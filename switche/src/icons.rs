

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::string::ToString;
use std::sync::{Arc, RwLock, OnceLock};
//use no_deadlocks::RwLock;
use std::thread::{sleep, spawn};
use std::time::{Duration};

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use rand::Rng;
use tracing::{info, warn};


use crate::config::Config;
use crate::switche::{Hwnd, SwitcheState, WinDatEntry};



/// Where an icon for a window is obtained from
#[derive (Debug, Default, Eq, PartialEq, Hash, Clone, Copy)]
enum IconSrc {
    #[default]
    HwndOrExe,   // ask the window first, falling back to the icon of its exe
    ImageFile,   // read the icon directly from an image file (uwp manifest png, or a config override)
}

#[derive (Debug, Default, Eq, PartialEq, Hash, Clone)]
struct HwndExePathPair { hwnd:Hwnd, path:String, src:IconSrc }

#[derive (Debug, Default, Copy, Clone)]
struct IconCacheMapping { cache_idx:usize, is_stale:bool }


/// A single icon-override rule, as configured via the [[icon_override]] tables in the conf file
#[derive (Debug, Clone)]
struct IconOverride {
    exe    : String,          // exe file-name, lowercased
    title  : Option<String>,  // full or partial window-title, lowercased
    path   : PathBuf,         // resolved to an absolute path
    allow_partial_match : bool,
}

impl IconOverride {
    /// note that the exe-name and title are expected to be pre-lowercased by the caller
    fn matches (&self, exe_name:&str, win_text:Option<&str>) -> bool {
        if self.exe != exe_name { return false }
        match (self.title.as_deref(), win_text) {
            (None, _)            => true,
            (Some (_), None)     => false,
            (Some (t), Some (w)) => if self.allow_partial_match { w.contains (t) } else { w == t },
        }
    }
}


#[derive (Default)]
pub struct IconsManager {

    // we'll store icons in a vec and just add remove mappings to its indices for associated hwnds
    icons_cache : RwLock <Vec <Arc <RenderImage>>>,
    // we'll use content-hashes of the icon pixels as map-key for reverse lookup
    icons_idx_map : RwLock <HashMap <u64, usize>>,

    // for hwnds, key needs to incl the exe-path as a hpp pair
    icons_hpp_map : RwLock <HashMap <HwndExePathPair, IconCacheMapping>>,
    // for exes, icons dont go stale, so directly mapping to icons idx
    icons_exe_map : RwLock <HashMap <String, usize>>,

    // we'll need a reverse lookup table from exe paths to check if they were queried
    queried_exe_cache : RwLock <HashSet <String>>,
    // but for hpps, since cache map key is hwnd+path, we'll store that as a map and compare against it (alt coudld use an hpp set)
    // (that will also ensure only one hpp for a hwnd is in the map as it should be)
    queried_hpp_cache : RwLock <HashMap <Hwnd, HwndExePathPair>>,

    // the [[icon_override]] rules from the configs, as parsed/resolved by this module
    icon_overrides : RwLock <Vec <IconOverride>>,

}



impl IconsManager {

    pub fn instance () -> &'static IconsManager {
        static INSTANCE: OnceLock <IconsManager> = OnceLock::new();
        INSTANCE .get_or_init ( || IconsManager::default() )
    }

    /// (re)parses the [[icon_override]] rules from the configs .. called upon config load/reload
    pub fn reload_icon_overrides (&'static self) {
        let conf_dir = Config::instance() .get_conf_dir();
        let overrides = Config::instance() .get_icon_override_entries() .into_iter() .enumerate()
            .filter_map (|(n, cfg)| parse_icon_override (n+1, cfg, conf_dir.as_deref()))
            .collect::<Vec <_>>();
        info! ("icon overrides active: {}", overrides.len());
        *self.icon_overrides.write().unwrap() = overrides;
    }

    /// Returns the configured icon-override path for a window, if any of the configured rules match
    fn get_icon_override_path (&self, exe_name:Option<&str>, win_text:Option<&str>) -> Option <PathBuf> {
        let overrides = self.icon_overrides.read().unwrap();
        if overrides.is_empty() { return None }
        let exe_name = exe_name?.to_lowercase();
        let win_text = win_text.map (str::to_lowercase);
        overrides.iter() .find (|r| r.matches (&exe_name, win_text.as_deref())) .map (|r| r.path.clone())
    }

    fn make_hwnd_path_pair (wde:&WinDatEntry) -> Option<HwndExePathPair> {
        // a configured override takes precedence over anything the window/exe/manifest provides
        let override_path = Self::instance() .get_icon_override_path (
            wde.exe_path_name.as_ref() .map (|p| p.name.as_ref()),
            wde.win_text.as_deref()
        );
        if let Some (path) = override_path {
            return Some (HwndExePathPair {
                hwnd : wde.hwnd,
                path : path.to_string_lossy() .into_owned(),
                src  : IconSrc::ImageFile,
            })
        }
        if wde.is_uwp_app == Some(true) {
            return wde.uwp_icon_path.as_ref() .map (|p| HwndExePathPair {
                hwnd : wde.hwnd,
                path : p.clone(),           // note: for uwp, the path holds the manifest icon path, not the exe path
                src  : IconSrc::ImageFile,
            })
        }
        wde.exe_path_name.as_ref() .map (|p| HwndExePathPair {
            hwnd : wde.hwnd,
            path : p.full_path.to_string(),
            src  : IconSrc::HwndOrExe,
        })
    }

    pub fn get_cached_icon_idx (&'static self, wde:&WinDatEntry) -> Option<usize> {
        // note that to allow marking stale, we always return from hwnd map, even for those where the cache idx is from exe-icon cache
        Self::make_hwnd_path_pair (wde) .and_then ( |hpp| {
            self.icons_hpp_map.read().unwrap() .get(&hpp) .map (|icm| icm.cache_idx)
        } )
    }

    /// returns the shared, immutable render image for a window's icon (if one has been extracted yet)
    pub fn get_cached_icon_image (&'static self, wde:&WinDatEntry) -> Option <Arc <RenderImage>> {
        let idx = Self::make_hwnd_path_pair (wde) .and_then ( |hpp| {
            self.icons_hpp_map.read().unwrap() .get(&hpp) .map (|icm| icm.cache_idx)
        })?;
        self.icons_cache.read().unwrap() .get (idx) .cloned()
    }

    pub fn remove_cached_icon_mapping (&'static self, wde:&WinDatEntry) {
        Self::make_hwnd_path_pair (wde) .into_iter() .for_each ( |hpp| {
            self.icons_hpp_map .write().unwrap() .remove(&hpp);
            self.queried_hpp_cache .write().unwrap() .remove(&hpp.hwnd);
        } );
    }


    pub fn mark_cached_icon_mapping_stale (&'static self, wde:&WinDatEntry) {
        if let Some(hpp) = Self::make_hwnd_path_pair(wde) {
            self.icons_hpp_map.write().unwrap() .get_mut(&hpp) .iter_mut().for_each (|icm| { icm.is_stale = true });
        }
    }
    pub fn mark_all_cached_icon_mappings_stale (&'static self) {
        self.icons_hpp_map.write().unwrap() .iter_mut() .for_each (|(_,icm)| { icm.is_stale = true })
    }

    /// Drops all hwnd/exe icon mappings and the queried-caches, while keeping the extracted pixel
    /// .. cache (which is content-addressed and stays valid). Needed on config reload, since icon
    /// .. overrides can change the hpp (cache key) for a window, which would otherwise leave the
    /// .. mappings under the prior key orphaned
    pub fn clear_all_icon_mappings (&'static self) {
        self.icons_hpp_map  .write().unwrap() .clear();
        self.icons_exe_map  .write().unwrap() .clear();
        self.queried_hpp_cache .write().unwrap() .clear();
        self.queried_exe_cache .write().unwrap() .clear();
    }

    pub fn queue_icon_refresh (&'static self, wde:&WinDatEntry) {
        self.mark_cached_icon_mapping_stale(wde);
        self.process_found_hwnd_exe_path(wde);
    }

    pub fn clear_dead_hwnd (&'static self, wde:&WinDatEntry) {
        self.remove_cached_icon_mapping(wde)
    }

    fn queue_hwnd_icon_query (&'static self, hpp:&HwndExePathPair) {
        //debug!("hwnd icon query: {:?} : {:?}", &hpp.hwnd, &hpp.path.clone().split(r"\").last());
        let hppc = hpp.clone();
        spawn ( move || unsafe {
            if let Some(img) = icon_extraction::extract_hwnd_icon (hppc.hwnd.HWND()) {
                self.icon_data_callback (&hppc, img, true);
            } else {
                self.queue_exe_icon_query (&hppc);
            }
        } );
    }

    fn queue_exe_icon_query (&'static self, hpp:&HwndExePathPair) {
        let hppc = hpp.clone();
        spawn ( move || unsafe {
            let delay = rand::thread_rng().gen_range(10..80);
            sleep (Duration::from_millis(delay));   // randomized so multiple fallbacks on same exe dont race together
            let was_past_queried = self.queried_exe_cache.read().unwrap().contains(&hppc.path);
            if !was_past_queried {
                self.queried_exe_cache .write().unwrap() .insert (hppc.path.clone());
                let img = icon_extraction::extract_exe_path_icon (&hppc.path) .or_else (|| icon_extraction::get_default_icon());
                // note ^^ this is the win default 'exe' icon, not our empty icon
                img .into_iter() .for_each (|i| self.icon_data_callback (&hppc, i, false));
            } else {
                // if multiple hwnds for same app get queued, because of random delay and cache checking the second one might end up here
                // so hopefully we have a cached icon and we can populate its icm with it
                let cache_idx_opt = self.icons_exe_map .read().unwrap() .get(&hppc.path) .copied();
                if let Some(cache_idx) = cache_idx_opt {
                    self.handle_icon_cache_mapping_update (cache_idx, false, false, &hppc);
                } else { warn!("WARNING: exe icon lookup says prior-queried but nothing in cache!")
                    // means we tried the exe query and failed .. nothing to do as thats prob not gonna change
                }
        } } );
    }

    /// Loads an icon directly from an image file (a config override, or a uwp manifest icon)
    fn queue_file_icon_query (&'static self, hpp:&HwndExePathPair) {
        let hppc = hpp.clone();
        spawn ( move || unsafe {
            // note that we deliberately re-read the file on every (stale) query, so that edits to
            // .. an override icon file show up on Refresh .. the content-hash cache keeps that cheap
            let img = icon_extraction::extract_image_file_icon (&hppc.path);
            if img.is_none() { warn! ("WARNING: could not load icon file: {:?}", &hppc.path) }
            let img = img .or_else (|| icon_extraction::get_default_icon());
            img .into_iter() .for_each (|i| self.icon_data_callback (&hppc, i, false));
        } );
    }

    fn icon_data_callback (&'static self, hpp:&HwndExePathPair, img:RgbaImage, is_from_hwnd:bool) {
        if img.width() == 0 || img.height() == 0 {
            warn! ("WARNING: got empty icon-image callback for hwnd: {:?} {:?}", hpp.hwnd, &hpp.path.rsplit('\\').next());
            if is_from_hwnd { self.queue_exe_icon_query (hpp) }
            return
        }
        // apply the old-ui presentation (dim + gpui's BGRA layout) before caching
        let img = finalize_icon (img);
        let icon_hash = hash_icon (&img);

        // icons are content-addressed, so identical pixels always resolve to the same
        // .. immutable cache entry (and therefore the same shared RenderImage)
        let prior_cache_idx = self.icons_idx_map.read().unwrap() .get (&icon_hash) .copied();
        let cache_idx = prior_cache_idx .unwrap_or_else ( || {
            let mut icm = self.icons_cache.write().unwrap();
            let mut iidm = self.icons_idx_map.write().unwrap();
            // re-check under the write lock in case another callback just inserted it
            if let Some (idx) = iidm.get(&icon_hash).copied() { return idx }
            let new_cache_idx = icm.len();
            iidm.insert (icon_hash, new_cache_idx);
            let frames : smallvec::SmallVec<[Frame; 1]> = smallvec::smallvec![Frame::new (img)];
            icm.push (Arc::new (RenderImage::new (frames)));
            new_cache_idx
        } );
        //debug!("ico-cb (exe?:{:?}) (idx:{:?}) : {:?}", !is_from_hwnd, cache_idx, hpp.path.clone().split(r"\").last());
        // now we can send it for hwnd/path icon-idx mappings
        self.handle_icon_cache_mapping_update (cache_idx, is_from_hwnd, prior_cache_idx.is_none(), hpp);
    }
    fn handle_icon_cache_mapping_update (&'static self, cache_idx:usize, is_from_hwnd:bool, is_new_icon:bool, hpp:&HwndExePathPair) {
        let ss = SwitcheState::instance();
        // we'll update mappings, and use the return val to see if the mapping is new or changed
        let is_mapping_update = if is_from_hwnd {
            let prior = self.icons_hpp_map.write().unwrap() .insert (hpp.clone(), IconCacheMapping { cache_idx, is_stale:false});
            Some(cache_idx) != prior.map (|icm| icm.cache_idx)
        } else {
            let exe_prior  = self.icons_exe_map .write().unwrap() .insert (hpp.path.clone(), cache_idx);
            let hwnd_prior = self.icons_hpp_map .write().unwrap() .insert (hpp.clone(), IconCacheMapping { cache_idx, is_stale:false});
            Some(cache_idx) != exe_prior || Some(cache_idx) != hwnd_prior.map (|icm| icm.cache_idx)
        };
        if is_new_icon || is_mapping_update {
            // the icon is part of the row view, so queue a fresh model push
            ss.emit_model_queued();
        }
    }
    /* debug printout helper fns:
    pub fn stamp(&self) -> u128 { SystemTime::UNIX_EPOCH.elapsed().unwrap().as_millis() }
    fn hpp_split (&self, hpp:&HwndExePathPair) -> String { hpp.path.clone().split(r"\").last().unwrap_or("").into() }
    fn format_icp (&self, hpp:&HwndExePathPair) -> String { if let Some(icp) = self.icons_hwnd_map.read().unwrap().get(hpp) {
        let exe = hpp.path.clone().split(r"\").last().unwrap_or("").to_string();
        format! ("hwnd:{:?}, exe:{:?}, iid:{:?}, stale:{:?}", hpp.hwnd, exe, icp.cache_idx, icp.is_stale)
    } else {"hpp-icp-- None".into()} }
    // */


    pub fn process_found_hwnd_exe_path (&'static self, wde:&WinDatEntry) {
        if wde.should_exclude == Some(true) { return }
        if let Some(hpp) = Self::make_hwnd_path_pair(wde) {
            let was_past_queried = self.queried_hpp_cache.read().unwrap().get(&wde.hwnd).filter(|h| *h == &hpp).is_some();
            let do_refresh = Some(true) != self.icons_hpp_map.read().unwrap().get(&hpp).map(|icm| !icm.is_stale);
            if !was_past_queried || do_refresh {
                self.queried_hpp_cache .write().unwrap() .insert(wde.hwnd, hpp.clone());
                match hpp.src {
                    IconSrc::HwndOrExe => self.queue_hwnd_icon_query (&hpp),
                    IconSrc::ImageFile => self.queue_file_icon_query (&hpp),
                }
        } };
    }


}


/// Parses/validates one [[icon_override]] config entry .. invalid entries are logged and skipped,
/// .. so that the app's own icon is shown rather than a broken override
fn parse_icon_override (rule_no:usize, cfg:(Option<String>, Option<String>, Option<String>, bool), conf_dir:Option<&Path>) -> Option <IconOverride> {
    let (exe, title, path, allow_partial_match) = cfg;
    let exe  = exe.as_deref() .map (str::trim) .filter (|s| !s.is_empty());
    let path = path.as_deref() .map (str::trim) .filter (|s| !s.is_empty());
    let (Some (exe), Some (path)) = (exe, path) else {
        warn! ("WARNING: icon_override #{}: needs both 'exe' and 'path' .. skipping", rule_no);
        return None
    };
    let path = resolve_icon_path (path, conf_dir);
    let Some ((w, h)) = image_file_dimensions (&path) else {
        warn! ("WARNING: icon_override #{} ({}): cannot read image file {:?} .. skipping", rule_no, exe, path);
        return None
    };
    if w != h {
        warn! ("WARNING: icon_override #{} ({}): {:?} is {}x{}, but a square icon is expected .. it will be rendered at 16px height w proportional width", rule_no, exe, path, w, h);
    }
    Some (IconOverride {
        exe                 : exe.to_lowercase(),
        title               : title.as_deref() .map (str::trim) .filter (|s| !s.is_empty()) .map (str::to_lowercase),
        allow_partial_match,
        path,
    })
}

/// Resolves an icon path from the configs .. absolute paths are used as-is, while relative ones are
/// .. resolved against the directory holding the config file (never against the cwd)
fn resolve_icon_path (raw:&str, conf_dir:Option<&Path>) -> PathBuf {
    let path = Path::new (raw);
    if path.is_absolute() { return path.to_path_buf() }
    conf_dir.map (|d| d.join(path)) .unwrap_or_else (|| path.to_path_buf())
}

/// Reads just the dimensions of an image file (i.e. validates its header) without decoding it all
fn image_file_dimensions (path:&Path) -> Option <(u32, u32)> {
    image::ImageReader::open (path) .ok()? .with_guessed_format() .ok()? .into_dimensions() .ok()
}


/// Applies the old-ui's icon presentation (brightness 90%) and converts to gpui's BGRA layout.
fn finalize_icon (mut img:RgbaImage) -> RgbaImage {
    for p in img.pixels_mut() {
        p.0[0] = (p.0[0] as f32 * 0.9) as u8;
        p.0[1] = (p.0[1] as f32 * 0.9) as u8;
        p.0[2] = (p.0[2] as f32 * 0.9) as u8;
        p.0.swap (0, 2);
    }
    img
}

/// Content-hash of an icon's pixels (used to dedup identical icons across windows/exes).
fn hash_icon (img:&RgbaImage) -> u64 {
    let mut h = DefaultHasher::new();
    img.width() .hash (&mut h);
    img.height().hash (&mut h);
    img.as_raw().hash (&mut h);
    h.finish()
}





pub(crate) mod uwp_processing {
    use std::path::{Path, PathBuf};
    use tracing::error;

    pub struct ManifestParse { pub(crate) ico:PathBuf, pub(crate) exe:PathBuf }

    pub fn get_uwp_manifest_parse (exe_path:&String) -> Option<ManifestParse> {
        fn append_manifest_path (p:&Path) -> PathBuf { p.join("AppxManifest.xml") }
        let exe_path = Path::new (exe_path);
        let mut manifest = exe_path.parent().map(append_manifest_path);
        if manifest.as_ref().filter(|mf| mf.exists()).is_none() {
            manifest = Some (append_manifest_path(exe_path));
        }
        let mut buf = Vec::new();
        let mut ico_path : Option<String> = None;
        let mut app_path : Option<String> = None;
        use quick_xml::events::Event::*;
        manifest.as_ref() .filter (|mf| mf.exists()) .iter() .for_each (|mf| {
            quick_xml::reader::Reader::from_file(mf) .ok() .iter_mut() .for_each ( |reader| {
                loop {
                    match reader.read_event_into(&mut buf) {
                        Err (e) => { error!("UWP Manifest parse error at position {}: {:?}", reader.buffer_position(), e); break; },
                        Ok (Eof) => break,
                        Ok (Start (ref e)) => {
                            reader.decoder() .decode (e.name().as_ref()) .ok() .iter() .for_each (|tag| {
                            if tag == "Application"  {
                                app_path = e.attributes() .filter (|a| a.as_ref().ok() .filter (|a| a.key.as_ref() == "Executable".as_bytes()) .is_some())
                                    .flatten() .next() .map (|a| String::from_utf8_lossy(&a.value).into_owned());
                            } else if tag == "uap:VisualElements" || tag == "VisualElements" {
                                ico_path = e.attributes() .filter (|a| a.as_ref().ok() .filter (|a| a.key.as_ref() == "Square44x44Logo".as_bytes()) .is_some())
                                    .flatten() .next() .map (|a| String::from_utf8_lossy(&a.value).into_owned());
                            }
                        } ) },
                        _ => (),
                    }
                    if ico_path.is_some() && app_path.is_some() { break }
            } } )
        } );
        fn get_checked_file_path (file:&Path) -> Option<PathBuf> {
            let stem = file.file_stem()? .to_str()?;
            file.parent()? .read_dir().ok()? .flat_map (|e| Some(e.ok()?.path())) .find (|p|
                p.file_name() .filter (|f| f.to_string_lossy().contains(stem)) .is_some()
            )
        }
        fn get_full_path (rel_path:&String, manifest:&Path) -> Option<PathBuf> {
            manifest.parent() .map (|mpp| mpp.join(rel_path))
        }
        if let Some(mf) = manifest.as_ref() {
        if let (Some(ico), Some(exe)) = (ico_path, app_path) { //dbg!((&ico, &exe));
        if let (Some(ico), Some(exe)) = ( get_full_path(&ico,mf), get_full_path(&exe,mf) ) {
        if let (Some(ico), Some(exe)) = ( get_checked_file_path(&ico), Some(exe) ) { //dbg! ((&ico,&exe));
            return Some ( ManifestParse {ico, exe} );
        } } } }
        None
    }


}




pub(crate) mod icon_extraction {
    use std::mem;
    use std::ops::Not;
    use std::path::Path;

    use image::RgbaImage;

    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, WPARAM};
    use windows::Win32::Graphics::Gdi::{BITMAP, DeleteObject, GetBitmapBits, GetObjectW, HGDIOBJ};
    use windows::Win32::UI::Shell::{ExtractAssociatedIconA};
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, GCL_HICON, GCL_HICONSM, GetClassLongPtrW, GetIconInfo, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2,
        ICONINFO, IDI_APPLICATION, LoadIconW, SendMessageA, WM_GETICON
    };

    pub unsafe fn extract_exe_path_icon (exe_path:&String) -> Option<RgbaImage> {
        //debug!("exe-ico-ext-- {:?}", exe_path.split(r"\").last());
        let mut path_arr = [0u8; 128];
        path_arr[.. exe_path.len()] .copy_from_slice (exe_path.as_bytes());
        let mut icon_idx = 0u16;
        let hicon = ExtractAssociatedIconA (HINSTANCE::default(), &mut path_arr, &mut icon_idx);
        hicon_to_rgba(hicon)
    }

    pub unsafe fn extract_hwnd_icon (hwnd:HWND) -> Option<RgbaImage> {
        let mut hicon = HICON::default();
        // first we'll ask the window directly for the latest icon it has
        if hicon.is_invalid() { hicon = HICON ( SendMessageA ( hwnd, WM_GETICON, WPARAM (ICON_BIG    as usize), LPARAM(0) ) .0 as *mut _ ) }
        if hicon.is_invalid() { hicon = HICON ( SendMessageA ( hwnd, WM_GETICON, WPARAM (ICON_SMALL  as usize), LPARAM(0) ) .0 as *mut _ ) }
        if hicon.is_invalid() { hicon = HICON ( SendMessageA ( hwnd, WM_GETICON, WPARAM (ICON_SMALL2 as usize), LPARAM(0) ) .0 as *mut _ ) }
        // else we'll try and get the icon for its registered window class
        if hicon.is_invalid() { hicon = HICON ( GetClassLongPtrW ( hwnd, GCL_HICON ) as *mut _   ) }
        if hicon.is_invalid() { hicon = HICON ( GetClassLongPtrW ( hwnd, GCL_HICONSM ) as *mut _  ) }

        hicon_to_rgba(hicon)
    }
    pub unsafe fn get_default_icon () -> Option<RgbaImage> {
        // IDI_APPLICATION pulls the default system 'application' icon as fallback
        let hicon = LoadIconW (HINSTANCE::default(), IDI_APPLICATION) .unwrap_or_default();
        hicon_to_rgba(hicon)
    }
    /// Loads an icon from an arbitrary image file (png/ico/jpg/bmp etc), normalizing its size for
    /// .. the cache .. (used for config-specified icon overrides, and for uwp manifest icons)
    pub unsafe fn extract_image_file_icon (path:&str) -> Option<RgbaImage> {
        let decoded = image::ImageReader::open (Path::new(path)) .ok()
            .and_then (|r| r.with_guessed_format().ok())
            .and_then (|r| r.decode().ok())
            .map (|img| img.to_rgba8());
        // some .ico files (e.g. those written by a few converters) have slightly malformed
        // .. directory entries that windows itself tolerates but the image-decoder rejects
        let img = decoded .or_else (|| extract_icon_file_native (path))?;
        Some (downscale_icon (img))
    }

    /// Fallback for icon files that the image-decoder could not read .. shell out to windows itself
    unsafe fn extract_icon_file_native (path:&str) -> Option<RgbaImage> {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{LoadImageW, IMAGE_ICON, LR_LOADFROMFILE};
        let wide : Vec<u16> = path.encode_utf16() .chain (std::iter::once(0)) .collect();
        let handle = LoadImageW (HINSTANCE::default(), PCWSTR(wide.as_ptr()), IMAGE_ICON, 0, 0, LR_LOADFROMFILE) .ok()?;
        if handle.is_invalid() { return None }
        hicon_to_rgba (HICON (handle.0 as *mut _))
    }

    /// Downscales large source images to twice the system small-icon size, which leaves headroom
    /// .. for high-dpi rendering without wasting cache/GPU memory on oversized source assets
    fn downscale_icon (img:RgbaImage) -> RgbaImage {
        let max_dim = crate::win_apis::win_get_small_icon_size() .saturating_mul (2) .max (16);
        let (w, h) = (img.width(), img.height());
        if w <= max_dim && h <= max_dim { return img }
        let scale = max_dim as f32 / w.max(h) as f32;
        let nw = ((w as f32 * scale) .round() as u32) .max (1);
        let nh = ((h as f32 * scale) .round() as u32) .max (1);
        image::imageops::resize (&img, nw, nh, image::imageops::FilterType::Lanczos3)
    }


    unsafe fn hicon_to_rgba (hicon: HICON) -> Option<RgbaImage> {

        if hicon.is_invalid() { return None }

        // first gotta get the details on the icon
        let mut info = ICONINFO::default();
        let res = GetIconInfo (hicon, &mut info as *mut _);
        if res.is_err() { return None }

        // then we'll get the actual bitmap (and later its mask if necessary)
        let mut bmp = BITMAP::default();
        let _ = GetObjectW ( HGDIOBJ (info.hbmColor.0), mem::size_of::<BITMAP>() as i32, Some ( &mut bmp as *mut BITMAP as _) );
        let buf_size = bmp.bmWidth * bmp.bmHeight * 4;
        let mut buf = vec![0u8; buf_size as usize];
        let _ = GetBitmapBits (info.hbmColor, buf_size, buf.as_mut_ptr() as _);

        //let title =  crate::switche::SwitcheState::instance().hwnd_map.read().unwrap().get(&_hwnd.0).and_then(|wde| wde.win_text.to_owned()).unwrap_or_default();
        //debug! ("hwnd:{} \t: w:{},h:{}, {}bpp .. {}", _hwnd.0, bmp.bmWidth, bmp.bmHeight, bmp.bmBitsPixel, title);

        // we'll check to see if all alpha values are 0, in which case we'll fallback to looking at the mask
        let mut alpha_invalid = true;
        for n in 0 .. buf.len()/4 {
            if buf [n*4 + 3] != 0 { alpha_invalid = false; break }
        }

        // lets do the same for the mask (if the alpha channel was invalid)
        let use_mask = alpha_invalid && info.hbmMask.is_invalid().not();
        let buf_size_mask = bmp.bmWidth * bmp.bmHeight / 8;
        let mut mask = BITMAP::default();
        let mut buf_mask = vec![0u8; buf_size_mask as usize];
        if use_mask {
            let _ = GetObjectW ( HGDIOBJ (info.hbmMask.0), mem::size_of::<BITMAP>() as i32, Some ( &mut mask as *mut BITMAP as _) );
            let _ = GetBitmapBits (info.hbmMask, buf_size_mask, buf_mask.as_mut_ptr() as _);
        }

        // requesting info has the system allocate the bitmap and mask, should release that memory
        let _ = DeleteObject (info.hbmColor);
        let _ = DeleteObject (info.hbmMask);
        let _ = DestroyIcon  (hicon);

        // then rearrange the bitmap into rgba channels for the image representation
        for (i, chunk) in buf.chunks_exact_mut(4).enumerate() {
            let [b, _g, r, a] = chunk else { unreachable!() };
            mem::swap(b, r);
            //if alpha_invalid { *a = 0xFF }
            // ^^ this alone mostly works w/o loading mask, but ofc the transparency would be lost
            if use_mask {
                let mask_byte = buf_mask.get(i/8).unwrap_or(&0);
                let mask_bit = 1 << (i % 8);
                *a = if mask_byte & mask_bit != 0 { *a } else { 0xFF };
            }
        }
        RgbaImage::from_vec (bmp.bmWidth as u32, bmp.bmHeight as u32, buf)
    }


}

#[cfg(test)]
mod test {
    use super::*;

    fn icon_override_rule (exe:&str, title:Option<&str>, allow_partial_match:bool) -> IconOverride {
        IconOverride {
            exe                 : exe.to_lowercase(),
            title               : title.map (|t| t.to_lowercase()),
            allow_partial_match,
            path                : PathBuf::from ("unused"),
        }
    }

    #[test]
    fn icon_override_matches_exe_only () {
        let ovr = icon_override_rule ("chrome.exe", None, false);
        assert! (ovr.matches ("chrome.exe", Some ("anything")));
        assert! (ovr.matches ("chrome.exe", None));
        assert! (! ovr.matches ("msedge.exe", Some ("anything")));
    }

    #[test]
    fn icon_override_matches_title_exact_and_partial () {
        let exact   = icon_override_rule ("chrome.exe", Some ("Simplenote"), false);
        let partial = icon_override_rule ("chrome.exe", Some ("Deepseek Platform"), true);
        // exact match needs the full title, partial needs only a substring
        assert! (exact.matches ("chrome.exe", Some ("simplenote")));
        assert! (! exact.matches ("chrome.exe", Some ("simplenote - google chrome")));
        assert! (! exact.matches ("chrome.exe", None));
        assert! (partial.matches ("chrome.exe", Some ("deepseek platform")));
        assert! (partial.matches ("chrome.exe", Some ("deepseek platform - google chrome")));
        assert! (! partial.matches ("chrome.exe", Some ("chatgpt")));
    }

    #[test]
    fn resolve_icon_path_uses_conf_dir_for_relative_paths () {
        let conf_dir = Path::new (r"C:\some\conf\dir");
        assert_eq! (resolve_icon_path (r"D:\icons\a.png", Some (conf_dir)), PathBuf::from (r"D:\icons\a.png"));
        assert_eq! (resolve_icon_path (r"icons\a.png", Some (conf_dir)), conf_dir.join (r"icons\a.png"));
    }

    #[test]
    fn parse_icon_override_skips_invalid_rules () {
        // we need a real image file for the valid rules, and a dir for the relative-path rule
        let dir = std::env::temp_dir() .join (format! ("switche-icon-override-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all (&dir);
        let png = dir.join ("deepseek.png");
        let px = image::Rgba::<u8> ([10, 20, 30, 255]);
        image::RgbaImage::from_pixel (64, 64, px) .save (&png) .unwrap();
        let abs = png.to_string_lossy() .into_owned();

        let abs_rule = parse_icon_override (1, (Some ("chrome.exe".into()), Some ("Simplenote".into()), Some (abs.clone()), false), Some (&dir));
        assert! (abs_rule.is_some());
        let abs_rule = abs_rule.unwrap();
        assert_eq! (abs_rule.exe, "chrome.exe");
        assert_eq! (abs_rule.title.as_deref(), Some ("simplenote"));
        assert! (! abs_rule.allow_partial_match);
        assert_eq! (abs_rule.path, png);

        let rel_rule = parse_icon_override (2, (Some ("chrome.exe".into()), Some ("DeepSeek Platform".into()), Some ("deepseek.png".into()), true), Some (&dir));
        assert! (rel_rule.is_some());
        let rel_rule = rel_rule.unwrap();
        assert! (rel_rule.allow_partial_match);
        assert_eq! (rel_rule.path, dir.join ("deepseek.png"));   // relative path got resolved against conf-dir

        // a missing image file, and a rule with no exe, are both skipped
        let bad_path = parse_icon_override (3, (Some ("chrome.exe".into()), None, Some ("does-not-exist.png".into()), false), Some (&dir));
        assert! (bad_path.is_none());
        let no_exe = parse_icon_override (4, (None, Some ("some title".into()), Some (abs), false), Some (&dir));
        assert! (no_exe.is_none());

        let _ = std::fs::remove_dir_all (&dir);
    }

    #[test]
    fn calculator_manifest_test () { unsafe {
        let calc_loc = r"C:\Program Files\WindowsApps\Microsoft.WindowsCalculator_11.2210.0.0_x64__8wekyb3d8bbwe\CalculatorApp.exe".to_string();
        let mfp = crate::icons::uwp_processing::get_uwp_manifest_parse (&calc_loc);
        assert! (mfp.is_some());
        if let Some(ico_path) = mfp.as_ref() .map(|mfp| mfp.ico.to_string_lossy()) {
            assert! (crate::icons::icon_extraction::extract_image_file_icon (ico_path.as_ref()).is_some());
        }
    } }
    #[test]
    fn dbgview_ico_test () { unsafe {
        let dbgview_loc = r"C:\yakdat\downloads\ins-bin\SysinternalsSuite\dbgview64.exe".to_string();
        assert! (crate::icons::icon_extraction::extract_exe_path_icon (&dbgview_loc).is_some());
    } }

    #[test]
    fn image_file_icon_extraction_downscales () { unsafe {
        let dir = std::env::temp_dir() .join (format! ("switche-icon-extract-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all (&dir);
        let png = dir.join ("big-oversized.png");
        let px = image::Rgba::<u8> ([200, 40, 40, 255]);
        image::RgbaImage::from_pixel (256, 256, px) .save (&png) .unwrap();

        let img = crate::icons::icon_extraction::extract_image_file_icon (png.to_str().unwrap()) .unwrap();
        assert_eq! (img.width(), img.height());
        assert! (img.width() < 256, "expected downscale, got {}x{}", img.width(), img.height());

        let _ = std::fs::remove_dir_all (&dir);
    } }
}

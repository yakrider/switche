#![allow (non_snake_case, non_upper_case_globals)]

use std::{fs, io, time};
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, RwLock, LazyLock, OnceLock};

use toml_edit::DocumentMut;

use tracing::{info, error, warn, Level};
use tracing::metadata::LevelFilter;
use tracing_appender::non_blocking;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{Layer, Registry, reload};
use tracing_subscriber::fmt::time::LocalTime;
use tracing_subscriber::reload::Handle;
use tracing_subscriber::prelude::*;

use crate::deferred::{CoalescingExecutor, DeferredExecutor};
use crate::switche::SwitcheState;
use crate::win_apis;




#[derive (Debug)]
pub struct Config {
    pub toml     : RwLock <Option <DocumentMut>>,
    pub default  : DocumentMut,
    pub loglevel : RwLock <Option <Handle <LevelFilter, Registry>>>,
}





// first some module level helper functions ..
/// Returns the directory of the currently running executable
fn get_app_dir () -> Option<PathBuf> {
    std::env::current_exe().ok() .and_then (|p| p.parent() .map (|p| p.to_path_buf()))
}

/// Checks whether a path is readonly .. note: this is not a good indicator of whether the path is writeable by a user
fn _is_writeable (path: &Path) -> bool {
    if let Ok(metadata) = fs::metadata(path) {
        metadata.permissions().readonly().not()
        // ^^ doesnt work .. its a direct read-only flag check, orthogonal to user-role based permissions
    } else { false }
}

/// Checks whether a path is writeable by the current user by attempting to open/create a file in write mode
fn is_writeable (path: &Path) -> bool {
    fs::OpenOptions::new().write(true).create(true).truncate(false).open(path).is_ok()
    // note that ^^ this is similar to 'touch' and will create an empty file if it doesnt exist
}

/// Returns the newest dated log file in the given directory (ignoring the rolling appender's 'latest' symlink)
fn get_newest_log_file (dir:&Path) -> Option <PathBuf> {
    fs::read_dir (dir) .ok()?
        .filter_map (|e| e.ok())
        .filter (|e| {
            let fname = e.file_name();
            let fname = fname.to_string_lossy();
            fname .starts_with (Config::LOG_FILE_NAME_PREFIX)
                && fname .ends_with (".log")
                && fname .as_ref() != Config::LATEST_LOG_FILE_NAME
        })
        .filter_map (|e| e.metadata() .ok() .filter (|m| m.is_file()) .and_then (|m| m.modified() .ok()) .map (|t| (t, e.path())) )
        .max_by_key (|(t, _)| *t)
        .map (|(_, p)| p)
}




impl Config {

    pub fn instance () -> &'static Config {
        static INSTANCE: OnceLock <Config> = OnceLock::new();
        INSTANCE .get_or_init ( || {
            let conf = Config {
                toml     : RwLock::new (None),
                default  : DocumentMut::from_str (include_str!("../../switche.conf.toml")).unwrap(),
                // ^^ our switche.conf.toml is at root of project, the include_str macro will load the contents at compile time
                loglevel : RwLock::new (None),
            };
            conf.load();
            conf
        } )
    }

    pub const CONF_FILE_NAME  : &'static str = "switche.conf.toml";
    pub const UNKNOWN_EXE_STR : &'static str = "__unknown__";

    /// Suffix we append to the config-file name for its (single-slot) backup, which lives in the same
    /// directory as the config itself .. e.g. 'switche.conf.toml.bkp'
    pub const CONF_BKP_SUFFIX : &'static str = ".bkp";

    pub const LOG_FILE_NAME_PREFIX : &'static str = "switche_log_";
    pub const LATEST_LOG_FILE_NAME : &'static str = "switche_log_latest_.log";

    pub const SWITCHE_VERSION : &'static str = env!("CARGO_PKG_VERSION");


    fn get_config_file (&self) -> Option<PathBuf> {  //debug! ("get_config_file called");
        let app_dir_loc = get_app_dir() .map (|p| p.join(Self::CONF_FILE_NAME));
        //println! ("app_dir_loc: {:?}", app_dir_loc);
        //win_apis::write_win_dbg_string (&format!("SWITCHE : app_dir_loc: {:?}", &app_dir_loc));
        if app_dir_loc.as_ref() .is_some_and (|p| is_writeable(p)) {
            return app_dir_loc
        }
        let swi_data_dir = dirs::data_local_dir() .map (|p| p.join("Switche"));
        if swi_data_dir .as_ref() .is_some_and (|p| !p.exists()) {
            let _ = fs::create_dir (swi_data_dir.as_ref().unwrap());
        }
        let swi_data_dir_loc = swi_data_dir .map (|p| p.join(Self::CONF_FILE_NAME));
        //println! ("swi_data_dir_loc: {:?}", swi_data_dir_loc);
        //win_apis::write_win_dbg_string (&format!("SWITCHE : swi_data_dir_loc: {:?}", &swi_data_dir_loc));

        if swi_data_dir_loc .as_ref() .is_some_and (|p| is_writeable(p)) {
            return swi_data_dir_loc
        }
        None
    }
    /// Returns the directory the active config file lives in .. (also where logs go, and what
    /// .. relative paths in the configs are resolved against)
    pub fn get_conf_dir (&self) -> Option <PathBuf> {
        if let Some(conf_path) = self.get_config_file() {
            if let Some(conf_loc) = conf_path.parent() {
                return Some(conf_loc.to_path_buf())
        } }
        None
    }
    pub fn get_log_loc (&self) -> Option <PathBuf> { self.get_conf_dir() }

    /// Path of the config's single-slot backup file, which is kept right next to the config itself
    pub fn get_config_bkp_file (&self) -> Option <PathBuf> {
        let conf_path = self.get_config_file()?;
        let mut bkp_name = conf_path.file_name()?.to_os_string();
        bkp_name.push (Self::CONF_BKP_SUFFIX);
        Some (conf_path.with_file_name (bkp_name))
    }


    pub fn trigger_config_file_edit (&'static self) {
        if let Some (conf_path) = self.get_config_file() {
            if let Err (code) = win_apis::shell_open_path (&conf_path) {
                warn! ("[edit-config] could not open {:?} (shell-execute code {})", conf_path, code);
            }
        }
    }
    /// Opens the latest log file (the rolling appender's 'latest' symlink) in its default application
    pub fn trigger_log_file_open (&self) {
        let Some (log_dir) = self.get_log_loc() else {
            warn! ("[open-log] no usable log location");
            return
        };
        let latest_log = log_dir .join (Self::LATEST_LOG_FILE_NAME);
        // note: we open the symlink's target rather than the symlink itself .. shell-execute refuses
        // .. symlink paths outright (SE_ERR_NOASSOC for the long, 8.3 short and '\\?\' forms alike),
        // .. and the appender rotates the link anyway, so the dated log is what we want to show
        let latest_target = fs::read_link (&latest_log) .ok()
            .map (|t| if t.is_absolute() { t } else { log_dir .join (t) });
        let Some (log_file) = latest_target .filter (|t| t.is_file()) .or_else (|| get_newest_log_file (&log_dir)) else {
            warn! ("[open-log] no log files found in {:?} .. opening the folder instead", log_dir);
            if let Err (code) = win_apis::shell_open_path (&log_dir) {
                error! ("[open-log] could not open the log folder either (shell-execute code {})", code);
            }
            return
        };
        info! ("[open-log] opening {:?}", log_file);
        if let Err (code) = win_apis::shell_open_path (&log_file) {
            warn! ("[open-log] shell-open failed for {:?} (shell-execute code {})", log_file, code);
        }
    }
    /// Copies the current on-disk config out to its single-slot backup (same dir), and reports whether
    /// the config file is therefore safe to overwrite.
    ///
    /// We only skip the copy when there is nothing to lose, i.e. when the config file does not exist
    /// (first run), is empty, or is still exactly the packaged default. In that last case we also
    /// deliberately leave any existing backup alone, so a second (or third) reset cannot replace a
    /// backup holding the user's real customizations with default content.
    fn backup_config_file (&self) -> bool {
        let Some (conf_path) = self.get_config_file() else {
            return true // no usable config location .. nothing can be persisted (nor protected)
        };
        let Ok (metadata) = fs::metadata (&conf_path) else {
            return true // no existing config file .. nothing to back up
        };
        if !metadata.is_file() || metadata.len() == 0 {
            return true
        }
        match fs::read_to_string (&conf_path) {
            Ok (cfg_str) if cfg_str == self.default.to_string() => return true,
            Ok (_) => {}
            // if we cant read it as text, we'll still copy it byte for byte below .. (eg non-utf8 edits)
            Err (e) => warn! ("[conf-backup] could not read {:?} ({}) .. copying it as raw bytes", conf_path, e),
        }
        let Some (bkp_path) = self.get_config_bkp_file() else {
            warn! ("[conf-backup] could not determine a backup path for {:?}", conf_path);
            return false
        };
        if let Err (e) = fs::copy (&conf_path, &bkp_path) {
            warn! ("[conf-backup] failed to copy {:?} to {:?} : {}", conf_path, bkp_path, e);
            return false
        }
        info! ("[conf-backup] backed up {:?} to {:?}", conf_path, bkp_path);
        true
    }


    /// Resets the config to the packaged default and writes that back over the on-disk config.
    ///
    /// Since a reset discards all user customizations, the config being reset is first copied to its
    /// single-slot backup (see backup_config_file), and the overwrite only proceeds if that copy
    /// succeeded .. (returns whether the reset was applied)
    pub fn trigger_config_file_reset (&self) -> bool {
        if !self.backup_config_file() {
            warn! ("[conf-reset] could not back up the existing config .. leaving it untouched rather than overwriting it");
            return false
        }
        self.toml.write().unwrap() .replace (self.default.clone());
        if !self.write_back_toml() {
            warn! ("[conf-reset] config was reset in memory, but could not be written to disk");
            return false
        }
        true
    }


    pub fn load (&self) {
        let Some (toml) = self.read_config_file() else {
            // there's no writeable location, or the file was empty, or we failed to read or parse it ..
            // .. so we'll load the packaged defaults and write those back (keeping a backup of whatever
            // .. the config file held before, see trigger_config_file_reset)
            self.trigger_config_file_reset();
            return
        };
        self.toml.write().unwrap().replace(toml);
    }

    /// Reads and parses the config file, logging why it couldnt be used (in which case it returns None)
    fn read_config_file (&self) -> Option <DocumentMut> {
        let Some (conf_path) = self.get_config_file() else {
            warn! ("[conf-load] no writeable config location found .. falling back to packaged defaults");
            return None
        };
        let cfg_str = match fs::read_to_string (&conf_path) {
            Ok (cfg_str) => cfg_str,
            Err (e) if e.kind() == io::ErrorKind::NotFound => {
                info! ("[conf-load] no config file at {:?} .. using packaged defaults", conf_path);
                return None
            }
            Err (e) => {
                warn! ("[conf-load] could not read {:?} ({}) .. using packaged defaults", conf_path, e);
                return None
            }
        };
        if cfg_str.trim().is_empty() {
            info! ("[conf-load] config file at {:?} is empty .. using packaged defaults", conf_path);
            return None
        }
        match DocumentMut::from_str (&cfg_str) {
            Ok (toml) => Some (toml),
            Err (e) => {
                warn! ("[conf-load] could not parse {:?} ({}) .. using packaged defaults", conf_path, e);
                None
        }   }
    }

    /// Raw entries from the [[icon_override]] tables, as (exe, title, path, allow_partial_match)
    /// .. note that these are just the configured values .. their interpretation, validation and
    /// .. matching is owned by the icons module
    pub fn get_icon_override_entries (&self) -> Vec < (Option<String>, Option<String>, Option<String>, bool) > {
        let toml_guard = self.toml.read().unwrap();
        let Some (rules) = toml_guard.as_ref() .and_then (|t| t.get("icon_override")) .and_then (|t| t.as_array_of_tables()) else {
            return Vec::new()
        };
        rules.iter() .map (|e| (
            e.get("exe")   .and_then (|v| v.as_str()) .map (|v| v.to_string()),
            e.get("title") .and_then (|v| v.as_str()) .map (|v| v.to_string()),
            e.get("path")  .and_then (|v| v.as_str()) .map (|v| v.to_string()),
            e.get("allow_partial_match") .and_then (|v| v.as_bool()) .unwrap_or(false),
        ) ) .collect()
    }

    /// The status-bar spec .. interpretation/validation/fallback is owned by the status_bar module
    pub fn get_status_bar_spec (&self) -> crate::status_bar::StatusBarSpec {
        crate::status_bar::StatusBarSpec::parse (self.toml.read().unwrap().as_ref(), &self.default)
    }

    pub fn reload_log_level (&self) {
        // we'll revisit log-subscriber setup in case there was a switch from disabled to enabled
        // (but note we still want to have the initial setup_log_subscriber called direct from main first to keep around the flush guard)
        let _ = self.setup_log_subscriber();
        let log_level = self.get_log_level();
        warn! ("Setting log-level to {:?}", log_level.into_level());
        self.loglevel.write().unwrap().as_ref() .map (|h| {
            h.modify (|f| *f = log_level)
        } );
    }

    #[allow (clippy::result_unit_err)]
    pub fn setup_log_subscriber (&self) -> Result <WorkerGuard, ()> {
        // todo .. ^^ prob use actual errors, though little utility here

        if self.check_flag__logging_enabled().not() ||  self.loglevel.read().unwrap().is_some() {
            return Err(())
        }

        if let Some(log_loc) = self.get_log_loc() {

            let log_appender = RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix(Self::LOG_FILE_NAME_PREFIX)
                .filename_suffix("log")
                .latest_symlink (Self::LATEST_LOG_FILE_NAME)
                .max_log_files(7)
                .build(log_loc)
                .map_err (|_e| ())?;

            let (nb_log_appender, guard) = non_blocking (log_appender);

            let (level_filter, filter_handle) = reload::Layer::new(self.get_log_level());

            *self.loglevel.write().unwrap() = Some(filter_handle.clone());

            let timer = LocalTime::new ( ::time::format_description::parse (
                "[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3]"
            ).unwrap() );

            let file_subscriber = tracing_subscriber::fmt::Layer::new()
                .with_writer(nb_log_appender)
                .with_ansi(false) .with_timer(timer.clone()) .with_filter(level_filter);

            let console_subscriber = tracing_subscriber::fmt::Layer::new()
                .with_ansi(true) .with_timer(timer.clone()) //.with_filter(filter_handle)
                .with_file(true).with_line_number(true)
                .with_writer ( io::stderr.with_min_level(Level::WARN) .or_else(io::stdout) );

            tracing_subscriber::registry() .with (file_subscriber) .with (console_subscriber) .init();

            return Ok(guard)
        }
        Err(())
    }


    fn write_back_toml (&self) -> bool {
        //debug! ("write_back_toml");
        let Some (conf_path) = self.get_config_file() else { return false };
        let toml_str = self.toml.read().unwrap().as_ref() .map (|d| d.to_string()) .unwrap_or_default();
        if let Err (e) = fs::write (&conf_path, toml_str) {
            warn! ("[conf-write] failed to write {:?} : {}", conf_path, e);
            return false
        }
        true
    }
    fn write_back_toml_if_changed (&'static self) {
        let conf_path = self.get_config_file();
        if conf_path.is_none() { return }
        let toml_str = self.toml.read().unwrap().as_ref() .map (|d| d.to_string()) .unwrap_or_default();
        let old_toml_str = fs::read_to_string (conf_path.as_ref().unwrap()) .unwrap_or_default();
        if toml_str != old_toml_str {
            let _ = fs::write (conf_path.as_ref().unwrap(), toml_str);
        }
    }
    pub fn deferred_write_back_toml (&'static self) {
        static dfr_ex: LazyLock <DeferredExecutor> = LazyLock::new (DeferredExecutor::default);
        let action = Arc::new (move || self.write_back_toml_if_changed());
        dfr_ex .setup_deferred_action (action, time::Duration::from_millis(300));
    }



    fn check_flag (&self, flag_name:&str) -> bool {
        self.toml.read().unwrap().as_ref()
            .and_then (|t| t.get(flag_name))
            .and_then (|t| t.as_bool())
            .unwrap_or (self.default.get(flag_name).unwrap().as_bool().unwrap())
    }
    #[allow (dead_code)]
    fn set_flag (&'static self, flag_name:&str, flag_val:bool) {
        if let Some(toml) = self.toml.write().unwrap().as_mut() {
            toml [flag_name] = toml_edit::value (flag_val);
            self.deferred_write_back_toml();
        }
    }
    #[allow (dead_code)]
    fn toggle_flag (&'static self, flag_name:&str) -> bool {
        // WARNING: this fn is not synchronized, it is NOT suitable for unguarded high-freq or multi-threaded use
        let flag_val = self.check_flag(flag_name);
        self.set_flag(flag_name, flag_val.not());
        flag_val.not()
    }


    fn get_number (&self, key:&str) -> u32 {
        self.toml.read().unwrap().as_ref()
            .and_then (|t| t.get(key))
            .and_then (|t| t.as_integer().map(|n| n as u32))
            .unwrap_or ( self.default.get(key) .and_then (|t| t.as_integer().map(|n| n as u32)) .unwrap_or_default() )
    }

    fn get_string (&self, key:&str) -> String {
        self.toml.read().unwrap().as_ref()
            .and_then (|t| t.get(key))
            .and_then (|t| t.as_str()) .map (|s| s.to_string())
            .unwrap_or ( self.default.get(key) .and_then (|t| t.as_str()) .map (|s| s.to_string()) .unwrap_or_default() )
    }

    fn get_string_array (&self, key:&str) -> Vec<String> {
        self.toml.read().unwrap() .as_ref()
            .and_then (|t| t.get(key))
            .and_then (|t| t.as_array())
            .map (|t| t.iter() .filter_map (|v| v.as_str().map(|s| s.to_string())) .collect())
            .unwrap_or (
                self.default.get(key) .and_then (|t| t.as_array())
                    .map (|t| t.iter() .filter_map (|v| v.as_str().map(|s| s.to_string())) .collect())
                    .unwrap_or_default()
            )
    }



    // all the config flags we can check
    pub fn check_flag__auto_hide_enabled          (&self) -> bool { self.check_flag ( "auto_hide_enabled"              ) }
    pub fn check_flag__group_mode_enabled         (&self) -> bool { self.check_flag ( "group_mode_enabled"             ) }
    pub fn check_flag__alt_tab_enabled            (&self) -> bool { self.check_flag ( "alt_tab_enabled"                ) }
    pub fn check_flag__rbtn_scroll_enabled        (&self) -> bool { self.check_flag ( "mouse_right_btn_scroll_enabled" ) }
    pub fn check_flag__restore_window_dimensions  (&self) -> bool { self.check_flag ( "restore_window_dimensions"      ) }
    pub fn check_flag__auto_order_window_groups   (&self) -> bool { self.check_flag ( "auto_order_window_groups"       ) }
    pub fn check_flag__logging_enabled            (&self) -> bool { self.check_flag ( "logging_enabled"                ) }


    pub fn get_log_level (&self) -> LevelFilter {
        if !self.check_flag__logging_enabled() {
            return LevelFilter::OFF;
        }
        match self.get_string("logging_level").as_str() {
            "TRACE" => LevelFilter::TRACE,
            "DEBUG" => LevelFilter::DEBUG,
            //"INFO"  => LevelFilter::INFO,
            "WARN"  => LevelFilter::WARN,
            "ERROR" => LevelFilter::ERROR,
            "OFF"   => LevelFilter::OFF,
            _       => LevelFilter::INFO,
        }
    }


    // only a few flags are settable via code/UI .. (the rest can be changed directly in config file)
    //pub fn set_flag__auto_hide_enabled  (&self, auto_hide:bool) { self.set_flag ( "auto_hide_enabled",  auto_hide ) }
    //pub fn set_flag__group_mode_enabled (&self, grp_mode:bool ) { self.set_flag ( "group_mode_enabled", grp_mode  ) }
    // ^^ disabled since we only want to use the deferred update functionality for these


    pub fn get_n_grp_mode_top_recents (&'static self) -> u32 {
        let ngmtr = self.get_number("number_of_top_recents_in_grouped_mode");
        if ngmtr > 2 { ngmtr } else { 2 }
        // ^^ we enforce a min of 2 as that is necessary to make the basic switch-to-next work (and for scroll across grp logic etc)
    }
    pub fn get_n_grp_mode_last_recents (&'static self) -> u32 {
        self.get_number("number_of_last_recents_in_grouped_mode")
    }


    /// Width (in logical px) of the exe-name column in the windows list .. (the exe names are
    /// .. right-aligned against the icon column, so a wider value pads them out on the left)
    pub fn get_exe_column_width (&self) -> f32 {
        // we clamp so that a typo'd value can neither squash the column to nothing nor swamp the window
        (self.get_number ("exe_column_width") .clamp (50, 600)) as f32
    }
    pub fn deferred_update_conf__grp_mode (&'static self, enabled:bool) {
        if let Some(toml) = self.toml.write().unwrap().as_mut() {   // serves as re-entrancy guard too
            toml["group_mode_enabled"] = toml_edit::value (enabled);
            self.deferred_write_back_toml();
        }
    }


    pub fn deferred_update_conf__auto_hide (&'static self, enabled:bool) {
        if let Some(toml) = self.toml.write().unwrap().as_mut() {   // serves as re-entrancy guard too
            toml["auto_hide_enabled"] = toml_edit::value (enabled);
            self.deferred_write_back_toml();
        }
    }



    pub fn read_conf__window_dimensions (&'static self) -> Option<(i32, i32, i32, i32)> {
        if let Some(toml) = self.toml.read().unwrap().as_ref() {
            if let ( Some(x), Some(y), Some(w), Some(h) ) = (
                toml .get("window_dimensions") .and_then (|t| t.get("location")) .and_then (|t| t.get("x"))  .and_then (|v| v.as_integer()),
                toml .get("window_dimensions") .and_then (|t| t.get("location")) .and_then (|t| t.get("y"))  .and_then (|v| v.as_integer()),
                toml .get("window_dimensions") .and_then (|t| t.get("size")) .and_then (|t| t.get("width"))  .and_then (|v| v.as_integer()),
                toml .get("window_dimensions") .and_then (|t| t.get("size")) .and_then (|t| t.get("height")) .and_then (|v| v.as_integer()),
            ) {
                return Some ( (x as i32, y as i32, w as i32, h as i32) )
        } }
        None
    }
    /// current self-window location and size (in physical px), or None if there isn't a usable window
    fn read_live_window_rect (&'static self, ss: &'static SwitcheState) -> Option <(i32, i32, i32, i32)> {
        let hwnd = ss.get_self_hwnd();
        if hwnd.is_null() { return None }
        let rect = win_apis::win_get_window_rect (hwnd);
        let (x, y) = (rect.left, rect.top);
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        // we'll filter out the minimized loc (-32000), as well as any degenerate sizes
        if x == -32000 && y == -32000 { return None }
        if w <= 0 || h <= 0 { return None }
        Some ((x, y, w, h))
    }

    pub fn update_conf__switche_window_now (&'static self, ss: &'static SwitcheState) {
        let hwnd = ss.get_self_hwnd();
        if hwnd.is_null() { return }
        // we'll filter out the minimized state
        if win_apis::check_window_minimized (hwnd) {
            win_apis::window_activate (hwnd);
            ss.proc_menu_req__switche_reload();
            return
        }
        let Some ((x, y, w, h)) = self.read_live_window_rect (ss) else { return };
        // note that gpui's bounds observer also fires on activation/show (and the OS sends WM_MOVE on
        // .. show too), so we'll only write back when the geometry actually has changed
        if self.read_conf__window_dimensions() == Some ((x, y, w, h)) {
            //tracing::debug! ("[update_conf__switche_window]: unchanged {:?}", (x, y, w, h));
            return
        }
        info! ("[update_conf__switche_window] {:?}", (x, y, w, h));
        let mut toml_guard = self.toml.write().unwrap();
        if let Some(toml) = toml_guard.as_mut() {
            toml ["window_dimensions"] ["location"] ["x"]  = toml_edit::value (x as i64);
            toml ["window_dimensions"] ["location"] ["y"]  = toml_edit::value (y as i64);
            toml ["window_dimensions"] ["size"] ["width"]  = toml_edit::value (w as i64);
            toml ["window_dimensions"] ["size"] ["height"] = toml_edit::value (h as i64);
            drop(toml_guard);
            self.write_back_toml_if_changed();
        } else {
            error!("[update_conf__switche_window]: failed to get window position, size, or toml doc");
        }
    }
    pub fn update_conf__switche_window (&'static self, ss: &'static SwitcheState) {
        std::thread::spawn ( move || self.update_conf__switche_window_now (ss) );
    }
    pub fn deferred_update_conf__switche_window (&'static self, ss: &'static SwitcheState) {
        // note: this one gets setup once per window-move event while dragging, so we use the
        // .. coalescing (single-worker) variant rather than spawning a sleeping thread per setup
        static dfr_ex: LazyLock <CoalescingExecutor> = LazyLock::new (CoalescingExecutor::default);
        if !self.check_flag__restore_window_dimensions() { return }
        if let Some ((x, y, w, h)) = self.read_live_window_rect (ss) {
            if self.read_conf__window_dimensions() == Some ((x, y, w, h)) { return }
        }
        let action = Arc::new ( move || self.update_conf__switche_window(ss) );
        dfr_ex .setup_deferred_action (action, time::Duration::from_millis(1000));
    }



    pub fn get_exe_exclusions_list               (&self)  -> Vec<String> { self.get_string_array ("exe_exclusions_list") }
    pub fn get_exe_manual_ordering_seq           (&self)  -> Vec<String> { self.get_string_array ("exe_manual_ordering_seq") }

    pub fn get_switche_invocation_hotkeys        (&self)  -> Vec<String> { self.get_string_array ("switche_invocation_hotkeys") }

    pub fn get_direct_last_window_switch_hotkeys (&self)  -> Vec<String> { self.get_string_array ("last_window_direct_switch_hotkeys") }
    pub fn get_second_last_window_switch_hotkeys (&self)  -> Vec<String> { self.get_string_array ("second_last_window_direct_switch_hotkeys") }
    pub fn get_third_last_window_switch_hotkeys  (&self)  -> Vec<String> { self.get_string_array ("third_last_window_direct_switch_hotkeys") }

    pub fn get_switch_next_non_minimized_hotkeys (&self)  -> Vec<String> { self.get_string_array ("switch_next_non_minimized_hotkeys") }

    pub fn get_windows_list_snapshot_hotkeys     (&self)  -> Vec<String> { self.get_string_array ("windows_list_snapshot_hotkeys") }
    pub fn get_snap_list_switch_next_hotkeys     (&self)  -> Vec<String> { self.get_string_array ("snap_list_switch_next_hotkeys") }
    pub fn get_snap_list_switch_prev_hotkeys     (&self)  -> Vec<String> { self.get_string_array ("snap_list_switch_prev_hotkeys") }
    pub fn get_snap_list_switch_top_hotkeys      (&self)  -> Vec<String> { self.get_string_array ("snap_list_switch_top_hotkeys") }
    pub fn get_snap_list_switch_bottom_hotkeys   (&self)  -> Vec<String> { self.get_string_array ("snap_list_switch_bottom_hotkeys") }


    pub fn get_direct_app_switch_hotkeys (&'static self) -> Vec < (String, Option<String>, Option<String>, bool) > {
        self.toml.read().unwrap().as_ref()
            .and_then (|t| t.get("flex_hotkey"))
            .and_then (|t| t.as_array_of_tables())
            .and_then (|arr| arr.iter() .map (|e| {
                let hotkey = e.get("hotkey") .and_then (|v| v.as_str() .map (|v| v.to_string()) );
                let exe    = e.get("exe")    .and_then (|v| v.as_str() .map (|v| v.to_string()) );
                let title  = e.get("title")  .and_then (|v| v.as_str() .map (|v| v.to_string()) );
                let partial = e.get("allow_partial_match") .and_then (|v| v.as_bool()) .unwrap_or(false);
                hotkey .map (|hk| Some ( (hk, exe, title, partial) )) .unwrap_or (None)
            } ) .collect() )
            .unwrap_or_default()
    }



}





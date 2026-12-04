#![allow (non_snake_case, non_upper_case_globals)]


// Status-bar model .. parses the [[status_cell]] configs into a presentation spec, and resolves
// .. that spec to plain text/color views for a given moment. All actual rendering lives in the
// .. ui module, so this file stays free of gpui and is unit-testable.
//
// Note that this is deliberately NOT a free-form format-string engine .. the formats are a short
// .. set of named presets, and there are no seconds anywhere (the bar is only ever minute-granular)
//
// World clocks resolve their zone through the embedded iana database (tzdb), so they follow the
// .. zone's own daylight-saving rules instead of a fixed offset


use std::time::Duration;

use toml_edit::{DocumentMut, Table};
use tracing::warn;

use crate::metrics::{Gauge, Vitals};


/// all colors in this module are kept as RGBA (0xRRGGBBAA), so a cell can carry an alpha too
pub const DEFAULT_CELL_COLOR : u32 = 0xd0c0a0ff;

/// what a bare 'separator' cell renders as .. (its text and color can be overridden per cell)
pub const DEFAULT_SEPARATOR_TEXT  : &str = "|";
pub const DEFAULT_SEPARATOR_COLOR : u32 = 0x808080ff;

/// the cpu averaging window a cell gets when it doesn't say .. (long enough to be a glanceable
/// .. figure rather than a flickering one, short enough to react to what you just did)
const DEFAULT_BIN : u32 = 15;

const WEEKDAYS_SHORT : [&str; 7] = [ "Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat" ];
const WEEKDAYS_LONG  : [&str; 7] = [ "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday" ];
const MONTHS_SHORT   : [&str; 12] = [ "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec" ];
const MONTHS_LONG    : [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"
];



/// a wall-clock moment, split into its calendar parts (no timezone attached)
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    pub year   : i32,
    pub month  : u32,   // 1..12
    pub day    : u32,   // 1..31
    pub hour   : u32,   // 0..23
    pub minute : u32,
    pub wday   : u32,   // 0 = Sunday
}

impl Civil {
    /// The civil time of a unix timestamp .. (used for the world clocks, where the zone's utc
    /// .. offset is added to the timestamp first). No os access, so it is testable.
    pub fn from_unix (secs:i64) -> Civil {
        let days = secs.div_euclid (86400);
        let sod  = secs.rem_euclid (86400);
        // 1970-01-01 was a thursday, and our week starts on sunday
        let wday = (days + 4) .rem_euclid (7) as u32;
        // days -> (year, month, day) via howard hinnant's civil_from_days
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;                                                // 0..146096
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;          // 0..399
        let y   = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);                          // 0..365
        let mp  = (5 * doy + 2) / 153;                                              // 0..11
        let d   = doy - (153 * mp + 2) / 5 + 1;
        let m   = if mp < 10 { mp + 3 } else { mp - 9 };
        Civil {
            year   : (if m <= 2 { y + 1 } else { y }) as i32,
            month  : m as u32,
            day    : d as u32,
            hour   : (sod / 3600) as u32,
            minute : ((sod % 3600) / 60) as u32,
            wday,
        }
    }

    /// the unix timestamp for this civil time .. (inverse of `from_unix`, and the same hinnant
    /// .. convention: the parts are taken as utc, which is what we want for offset arithmetic)
    pub fn to_unix (&self) -> i64 {
        let y = self.year as i64 - if self.month <= 2 { 1 } else { 0 };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp  = if self.month > 2 { self.month as i64 - 3 } else { self.month as i64 + 9 };
        let doy = (153 * mp + 2) / 5 + self.day as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 86_400 + self.hour as i64 * 3600 + self.minute as i64 * 60
    }

    /// e.g. "Saturday, December 5, 2026"
    pub fn long_date (&self) -> String {
        let wd = self.wday as usize % 7;
        let mo = (self.month.clamp (1, 12) - 1) as usize;
        format! ("{}, {} {}, {}", WEEKDAYS_LONG [wd], MONTHS_LONG [mo], self.day, self.year)
    }
}


/// the moment a status-bar cell is resolved against .. (kept as plain numbers so that resolution
/// .. is testable without touching the os)
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    /// the local wall-clock time
    pub local : Civil,
    /// the current unix timestamp, which the world clocks convert through their own zones
    pub utc_secs : i64,
}

impl Now {
    pub fn new (local:Civil, utc_secs:i64) -> Now { Now { local, utc_secs } }
}




#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind { Date, Time, Text, Separator, Pipe, Cpu, Commit, Mem }

/// which side of the bar a cell sits on .. (right-aligned cells keep their relative order)
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align { Left, Right }

impl Align {
    fn parse (s:&str) -> Option <Align> {
        Some (match s {
            "left"  => Align::Left,
            "right" => Align::Right,
            _ => return None,
        })
    }
}

/// overall bar sizing .. (the ui maps these to actual height/font sizes)
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarSize { Small, Medium, Large }

impl BarSize {
    fn parse (s:&str) -> Option <BarSize> {
        Some (match s {
            "small"  => BarSize::Small,
            "medium" => BarSize::Medium,
            "large"  => BarSize::Large,
            _ => return None,
        })
    }
}




/// the date presets .. a closed set on purpose (see the module comment)
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateFmt { WeekdayShort, WeekdayLong, DayMonth, Iso }

impl DateFmt {
    fn parse (s:&str) -> Option <DateFmt> {
        Some (match s {
            "weekday_short" => DateFmt::WeekdayShort,   // Fri, Feb 14
            "weekday_long"  => DateFmt::WeekdayLong,    // Friday, February 14
            "day_month"     => DateFmt::DayMonth,       // 14 Feb
            "iso"           => DateFmt::Iso,            // 2026-02-14
            _ => return None,
        })
    }
    fn text (&self, civil:&Civil) -> String {
        let wd = civil.wday as usize % 7;
        let mo = (civil.month.clamp (1, 12) - 1) as usize;
        match self {
            DateFmt::WeekdayShort => format! ("{}, {} {}", WEEKDAYS_SHORT [wd], MONTHS_SHORT [mo], civil.day),
            DateFmt::WeekdayLong  => format! ("{}, {} {}", WEEKDAYS_LONG  [wd], MONTHS_LONG  [mo], civil.day),
            DateFmt::DayMonth     => format! ("{} {}", civil.day, MONTHS_SHORT [mo]),
            DateFmt::Iso          => format! ("{:04}-{:02}-{:02}", civil.year, civil.month, civil.day),
        }
    }
}

/// the time presets .. note that seconds are deliberately not a preset (or an option)
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFmt { AmPmShort, AmPm, H24 }

impl TimeFmt {
    fn parse (s:&str) -> Option <TimeFmt> {
        Some (match s {
            "ampm_short" => TimeFmt::AmPmShort,   // 11:02p
            "ampm"       => TimeFmt::AmPm,        // 11:02pm
            "h24"        => TimeFmt::H24,         // 23:02
            _ => return None,
        })
    }
    fn text (&self, civil:&Civil) -> String {
        let (h, suffix) = match civil.hour {
            0          => (12, 'a'),
            h if h < 12 => (h, 'a'),
            12         => (12, 'p'),
            h          => (h - 12, 'p'),
        };
        match self {
            TimeFmt::AmPmShort => format! ("{}:{:02}{}", h, civil.minute, suffix),
            TimeFmt::AmPm      => format! ("{}:{:02}{}m", h, civil.minute, suffix),
            TimeFmt::H24       => format! ("{:02}:{:02}", civil.hour, civil.minute),
        }
    }
}




/// how a native metric cell renders its number ..
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricFmt { Percent, Gb }

impl MetricFmt {
    fn parse (s:&str) -> Option <MetricFmt> {
        Some (match s {
            "percent" | "pct" => MetricFmt::Percent,   // 57﹪
            "gb"              => MetricFmt::Gb,        // 46ɢ
            _ => return None,
        })
    }
}




/// one configured cell, as read from the configs
#[derive (Debug, Clone, PartialEq)]
pub struct CellSpec {
    pub kind     : CellKind,
    pub align    : Align,
    pub color    : u32,
    pub label    : Option <String>,   // shown as "label: text" (world clocks, mostly)
    pub text     : String,            // display text for Text/Separator cells
    pub tip      : Option <String>,   // hover text .. (pipe cells can also get one from the pusher)
    pub tz       : Option <String>,   // iana zone name for a world clock (validated at parse time)
    pub key      : Option <String>,   // pipe key for a pipe cell, e.g. "dusky.gamma"
    pub date_fmt : DateFmt,
    pub time_fmt : TimeFmt,
    pub cpu_bin  : u32,               // cpu averaging window in seconds
    pub metric_fmt : MetricFmt,       // how a 'commit'/'mem' cell renders .. (cpu is always percent)
    pub stale_after : Option <u64>,   // seconds after which a pipe value dims .. (None = never)
}

/// the whole bar as read from the configs .. (the cells are just an ordered list, and a cell of
/// .. kind 'separator' is how punctuation gets placed between them)
#[derive (Debug, Clone, PartialEq)]
pub struct StatusBarSpec {
    pub enabled : bool,
    pub size    : BarSize,
    pub cells   : Vec <CellSpec>,
}

impl Default for StatusBarSpec {
    fn default () -> Self {
        StatusBarSpec { enabled: true, size: BarSize::Medium, cells: Vec::new() }
    }
}

/// one resolved cell, ready to render .. (label stays separate so it can be dimmed)
#[derive (Debug, Clone, PartialEq)]
pub struct CellView {
    pub align : Align,
    pub label : Option <String>,
    pub text  : String,
    pub color : u32,
    pub stale : bool,
    pub tip   : Option <String>,
}




impl StatusBarSpec {

    /// Reads the status-bar configs, falling back to the default doc for anything the live
    /// .. config doesn't specify. Bad cells are logged and skipped, never fatal.
    pub fn parse (live: Option <&DocumentMut>, fallback:&DocumentMut) -> StatusBarSpec {
        let enabled = live
            .and_then (|t| t.get ("status_bar_enabled")) .and_then (|v| v.as_bool())
            .or_else (|| fallback.get ("status_bar_enabled") .and_then (|v| v.as_bool()))
            .unwrap_or (true);

        let size = match str_setting (live, fallback, "status_bar_size") {
            None => BarSize::Medium,
            Some (s) => BarSize::parse (&s) .unwrap_or_else (|| {
                warn! ("[status-bar] unknown size '{}' .. using medium", s);
                BarSize::Medium
            }),
        };

        // note that a missing [[status_cell]] key means "use the defaults", while an explicitly
        // .. empty list (status_cell = []) means "no cells" (i.e. a deliberately empty bar)
        let cells = match live.and_then (|t| t.get ("status_cell")) {
            None => Self::cells_from (fallback, "default"),
            Some (item) => {
                if let Some (tables) = item.as_array_of_tables() {
                    Self::parse_cells (tables.iter())
                } else if item.as_array().is_some_and (|a| a.is_empty()) {
                    Vec::new()
                } else {
                    warn! ("[status-bar] 'status_cell' is not a list of tables .. using the default cells");
                    Self::cells_from (fallback, "default")
                }
            }
        };

        StatusBarSpec { enabled, size, cells }
    }

    fn cells_from (doc:&DocumentMut, what:&str) -> Vec <CellSpec> {
        let Some (tables) = doc.get ("status_cell") .and_then (|i| i.as_array_of_tables()) else {
            warn! ("[status-bar] no {} cells found in the default configs", what);
            return Vec::new()
        };
        Self::parse_cells (tables.iter())
    }

    fn parse_cells<'a> (tables: impl Iterator <Item=&'a Table>) -> Vec <CellSpec> {
        tables.enumerate() .filter_map (|(idx, t)| parse_cell (t, idx)) .collect()
    }
}




fn parse_cell (t:&Table, idx:usize) -> Option <CellSpec> {

    let Some (kind_str) = t.get ("kind") .and_then (|v| v.as_str()) else {
        warn! ("[status-bar] cell #{} has no 'kind' .. skipping", idx);
        return None
    };
    let kind = match kind_str {
        "date"      => CellKind::Date,
        "time"      => CellKind::Time,
        "text"      => CellKind::Text,
        "separator" => CellKind::Separator,
        "pipe"      => CellKind::Pipe,
        "cpu"       => CellKind::Cpu,
        "commit"    => CellKind::Commit,
        "mem"       => CellKind::Mem,
        "metric" => {
            warn! ("[status-bar] cell #{} uses 'metric' .. spell it 'cpu', 'commit' or 'mem'", idx);
            return None
        }
        other => {
            warn! ("[status-bar] cell #{} has unknown kind '{}' .. skipping", idx, other);
            return None
        }
    };

    if t.get ("group").is_some() {
        warn! ("[status-bar] cell #{} has 'group', which is no longer used .. use 'align' instead", idx);
    }

    let align = match t.get ("align") .and_then (|v| v.as_str()) {
        None => Align::Left,
        Some (s) => Align::parse (s) .unwrap_or_else (|| {
            warn! ("[status-bar] cell #{} has unknown align '{}' .. using left", idx, s);
            Align::Left
        }),
    };

    let tip = t.get ("tip") .and_then (|v| v.as_str()) .map (|s| s.to_string());

    let color = match t.get ("color") .and_then (|v| v.as_str()) {
        None => if kind == CellKind::Separator { DEFAULT_SEPARATOR_COLOR } else { DEFAULT_CELL_COLOR },
        Some (s) => parse_color (s) .unwrap_or_else (|| {
            warn! ("[status-bar] cell #{} has invalid color '{}' .. using the default", idx, s);
            DEFAULT_CELL_COLOR
        }),
    };

    // a 'tz' turns a time cell into a world clock .. an unknown zone would silently show the
    // .. wrong time, so we skip the cell instead (and say why)
    let tz = match (kind, t.get ("tz") .and_then (|v| v.as_str())) {
        (CellKind::Time, Some (name)) => {
            if tzdb::tz_by_name (name).is_none() {
                warn! ("[status-bar] cell #{} has unknown timezone '{}' .. skipping", idx, name);
                return None
            }
            Some (name.to_string())
        }
        (_, Some (_)) => {
            warn! ("[status-bar] cell #{} has 'tz' but isn't a time cell .. ignoring it", idx);
            None
        }
        (_, None) => None,
    };

    // the label defaults to the zone's city name, so "America/New_York" needs no label
    let label = t.get ("label") .and_then (|v| v.as_str()) .map (|s| s.to_string())
        .or_else (|| tz.as_deref() .map (zone_display_name));

    let date_fmt = if kind == CellKind::Date {
        preset_or_default (t.get ("format").and_then (|v| v.as_str()), DateFmt::parse, DateFmt::WeekdayShort, idx, "date")
    } else { DateFmt::WeekdayShort };

    let time_fmt = if kind == CellKind::Time {
        preset_or_default (t.get ("format").and_then (|v| v.as_str()), TimeFmt::parse, TimeFmt::AmPmShort, idx, "time")
    } else { TimeFmt::AmPmShort };

    // the cpu averaging window .. (seconds, clamped to what the sampler actually keeps, since a
    // .. longer window would silently be a different one)
    let cpu_bin = match (t.get ("bin") .and_then (|v| v.as_integer()), kind) {
        (None, _) => DEFAULT_BIN,
        (Some (n), CellKind::Cpu) if n >= 1 => {
            if n as u32 > crate::metrics::MAX_BIN {
                warn! ("[status-bar] cell #{} has bin {}s .. clamping to {}s", idx, n, crate::metrics::MAX_BIN);
                crate::metrics::MAX_BIN
            } else { n as u32 }
        }
        (Some (n), CellKind::Cpu) => {
            warn! ("[status-bar] cell #{} has bin {} .. using {}s", idx, n, DEFAULT_BIN);
            DEFAULT_BIN
        }
        (Some (_), _) => {
            warn! ("[status-bar] cell #{} has 'bin' but isn't a cpu cell .. ignoring it", idx);
            DEFAULT_BIN
        }
    };

    // the memory gauges default to nearest gigabytes .. ('32G' says more at a glance than '50%',
    // .. and the exact figures are in the tooltip)
    let metric_fmt = match kind {
        CellKind::Commit | CellKind::Mem => preset_or_default (
            t.get ("format") .and_then (|v| v.as_str()), MetricFmt::parse, MetricFmt::Gb, idx, "metric"
        ),
        CellKind::Cpu => {
            if t.get ("format").is_some() {
                warn! ("[status-bar] cell #{} is a cpu cell .. 'format' isn't used (cpu is always busy time)", idx);
            }
            MetricFmt::Percent
        }
        _ => MetricFmt::Percent,
    };

    let text = match t.get ("text") .and_then (|v| v.as_str()) {
        Some (s) => s.to_string(),
        // a separator can just say 'kind = "separator"' and get the default punctuation
        None if kind == CellKind::Separator => DEFAULT_SEPARATOR_TEXT.to_string(),
        None if kind == CellKind::Text => {
            warn! ("[status-bar] cell #{} is a 'text' cell without 'text' .. skipping", idx);
            return None
        }
        None => String::new(),
    };

    // a pipe cell needs the key that its pusher writes to .. (the value itself arrives at runtime)
    let key = match kind {
        CellKind::Pipe => match t.get ("key") .and_then (|v| v.as_str()) {
            Some (k) if !k.is_empty() => Some (k.to_string()),
            _ => {
                warn! ("[status-bar] cell #{} is a 'pipe' cell without 'key' .. skipping", idx);
                return None
            }
        }
        _ => {
            if t.get ("key").is_some() {
                warn! ("[status-bar] cell #{} has 'key' but isn't a pipe cell .. ignoring it", idx);
            }
            None
        }
    };

    // optional .. negative or absent means the value never goes stale
    let stale_after = t.get ("stale_after") .and_then (|v| v.as_integer())
        .map (|n| n.max (0) as u64) .filter (|n| *n > 0);

    Some (CellSpec { kind, align, color, label, text, tip, tz, key, stale_after, date_fmt, time_fmt, metric_fmt, cpu_bin })
}


fn preset_or_default <T> (
    value:Option <&str>, parse:impl Fn (&str) -> Option <T>, default:T, idx:usize, what:&str
) -> T {
    match value {
        None => default,
        Some (s) => parse (s) .unwrap_or_else (|| {
            warn! ("[status-bar] cell #{} has unknown {} format '{}' .. using the default", idx, what, s);
            default
        }),
    }
}


/// a string-valued setting, from the live configs, else the default doc's
fn str_setting (live: Option <&DocumentMut>, fallback:&DocumentMut, key:&str) -> Option <String> {
    live.and_then (|t| t.get (key))
        .and_then (|v| v.as_str())
        .or_else (|| fallback.get (key) .and_then (|v| v.as_str()))
        .map (|s| s.to_string())
}


fn parse_color (s:&str) -> Option <u32> {
    let s = s.trim();
    let hex = s.strip_prefix('#') .unwrap_or (s);
    let v = u32::from_str_radix (hex, 16) .ok()?;
    match hex.len() {
        6 => Some ( (v << 8) | 0xff ),
        8 => Some (v),
        _ => None,
    }
}


/// "America/New_York" -> "New York"
fn zone_display_name (name:&str) -> String {
    name.rsplit('/') .next() .unwrap_or (name) .replace ('_', " ")
}


/// the civil time in a zone at the given instant, or None if the zone isn't in the database
fn zone_civil (name:&str, utc_secs:i64) -> Option <Civil> {
    let zone = tzdb::tz_by_name (name)?;
    let local_type = zone.find_local_time_type (utc_secs) .ok()?;
    Some (Civil::from_unix (utc_secs + local_type.ut_offset() as i64))
}




/// resolves the configured cells for the given moment .. (no os access, no clock reads, and the
/// .. pipe values and metric samples come in through the arguments, so this stays testable)
pub fn resolve (
    spec:&StatusBarSpec, now:&Now, pipe:&dyn Fn (&str) -> Option <PipeValue>, vitals:&Vitals
) -> Vec <CellView> {
    let mut cells = Vec::with_capacity (spec.cells.len());
    for c in &spec.cells {
        let (text, stale, default_tip) = match c.kind {
            CellKind::Date => (c.date_fmt.text (&now.local), false, Some (now.local.long_date())),
            CellKind::Time => {
                let civil = match c.tz.as_deref() {
                    None => now.local,
                    Some (name) => match zone_civil (name, now.utc_secs) {
                        Some (civil) => civil,
                        // validated at parse time, so this should be unreachable .. skip if not
                        None => continue,
                    },
                };
                // the zone's offset falls out of the civil time we just resolved
                let offset = civil.to_unix() - now.utc_secs;
                (c.time_fmt.text (&civil), false, Some (format! ("{} · {}", civil.long_date(), offset_label (offset))))
            }
            CellKind::Text | CellKind::Separator => (c.text.clone(), false, None),
            // the native metrics .. (cpu has no samples until the second tick, so it shows a
            // .. placeholder rather than making the bar jump around on the first frame)
            CellKind::Cpu => match vitals.cpu_window (c.cpu_bin) {
                None => ("--".to_string(), false, Some ("cpu .. still warming up".to_string())),
                Some (w) => (
                    format! ("{:>2}﹪", w.mean), false,
                    Some (format! ("{}s avg · peak {}﹪", w.span.max (1), w.peak)),
                ),
            },
            CellKind::Commit => (metric_text (vitals.commit, c.metric_fmt), false, Some (commit_tip (&vitals.commit))),
            CellKind::Mem    => (metric_text (vitals.ram,    c.metric_fmt), false, Some (ram_tip    (&vitals.ram))),
            CellKind::Pipe => {
                let Some (key) = c.key.as_deref() else { continue };
                // a pipe cell simply doesn't show up until its pusher has sent something
                let Some (value) = pipe (key) else { continue };
                let stale = match c.stale_after {
                    Some (secs) => value.age > Duration::from_secs (secs),
                    None => false,
                };
                let tip = value.tip.or_else (|| c.tip.clone());
                let color = if stale { faint (c.color) } else { c.color };
                cells.push (CellView { align: c.align, label: c.label.clone(), text: value.text, color, stale, tip });
                continue
            }
        };
        let color = if stale { faint (c.color) } else { c.color };
        cells.push (CellView { align: c.align, label: c.label.clone(), text, color, stale, tip: c.tip.clone() .or (default_tip) });
    }
    cells
}


/// a gauge as the cell asked for it .. ('--' until the first sample lands, so the bar keeps its
/// .. shape .. note that the numbers are deliberately NOT zero padded: these move slowly, so a
/// .. change of width is rare and the tighter text is worth it)
fn metric_text (g:Gauge, fmt:MetricFmt) -> String {
    if g.total == 0 { return "--".to_string() }
    match fmt {
        MetricFmt::Percent => format! ("{}﹪", g.pct()),
        MetricFmt::Gb      => format! ("{}ɢ", gb_round (g.used)),
    }
}


fn commit_tip (g:&Gauge) -> String {
    format! ("{:.1} / {:.1} GB committed ({}﹪)", gb (g.used), gb (g.total), g.pct())
}
fn ram_tip (g:&Gauge) -> String {
    format! ("{:.1} / {:.1} GB in use ({}﹪)", gb (g.used), gb (g.total), g.pct())
}


/// bytes as gigabytes .. (windows reports memory in 1024-based units, and so does task manager)
fn gb (bytes:u64) -> f64 { bytes as f64 / (1024.0 * 1024.0 * 1024.0) }
fn gb_round (bytes:u64) -> u64 { gb (bytes) .round() as u64 }


/// a utc offset as e.g. "UTC+05:45" .. (rounded to the minute, since our clock parts are minute-granular)
fn offset_label (secs:i64) -> String {
    let mins = ((secs as f64) / 60.0) .round() as i64;
    format! ("UTC{}{:02}:{:02}", if mins < 0 { '-' } else { '+' }, mins.abs() / 60, mins.abs() % 60)
}


/// one pipe value as the bar sees it ..
#[derive (Debug, Clone, PartialEq)]
pub struct PipeValue {
    pub text : String,
    /// optional hover text, supplied by the pusher (e.g. a full date for a compact cell)
    pub tip  : Option <String>,
    pub age  : Duration,
}


/// knocks a color's alpha down, for the secondary part of a cell (the label of a world clock) ..
/// .. kept mild, so the labels stay comfortably readable next to their times
pub fn dim (color:u32) -> u32 {
    let alpha = (color & 0xff) as f32 * 0.85;
    (color & 0xffffff00) | (alpha as u32)
}

/// a stronger fade, for a pipe value that has gone stale
pub fn faint (color:u32) -> u32 {
    let alpha = (color & 0xff) as f32 * 0.45;
    (color & 0xffffff00) | (alpha as u32)
}




#[cfg (test)]
mod tests {

    use super::*;
    use std::str::FromStr;

    fn civil (year:i32, month:u32, day:u32, hour:u32, minute:u32, wday:u32) -> Civil {
        Civil { year, month, day, hour, minute, wday }
    }

    /// a local-only moment (the utc part is irrelevant for the non-zone cells)
    fn now (year:i32, month:u32, day:u32, hour:u32, minute:u32, wday:u32) -> Now {
        Now::new (civil (year, month, day, hour, minute, wday), 0)
    }

    /// days-from-civil (hinnant), for readable test instants
    fn utc (year:i32, month:u32, day:u32, hour:u32, minute:u32) -> i64 {
        let y = year as i64 - if month <= 2 { 1 } else { 0 };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp  = if month > 2 { month as i64 - 3 } else { month as i64 + 9 };
        let doy = (153 * mp + 2) / 5 + day as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 86_400 + hour as i64 * 3600 + minute as i64 * 60
    }

    fn now_utc (secs:i64) -> Now { Now::new (Civil::from_unix (secs), secs) }

    /// no pipe values .. (for the tests that don't exercise pipe cells)
    fn no_pipe (_key:&str) -> Option <PipeValue> { None }

    fn spec (toml:&str) -> StatusBarSpec {
        let doc = DocumentMut::from_str (toml) .unwrap();
        StatusBarSpec::parse (Some (&doc), &doc)
    }

    /// resolve with no metric samples .. (for the tests that don't exercise the metrics)
    fn resolve (spec:&StatusBarSpec, now:&Now, pipe:&dyn Fn (&str) -> Option <PipeValue>) -> Vec <CellView> {
        super::resolve (spec, now, pipe, &Vitals::empty())
    }

    #[test]
    fn time_presets () {
        // 2026-02-14 is a saturday
        let afternoon = civil (2026, 2, 14, 11, 2, 6);
        assert_eq! (TimeFmt::AmPmShort.text (&afternoon), "11:02a");
        assert_eq! (TimeFmt::AmPm.text      (&afternoon), "11:02am");
        assert_eq! (TimeFmt::H24.text       (&afternoon), "11:02");

        let evening = civil (2026, 2, 14, 23, 2, 6);
        assert_eq! (TimeFmt::AmPmShort.text (&evening), "11:02p");
        assert_eq! (TimeFmt::H24.text       (&evening), "23:02");

        // the 12 am/pm boundaries
        assert_eq! (TimeFmt::AmPmShort.text (&civil (2026, 2, 14, 0, 5, 6)),  "12:05a");
        assert_eq! (TimeFmt::AmPmShort.text (&civil (2026, 2, 14, 12, 0, 6)), "12:00p");
        assert_eq! (TimeFmt::H24.text       (&civil (2026, 2, 14, 0, 5, 6)),  "00:05");
    }

    #[test]
    fn date_presets () {
        let c = civil (2026, 2, 14, 11, 2, 6);
        assert_eq! (DateFmt::WeekdayShort.text (&c), "Sat, Feb 14");
        assert_eq! (DateFmt::WeekdayLong.text  (&c), "Saturday, February 14");
        assert_eq! (DateFmt::DayMonth.text     (&c), "14 Feb");
        assert_eq! (DateFmt::Iso.text          (&c), "2026-02-14");
    }

    #[test]
    fn civil_from_unix () {
        // the epoch itself, and a known saturday .. (these exercise both directions of the
        // .. calendar math, since the test helper builds the timestamp independently)
        assert_eq! (Civil::from_unix (0), civil (1970, 1, 1, 0, 0, 4));
        assert_eq! (Civil::from_unix (utc (2026, 2, 14, 0, 0)), civil (2026, 2, 14, 0, 0, 6));
        assert_eq! (Civil::from_unix (utc (2026, 12, 31, 23, 59)), civil (2026, 12, 31, 23, 59, 4));
        // a leap day, and a timestamp just before a year boundary
        assert_eq! (Civil::from_unix (utc (2024, 2, 29, 12, 30)), civil (2024, 2, 29, 12, 30, 4));
        assert_eq! (Civil::from_unix (utc (2027, 1, 1, 0, 0) - 60), civil (2026, 12, 31, 23, 59, 4));
    }

    #[test]
    fn colors () {
        assert_eq! (parse_color ("#9be89b"), Some (0x9be89bff));
        assert_eq! (parse_color ("9be89b"),  Some (0x9be89bff));
        assert_eq! (parse_color ("#9be89b80"), Some (0x9be89b80));
        assert_eq! (parse_color ("#nope"), None);
        // the label is dimmed without changing the rgb channels
        assert_eq! (dim (0x9be89bff) & 0xffffff00, 0x9be89b00);
    }

    #[test]
    fn parses_cells () {
        let spec = spec (r##"
            status_bar_enabled = true

            [[status_cell]]
            kind = "date"
            color = "#9be89b"

            [[status_cell]]
            kind = "time"
            format = "ampm_short"
            color = "#e0d180"
            label = "NYC"

            [[status_cell]]
            kind = "separator"

            [[status_cell]]
            kind = "text"
            text = "hello"

            [[status_cell]]
            kind = "nonsense"
        "##);
        assert! (spec.enabled);
        assert_eq! (spec.cells.len(), 4);          // the bad one is skipped
        assert_eq! (spec.cells[0].kind, CellKind::Date);
        assert_eq! (spec.cells[0].color, 0x9be89bff);
        assert_eq! (spec.cells[1].label.as_deref(), Some ("NYC"));
        assert_eq! (spec.cells[1].tz, None);
        // a bare separator cell gets the default punctuation and a dim color
        assert_eq! (spec.cells[2].kind, CellKind::Separator);
        assert_eq! (spec.cells[2].text, "|");
        assert_eq! (spec.cells[2].color, 0x808080ff);
        assert_eq! (spec.cells[3].text, "hello");
    }

    #[test]
    fn separator_text_is_overridable () {
        let spec = spec (r##"
            [[status_cell]]
            kind  = "separator"
            text  = "·"
            color = "#bd9d2c"
        "##);
        assert_eq! (spec.cells[0].text, "·");
        assert_eq! (spec.cells[0].color, 0xbd9d2cff);
    }

    #[test]
    fn empty_cell_list_means_no_cells () {
        let doc = DocumentMut::from_str ("status_cell = []\n").unwrap();
        let default = DocumentMut::from_str (r#"
            [[status_cell]]
            kind = "date"
        "#) .unwrap();
        // explicit empty list wins over the default cells
        assert! (StatusBarSpec::parse (Some (&doc), &default).cells.is_empty());
        // while a missing key falls back to the defaults
        assert_eq! (StatusBarSpec::parse (None, &default).cells.len(), 1);
    }

    #[test]
    fn resolves_in_order () {
        let spec = spec (r#"
            [[status_cell]]
            kind = "date"
            format = "weekday_short"

            [[status_cell]]
            kind = "separator"

            [[status_cell]]
            kind = "time"
        "#);
        let cells = resolve (&spec, &now (2026, 2, 14, 23, 2, 6), &no_pipe);
        assert_eq! (cells.len(), 3);
        assert_eq! (cells[0].text, "Sat, Feb 14");
        assert_eq! (cells[1].text, "|");
        assert_eq! (cells[2].text, "11:02p");
    }

    #[test]
    fn shipped_default_config_has_a_bar () {
        // the compiled-in default config lives at the project root
        let default = DocumentMut::from_str (include_str! ("../../switche.conf.toml")).unwrap();
        let spec = StatusBarSpec::parse (None, &default);
        assert! (spec.enabled, "status_bar_enabled should default to true");
        assert_eq! (spec.size, BarSize::Medium);
        assert_eq! (spec.cells.len(), 2, "default cells should be date + time");
        assert_eq! (spec.cells[0].kind, CellKind::Date);
        assert_eq! (spec.cells[1].kind, CellKind::Time);
        assert_eq! (spec.cells[0].color, 0x9be89bff);
        assert_eq! (spec.cells[1].color, 0xe0d180ff);
    }

    #[test]
    fn size_presets () {
        assert_eq! (spec ("status_bar_size = \"large\"\n").size,  BarSize::Large);
        assert_eq! (spec ("status_bar_size = \"small\"\n").size,  BarSize::Small);
        // an unknown (or missing) size falls back to medium
        assert_eq! (spec ("status_bar_size = \"gigantic\"\n").size, BarSize::Medium);
        assert_eq! (spec ("").size, BarSize::Medium);
    }

    #[test]
    fn world_clock_follows_dst () {
        let spec = spec (r#"
            [[status_cell]]
            kind = "time"
            tz   = "America/New_York"
        "#);
        // 12:00 utc is 07:00 in new york in january (est, -5) and 08:00 in july (edt, -4)
        let winter = resolve (&spec, &now_utc (utc (2026, 1, 15, 12, 0)), &no_pipe);
        assert_eq! (winter[0].text, "7:00a");
        let summer = resolve (&spec, &now_utc (utc (2026, 7, 15, 12, 0)), &no_pipe);
        assert_eq! (summer[0].text, "8:00a");
    }

    #[test]
    fn world_clock_offsets () {
        let spec = spec (r##"
            [[status_cell]]
            kind  = "time"
            tz    = "Asia/Kathmandu"
            color = "#7fd4e8"

            [[status_cell]]
            kind = "time"
            tz   = "Asia/Tokyo"
        "##);
        // kathmandu is a +05:45 zone, and tokyo is +09:00 (no dst in either)
        let cells = resolve (&spec, &now_utc (utc (2026, 1, 1, 0, 0)), &no_pipe);
        assert_eq! (cells[0].text, "5:45a");
        assert_eq! (cells[0].color, 0x7fd4e8ff);
        assert_eq! (cells[1].text, "9:00a");
        // and the label defaults to the zone's city name, so no config label is needed
        assert_eq! (cells[0].label.as_deref(), Some ("Kathmandu"));
    }

    #[test]
    fn unknown_timezone_skips_the_cell () {
        let spec = spec (r#"
            [[status_cell]]
            kind = "time"
            tz   = "Nowhere/Nothing"

            [[status_cell]]
            kind = "date"
        "#);
        assert_eq! (spec.cells.len(), 1);
        assert_eq! (spec.cells[0].kind, CellKind::Date);
    }

    #[test]
    fn explicit_label_wins () {
        let spec = spec (r#"
            [[status_cell]]
            kind  = "time"
            tz    = "America/New_York"
            label = "NYC"
        "#);
        let cells = resolve (&spec, &now_utc (utc (2026, 1, 15, 17, 20)), &no_pipe);
        assert_eq! (cells[0].label.as_deref(), Some ("NYC"));
        assert_eq! (cells[0].text, "12:20p");
    }

    #[test]
    fn civil_roundtrip () {
        assert_eq! (civil (2026, 2, 14, 11, 2, 6) .to_unix(), utc (2026, 2, 14, 11, 2));
        assert_eq! (civil (1970, 1, 1, 0, 0, 4) .to_unix(), 0);
        assert_eq! (Civil::from_unix (utc (2027, 1, 1, 0, 0) - 60) .to_unix(), utc (2026, 12, 31, 23, 59));
    }

    #[test]
    fn native_cells_get_tips () {
        let spec = spec (r#"
            [[status_cell]]
            kind = "date"

            [[status_cell]]
            kind = "time"

            [[status_cell]]
            kind = "time"
            tz   = "America/New_York"

            [[status_cell]]
            kind = "date"
            tip  = "my own tooltip"
        "#);
        // 12:00 utc is 17:45 at a +05:45 local, and 07:00 in new york (est)
        let now = Now::new (civil (2026, 2, 14, 17, 45, 6), utc (2026, 2, 14, 12, 0));
        let cells = resolve (&spec, &now, &no_pipe);

        assert_eq! (cells[0].tip.as_deref(), Some ("Saturday, February 14, 2026"));
        assert_eq! (cells[1].tip.as_deref(), Some ("Saturday, February 14, 2026 · UTC+05:45"));
        assert_eq! (cells[2].tip.as_deref(), Some ("Saturday, February 14, 2026 · UTC-05:00"));
        // an explicit config tip always wins over the generated one
        assert_eq! (cells[3].tip.as_deref(), Some ("my own tooltip"));
    }

    #[test]
    fn pipe_cells () {
        let spec = spec (r##"
            [[status_cell]]
            kind  = "pipe"
            key   = "dusky.gamma"
            label = "Dusky"
            color = "#c79bff"

            [[status_cell]]
            kind = "pipe"
            key  = "not.pushed"
        "##);
        assert_eq! (spec.cells.len(), 2);

        // only the pushed key renders, and its label/color come from the config
        let lookup = |k:&str| if k == "dusky.gamma" {
            Some (PipeValue { text: "Night".into(), tip: None, age: Duration::from_secs (1) })
        } else { None };
        let cells = resolve (&spec, &now (2026, 2, 14, 23, 2, 6), &lookup);
        assert_eq! (cells.len(), 1);
        assert_eq! (cells[0].text, "Night");
        assert_eq! (cells[0].label.as_deref(), Some ("Dusky"));
        assert_eq! (cells[0].color, 0xc79bffff);
        assert! (! cells[0].stale);
    }

    #[test]
    fn pipe_staleness_is_opt_in () {
        let spec = spec (r##"
            [[status_cell]]
            kind  = "pipe"
            key   = "dusky.forever"
            color = "#c79bff"

            [[status_cell]]
            kind        = "pipe"
            key         = "dusky.gamma"
            color       = "#c79bff"
            stale_after = 30
        "##);
        let lookup = |_k:&str| Some (PipeValue { text: "Night".into(), tip: None, age: Duration::from_secs (120) });
        let cells = resolve (&spec, &now (2026, 2, 14, 23, 2, 6), &lookup);
        assert_eq! (cells.len(), 2);
        // without stale_after the value stays bright no matter how old it is
        assert! (! cells[0].stale);
        assert_eq! (cells[0].color, 0xc79bffff);
        // with stale_after it fades
        assert! (cells[1].stale);
        assert_ne! (cells[1].color, 0xc79bffff);
    }

    #[test]
    fn pipe_cell_needs_a_key () {
        assert! (spec ("[[status_cell]]\nkind = \"pipe\"\n").cells.is_empty());
    }

    #[test]
    fn metric_cells () {
        let spec = spec (r##"
            [[status_cell]]
            kind  = "cpu"
            color = "#c9c9c9"

            [[status_cell]]
            kind = "mem"

            [[status_cell]]
            kind   = "commit"
            format = "percent"
        "##);
        // 24 seconds at 20%, then the last 16 seconds flat out .. so a 15s window is all hot
        let mut vitals = Vitals::empty();
        for i in 0..40u64 { vitals.push_cpu (i * 1000, if i < 24 { 20.0 } else { 80.0 }) }
        vitals.ram    = Gauge { used: 33_800_000_000, total: 68_400_000_000 };
        vitals.commit = Gauge { used: 49_000_000_000, total: 85_600_000_000 };

        let cells = super::resolve (&spec, &now (2026, 2, 14, 23, 2, 6), &no_pipe, &vitals);
        assert_eq! (cells.len(), 3);
        assert_eq! (cells[0].text, "80﹪");
        assert_eq! (cells[0].color, 0xc9c9c9ff);
        assert_eq! (cells[0].tip.as_deref(), Some ("15s avg · peak 80﹪"));
        // the memory gauges are nearest gigabytes by default, not percentages
        assert_eq! (cells[1].text, "31ɢ");
        assert_eq! (cells[1].tip.as_deref(), Some ("31.5 / 63.7 GB in use (49﹪)"));
        // and 'format' can put a gauge back to percent
        assert_eq! (cells[2].text, "57﹪");
        assert_eq! (cells[2].tip.as_deref(), Some ("45.6 / 79.7 GB committed (57﹪)"));
    }

    #[test]
    fn metric_cells_before_the_first_sample () {
        let spec = spec ("[[status_cell]]\nkind = \"cpu\"\n");
        let cells = resolve (&spec, &now (2026, 2, 14, 23, 2, 6), &no_pipe);
        // no cpu sample yet .. a placeholder, so the bar doesn't change shape on the first frame
        assert_eq! (cells[0].text, "--");
    }

    #[test]
    fn metric_options_parse () {
        let s = spec (r#"
            [[status_cell]]
            kind = "cpu"

            [[status_cell]]
            kind = "cpu"
            bin  = 45

            [[status_cell]]
            kind = "cpu"
            bin  = 600

            [[status_cell]]
            kind   = "mem"
            format = "percent"
        "#);
        assert_eq! (s.cells[0].cpu_bin, 15);          // the default window
        assert_eq! (s.cells[1].cpu_bin, 45);
        assert_eq! (s.cells[2].cpu_bin, 60);          // clamped to what the sampler keeps
        assert_eq! (s.cells[3].metric_fmt, MetricFmt::Percent);
        assert_eq! (s.cells[3].cpu_bin, 15);          // harmless, but not used by a gauge
    }

}

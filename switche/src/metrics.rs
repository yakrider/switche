#![allow (non_snake_case)]


// Native machine metrics for the status bar .. cpu load, commit charge, physical memory.
//
// Three things shape this module :
//
// 1. The bar is a quick look, not a task-manager replacement, so cpu is only ever reported as a
// .. windowed average (a sliding mean over the cell's 'bin' seconds), never as a realtime figure.
// .. The window is a DISPLAY parameter: we sample once a second and keep the last minute of 1s
// .. aggregates, so changing a cell's 'bin' never has to touch the sampler.
//
// 2. Reading these is cheap .. one round of (GetSystemTimes + GlobalMemoryStatusEx) is a couple of
// .. microseconds, i.e. ~0.0003% of one core at 1 Hz. What is deliberately NOT here is a thread of
// .. our own: the ui ticker drives the sampler. It keeps sampling while the bar is hidden too (one
// .. wake a second), which is what lets a freshly opened bar show a properly filled window
// .. instead of a one-second blip.
//
// 3. Cpu means BUSY TIME: user + kernel - idle, the fraction of cpu cycles that ran something.
// .. That is what system informer, process explorer and hwinfo report, and it comes straight from
// .. the kernel's own cumulative counters via GetSystemTimes .. one call for the whole machine, no
// .. per-core enumeration, no service to talk to.
// ..
// .. Task manager reports something else ("% Processor Utility", windows 8+), which additionally
// .. scales by how far the cpu is boosting above its nominal clock, so it reads much *higher* ..
// .. measured 1.85x on this box. That figure would need a separate pdh query (~60us, plus a
// .. perflib dependency) for a number that disagrees with every other monitor, so it is not here.
//
// Commit and ram come from GlobalMemoryStatusEx .. one ~1us call for both, and its page-file
// .. numbers are byte-identical to the commit figures GetPerformanceInfo reports, so the heavier
// .. psapi call buys nothing. Both are gauges: they need no aggregation at all.


use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;


/// the longest window the bar can ask for .. (one sample per second, so this is also the ring size)
pub const MAX_BIN : u32 = 60;

/// a gap between samples larger than this means the machine was asleep, and any average computed
/// .. across it would be meaningless .. so the history restarts at the next sample
const GAP_RESET_MS : u64 = 3000;

/// the widest a single sample can be weighted .. (a stalled tick must not dominate the window)
const MAX_WEIGHT_MS : f32 = 5000.0;

/// one cpu sample .. (milliseconds since the sampler started, and that second's busy percentage)
#[derive (Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub ms   : u64,
    /// busy time .. user + kernel - idle, i.e. the fraction of cpu cycles that ran something
    pub busy : f32,
}


/// one gauge in bytes .. (used/total, e.g. commit charge or physical memory)
#[derive (Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gauge {
    pub used  : u64,
    pub total : u64,
}

impl Gauge {
    /// the gauge as a whole percentage .. (nearest, and 0 when there is nothing to divide by)
    pub fn pct (&self) -> u8 {
        if self.total == 0 { return 0 }
        ((100.0 * self.used as f64 / self.total as f64) .round() .clamp (0.0, 100.0)) as u8
    }
}


/// what a cpu cell asked for .. (mean and peak over the window, and how long that window really is)
#[derive (Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuWindow {
    pub mean : u8,
    pub peak : u8,
    /// seconds the window covers .. (== the configured bin once the history is that long, and less
    /// .. while it is still filling up)
    pub span : u32,
}




/// a snapshot of everything the bar can render .. (cloned out of the sampler, so that resolving a
/// .. bar stays pure, and so that the aggregation below is testable without touching the os)
#[derive (Debug, Clone, Default, PartialEq)]
pub struct Vitals {
    samples : VecDeque <Sample>,
    pub commit : Gauge,
    pub ram    : Gauge,
}

impl Vitals {

    pub fn empty () -> Vitals { Vitals::default() }


    /// records one cpu sample .. (the ring keeps the last MAX_BIN of them, and a sample that
    /// .. arrives after a suspiciously long gap starts a fresh history)
    pub fn push_cpu (&mut self, ms:u64, busy:f32) {
        if let Some (last) = self.samples.back() {
            if ms.saturating_sub (last.ms) > GAP_RESET_MS { self.samples.clear() }
        }
        while self.samples.len() >= MAX_BIN as usize { self.samples.pop_front(); }
        self.samples.push_back (Sample { ms, busy: busy.clamp (0.0, 100.0) });
    }


    /// the cpu figure for a cell's window .. (a mean over the trailing `bin` seconds, weighted by
    /// .. how long each sample stood for, so that a missed tick or a gap does not skew it)
    pub fn cpu_window (&self, bin:u32) -> Option <CpuWindow> {
        let last = self.samples.back()?;
        let bin = bin.clamp (1, MAX_BIN);
        let start = last.ms.saturating_sub (bin as u64 * 1000);

        let (mut sum, mut weight, mut peak) = (0.0f32, 0.0f32, 0.0f32);
        let mut prev_ms = None;
        for s in self.samples.iter() {
            // a sample stands for the time since the previous one .. (the very first stands for
            // .. one nominal tick, and we cap so that a stall cannot swallow the window)
            let w = match prev_ms {
                Some (prev) => ((s.ms - prev) as f32) .min (MAX_WEIGHT_MS),
                None => 1000.0,
            };
            prev_ms = Some (s.ms);
            if s.ms < start { continue }
            sum += s.busy * w;
            weight += w;
            peak = peak.max (s.busy);
        }

        if weight <= 0.0 { return None }
        // the length of the window is the time the samples collectively *stand for*, not the gap
        // .. between the first and last timestamp: each sample is the aggregate for the interval
        // .. ending at that timestamp, so a 15s window of 15 one-second samples covers 15s (the
        // .. timestamps alone would say 14, and the tick's own drift would compound it)
        let span = (weight.min (bin as f32 * 1000.0) / 1000.0) .round() as u32;
        Some (CpuWindow {
            mean : (sum / weight) .round() .clamp (0.0, 100.0) as u8,
            peak : peak.round() .clamp (0.0, 100.0) as u8,
            span,
        })
    }
}




/// the sampler's own state .. (just the previous GetSystemTimes reading, and the history)
struct Sampler {
    /// (busy, total) of the previous GetSystemTimes reading
    prev_times : Option <(u64, u64)>,
    t0 : Instant,
    vitals : Vitals,
}

impl Sampler {

    fn new () -> Sampler {
        Sampler { prev_times: None, t0: Instant::now(), vitals: Vitals::empty() }
    }


    fn tick (&mut self) {
        let ms = self.t0.elapsed() .as_millis() as u64;
        if let Some (m) = memory() {
            self.vitals.commit = Gauge { used: m.commit_used, total: m.commit_limit };
            self.vitals.ram    = Gauge { used: m.ram_used,    total: m.ram_total };
        }
        if let Some (busy) = self.busy_pct() {
            self.vitals.push_cpu (ms, busy);
        }
    }


    /// the busy-time figure .. (a delta of the kernel's own cumulative counters)
    fn busy_pct (&mut self) -> Option <f32> {
        let (busy, total) = times()?;
        let pct = match self.prev_times {
            // (a machine that reports no elapsed time, or a counter that went backwards, yields
            // .. nothing rather than a divide-by-zero or a nonsense percentage)
            Some ((prev_busy, prev_total)) if total > prev_total && busy >= prev_busy =>
                Some (100.0 * (busy - prev_busy) as f32 / (total - prev_total) as f32),
            _ => None,
        };
        self.prev_times = Some ((busy, total));
        pct
    }
}


static SAMPLER : OnceLock <Mutex <Sampler>> = OnceLock::new();

fn sampler () -> MutexGuard <'static, Sampler> {
    SAMPLER.get_or_init (|| Mutex::new (Sampler::new()))
        .lock() .unwrap_or_else (|e| e.into_inner())
}


/// takes one round of samples .. (driven by the ui ticker, so there is no thread of our own)
pub fn sample () {
    sampler() .tick()
}


/// a snapshot for one bar refresh
pub fn capture () -> Vitals {
    sampler() .vitals.clone()
}




// ---- windows side -------------------------------------------------------------------------


struct Mem {
    commit_used  : u64,
    commit_limit : u64,
    ram_used     : u64,
    ram_total    : u64,
}


/// the cpu counters .. (busy and total 100ns ticks, system wide, all cores)
fn times () -> Option <(u64, u64)> {
    let (mut idle, mut kern, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { GetSystemTimes (Some (&mut idle), Some (&mut kern), Some (&mut user)) .ok()? }
    let (idle, kern, user) = (ticks (idle), ticks (kern), ticks (user));
    // kernel time includes the idle time, so the whole interval is just kernel + user
    let total = kern + user;
    Some ((total.saturating_sub (idle), total))
}


fn ticks (t:FILETIME) -> u64 {
    ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
}


/// commit charge and physical memory .. (the page-file numbers are the commit limit and what is
/// .. free of it, which is what task manager calls 'committed')
fn memory () -> Option <Mem> {
    let mut info = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx (&mut info) .ok()? }
    Some (Mem {
        commit_used  : info.ullTotalPageFile.saturating_sub (info.ullAvailPageFile),
        commit_limit : info.ullTotalPageFile,
        ram_used     : info.ullTotalPhys.saturating_sub (info.ullAvailPhys),
        ram_total    : info.ullTotalPhys,
    })
}




#[cfg (test)]
mod tests {

    use super::*;

    /// samples one second apart, starting ten seconds into the session
    fn vitals (pcts:&[f32]) -> Vitals {
        let mut v = Vitals::empty();
        for (i, pct) in pcts.iter().enumerate() {
            v.push_cpu (10_000 + i as u64 * 1000, *pct);
        }
        v
    }

    #[test]
    fn cpu_mean_covers_only_the_bin () {
        // 40 seconds idle-ish, then 20 seconds flat out
        let mut pcts = vec! [10.0; 40];
        pcts.extend (vec! [90.0; 20]);
        let v = vitals (&pcts);

        // a 15s window sits entirely inside the hot part
        let w = v.cpu_window (15) .unwrap();
        assert_eq! (w.mean, 90);
        assert_eq! (w.peak, 90);
        assert_eq! (w.span, 15);

        // a 60s window sees both halves .. (40 * 10 + 20 * 90) / 60 = 36.7
        let w = v.cpu_window (60) .unwrap();
        assert_eq! (w.mean, 37);
        assert_eq! (w.peak, 90);
        assert_eq! (w.span, 60);
    }

    /// the ui ticker's timer fires a little *after* one second, so real samples are ~1003ms apart
    /// .. and a 15s window then holds 15 samples whose timestamps only span 14s .. the reported
    /// .. window must still be the 15s the config asked for
    #[test]
    fn the_window_is_not_shortened_by_tick_drift () {
        let mut v = Vitals::empty();
        for i in 0..40u64 { v.push_cpu (i * 1003, 50.0) }
        let w = v.cpu_window (15) .unwrap();
        assert_eq! (w.span, 15);
        // and a still-filling window reports how much it actually covers
        let mut v = Vitals::empty();
        for i in 0..4u64 { v.push_cpu (i * 1003, 50.0) }
        assert_eq! (v.cpu_window (15) .unwrap() .span, 4);
    }

    #[test]
    fn cpu_window_clamps_and_handles_no_data () {
        assert_eq! (Vitals::empty() .cpu_window (15), None);
        let v = vitals (&[50.0; 10]);
        // out of range bins are clamped, not rejected .. (and 0 means "one second")
        assert_eq! (v.cpu_window (0), v.cpu_window (1));
        assert_eq! (v.cpu_window (999), v.cpu_window (MAX_BIN));
    }

    #[test]
    fn a_long_gap_restarts_the_history () {
        let mut v = vitals (&[80.0; 10]);
        // the machine slept .. the next sample must not be averaged against the old history
        v.push_cpu (120_000, 10.0);
        let w = v.cpu_window (MAX_BIN) .unwrap();
        assert_eq! (w.mean, 10);
        assert_eq! (w.peak, 10);
        assert_eq! (v.samples.len(), 1);
    }

    #[test]
    fn the_ring_keeps_one_minute () {
        let v = vitals (&[50.0; 100]);
        assert_eq! (v.samples.len(), MAX_BIN as usize);
    }

    #[test]
    fn gauges_round_and_survive_empty () {
        let g = Gauge { used: 45_650_000_000, total: 85_631_635_456 };
        assert_eq! (g.pct(), 53);
        assert_eq! (Gauge::default() .pct(), 0);
        assert_eq! ( (Gauge { used: 10, total: 10 }) .pct(), 100);
    }

    /// the only test that touches the os .. (it proves the counters and the memory call actually
    /// .. work here, which the pure aggregation tests above cannot)
    #[test]
    fn a_live_sample_produces_values () {
        sample();
        std::thread::sleep (std::time::Duration::from_millis (1200));
        sample();
        let v = capture();
        assert! (v.commit.total > 0, "no commit limit .. is GlobalMemoryStatusEx working?");
        assert! (v.commit.used  > 0, "no commit charge");
        assert! (v.ram.total > 0, "no physical memory");
        let w = v.cpu_window (DEFAULT_TEST_BIN) .expect ("no cpu sample .. is GetSystemTimes working?");
        assert! (w.mean <= 100);
        assert! (w.peak <= 100);
    }

    const DEFAULT_TEST_BIN : u32 = 15;
}

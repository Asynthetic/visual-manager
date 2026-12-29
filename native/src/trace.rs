//! Opt-in timing of ingestion on the main thread, for qualification runs.
//!
//! Set `VISUAL_MANAGER_TRACE=1` to print one report to stderr per opened folder.
//! The ingestion timer doubles as a heartbeat: the time between two ticks beyond
//! the shortest observed gap is time the main thread or timer was unavailable.
//! The same heartbeat runs on after discovery ends to provide an idle control.
//!
//! In builds with `--features workloads`, it also prints what each change of the files
//! costs while the folder is open. See [`LiveTrace`].

use std::time::{Duration, Instant};

use visual_manager_core::{live::Seen, workspace::Applied};

const IDLE_TICKS: usize = 120;
const MAX_SAMPLES: usize = 10_000;

pub struct Trace {
    started: Instant,
    last_tick: Option<Instant>,
    first_asset: Option<Duration>,
    ended: Option<Duration>,
    active_gaps: Vec<Duration>,
    idle_gaps: Vec<Duration>,
    applies: Vec<Duration>,
}

impl Trace {
    pub fn from_env() -> Option<Self> {
        std::env::var_os("VISUAL_MANAGER_TRACE")?;
        Some(Self {
            started: Instant::now(),
            last_tick: None,
            first_asset: None,
            ended: None,
            active_gaps: Vec::new(),
            idle_gaps: Vec::new(),
            applies: Vec::new(),
        })
    }

    pub fn tick(&mut self) {
        let now = Instant::now();
        let gaps = match self.ended {
            None => &mut self.active_gaps,
            Some(_) => &mut self.idle_gaps,
        };
        if let Some(last) = self.last_tick.replace(now)
            && gaps.len() < MAX_SAMPLES
        {
            gaps.push(now - last);
        }
    }

    /// Call after each tick's work. Returns whether to keep ticking.
    pub fn applied(&mut self, assets: usize, running: bool) -> bool {
        let work = self.last_tick.map_or(Duration::ZERO, |tick| tick.elapsed());
        if assets > 0 {
            self.first_asset.get_or_insert(self.started.elapsed());
        }
        if self.ended.is_none() && self.applies.len() < MAX_SAMPLES {
            self.applies.push(work);
        }
        if !running {
            self.ended.get_or_insert(self.started.elapsed());
        }
        if self.idle_gaps.len() < IDLE_TICKS {
            return true;
        }
        self.report(assets);
        false
    }

    fn report(&mut self, assets: usize) {
        let milliseconds = |time: Option<Duration>| time.unwrap_or_default().as_secs_f64() * 1e3;
        eprintln!(
            "trace assets={assets} first_asset_ms={:.1} ended_ms={:.1}",
            milliseconds(self.first_asset),
            milliseconds(self.ended),
        );
        for (name, samples) in [
            ("apply", &mut self.applies),
            ("active_gap", &mut self.active_gaps),
            ("idle_gap", &mut self.idle_gaps),
        ] {
            samples.sort_unstable();
            let at = |percent: usize| {
                let index = (samples.len() * percent).div_ceil(100).max(1) - 1;
                milliseconds(samples.get(index).copied())
            };
            eprintln!(
                "trace {name} samples={} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
                samples.len(),
                at(50),
                at(95),
                at(100),
            );
        }
    }
}

/// Timing of what is done about reported changes, without any names.
///
/// One line for each look: `done_ms` is the time from the first report that led to it
/// until its results are taken over. A report itself is noticed up to 250 ms late, which
/// this does not include. `main_ms` is work on the main thread, in `slices` of at most
/// `longest_ms`, without drawing. The sum over all follows when the folder is closed.
pub struct LiveTrace {
    began: Instant,
    pass: LivePass,
    passes: usize,
    looks: usize,
    changes: usize,
    main: Duration,
    longest: Duration,
}

#[derive(Default)]
struct LivePass {
    asked: Option<Instant>,
    looked: Duration,
    main: Duration,
    longest: Duration,
    slices: usize,
    added: usize,
    changed: usize,
}

impl LiveTrace {
    pub fn from_env() -> Option<Self> {
        if !cfg!(feature = "workloads") {
            return None;
        }
        std::env::var_os("VISUAL_MANAGER_TRACE")?;
        Some(Self {
            began: Instant::now(),
            pass: LivePass::default(),
            passes: 0,
            looks: 0,
            changes: 0,
            main: Duration::ZERO,
            longest: Duration::ZERO,
        })
    }

    /// The main thread has decided whether to look. It does so several times per second.
    pub fn asked(&mut self, begun: Instant, is_due: bool) {
        self.main += begun.elapsed();
        if is_due {
            self.pass = LivePass {
                asked: Some(Instant::now()),
                ..LivePass::default()
            };
        }
    }

    /// Files that are about to be taken over.
    pub fn counted(&mut self, applied: &Applied) {
        self.pass.added += applied.added.len();
        self.pass.changed += applied.changed.len();
    }

    /// The main thread has taken over a part.
    pub fn reconciled(&mut self, begun: Instant, seen: &Seen, is_more: bool) {
        let (time, pass) = (begun.elapsed(), &mut self.pass);
        if let Some(asked) = pass.asked.take() {
            pass.looked = begun - asked;
        }
        pass.main += time;
        pass.longest = pass.longest.max(time);
        pass.slices += 1;
        if is_more {
            return;
        }
        self.passes += 1;
        self.looks += seen.looks;
        self.changes += pass.added + pass.changed;
        self.main += pass.main;
        self.longest = self.longest.max(pass.longest);
        let milliseconds = |time: Duration| time.as_secs_f64() * 1e3;
        let done = seen.pass.since.map_or(Duration::ZERO, |it| it.elapsed());
        eprintln!(
            "trace live files={} folders={} everything={} done_ms={:.1} look_ms={:.1} \
             main_ms={:.3} longest_ms={:.3} slices={} looks={} added={} changed={} waiting={} \
             outdated={}",
            seen.pass.entries.len(),
            seen.pass.folders.len(),
            seen.pass.everything,
            milliseconds(done),
            milliseconds(pass.looked),
            milliseconds(pass.main),
            milliseconds(pass.longest),
            pass.slices,
            seen.looks,
            pass.added,
            pass.changed,
            seen.unfinished.len(),
            !seen.is_done(),
        );
    }
}

impl Drop for LiveTrace {
    fn drop(&mut self) {
        let time = self.began.elapsed();
        eprintln!(
            "trace live_total seconds={:.1} passes={} looks={} changes={} looks_per_change={:.2} \
             main_ms={:.3} longest_ms={:.3} main_percent={:.4}",
            time.as_secs_f64(),
            self.passes,
            self.looks,
            self.changes,
            self.looks as f64 / self.changes.max(1) as f64,
            self.main.as_secs_f64() * 1e3,
            self.longest.as_secs_f64() * 1e3,
            100.0 * self.main.as_secs_f64() / time.as_secs_f64().max(1e-9),
        );
    }
}

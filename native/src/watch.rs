//! Measures playback of the selected video, for `--features workloads` builds. The
//! files are only read.
//!
//! `VISUAL_MANAGER_WATCH` names a video or a folder. `VISUAL_MANAGER_SECONDS` says
//! for how long, a minute by default; `1800` makes an endurance run. Each round
//! takes the next video: it selects it, plays, pauses, clicks on [`SEEKS`] places of
//! the track, and goes on to the next one, whose player opens while this one still
//! closes. A line of CSV follows each round and each class of rounds.
//! [`crate::tally`] says what a round counts for, and the last lines whether this was
//! a session in front from its beginning to its end.
//!
//! - `result` is `front`, `back`, `interrupted` or `invalid`. What is empty was not
//!   measured, which is not zero.
//! - `length` is that of the video, and `bytes` tells files apart without naming them.
//! - `first` is the time from the command until the first frame is handed to GPUI,
//!   `seek` that from a click. Both are seen at frames of the display, so they are
//!   up to one of these too long.
//! - `stalls` counts how often the player set its clock back because it had nothing
//!   to show, which drops no frames. `failed` frames could not be decoded.
//! - `submitted` counts frames of the window. When the display shows any of them is
//!   not visible here.
//! - `jitter` is how much later or earlier than its time stamp a frame came after
//!   the one before. The display alone causes up to one of its frames.
//! - `footprint_mib` contains `previews_mib`, which grow with every video seen.
//!   Compare the difference in the first line, before anything has played, with that
//!   in the last, after everything was closed.
//! - `draw` is how long GPUI draws one frame of the window on the main thread,
//!   without handing it to the GPU and without what the app does between frames. It is
//!   missing with `VISUAL_MANAGER_TRACE=off`, which saves the logs that
//!   GPUI keeps for it: up to 16 MiB for frames, and as much for each thread.
//! - `away_s` is time with another app in front. `still_s` is time without frames of
//!   the display, because the window was covered or the app was stuck, and `gap_max`
//!   the longest time between two of them.
//!
//! Keep the window in front and touch neither it nor the keyboard.
//! On macOS `scripts/watch-macos.sh` does the rest.

use std::{
    cell::Cell,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use gpui::{
    App, Entity, InputEvent, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Window,
    profiler::{FrameTimingCollector, set_trace_enabled},
};
use visual_manager_core::{
    geometry::{Camera, Rect, Size, Turn},
    scene::ObjectId,
    workspace::Ingestion,
};

use crate::{
    browse::footprint,
    pictures,
    surface::Player,
    tally::{Class, Counts, End, Round, Samples, Tally},
    view::WorkspaceView,
    workload::{Frames, at},
};

/// Clicks on the track per round.
const SEEKS: usize = 10;
const PLAY: Duration = Duration::from_secs(4);
const PAUSE: Duration = Duration::from_millis(300);
/// Nothing may take longer than this. The round ends then.
const PATIENCE: Duration = Duration::from_secs(20);
/// More than the two clocks can differ for any other reason.
const ASLEEP: Duration = Duration::from_secs(2);
/// Until threads have ended and the GPU has let go of the last frames.
const REST: Duration = Duration::from_secs(4);

const COLUMNS: [&str; 38] = [
    "round",
    "result",
    "why",
    "video",
    "seconds",
    "bytes",
    "length",
    "width",
    "height",
    "rate",
    "surface",
    "first_ms",
    "seek_p50",
    "seek_p95",
    "seek_p99",
    "seek_max",
    "decoded",
    "advanced",
    "dropped",
    "stalls",
    "failed",
    "unordered",
    "submitted",
    "jitter_p50",
    "jitter_p95",
    "jitter_p99",
    "jitter_max",
    "draw_p50",
    "draw_p99",
    "draw_max",
    "late_draws",
    "gap_max",
    "away_s",
    "still_s",
    "open",
    "closing",
    "previews_mib",
    "footprint_mib",
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Until the folder has been read.
    Read,
    /// Until the selected video has its poster.
    Poster,
    /// Until the first frame.
    First,
    Play,
    Pause,
    /// Until the frame of this click has arrived.
    Seek(usize),
    Rest,
}

struct Watch {
    /// Takes each line of the report.
    print: Box<dyn FnMut(String)>,
    view: Entity<WorkspaceView>,
    /// Only this one, if a file was named.
    only: Option<PathBuf>,
    videos: Vec<ObjectId>,
    round: usize,
    phase: Phase,
    /// The same, for tests.
    reached: Rc<Cell<Phase>>,
    /// When the phase began.
    since: Instant,
    /// When the last frame came, its time and its generation.
    last: Option<(Instant, Duration, u64)>,
    /// Where the round has put the view, and how large that is.
    view_was: (Camera, Size),
    /// Where the video was on the canvas once it had its poster.
    place: Option<(Rect, Turn)>,
    /// How often the player has jumped, all by order of the session.
    jumps: u64,
    /// It has to jump to the start once more, because the video was at its end.
    restarts: bool,
    /// The player is not the one that the round began with.
    is_other: bool,
    /// By both clocks, only one of which runs while the computer sleeps.
    began: (Instant, SystemTime),
    measured: Round,
    tally: Tally,
    is_traced: bool,
    /// One, unless the window has moved to another display.
    refreshes: Vec<Duration>,
    collector: FrameTimingCollector,
    random: u64,
}

fn requested() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("VISUAL_MANAGER_WATCH")?);
    Some(std::path::absolute(&path).unwrap_or(path))
}

/// The folder to open, if this session is asked for.
pub fn folder() -> Option<PathBuf> {
    let path = requested()?;
    match path.is_dir() {
        true => Some(path),
        false => Some(path.parent()?.into()),
    }
}

/// Returns whether this session was asked for.
pub fn start(view: &Entity<WorkspaceView>, window: &mut Window) -> bool {
    let Some(path) = requested() else {
        return false;
    };
    let print = Box::new(|line| println!("{line}"));
    requested_session(view, path, print).next(window);
    true
}

/// A session as the environment asks for it.
fn requested_session(
    view: &Entity<WorkspaceView>,
    path: PathBuf,
    print: Box<dyn FnMut(String)>,
) -> Watch {
    let seconds = std::env::var("VISUAL_MANAGER_SECONDS").ok();
    // Anything else would measure for another time than was asked for.
    let seconds = seconds.map_or(60, |value| value.parse().expect("whole seconds"));
    let is_traced = std::env::var_os("VISUAL_MANAGER_TRACE").is_none_or(|value| value != "off");
    set_trace_enabled(is_traced);
    Watch::new(view, path, Duration::from_secs(seconds), is_traced, print)
}

impl Watch {
    fn new(
        view: &Entity<WorkspaceView>,
        path: PathBuf,
        length: Duration,
        is_traced: bool,
        mut print: Box<dyn FnMut(String)>,
    ) -> Self {
        print(COLUMNS.join(","));
        let now = Instant::now();
        let mut tally = Tally::new(length, now);
        tally.is_traced = is_traced;
        Self {
            print,
            view: view.clone(),
            only: path.is_file().then_some(path),
            videos: Vec::new(),
            round: 0,
            phase: Phase::Read,
            reached: Rc::new(Cell::new(Phase::Read)),
            since: now,
            last: None,
            view_was: (Camera::default(), Size::default()),
            place: None,
            jumps: 0,
            restarts: false,
            is_other: false,
            began: (now, SystemTime::now()),
            measured: Round::default(),
            tally,
            is_traced,
            refreshes: Vec::new(),
            collector: FrameTimingCollector::new(),
            random: 1,
        }
    }

    fn next(self, window: &mut Window) {
        window.on_next_frame(move |window, cx| self.step(window, cx));
    }

    fn enter(&mut self, phase: Phase) {
        (self.phase, self.since) = (phase, Instant::now());
        self.reached.set(phase);
    }

    fn step(mut self, window: &mut Window, cx: &mut App) {
        let now = Instant::now();
        if !matches!(self.phase, Phase::Read | Phase::Rest) {
            let in_front = window.is_window_active();
            self.tally.frame(&mut self.measured, in_front, now);
            self.observe(cx);
            if let Some(reason) = self.interference(cx) {
                self.finish(End::Interrupted(reason), window, cx);
                return self.next(window);
            }
        }
        let elapsed = self.since.elapsed();
        let view = self.view.read(cx);
        let trouble = view.playback.trouble();
        let player = view.playback.player();
        let arrived = player.is_some_and(|player| !player.is_waiting());
        let ordered = view.playback.session().is_playing();
        let playing = ordered && player.is_some_and(Player::is_playing);
        match self.phase {
            Phase::Read => {
                let read = matches!(view.workspace.ingestion(), Ingestion::Ended(..));
                if read {
                    self.videos = self.find(cx);
                    if self.videos.is_empty() {
                        eprintln!("There is no video to watch.");
                        return cx.quit();
                    }
                    self.report("before", None, &mut Round::default(), cx);
                    self.tally.begin(Instant::now());
                    self.select(cx);
                } else if elapsed > PATIENCE {
                    eprintln!("The folder does not answer.");
                    return cx.quit();
                }
            }
            Phase::Poster => {
                let video = self.videos[self.round % self.videos.len()];
                let subject = view.playback.session().subject();
                if subject.is_some_and(|subject| subject.object == video) {
                    self.finish(End::Interrupted("somebody played"), window, cx);
                } else if view.has_controls() && view.previews.is_settled() {
                    self.place = self.place(cx);
                    self.collector = FrameTimingCollector::new();
                    self.toggle(cx);
                    self.enter(Phase::First);
                } else if elapsed > PATIENCE || view.is_unplayable() {
                    self.finish(End::Invalid("no poster"), window, cx);
                }
            }
            Phase::First if arrived => {
                self.measured.samples.first.push(elapsed);
                self.enter(Phase::Play);
            }
            Phase::Play if elapsed >= PLAY && playing => {
                self.toggle(cx);
                self.enter(Phase::Pause);
            }
            // A short one starts over.
            Phase::Play if !self.restarts && !ordered && player.is_some_and(Player::has_ended) => {
                self.restarts = true;
                self.toggle(cx);
            }
            Phase::Pause if elapsed >= PAUSE => self.seek(0, window, cx),
            Phase::Seek(index) if arrived => {
                self.measured.samples.seeks.push(elapsed);
                match index + 1 {
                    SEEKS => self.finish(End::Done, window, cx),
                    next => self.seek(next, window, cx),
                }
            }
            Phase::Rest if elapsed >= REST => {
                self.conclude(cx);
                return cx.quit();
            }
            Phase::Rest => {}
            _ => {
                if let Some(reason) = trouble {
                    self.finish(End::Invalid(reason), window, cx);
                } else if elapsed > PATIENCE {
                    let end = match self.measured.still.is_zero() {
                        true => End::Invalid("too slow"),
                        false => End::Interrupted("the window was covered"),
                    };
                    self.finish(end, window, cx);
                }
            }
        }
        self.next(window);
    }

    /// Notices what the session did not do itself. A player that has gone or stopped
    /// would otherwise look like one with little to report.
    fn interference(&mut self, cx: &App) -> Option<&'static str> {
        let view = self.view.read(cx);
        let video = self.videos[self.round % self.videos.len()];
        if view.canvas.selection().ids() != [video] {
            return Some("something else was selected");
        }
        if self.view_was != (*view.canvas.camera(), view.canvas.viewport()) {
            return Some("the view was moved");
        }
        if self.has_slept() {
            return Some("the computer slept");
        }
        if self.phase == Phase::Poster || view.playback.trouble().is_some() {
            return None;
        }
        if self.place != self.place(cx) {
            return Some("the video was moved or turned");
        }
        let session = view.playback.session();
        let wanted = matches!(self.phase, Phase::First | Phase::Play);
        let Some(player) = view.playback.player() else {
            return match (self.phase, self.measured.still.is_zero()) {
                // It is about to be opened.
                (Phase::First, _) if session.is_playing() => None,
                (_, true) => Some("the player was closed"),
                (_, false) => Some("the window was covered"),
            };
        };
        if self.restarts && player.generation() == self.jumps + 1 {
            (self.jumps, self.restarts) = (self.jumps + 1, false);
        }
        if player.generation() != self.jumps || self.is_other {
            return Some("somebody jumped");
        }
        // It stops at the end by itself.
        if session.is_playing() == wanted || wanted && player.has_ended() && !self.restarts {
            return None;
        }
        Some(match wanted {
            true => "somebody paused",
            false => "somebody played",
        })
    }

    /// `Instant` stands still meanwhile.
    fn has_slept(&self) -> bool {
        let awake = self.began.0.elapsed();
        (self.began.1.elapsed()).is_ok_and(|all| all > awake + ASLEEP)
    }

    fn place(&self, cx: &App) -> Option<(Rect, Turn)> {
        let video = self.videos[self.round % self.videos.len()];
        let object = self.view.read(cx).workspace.scene().get(video)?;
        Some((object.bounds, object.payload.turn))
    }

    /// The videos on the canvas, or the one that was named.
    fn find(&self, cx: &App) -> Vec<ObjectId> {
        let workspace = &self.view.read(cx).workspace;
        let objects = workspace.scene().objects().iter().map(|object| object.id);
        let is_wanted = |object: &ObjectId| {
            workspace.locator(*object).is_some_and(|locator| {
                let path = locator.as_path();
                pictures::is_video(path) && self.only.as_ref().is_none_or(|only| only == path)
            })
        };
        objects.filter(is_wanted).collect()
    }

    /// Selects the video of this round, enlarged as far as it fits.
    fn select(&mut self, cx: &mut App) {
        let video = self.videos[self.round % self.videos.len()];
        self.view.update(cx, |view, cx| {
            if view.canvas.selection().ids() == [video] {
                // The only one. Its player has to go, too.
                view.playback.stop();
            }
            view.canvas.select([video].into_iter().collect());
            let scene = view.workspace.scene_mut();
            view.canvas.fit_selection(scene);
            let (bounds, screen) = (scene.get(video).map(|it| it.bounds), view.canvas.viewport());
            if let Some(bounds) = bounds {
                let zoom = (screen.width / bounds.width).min(screen.height / bounds.height);
                let factor = 0.9 * zoom / view.canvas.camera().zoom();
                view.canvas.zoom_by(scene, factor);
            }
            cx.notify();
        });
        let canvas = &self.view.read(cx).canvas;
        self.view_was = (*canvas.camera(), canvas.viewport());
        (self.last, self.jumps, self.restarts) = (None, 0, false);
        self.is_other = false;
        if self.has_slept() {
            self.tally.interrupt();
        }
        self.began = (Instant::now(), SystemTime::now());
        self.tally.resume(Instant::now());
        self.enter(Phase::Poster);
    }

    fn toggle(&mut self, cx: &mut App) {
        self.view.update(cx, |view, cx| view.toggle_video(cx));
    }

    /// Clicks on a place of the track that is the same in every session.
    fn seek(&mut self, index: usize, window: &mut Window, cx: &mut App) {
        // Knuth's MMIX constants. The high bits are the good ones.
        let next = self.random.wrapping_mul(6_364_136_223_846_793_005);
        self.random = next.wrapping_add(1_442_695_040_888_963_407);
        let part = (self.random >> 40) as f64 / f64::from(1 << 24);
        let Some(position) = self.view.read(cx).on_track(part) else {
            return self.finish(End::Invalid("no track"), window, cx);
        };
        let (button, modifiers) = (MouseButton::Left, Modifiers::default());
        let press = MouseDownEvent {
            button,
            position,
            modifiers,
            click_count: 1,
            first_mouse: false,
        };
        let release = MouseUpEvent {
            button,
            position,
            modifiers,
            click_count: 1,
        };
        self.enter(Phase::Seek(index));
        window.dispatch_event(press.to_platform_input(), cx);
        window.dispatch_event(release.to_platform_input(), cx);
        // The player learns of it now instead of with the next frame, so that it is
        // not taken for one that has arrived.
        self.view
            .update(cx, |view, cx| view.follow_video(window, cx));
        self.jumps += 1;
        let player = self.view.read(cx).playback.player();
        if player.is_none_or(|player| player.generation() != self.jumps) {
            // A frame that is there already would be taken for the one of this click.
            self.finish(End::Invalid("a click did not jump"), window, cx);
        }
    }

    /// Notes a new frame, and what the player has counted by now.
    fn observe(&mut self, cx: &App) {
        if self.phase == Phase::Poster {
            return; // It may still be that of the round before.
        }
        let Some(player) = self.view.read(cx).playback.player() else {
            return;
        };
        let stats = player.stats();
        let counts = Counts {
            decoded: stats.decoded,
            advanced: stats.shown,
            dropped: stats.dropped,
            stalls: stats.stalls,
            failed: stats.failed,
            unordered: stats.unordered,
        };
        // Another player begins to count again.
        let before = self.measured.counts.replace(counts);
        self.is_other |= before.is_some_and(|before| {
            before.decoded > counts.decoded || before.advanced > counts.advanced
        });
        let Some(shown) = player.shown() else { return };
        let (now, playing) = (Instant::now(), player.is_playing());
        match self.last {
            Some((_, time, generation)) if (time, generation) == (shown.time, shown.generation) => {
                return;
            }
            Some((then, time, generation)) if generation == shown.generation && playing => {
                let due = shown.time.saturating_sub(time);
                let samples = &mut self.measured.samples;
                samples.jitter.push((now - then).abs_diff(due));
            }
            _ => {}
        }
        self.last = Some((now, shown.time, shown.generation));
    }

    /// Reports the round and begins the next one, or rests if time is up.
    fn finish(&mut self, end: End, window: &mut Window, cx: &mut App) {
        let mut measured = std::mem::take(&mut self.measured);
        if self.is_traced {
            let frames = Frames::collect(&mut self.collector, window);
            // Only those that took longer than the display waits. While a video plays,
            // most frames of the display have nothing new, so intervals say nothing.
            let refresh = frames.refresh;
            let is_late = |draw: &&Duration| **draw > refresh;
            let samples = &mut measured.samples;
            let late = frames.draws.iter().filter(is_late).count();
            samples.late_draws = (!refresh.is_zero()).then_some(late);
            samples.submitted = frames.submits.len();
            samples.draws = frames.draws;
            if !refresh.is_zero() && self.refreshes.last() != Some(&refresh) {
                self.refreshes.push(refresh);
            }
        }
        measured.settle();
        let (class, round) = (
            self.tally.end(measured.clone(), end),
            self.round.to_string(),
        );
        self.report(&round, Some((class, end)), &mut measured, cx);
        self.round += 1;
        if !self.tally.is_over(Instant::now()) {
            return self.select(cx);
        }
        self.view.update(cx, |view, cx| {
            view.canvas.select(std::iter::empty().collect());
            cx.notify();
        });
        self.enter(Phase::Rest);
    }

    /// Reports each class of rounds, and what the session may be called.
    fn conclude(&mut self, cx: &App) {
        for class in Class::ALL {
            let sum = self.tally.sum(class);
            if sum.rounds == 0 {
                continue;
            }
            let mut cells = vec!["all".into(), class.name().into()];
            cells.push(format!("{} rounds", sum.rounds));
            cells.resize(FIRST_MEASURED, String::new());
            cells.extend(measured(&mut sum.samples, sum.counts, self.is_traced));
            self.print(cells);
        }
        self.report("after", None, &mut Round::default(), cx);
        if !self.refreshes.is_empty() {
            let rates = self.refreshes.iter();
            let rates = rates.map(|refresh| format!("{:.0} Hz", 1. / refresh.as_secs_f64()));
            let rates: Vec<_> = rates.collect();
            (self.print)(format!("display: {}", rates.join(", then ")));
        }
        (self.print)(self.tally.verdict());
    }

    fn report(&mut self, round: &str, end: Option<(Class, End)>, it: &mut Round, cx: &App) {
        let view = self.view.read(cx);
        let (open, closing) = view.playback.players();
        let mut cells = vec![round.to_owned()];
        if let Some((class, end)) = end {
            let why = match end {
                End::Done => it.remark(),
                End::Interrupted(why) | End::Invalid(why) => why,
            };
            let player = view.playback.player();
            let probe = player.and_then(Player::probe);
            let surface = player.and_then(Player::shown).map(|shown| shown.size());
            let seconds = |time: Duration| format!("{:.1}", time.as_secs_f64());
            // Names of files stay out of it.
            cells.extend([class.name().into(), why.into()]);
            cells.push((self.round % self.videos.len()).to_string());
            cells.push(seconds(self.tally.elapsed(Instant::now())));
            let known = [
                probe.map(|probe| probe.fingerprint.size.to_string()),
                probe.and_then(|probe| probe.duration).map(seconds),
                probe.map(|probe| probe.width.to_string()),
                probe.map(|probe| probe.height.to_string()),
                probe.and_then(|probe| Some(format!("{:.2}", probe.frame_rate?))),
                surface.map(|(across, down)| format!("{across}x{down}")),
            ];
            cells.extend(known.map(Option::unwrap_or_default));
        }
        cells.resize(FIRST_MEASURED, String::new());
        cells.extend(measured(&mut it.samples, it.counts, self.is_traced));
        cells.extend([
            format!("{:.1}", it.away.as_secs_f64()),
            format!("{:.1}", it.still.as_secs_f64()),
            open.to_string(),
            closing.to_string(),
            (view.previews.stats().held_bytes >> 20).to_string(),
            footprint(),
        ]);
        self.print(cells);
    }

    fn print(&mut self, mut cells: Vec<String>) {
        cells.resize(COLUMNS.len(), String::new());
        (self.print)(cells.join(","));
    }
}

/// The first of the columns that [`measured`] fills.
const FIRST_MEASURED: usize = 11;

/// The columns from `first_ms` to `gap_max`.
fn measured(samples: &mut Samples, counts: Option<Counts>, is_traced: bool) -> [String; 21] {
    /// Milliseconds at this percentile, or nothing if there is no sample.
    fn time(samples: &mut [Duration], percent: usize) -> String {
        match samples.is_empty() {
            true => String::new(),
            false => format!("{:.2}", at(samples, percent)),
        }
    }
    let count = |count: fn(Counts) -> u64| counts.map_or(String::new(), |c| count(c).to_string());
    let traced = |count: usize| match is_traced && counts.is_some() {
        true => count.to_string(),
        false => String::new(),
    };
    [
        time(&mut samples.first, 50),
        time(&mut samples.seeks, 50),
        time(&mut samples.seeks, 95),
        time(&mut samples.seeks, 99),
        time(&mut samples.seeks, 100),
        count(|counts| counts.decoded),
        count(|counts| counts.advanced),
        count(|counts| counts.dropped),
        count(|counts| counts.stalls),
        count(|counts| counts.failed),
        count(|counts| counts.unordered),
        traced(samples.submitted),
        time(&mut samples.jitter, 50),
        time(&mut samples.jitter, 95),
        time(&mut samples.jitter, 99),
        time(&mut samples.jitter, 100),
        time(&mut samples.draws, 50),
        time(&mut samples.draws, 99),
        time(&mut samples.draws, 100),
        samples.late_draws.map_or(String::new(), traced),
        match samples.gap.is_zero() {
            true => String::new(),
            false => format!("{:.2}", samples.gap.as_secs_f64() * 1e3),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        journey::state_of,
        view::tests::{Fixture, finish, open_view},
    };
    use gpui::{TestAppContext, VisualTestContext};
    use std::{
        cell::RefCell,
        collections::HashMap,
        fs,
        path::Path,
        sync::{Mutex, PoisonError},
        thread,
    };

    type Row = HashMap<&'static str, String>;

    fn clip(name: &str) -> Vec<u8> {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("video/tests/fixtures");
        fs::read(folder.join(name)).unwrap()
    }

    /// Runs a session of one round, and does something to it `after` the round has
    /// reached a phase. Returns the report by columns.
    fn session(
        cx: &mut TestAppContext,
        after: Option<Phase>,
        mut act: impl FnMut(&Entity<WorkspaceView>, &mut VisualTestContext),
    ) -> (Vec<Row>, String) {
        let bytes = clip("count-h264-1080p30.mp4");
        let clips = [("a.mp4", bytes.clone()), ("b.mp4", bytes)];
        run(cx, &clips, |view, cx, phase, _| {
            let now = after == Some(phase);
            if now {
                act(view, cx);
            }
            now
        })
    }

    /// Runs a session of one round with these files in a window that is never drawn.
    /// Before each frame, `act` learns the phase and for how long it has lasted, until
    /// it returns true.
    fn run(
        cx: &mut TestAppContext,
        clips: &[(&str, Vec<u8>)],
        mut act: impl FnMut(&Entity<WorkspaceView>, &mut VisualTestContext, Phase, Duration) -> bool,
    ) -> (Vec<Row>, String) {
        // Posters are made on this thread here. Several sessions that begin at once would
        // keep each other from drawing for so long that it counts.
        static BEGINNING: Mutex<()> = Mutex::new(());
        let mut turn = Some(BEGINNING.lock().unwrap_or_else(PoisonError::into_inner));

        let folder = Fixture::new(0);
        for (name, bytes) in clips {
            fs::write(folder.0.join(name), bytes).unwrap();
        }
        let (view, cx) = open_view(Some(folder.0.clone()), cx);
        cx.update(|window, _| window.activate_window());
        finish(&view, cx);

        let lines = Rc::new(RefCell::new(Vec::new()));
        let print = Box::new({
            let lines = lines.clone();
            move |line| lines.borrow_mut().push(line)
        });
        let path = folder.0.clone();
        // Time is up after the first round.
        let watch = Watch::new(&view, path, Duration::ZERO, false, print);
        let phase = watch.reached.clone();
        cx.update(|window, _| watch.next(window));
        let started = Instant::now();
        let mut reached = (phase.get(), started);
        let mut acted = false;
        while !lines.borrow().last().unwrap().contains("session") {
            assert!(started.elapsed().as_secs() < 60, "{:?}", lines.borrow());
            if phase.get() == Phase::Play {
                drop(turn.take());
            }
            if reached.0 != phase.get() {
                reached = (phase.get(), Instant::now());
            }
            acted = acted || act(&view, cx, reached.0, reached.1.elapsed());
            thread::sleep(Duration::from_millis(4));
            cx.executor().advance_clock(Duration::from_millis(4));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        let lines = lines.borrow();
        let rows = lines[1..]
            .iter()
            .filter(|line| line.matches(',').count() > 20);
        let rows = rows.map(|line| {
            let cells: Vec<_> = line.split(',').map(str::to_owned).collect();
            assert_eq!(cells.len(), COLUMNS.len(), "{line}");
            COLUMNS.into_iter().zip(cells).collect()
        });
        (rows.collect(), lines.last().unwrap().clone())
    }

    /// Runs a session that nobody interferes with, again if the computer was too busy.
    fn leave_alone(cx: &mut TestAppContext, clips: &[(&str, Vec<u8>)]) -> (Vec<Row>, String) {
        let mut left = 3;
        loop {
            let found = run(cx, clips, |_, _, _, _| true);
            left -= 1;
            if left == 0 || cell(&found.0[1], "why") != "no frames of the display for a while" {
                return found;
            }
        }
    }

    fn cell<'a>(row: &'a HashMap<&str, String>, name: &str) -> &'a str {
        &row[name]
    }

    #[gpui::test]
    fn an_undisturbed_round_is_measured(cx: &mut TestAppContext) {
        let bytes = clip("count-h264-1080p30.mp4");
        let clips = [("a.mp4", bytes.clone()), ("b.mp4", bytes)];
        let (rows, verdict) = leave_alone(cx, &clips);
        let names: Vec<_> = rows.iter().map(|row| cell(row, "round")).collect();
        assert_eq!(names, ["before", "0", "all", "after"]);
        let round = &rows[1];
        assert_eq!((cell(round, "result"), cell(round, "why")), ("front", ""));
        assert_eq!(
            (cell(round, "width"), cell(round, "height")),
            ("1920", "1080")
        );
        assert!(!cell(round, "length").is_empty() && !cell(round, "bytes").is_empty());
        let count = |name| cell(round, name).parse::<u64>().unwrap();
        // Four seconds at 30 fps, and ten jumps.
        assert!(count("advanced") > 100, "{round:?}");
        assert!(count("decoded") >= count("advanced") + count("dropped"));
        assert_eq!(cell(&rows[2], "result"), "front");
        assert_eq!(cell(&rows[2], "advanced"), cell(round, "advanced"));
        assert_eq!(cell(&rows[3], "open"), "0");
        assert!(verdict.contains("1 requested, 1 with a first frame, 1 front"));
        assert!(
            verdict.ends_with("\ncompleted foreground session"),
            "{verdict}"
        );
    }

    /// What probably happened to four rounds of a session of half an hour, which
    /// then had no dropped frames.
    #[gpui::test]
    fn a_round_that_lost_its_player_is_interrupted(cx: &mut TestAppContext) {
        let (rows, verdict) = session(cx, Some(Phase::Play), |view, cx| {
            view.update(cx, |view, cx| {
                view.playback.stop();
                cx.notify();
            });
        });
        let round = &rows[1];
        assert_eq!(cell(round, "result"), "interrupted");
        assert_eq!(cell(round, "why"), "the player was closed");
        assert!(rows.iter().all(|row| cell(row, "result") != "front"));
        assert!(
            !cell(round, "advanced").is_empty(),
            "what it had seen by then"
        );
        assert!(verdict.contains("NOT a completed foreground session"));
    }

    /// Does something to the view in the middle of a round, which has to give `why`.
    fn assert_noticed(
        cx: &mut TestAppContext,
        during: Phase,
        why: &str,
        act: fn(&mut WorkspaceView, &mut gpui::Context<WorkspaceView>),
    ) {
        let (rows, verdict) = session(cx, Some(during), |view, cx| {
            view.update(cx, |view, cx| {
                act(view, cx);
                cx.notify();
            });
        });
        assert_eq!(cell(&rows[1], "result"), "interrupted");
        assert_eq!(cell(&rows[1], "why"), why);
        assert!(verdict.contains("NOT"));
    }

    #[gpui::test]
    fn a_pause_by_somebody_else_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Play, "somebody paused", |view, cx| {
            view.toggle_video(cx);
        });
    }

    #[gpui::test]
    fn a_jump_by_somebody_else_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Play, "somebody jumped", |view, cx| {
            view.step_video(true, cx);
        });
    }

    #[gpui::test]
    fn another_selection_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Play, "something else was selected", |view, _| {
            let chosen = view.canvas.selection().ids()[0];
            let objects = view.workspace.scene().objects();
            let other = objects.iter().find(|other| other.id != chosen).unwrap().id;
            view.canvas.select([other].into_iter().collect());
        });
    }

    #[gpui::test]
    fn another_view_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Play, "the view was moved", |view, _| {
            view.canvas.zoom_by(view.workspace.scene_mut(), 0.5);
        });
    }

    /// Pauses and jumps are short, so what somebody does then is over soon.
    #[gpui::test]
    fn playing_while_the_session_has_paused_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Seek(0), "somebody played", |view, cx| {
            view.toggle_video(cx);
        });
    }

    #[gpui::test]
    fn a_jump_before_those_of_the_session_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Pause, "somebody jumped", |view, cx| {
            view.step_video(true, cx);
        });
    }

    #[gpui::test]
    fn a_jump_before_the_first_frame_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::First, "somebody jumped", |view, cx| {
            view.step_video(true, cx);
        });
    }

    /// The command comes back later, or came before that of the session.
    #[gpui::test]
    fn a_player_that_somebody_else_opened_is_noticed(cx: &mut TestAppContext) {
        let clips = [("a.mp4", clip("count-h264-1080p30.mp4"))];
        let mut stopped = false;
        let (rows, _) = run(cx, &clips, |view, cx, phase, since| {
            if phase != Phase::First {
                return false;
            }
            if !stopped && view.read_with(cx, |view, _| view.playback.player().is_some()) {
                stopped = true;
                view.update(cx, |view, _| view.playback.stop());
            } else if stopped && since > Duration::from_millis(600) {
                view.update(cx, |view, cx| view.toggle_video(cx));
                return true;
            }
            false
        });
        assert_eq!(cell(&rows[1], "why"), "the player was closed");

        let mut opened = None;
        let (rows, _) = run(cx, &clips, |view, cx, phase, _| {
            let ready = |view: &WorkspaceView| view.has_controls();
            if opened.is_none() && phase == Phase::Poster && view.read_with(cx, |v, _| ready(v)) {
                opened = Some(());
                view.update(cx, |view, cx| view.toggle_video(cx));
                cx.run_until_parked();
            }
            opened.is_some()
        });
        assert_eq!(cell(&rows[1], "result"), "interrupted", "{rows:?}");
    }

    #[gpui::test]
    fn a_pause_that_begins_before_the_first_frame_is_noticed(cx: &mut TestAppContext) {
        let clips = [("a.mp4", clip("count-h264-1080p30.mp4"))];
        let mut paused = false;
        let (rows, _) = run(cx, &clips, |view, cx, phase, since| {
            let has_player = view.read_with(cx, |view, _| view.playback.player().is_some());
            if phase == Phase::First && !paused && has_player {
                paused = true;
                view.update(cx, |view, cx| view.toggle_video(cx));
            } else if phase == Phase::Play && since > Duration::from_millis(180) {
                view.update(cx, |view, cx| view.toggle_video(cx));
                return true;
            }
            false
        });
        assert_eq!(cell(&rows[1], "result"), "interrupted", "{rows:?}");
    }

    #[gpui::test]
    fn a_turn_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(
            cx,
            Phase::Seek(3),
            "the video was moved or turned",
            |view, _| {
                assert!(view.workspace.turn(&mut view.canvas, Turn::Right));
            },
        );
    }

    #[gpui::test]
    fn another_view_before_the_video_plays_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Poster, "the view was moved", |view, _| {
            view.canvas.zoom_by(view.workspace.scene_mut(), 0.5);
        });
    }

    #[gpui::test]
    fn another_player_of_the_same_video_is_noticed(cx: &mut TestAppContext) {
        assert_noticed(cx, Phase::Seek(8), "somebody jumped", |view, cx| {
            view.playback.stop();
            view.toggle_video(cx);
        });
    }

    #[gpui::test]
    fn another_size_of_the_window_is_noticed(cx: &mut TestAppContext) {
        let (rows, _) = session(cx, Some(Phase::Play), |_, cx| {
            cx.simulate_resize(gpui::size(gpui::px(500.), gpui::px(400.)));
        });
        assert_eq!(cell(&rows[1], "why"), "the view was moved");
    }

    #[gpui::test]
    fn a_short_pause_is_noticed(cx: &mut TestAppContext) {
        let mut paused = false;
        let clips = [("a.mp4", clip("count-h264-1080p30.mp4"))];
        let (rows, _) = run(cx, &clips, |view, cx, phase, since| {
            let at = Duration::from_millis(if paused { 1150 } else { 1000 });
            if phase != Phase::Play || since < at {
                return false;
            }
            view.update(cx, |view, cx| view.toggle_video(cx));
            std::mem::replace(&mut paused, true)
        });
        assert_eq!(cell(&rows[1], "why"), "somebody paused");
    }

    /// The track does not work without a length, so nothing arrives after a click.
    #[gpui::test]
    fn a_video_without_a_length_has_no_times_of_jumps(cx: &mut TestAppContext) {
        let clips = [("live.mkv", clip("live.mkv"))];
        let (rows, verdict) = run(cx, &clips, |_, _, _, _| true);
        assert_eq!(cell(&rows[1], "result"), "invalid");
        assert_eq!(cell(&rows[1], "why"), "a click did not jump");
        assert_eq!(cell(&rows[1], "seek_p50"), "");
        assert!(verdict.contains("NOT"));
    }

    /// Nothing gives surfaces back for a while, as when the GPU hangs. The player sets
    /// its clock back and drops next to nothing. On Linux it makes a new one each time and
    /// waits for none.
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn a_picture_that_stands_still_is_reported(cx: &mut TestAppContext) {
        let clips = [("a.mp4", clip("count-h264-1080p30.mp4"))];
        let mut held = Vec::new();
        let (rows, _) = run(cx, &clips, |view, cx, phase, since| {
            match (phase, since.as_millis()) {
                (Phase::Play, 300..2_000) => held.extend(view.read_with(cx, |view, _| {
                    let shown = view.playback.player()?.shown()?;
                    Some(shown.surface.clone())
                })),
                _ => held.clear(),
            }
            false
        });
        let number = |name| cell(&rows[1], name).parse::<f64>().unwrap();
        assert!(
            number("stalls") >= 1. && number("jitter_max") > 500.,
            "{rows:?}"
        );
    }

    #[gpui::test]
    fn frames_that_cannot_be_decoded_are_reported(cx: &mut TestAppContext) {
        let mut bytes = clip("count-h264-1080p30.mp4");
        let find = |name| bytes.windows(4).position(|at| at == name).unwrap();
        let (from, to) = (find(b"mdat"), find(b"moov"));
        let (from, length) = match from < to {
            true => (from, to - from),
            false => (from, bytes.len() - from),
        };
        bytes[from + length / 12..from + length / 5].fill(0xff);
        let (rows, _) = run(cx, &[("a.mp4", bytes)], |_, _, _, _| true);
        assert!(
            cell(&rows[1], "failed").parse::<u64>().unwrap() > 0,
            "{rows:?}"
        );
    }

    /// Those that end soon start over, and some begin late or have odd lengths.
    #[gpui::test]
    fn unusual_videos_are_not_taken_for_interference(cx: &mut TestAppContext) {
        for name in [
            "one-key.mp4",
            "cut-end.mp4",
            "late.mp4",
            "count-vfr.mp4",
            "turned-90.mov",
        ] {
            let (rows, _) = leave_alone(cx, &[(name, clip(name))]);
            assert_eq!(cell(&rows[1], "result"), "front", "{name}: {rows:?}");
        }
    }

    #[gpui::test]
    fn a_round_behind_another_app_is_kept_apart(cx: &mut TestAppContext) {
        let (rows, verdict) = session(cx, Some(Phase::Play), |_, cx| cx.deactivate_window());
        assert_eq!(cell(&rows[1], "result"), "back");
        assert!(cell(&rows[1], "away_s").parse::<f64>().unwrap() > 3.);
        assert!(verdict.contains("1 back"));
    }

    /// A long session on real videos in a window that is never drawn. It says nothing
    /// about smoothness, but tells what memory the app itself keeps from what the
    /// screen needs. Takes the same variables as the app:
    ///
    /// ```sh
    /// VISUAL_MANAGER_WATCH=/videos VISUAL_MANAGER_SECONDS=300 cargo +1.100.1 test \
    ///     --release --locked --features workloads headless -- --ignored --nocapture
    /// ```
    #[gpui::test]
    #[ignore = "needs a folder of videos"]
    fn a_headless_session(cx: &mut TestAppContext) {
        let folder = folder().expect("a folder in VISUAL_MANAGER_WATCH");
        let before = state_of(&folder);
        let (view, cx) = open_view(Some(folder.clone()), cx);
        cx.update(|window, _| window.activate_window());
        let is_over = Rc::new(Cell::new(false));
        let print = Box::new({
            let is_over = is_over.clone();
            move |line: String| {
                println!("{line}");
                is_over.set(line.contains("session"));
            }
        });
        let mut watch = requested_session(&view, requested().expect("a path"), print);
        watch.tally.has_screen = false;
        cx.update(|window, _| watch.next(window));
        while !is_over.get() {
            // As often as a display at 120 Hz.
            thread::sleep(Duration::from_millis(8));
            cx.executor().advance_clock(Duration::from_millis(8));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        assert!(state_of(&folder) == before, "a source file has changed");
    }

    #[test]
    fn what_was_not_measured_is_empty_and_not_zero() {
        assert_eq!(COLUMNS[FIRST_MEASURED], "first_ms");
        assert_eq!(COLUMNS[FIRST_MEASURED + 20], "gap_max");
        let nothing = measured(&mut Samples::default(), None, true);
        assert!(nothing.iter().all(String::is_empty));
        let counts = Some(Counts::default());
        let still = measured(&mut Samples::default(), counts, true);
        let dropped = COLUMNS.iter().position(|&name| name == "dropped");
        assert_eq!(still[dropped.unwrap() - FIRST_MEASURED], "0");
        let untraced = measured(&mut Samples::default(), counts, false);
        let submitted = COLUMNS.iter().position(|&name| name == "submitted");
        let submitted = submitted.unwrap() - FIRST_MEASURED;
        assert_eq!(untraced[submitted], "", "GPUI's log is off");
        assert_eq!(still[submitted], "0");
    }
}

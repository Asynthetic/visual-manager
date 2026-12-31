//! Plays the video of one file, without sound.
//!
//! This has the names and the meaning of `player` in `visual-manager-video`, so the app
//! uses either. The clock, the generations and the queue are the same.
//!
//! # Who owns what
//!
//! - **Time stamps** come from the container and are never recomputed. An edit of an MP4
//!   file is applied once, by the reader.
//! - **The clock** belongs to the [`Player`] and with it to the thread that
//!   presents. It is a pair of a media time and the instant at which that was
//!   shown. It starts when the first frame after opening or seeking is shown, so a
//!   slow disk delays the start and drops nothing.
//! - **A generation** is one run from a place in the file. Every seek starts a new
//!   one and raises a flag, which the decoding thread and FFmpeg read between steps. The
//!   thread gives up what it is doing then, and can only queue a frame while the number
//!   of the generation is still the same.
//! - **The queue** holds at most [`QUEUE`] frames ready to show. The decoding
//!   thread waits when it is full, with one more frame that is not converted yet.
//! - **Surfaces** are made by the caller from the pixels of a frame, on the decoding
//!   thread. Nobody writes to one afterwards, and whoever drops the last reference frees
//!   it.
//! - **Failures** end a generation, after the frames in front of them. The next
//!   seek clears them and tries again, unless the file could not be opened.
//! - **The file** is compared with what was opened at every seek, at the end and once a
//!   second. One that was replaced, edited or removed is a failure, although the system
//!   might still read the old contents.
//! - **Closing** is dropping the player. It never waits. The decoding thread ends
//!   after the read or the frame it is in and releases everything. Its last act is to
//!   have glibc return that to the system, which would keep more than 100 MiB otherwise.
//!
//! # Memory
//!
//! [`working_bytes`] estimates it: 250 MiB for a film of 1920 x 1080, 640 MiB for one of
//! 4K and 1.6 GiB for the largest frames. 47 MiB of that are the [`SURFACES`] of 1920 x
//! 1080, and most of the rest is what the threads of the decoder work on. `reader.rs` says
//! why it does not depend on the length.
//!
//! # Known limits
//!
//! - A read from a disk that does not answer cannot be interrupted, so the thread of a
//!   closed player stays until it does.
//! - Of a film with several edits, the first frame after each cut is shown a little early
//!   if it does not begin with the cut.
//! - Times are taken as they are. If damage puts some frames far ahead, the picture stands
//!   still from there until the clock gets to them, and the good frames behind them
//!   are left out. A seek past the damage plays on. The player of macOS has the same rule.
//! - With FFmpeg 6.1, a seek to the end of an H.264 film can show a frame up to 16 too
//!   early. That FFmpeg keeps back the last ones if they are few and follow a keyframe
//!   that is no IDR picture. 9.1 does not, and playing up to there shows them all.
//! - HDR is [`MediaError::Unsupported`], as for posters.

use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use visual_manager_core::{cache, geometry::Turn};

use crate::{
    MediaError, Probe,
    memory::{Kept, Trim},
    poster::fit,
    reader::{Reader, Stop, kept_frames, threads_for},
};

/// Frames ready to show: 67 ms at 60 frames per second hides a slow frame.
pub const QUEUE: usize = 4;
/// Surfaces in use at once: the queue, the one that is shown and the one being made.
pub const SURFACES: usize = QUEUE + 2;
/// A frame is due so much before its time, half a refresh of a display with 60 Hz. The
/// clock starts with a frame, so the times of a video with 60 frames per second would be
/// exactly at the refreshes, and the smallest jitter would show none and then drop one.
pub const EARLY: Duration = Duration::from_millis(8);
/// Threads that decode, at most. Each works on a frame of its own.
const THREADS: i32 = 8;
/// Behind by more than this, the clock is set back instead of dropping frames
/// until the decoder has caught up.
const STALL: Duration = Duration::from_millis(500);
/// Frames that fail in a row before a generation ends.
const MAX_FAILURES: u32 = 60;
/// How often the file is looked at while it plays.
const LOOK: Duration = Duration::from_secs(1);
const CLOSED: u64 = u64::MAX;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Longest side of a surface in pixels. Never enlarged.
    pub max_pixel: u32,
    /// Clockwise quarter turns, 0 to 3, on top of the rotation that the file asks for.
    pub turn: u8,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_pixel: u32::MAX,
            turn: 0,
        }
    }
}

/// A frame to show.
#[derive(Clone)]
pub struct Picture<S> {
    pub time: Duration,
    pub generation: u64,
    pub surface: S,
    size: (u32, u32),
    /// [`Options::max_pixel`] when it was made.
    max_pixel: u32,
}

impl<S> Picture<S> {
    /// Width and height of the surface in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Frames that came out of the decoder, and those of them on the way to a target
    /// that nobody was to see.
    pub decoded: u64,
    pub skipped: u64,
    pub shown: u64,
    /// Queued but passed over, because a later one was due as well.
    pub dropped: u64,
    /// Finished after a seek had made them useless.
    pub stale: u64,
    /// Came out later than a frame with a higher time.
    pub unordered: u64,
    pub failed: u64,
    /// Times the clock was set back.
    pub stalls: u64,
    /// Time spent converting on the decoding thread, in total and at most.
    pub converting: Duration,
    pub longest_conversion: Duration,
    pub read_bytes: u64,
}

/// What the decoding thread reads from. Tests have one without a file.
pub(crate) trait Source {
    type Frame;

    fn probe(&self) -> Probe;

    /// Whether the path still leads to the file that was opened, unchanged.
    fn look(&self) -> Result<(), MediaError>;

    /// Goes to a keyframe from which the frame at this time can be decoded. Returns the
    /// time, or the nearest one that the film has.
    fn seek(&mut self, target_ns: i64) -> Result<i64, MediaError>;

    /// The next frame and its time, in the order in which they are shown, or `None` at the
    /// end. After [`MediaError::Corrupt`], the frames behind the damage may still come.
    fn next(&mut self) -> Result<Option<(i64, Self::Frame)>, MediaError>;

    fn picture(
        &mut self,
        frame: &Self::Frame,
        max_pixel: u32,
        turn: Turn,
    ) -> Result<cache::Picture, MediaError>;

    fn read_bytes(&self) -> u64;

    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct State<S> {
    generation: u64,
    target_ns: i64,
    queue: VecDeque<Picture<S>>,
    /// Nothing follows the queue in this generation.
    ended: bool,
    probe: Option<Probe>,
    failure: Option<MediaError>,
    stats: Stats,
}

struct Shared<S> {
    state: Mutex<State<S>>,
    wake: Condvar,
    /// The decoding thread should give up what it does. Raised and lowered while the state
    /// is locked. Opening goes on when only another place is wanted.
    stop: Stop,
    /// [`Options::max_pixel`] and [`Options::turn`], which can change.
    max_pixel: AtomicU32,
    turn: AtomicU8,
}

impl<S> Shared<S> {
    fn lock(&self) -> MutexGuard<'_, State<S>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State<S>>) -> MutexGuard<'a, State<S>> {
        self.wake
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clock {
    Paused(Duration),
    /// Playing, but nothing of this generation was shown yet.
    Waiting(Duration),
    Running {
        from: Duration,
        since: Instant,
    },
}

/// Belongs to the thread that presents. No method waits for a disk or a decoder.
pub struct Player<S> {
    shared: Arc<Shared<S>>,
    thread: Option<JoinHandle<()>>,
    clock: Clock,
    shown: Option<Picture<S>>,
    _kept: Kept,
}

impl<S: Send + 'static> Player<S> {
    /// Returns at once, paused at the first frame. Errors show up in
    /// [`failure`](Self::failure).
    ///
    /// `make` gets the width, the height and tight rows of blue, green, red and an alpha of
    /// 255, in sRGB and upright. It runs on the decoding thread.
    pub fn open(path: PathBuf, options: Options, make: fn(u32, u32, Vec<u8>) -> S) -> Self {
        Self::with(options, make, move |stop| {
            Reader::open(&path, threads(), stop)
        })
    }

    fn with<R: Source>(
        options: Options,
        make: fn(u32, u32, Vec<u8>) -> S,
        open: impl FnOnce(Stop) -> Result<R, MediaError> + Send + 'static,
    ) -> Self {
        let kept = Kept::new();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 0,
                target_ns: 0,
                queue: VecDeque::new(),
                ended: false,
                probe: None,
                failure: None,
                stats: Stats::default(),
            }),
            wake: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            max_pixel: AtomicU32::new(options.max_pixel),
            turn: AtomicU8::new(options.turn),
        });
        let worker = shared.clone();
        let thread = thread::Builder::new()
            .name("video decoder".into())
            .spawn(move || {
                let trim = Trim;
                run(&worker, make, open);
                drop((worker, trim));
            });
        if let Err(error) = &thread {
            shared.lock().failure = Some(MediaError::Unavailable(error.kind()));
        }
        Self {
            shared,
            thread: thread.ok(),
            clock: Clock::Paused(Duration::ZERO),
            shown: None,
            _kept: kept,
        }
    }
}

impl<S> Player<S> {
    pub fn play(&mut self, now: Instant) {
        if let Clock::Paused(from) = self.clock {
            self.clock = match self.is_waiting() {
                true => Clock::Waiting(from),
                false => Clock::Running { from, since: now },
            };
        }
    }

    pub fn pause(&mut self, now: Instant) {
        self.clock = Clock::Paused(self.place(now));
        self.sharpen(now);
    }

    /// Decodes a still frame again if it was queued before the size changed.
    fn sharpen(&mut self, now: Instant) {
        let max_pixel = self.shared.max_pixel.load(Ordering::Relaxed);
        let is_old = (self.shown.as_ref()).is_some_and(|shown| shown.max_pixel != max_pixel);
        if is_old && !self.is_playing() && !self.is_waiting() {
            self.seek(self.position(now));
        }
    }

    /// The time from which the frame on screen can be decoded again. It may have been
    /// shown [`EARLY`], and the time to show still belongs to the one before it.
    fn place(&self, now: Instant) -> Duration {
        let shown = self.shown.as_ref().filter(|_| !self.is_waiting());
        let position = self.position(now);
        shown.map_or(position, |shown| position.max(shown.time))
    }

    pub fn is_playing(&self) -> bool {
        !matches!(self.clock, Clock::Paused(_))
    }

    /// The time to show, which is that of the target while a seek is running.
    pub fn position(&self, now: Instant) -> Duration {
        match self.clock {
            Clock::Paused(at) | Clock::Waiting(at) => at,
            Clock::Running { from, since } => from + now.saturating_duration_since(since),
        }
    }

    /// Continues at another time, playing or paused as before. The previous frame
    /// stays until the new one is there. Only the last of several seeks matters.
    pub fn seek(&mut self, to: Duration) {
        let mut state = self.shared.lock();
        state.generation += 1;
        state.target_ns = i64::try_from(to.as_nanos()).unwrap_or(i64::MAX);
        let queue = std::mem::take(&mut state.queue);
        // Without a probe, opening failed, and nothing will change that, or it is still
        // going on.
        if state.failure.is_none() || state.probe.is_some() {
            state.failure = None;
            state.ended = false;
        }
        if state.probe.is_some() {
            self.shared.stop.store(true, Ordering::Relaxed);
        }
        drop(state);
        self.shared.wake.notify_one();
        drop(queue);
        self.clock = match self.is_playing() {
            true => Clock::Waiting(to),
            false => Clock::Paused(to),
        };
    }

    /// Makes surfaces of another size or turn from now on, without opening the file
    /// again. Queued ones keep their size, so for a moment there are both. A player
    /// that is paused, or pauses at one of those, decodes its frame once more, which
    /// counts as a seek. So does another turn, because the queued frames would lie on
    /// their side.
    pub fn reshape(&mut self, max_pixel: u32, turn: u8, now: Instant) {
        let size = self.shared.max_pixel.swap(max_pixel, Ordering::Relaxed) != max_pixel;
        let turned = self.shared.turn.swap(turn, Ordering::Relaxed) != turn;
        if turned || size && !self.is_playing() {
            self.seek(self.place(now));
        }
    }

    /// How often it has been sent to another place since it was opened.
    pub fn generation(&self) -> u64 {
        self.shared.lock().generation
    }

    /// Whether the frame that is shown is not from the last seek yet.
    pub fn is_waiting(&self) -> bool {
        let generation = self.shared.lock().generation;
        self.shown
            .as_ref()
            .is_none_or(|shown| shown.generation != generation)
    }

    /// Moves on to the frame that is due at `now` and returns it if it is new.
    pub fn advance(&mut self, now: Instant) -> Option<&Picture<S>> {
        let waiting = self.is_waiting();
        let position = self.position(now);
        let mut passed = Vec::new();
        let mut state = self.shared.lock();
        let next = if waiting {
            state.queue.pop_front()
        } else if self.is_playing() {
            let mut next = None;
            while state
                .queue
                .front()
                .is_some_and(|picture| picture.time <= position + EARLY)
            {
                passed.extend(next.take());
                next = state.queue.pop_front();
            }
            state.stats.dropped += passed.len() as u64;
            next
        } else {
            None
        }?;
        state.stats.shown += 1;
        // A video can start later than the target, and then the clock does, too.
        if let Clock::Waiting(target) = self.clock {
            self.clock = Clock::Running {
                from: target.max(next.time),
                since: now,
            };
        } else if let Clock::Paused(target) = self.clock {
            self.clock = Clock::Paused(target.max(next.time));
        } else if self.is_playing() && position.saturating_sub(next.time) > STALL {
            state.stats.stalls += 1;
            self.clock = Clock::Running {
                from: next.time,
                since: now,
            };
        }
        drop(state);
        self.shared.wake.notify_one();
        // Replacing the frame releases the one before outside the lock.
        self.shown = Some(next);
        self.sharpen(now);
        self.shown.as_ref()
    }

    pub fn shown(&self) -> Option<&Picture<S>> {
        self.shown.as_ref()
    }

    /// The last frame was shown.
    pub fn has_ended(&self) -> bool {
        self.is_fully_decoded() && self.queued() == 0
    }

    /// Nothing follows the frames that are queued.
    pub fn is_fully_decoded(&self) -> bool {
        self.shared.lock().ended
    }

    /// Frames ready to show.
    pub fn queued(&self) -> usize {
        self.shared.lock().queue.len()
    }

    pub fn probe(&self) -> Option<Probe> {
        self.shared.lock().probe
    }

    /// Why nothing more is shown until the next seek, or at all if the file could
    /// not be opened. Frames from before the failure may still be queued.
    pub fn failure(&self) -> Option<MediaError> {
        self.shared.lock().failure
    }

    pub fn stats(&self) -> Stats {
        self.shared.lock().stats
    }

    /// The same as dropping it, for tests that check when the thread has ended.
    pub fn close(mut self) -> Option<JoinHandle<()>> {
        self.thread.take()
    }
}

impl<S> Drop for Player<S> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.generation = CLOSED;
        let queue = std::mem::take(&mut state.queue);
        self.shared.stop.store(true, Ordering::Relaxed);
        drop(state);
        self.shared.wake.notify_one();
        drop(queue);
    }
}

fn threads() -> i32 {
    let count = thread::available_parallelism().map_or(1, |count| count.get());
    i32::try_from(count).map_or(THREADS, |count| count.min(THREADS))
}

/// Estimates the most memory that a player uses at once.
pub fn working_bytes(probe: &Probe, max_pixel: u32) -> u64 {
    let (width, height) = fit(probe.width, probe.height, max_pixel);
    let surface = 4 * u64::from(width) * u64::from(height);
    // The scaled frame, and the same before it is turned.
    let surfaces = SURFACES as u64 + 2;
    let frames = kept_frames(probe, threads_for(probe, threads()));
    // The index, the packets that the threads decode, and what the libraries take.
    const OVERHEAD: u64 = 48 << 20;
    OVERHEAD + frames * probe.frame_bytes + surfaces * surface
}

fn run<S, R: Source>(
    shared: &Shared<S>,
    make: fn(u32, u32, Vec<u8>) -> S,
    open: impl FnOnce(Stop) -> Result<R, MediaError>,
) {
    // A panic would otherwise leave the presenter waiting for ever.
    let work = AssertUnwindSafe(|| decode(shared, make, open(shared.stop.clone())?));
    let result = catch_unwind(work).unwrap_or(Err(MediaError::Corrupt));
    if let Err(error) = result
        && error != MediaError::Cancelled
    {
        let mut state = shared.lock();
        state.failure = Some(error);
        state.ended = true;
        // Nobody is left who could go anywhere, so a seek must not clear the failure.
        state.probe = None;
    }
}

fn decode<S, R: Source>(
    shared: &Shared<S>,
    make: fn(u32, u32, Vec<u8>) -> S,
    source: R,
) -> Result<(), MediaError> {
    let mut run = Run {
        shared,
        make,
        looked: source.now(),
        source,
        generation: 0,
        target_ns: 0,
    };
    let mut state = shared.lock();
    state.probe = Some(run.source.probe());
    loop {
        if state.generation == CLOSED {
            return Ok(());
        }
        (run.generation, run.target_ns) = (state.generation, state.target_ns);
        shared.stop.store(false, Ordering::Relaxed);
        drop(state);
        let mut result = run.generation();
        // A file that is being replaced looks damaged, or as if it ended early.
        if result != Err(MediaError::Cancelled)
            && let Err(changed) = run.look()
        {
            result = Err(changed);
        }
        state = shared.lock();
        if state.generation == run.generation && result != Err(MediaError::Cancelled) {
            state.failure = result.err();
            state.ended = true;
        }
        // Wait for a seek or the end.
        while state.generation == run.generation {
            state = shared.wait(state);
        }
    }
}

/// The decoding thread at work on one generation after the other.
struct Run<'a, S, R> {
    shared: &'a Shared<S>,
    make: fn(u32, u32, Vec<u8>) -> S,
    source: R,
    /// When the file was last looked at.
    looked: Instant,
    generation: u64,
    target_ns: i64,
}

impl<S, R: Source> Run<'_, S, R> {
    fn look(&mut self) -> Result<(), MediaError> {
        self.looked = self.source.now();
        self.source.look()
    }

    fn proceed(&self) -> Result<(), MediaError> {
        match self.shared.stop.load(Ordering::Relaxed) {
            true => Err(MediaError::Cancelled),
            false => Ok(()),
        }
    }

    /// Queues the frames from the target to the end, or until it is outdated.
    fn generation(&mut self) -> Result<(), MediaError> {
        self.look()?;
        self.target_ns = self.source.seek(self.target_ns)?;
        // The last frame before the target, which is shown if the next one is
        // after it.
        let mut before = None;
        let (mut last, mut failures, mut queued) = (None, 0, false);
        let result = loop {
            self.proceed()?;
            if self.source.now().saturating_duration_since(self.looked) >= LOOK {
                self.look()?;
            }
            let next = self.source.next();
            let mut state = self.shared.lock();
            state.stats.read_bytes = self.source.read_bytes();
            let (time_ns, frame) = match next {
                Ok(Some(next)) => next,
                Ok(None) => break Ok(()),
                Err(MediaError::Corrupt) => {
                    state.stats.failed += 1;
                    failures += 1;
                    if failures > MAX_FAILURES {
                        break Err(MediaError::Corrupt);
                    }
                    continue;
                }
                Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
                // What was read so far is still good.
                Err(error) => break Err(error),
            };
            failures = 0;
            state.stats.decoded += 1;
            if last.is_some_and(|last| time_ns <= last) {
                state.stats.unordered += 1;
                continue;
            }
            last = Some(time_ns);
            if time_ns < self.target_ns {
                state.stats.skipped += u64::from(before.is_some());
                drop(state);
                before = Some((time_ns, frame));
                continue;
            }
            drop(state);
            if let Some(before) = before.take()
                && time_ns > self.target_ns
            {
                self.show(before)?;
            }
            self.show((time_ns, frame))?;
            queued = true;
        };
        // Nothing follows, so the frame before the target stays.
        if let Some(last) = before {
            self.show(last)?;
            queued = true;
        }
        match queued {
            true => result,
            false => result.and(Err(MediaError::Corrupt)),
        }
    }

    /// Prepares a frame and queues it, as soon as there is room.
    fn show(&mut self, (time_ns, frame): (i64, R::Frame)) -> Result<(), MediaError> {
        let shared = self.shared;
        let mut state = shared.lock();
        while state.generation == self.generation && state.queue.len() >= QUEUE {
            state = shared.wait(state);
        }
        drop(state);
        let max_pixel = shared.max_pixel.load(Ordering::Relaxed);
        let turn = Turn::ALL[usize::from(shared.turn.load(Ordering::Relaxed) % 4)];
        let start = Instant::now();
        let made = self.proceed().and_then(|()| {
            let picture = self.source.picture(&frame, max_pixel, turn)?;
            let size = (picture.width, picture.height);
            Ok(Picture {
                // The first one can start before the video does.
                time: Duration::from_nanos(time_ns.max(0) as u64),
                generation: self.generation,
                surface: (self.make)(size.0, size.1, picture.bgra),
                size,
                max_pixel,
            })
        });
        let took = start.elapsed();
        let mut state = shared.lock();
        match made {
            Ok(picture) if state.generation == self.generation => {
                let stats = &mut state.stats;
                stats.converting += took;
                stats.longest_conversion = stats.longest_conversion.max(took);
                state.queue.push_back(picture);
                Ok(())
            }
            Ok(_) | Err(MediaError::Cancelled) => {
                state.stats.stale += 1;
                Err(MediaError::Cancelled)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ops::Range,
        sync::{atomic::AtomicU64, mpsc},
    };

    use super::*;
    use crate::{Codec, Color, Fingerprint, Matrix, Orientation, Primaries, Transfer};

    const MS: Duration = Duration::from_millis(1);

    fn probe() -> Probe {
        Probe {
            width: 2,
            height: 1,
            coded_width: 2,
            coded_height: 1,
            frame_bytes: 8,
            references: None,
            orientation: Orientation::default(),
            codec: Codec::H264,
            color: Color {
                primaries: Primaries::Bt709,
                transfer: Transfer::Bt709,
                matrix: Matrix::Bt709,
                full_range: false,
            },
            duration: None,
            frame_rate: None,
            fingerprint: Fingerprint {
                volume: 0,
                file: 0,
                size: 0,
                modified_ns: 0,
                changed_ns: 0,
            },
        }
    }

    #[test]
    fn large_films_are_decoded_by_several_threads() {
        // Ten bits each.
        for (width, height, least) in [(3840, 2160, 8), (6144, 3456, 4), (7680, 4320, 2)] {
            for codec in [Codec::Hevc, Codec::Av1] {
                let probe = Probe {
                    coded_width: width,
                    coded_height: height,
                    frame_bytes: u64::from(width) * u64::from(height) * 3,
                    codec,
                    ..probe()
                };
                assert!(threads_for(&probe, 16) >= least, "{codec:?} {width}");
            }
        }
    }

    /// A film whose keyframe is the first frame. Its frames are their own numbers.
    struct Fake {
        times: Vec<i64>,
        next: usize,
        /// Taken by every frame, if there is one.
        permits: Option<mpsc::Receiver<()>>,
        entered: Arc<AtomicU64>,
        is_changed: Arc<AtomicBool>,
        /// Frames that panic.
        broken: Range<usize>,
        start: Instant,
        /// Milliseconds since the start.
        clock: Arc<AtomicU64>,
        stop: Stop,
    }

    impl Fake {
        fn new(times: Vec<i64>) -> Self {
            Self {
                times,
                next: 0,
                permits: None,
                entered: Arc::default(),
                is_changed: Arc::default(),
                broken: 0..0,
                start: Instant::now(),
                clock: Arc::default(),
                stop: Arc::default(),
            }
        }

        /// Frames at 60 per second.
        fn sixty(count: i64) -> Self {
            Self::new((0..count).map(|n| n * 1_000_000_000 / 60).collect())
        }

        fn open(mut self) -> Player<usize> {
            let number = |_, _, bgra: Vec<u8>| usize::from_le_bytes(*bgra.first_chunk().unwrap());
            Player::with(Options::default(), number, move |stop| {
                self.stop = stop;
                Ok(self)
            })
        }
    }

    impl Source for Fake {
        type Frame = usize;

        fn probe(&self) -> Probe {
            probe()
        }

        fn look(&self) -> Result<(), MediaError> {
            match self.is_changed.load(Ordering::Relaxed) {
                true => Err(MediaError::ChangedWhileReading),
                false => Ok(()),
            }
        }

        fn seek(&mut self, target_ns: i64) -> Result<i64, MediaError> {
            self.next = 0;
            Ok(target_ns)
        }

        fn next(&mut self) -> Result<Option<(i64, usize)>, MediaError> {
            self.entered.fetch_add(1, Ordering::Relaxed);
            while let Some(permits) = &self.permits {
                match permits.recv_timeout(MS) {
                    Ok(()) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => self.permits = None,
                    // As FFmpeg asks between two reads.
                    Err(_) if self.stop.load(Ordering::Relaxed) => {
                        return Err(MediaError::Cancelled);
                    }
                    Err(_) => {}
                }
            }
            let number = self.next;
            assert!(!self.broken.contains(&number), "part of the test");
            self.next += 1;
            Ok(self.times.get(number).map(|time| (*time, number)))
        }

        fn picture(
            &mut self,
            frame: &usize,
            _: u32,
            _: Turn,
        ) -> Result<cache::Picture, MediaError> {
            Ok(cache::Picture {
                width: 2,
                height: 1,
                bgra: frame.to_le_bytes().to_vec(),
            })
        }

        fn read_bytes(&self) -> u64 {
            0
        }

        fn now(&self) -> Instant {
            self.start + Duration::from_millis(self.clock.load(Ordering::Relaxed))
        }
    }

    /// Waits for the decoding thread, which works in real time.
    fn wait(what: &str, mut until: impl FnMut() -> bool) {
        let start = Instant::now();
        while !until() {
            assert!(start.elapsed() < 20_000 * MS, "waited too long: {what}");
            thread::sleep(MS / 4);
        }
    }

    fn settle(player: &Player<usize>) {
        wait("a full queue", || {
            player.queued() == QUEUE || player.is_fully_decoded()
        });
    }

    fn first(player: &mut Player<usize>, now: Instant) -> usize {
        let mut number = None;
        wait("a frame", || {
            number = player.advance(now).map(|picture| picture.surface);
            number.is_some()
        });
        number.unwrap()
    }

    fn finish(player: Player<usize>) {
        let thread = player.close().unwrap();
        wait("the thread", || thread.is_finished());
        thread.join().unwrap();
    }

    #[test]
    fn a_tick_a_little_early_or_late_drops_nothing() {
        const TICKS: u32 = 600;
        let mut player = Fake::sixty(i64::from(TICKS)).open();
        let start = Instant::now() + 1_000 * MS;
        player.play(start);
        for tick in 0..TICKS {
            settle(&player);
            // Up to 3 ms to either side, without a pattern.
            let jitter = tick.wrapping_mul(2_654_435_761) >> 16;
            let early = Duration::from_micros(u64::from(jitter % 6_001));
            let now = start + Duration::from_secs(1) * tick / 60 + 3 * MS - early;
            let shown = player.advance(now).map(|picture| picture.surface);
            assert_eq!(shown, Some(tick as usize));
        }
        assert_eq!(player.stats().dropped, 0);
        assert!(player.has_ended());
        finish(player);
    }

    #[test]
    fn a_frame_of_an_older_seek_is_never_shown() {
        let (permit, permits) = mpsc::channel();
        let mut fake = Fake::sixty(100);
        // Such a read cannot be interrupted.
        fake.permits = Some(permits);
        let entered = fake.entered.clone();
        let mut player = Player::with(
            Options::default(),
            |_, _, bgra| usize::from(bgra[0]),
            move |_| Ok(fake),
        );
        wait("the first read", || entered.load(Ordering::Relaxed) == 1);
        player.seek(500 * MS);
        player.seek(1_000 * MS);
        assert!(player.advance(Instant::now()).is_none());
        drop(permit);
        assert_eq!(first(&mut player, Instant::now()), 60);
        let shown = player.shown().unwrap();
        assert_eq!((shown.time, shown.generation), (1_000 * MS, 2));
        assert_eq!(player.stats().stale, 1);
        finish(player);
    }

    #[test]
    fn the_queue_holds_no_more_than_its_limit() {
        let fake = Fake::sixty(100);
        let entered = fake.entered.clone();
        let player = fake.open();
        wait("one more", || {
            entered.load(Ordering::Relaxed) > QUEUE as u64
        });
        thread::sleep(20 * MS);
        assert_eq!(player.queued(), QUEUE);
        assert!(player.stats().decoded <= SURFACES as u64);
        assert!(!player.is_fully_decoded());
        finish(player);
    }

    #[test]
    fn closing_ends_the_thread_while_it_waits_for_room_or_reads() {
        let player = Fake::sixty(100).open();
        settle(&player);
        finish(player);

        let (_permit, permits) = mpsc::channel();
        let mut fake = Fake::sixty(100);
        fake.permits = Some(permits);
        let entered = fake.entered.clone();
        let player = fake.open();
        wait("a read", || entered.load(Ordering::Relaxed) == 1);
        finish(player);

        // At the end, it waits for a seek.
        let player = Fake::sixty(2).open();
        wait("the end", || player.is_fully_decoded());
        finish(player);
    }

    #[test]
    fn a_target_between_two_frames_shows_the_earlier_one() {
        let mut player = Fake::new([0, 40, 100, 140].map(|ms| ms * 1_000_000).into()).open();
        let now = Instant::now();
        for (target, number) in [(99, 1), (100, 2), (101, 2), (39, 0), (0, 0)] {
            player.seek(target * MS);
            assert_eq!(first(&mut player, now), number, "{target}");
            assert_eq!(player.position(now), target * MS);
        }
        finish(player);
    }

    #[test]
    fn a_frame_that_was_shown_early_stays_when_it_is_made_again() {
        let mut player = Fake::sixty(30).open();
        let start = Instant::now();
        player.play(start);
        first(&mut player, start);
        settle(&player);
        // The second one is due in 7 ms.
        let now = start + 10 * MS;
        assert_eq!(first(&mut player, now), 1);
        player.reshape(1, 1, now);
        assert_eq!(first(&mut player, now), 1, "playing");

        settle(&player);
        let now = now + 10 * MS;
        assert_eq!(first(&mut player, now), 2);
        player.pause(now);
        player.reshape(2, 1, now);
        assert_eq!(first(&mut player, now), 2, "paused");
        finish(player);
    }

    #[test]
    fn a_target_beyond_the_end_shows_the_last_frame() {
        let mut player = Fake::sixty(30).open();
        for target in [5_000 * MS, Duration::MAX] {
            player.seek(target);
            assert_eq!(first(&mut player, Instant::now()), 29);
            wait("the end", || player.has_ended());
            assert_eq!(player.failure(), None);
        }
        finish(player);
    }

    #[test]
    fn a_file_replaced_while_playing_fails_as_changed() {
        let fake = Fake::sixty(1_000);
        let (clock, is_changed) = (fake.clock.clone(), fake.is_changed.clone());
        let mut player = fake.open();
        let start = Instant::now();
        player.play(start);
        first(&mut player, start);
        settle(&player);
        is_changed.store(true, Ordering::Relaxed);
        // It is looked at once a second.
        clock.store(900, Ordering::Relaxed);
        player.advance(start + 50 * MS);
        settle(&player);
        assert_eq!(player.failure(), None);
        clock.store(1_000, Ordering::Relaxed);
        let mut now = start + 50 * MS;
        wait("a failure", || {
            now += 5 * MS;
            player.advance(now);
            player.has_ended()
        });
        assert_eq!(player.failure(), Some(MediaError::ChangedWhileReading));
        // The next seek looks again.
        is_changed.store(false, Ordering::Relaxed);
        player.seek(500 * MS);
        assert_eq!(first(&mut player, now), 30);
        assert_eq!(player.failure(), None);
        finish(player);
    }

    #[test]
    fn a_panic_is_a_failure_that_stays() {
        let mut fake = Fake::sixty(10);
        fake.broken = 2..3;
        let mut player = fake.open();
        for _ in 0..2 {
            wait("a failure", || player.is_fully_decoded());
            assert_eq!(player.failure(), Some(MediaError::Corrupt));
            player.seek(Duration::ZERO);
        }
        finish(player);
    }
}

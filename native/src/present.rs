//! Measures what it costs GPUI on Linux to show a video as a new image for every
//! frame, for `--features workloads` builds. No video is read: the pictures are drawn
//! here, and nothing but how they are shown is like playback.
//!
//! `VISUAL_MANAGER_PRESENT=1920x1080@60` names the size of the pictures and how many
//! there are per second. `VISUAL_MANAGER_SECONDS` says for how long each mode is
//! measured, a minute by default and never more than that for `Still`.
//! `VISUAL_MANAGER_PHASES=Play` runs one mode alone. `VISUAL_MANAGER_OBJECTS=100000`
//! puts a workspace behind the picture, zoomed out until everything is visible, which
//! is the slowest view of one that nobody touches.
//!
//! Each mode begins with [`WARM_UP`], and a line of CSV follows each minute:
//!
//! - `work` is the time to draw one frame and to submit it. The first copy of a new
//!   picture is made while drawing and the second one while submitting, which also
//!   waits for the display. So compare it with that of `Still`.
//! - `late` counts frames that came more than one and a half times the usual interval
//!   after the one before, and `stuck` more than three times.
//! - `starved` counts pictures that were not ready in time. This is a fault of the
//!   measurement, not of GPUI.
//! - `main_cpu` is the time that the main thread ran, in percent of one core.
//! - `rss_mib` is the median of the process's own memory. It contains up to
//!   [`QUEUE`] pictures that wait.
//! - `active` is false if another window was in front, where GPUI draws 30 frames per
//!   second at most. Such a line says nothing.
//!
//! `scripts/present-check.py` runs this, adds the memory of the GPU and compares the
//! result with the limits. It also reads the pictures back from a recording of the
//! screen, which is what they are made for. See [`draw`].

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        mpsc::{Receiver, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use gpui::{
    App, Bounds, Context, Corners, Entity, Pixels, Render, RenderImage, TextAlign, TextRun, Window,
    div, fill, point,
    prelude::*,
    profiler::{FrameTimingCollector, set_trace_enabled},
    px, rgb, size,
};
use image::{Frame, RgbaImage};

use crate::{
    browse::footprint_mib,
    loader::Image,
    view::WorkspaceView,
    workload::{Frames, Options, at},
};

const WARM_UP: Duration = Duration::from_secs(5);
/// What one line of the report is about.
const PART: Duration = Duration::from_secs(60);
/// Pictures that wait to be shown, as many as a player would have.
const QUEUE: usize = 4;
/// A picture is shown this much too early rather than one frame of the display too
/// late. Half a frame at 60 Hz, so that the jitter of the timer changes nothing.
const EARLY: Duration = Duration::from_millis(8);
/// Around the picture, where the script looks for its edges. No picture has it.
const BACKGROUND: u32 = 0xff00ff;
const MARGIN: f32 = 20.0;

/// Pictures are laid out in units of a fortieth of their width.
const UNITS: u32 = 40;
const WHITE: [u8; 4] = [255, 255, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];
const YELLOW: [u8; 4] = [0, 255, 255, 255];
const ORANGE: [u8; 4] = [0, 128, 255, 255];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Spec {
    width: u32,
    height: u32,
    rate: u32,
}

impl Spec {
    fn parse(text: &str) -> Option<Self> {
        let (size, rate) = text.split_once('@')?;
        let (width, height) = size.split_once('x')?;
        let spec = Self {
            width: width.parse().ok()?,
            height: height.parse().ok()?,
            rate: rate.parse().ok()?,
        };
        // Everything in the picture has its place in these shapes and sizes.
        let fits = (320..=8192).contains(&spec.width)
            && (spec.width / 2..=spec.width).contains(&spec.height)
            && (1..=240).contains(&spec.rate);
        fits.then_some(spec)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// Draws the same picture again and again, to know what a frame costs without a
    /// new one.
    Still,
    /// Draws a new picture each time.
    Play,
}

impl Mode {
    fn selected() -> Option<VecDeque<Self>> {
        let Ok(names) = std::env::var("VISUAL_MANAGER_PHASES") else {
            return Some([Self::Still, Self::Play].into());
        };
        let find = |name| {
            let mut modes = [Self::Still, Self::Play].into_iter();
            modes.find(|mode| format!("{mode:?}") == name)
        };
        names.split(',').map(find).collect()
    }
}

/// Says when the next picture is due.
struct Pace {
    interval: Duration,
    due: Option<Instant>,
}

impl Pace {
    /// Whether to show another picture in the frame that begins `now`. There is never
    /// more than one per frame, because each of them has to be seen.
    fn is_due(&mut self, now: Instant) -> bool {
        let due = self.due.unwrap_or(now);
        if now + EARLY < due {
            return false;
        }
        let next = due + self.interval;
        // What was missed by more than that is not made up for.
        self.due = Some(if next < now {
            now + self.interval
        } else {
            next
        });
        true
    }
}

/// One line of the report while it is measured.
struct Part {
    began: Instant,
    cpu: Option<Duration>,
    collector: FrameTimingCollector,
    pictures: usize,
    starved: usize,
    active: bool,
    /// Once per second, in MiB.
    memory: Vec<u64>,
}

impl Part {
    fn new(now: Instant) -> Self {
        // Empties the logs that GPUI keeps for the measurement. They would grow by
        // some MiB per minute, which has nothing to do with pictures.
        set_trace_enabled(false);
        set_trace_enabled(true);
        Self {
            began: now,
            cpu: main_thread_time(),
            collector: FrameTimingCollector::new(),
            pictures: 0,
            starved: 0,
            active: true,
            memory: Vec::new(),
        }
    }
}

/// What to measure.
struct Session {
    spec: Spec,
    /// The first one is running.
    modes: VecDeque<Mode>,
    warm_up: Duration,
    length: Duration,
}

struct Present {
    workspace: Entity<WorkspaceView>,
    /// The workspace has objects and is drawn behind the picture.
    is_full: bool,
    session: Session,
    pictures: Receiver<Image>,
    picture: Option<Image>,
    /// When the mode began.
    since: Instant,
    /// How much of the mode has been reported.
    measured: Duration,
    part: Option<Part>,
    pace: Pace,
    print: Box<dyn FnMut(String)>,
}

/// Returns whether this session was asked for.
pub fn start(
    view: &Entity<WorkspaceView>,
    options: &Options,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Ok(text) = std::env::var("VISUAL_MANAGER_PRESENT") else {
        return false;
    };
    match Session::from_env(&text) {
        Some(session) => {
            let print = Box::new(|line| println!("{line}"));
            session.begin(view.clone(), options, print, window, cx);
        }
        None => {
            eprintln!(
                "VISUAL_MANAGER_PRESENT is a size and a rate such as 1920x1080@60, \
                 VISUAL_MANAGER_SECONDS a whole number, and VISUAL_MANAGER_PHASES Still or Play."
            );
            cx.quit();
        }
    }
    true
}

impl Session {
    fn from_env(text: &str) -> Option<Self> {
        let seconds = match std::env::var("VISUAL_MANAGER_SECONDS") {
            Ok(value) => value.parse().ok().filter(|&seconds| seconds > 0)?,
            Err(_) => 60,
        };
        Some(Self {
            spec: Spec::parse(text)?,
            modes: Mode::selected()?,
            warm_up: WARM_UP,
            length: Duration::from_secs(seconds),
        })
    }

    /// Takes the place of the workspace in the window, or puts itself in front of it.
    fn begin(
        self,
        workspace: Entity<WorkspaceView>,
        options: &Options,
        print: Box<dyn FnMut(String)>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let is_full = options.objects > 0;
        if is_full {
            workspace.update(cx, |view, _| {
                view.synthesize(options.objects, options.images)
            });
        }
        // The window gets its first contents only after the app has called this.
        window.on_next_frame(move |window, cx| {
            window.replace_root(cx, |window, cx| {
                let mut present = Present::new(workspace, is_full, self, print);
                present.tick(window, cx);
                present
            });
        });
    }
}

impl Present {
    fn new(
        workspace: Entity<WorkspaceView>,
        is_full: bool,
        session: Session,
        mut print: Box<dyn FnMut(String)>,
    ) -> Self {
        print(
            "mode,part,seconds,active,visible,pictures,starved,frames,draw_p50,draw_p99,draw_max,\
             submit_p50,submit_p99,submit_max,work_p50,work_p99,work_max,\
             interval_p50,interval_p99,interval_max,late,stuck,main_cpu,rss_mib"
                .into(),
        );
        Self {
            workspace,
            is_full,
            pictures: produce(session.spec),
            picture: None,
            since: Instant::now(),
            measured: Duration::ZERO,
            part: None,
            pace: Pace {
                interval: Duration::from_secs(1) / session.spec.rate,
                due: None,
            },
            session,
            print,
        }
    }

    /// Runs before each frame of the display, whether or not anything is drawn in it.
    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let Some(&mode) = self.session.modes.front() else {
            return cx.quit();
        };
        self.measure(mode, now, window, cx);
        if self.pace.is_due(now) && self.turn(mode) {
            if self.is_full {
                // In the app the picture is a part of it, so both are drawn again.
                self.workspace.update(cx, |_, cx| cx.notify());
            }
            cx.notify();
        }
        cx.on_next_frame(window, Self::tick);
    }

    /// Takes the picture for the next frame. Returns whether to draw one.
    fn turn(&mut self, mode: Mode) -> bool {
        if mode == Mode::Still && self.picture.is_some() {
            return true;
        }
        let next = self.pictures.try_recv().ok();
        if let Some(part) = &mut self.part {
            match next {
                Some(_) => part.pictures += 1,
                None => part.starved += 1,
            }
        }
        let is_new = next.is_some();
        self.picture = next.or(self.picture.take());
        is_new
    }

    fn measure(&mut self, mode: Mode, now: Instant, window: &Window, cx: &mut Context<Self>) {
        let length = match mode {
            Mode::Still => self.session.length.min(PART),
            Mode::Play => self.session.length,
        };
        let Some(part) = &mut self.part else {
            if self.is_full {
                self.workspace.update(cx, |view, _| {
                    view.canvas.fit_all(view.workspace.scene_mut());
                });
            }
            if now - self.since >= self.session.warm_up {
                self.part = Some(Part::new(now));
            }
            return;
        };
        let elapsed = now - part.began;
        part.active &= window.is_window_active();
        if elapsed.as_secs() >= part.memory.len() as u64 {
            part.memory.extend(footprint_mib());
        }
        let planned = PART.min(length - self.measured);
        if elapsed < planned {
            return;
        }
        self.report(mode, elapsed, window, cx);
        self.measured += planned;
        if self.measured < length {
            self.part = Some(Part::new(now));
        } else {
            self.part = None;
            self.session.modes.pop_front();
            (self.since, self.measured) = (now, Duration::ZERO);
        }
    }

    fn report(&mut self, mode: Mode, elapsed: Duration, window: &Window, cx: &App) {
        let Some(mut part) = self.part.take() else {
            return;
        };
        let mut frames = Frames::collect(&mut part.collector, window);
        let longer = |times: f64| {
            let limit = self.pace.interval.mul_f64(times);
            frames.intervals.iter().filter(|&&it| it > limit).count()
        };
        let (late, stuck) = (longer(1.5), longer(3.0));
        // What could not be measured stays empty, which is not zero.
        let cpu = main_thread_time().zip(part.cpu);
        let cpu = cpu.map_or(String::new(), |(after, before)| {
            let share = after.saturating_sub(before).as_secs_f64() / elapsed.as_secs_f64();
            format!("{:.1}", share * 100.0)
        });
        part.memory.sort_unstable();
        let memory = part.memory.get(part.memory.len() / 2);
        let visible = match self.is_full {
            true => self.workspace.read(cx).cost.visible,
            false => 0,
        };
        let mut cells = vec![
            format!("{mode:?}"),
            (self.measured.as_secs() / PART.as_secs()).to_string(),
            format!("{:.1}", elapsed.as_secs_f64()),
            part.active.to_string(),
            visible.to_string(),
            part.pictures.to_string(),
            part.starved.to_string(),
            frames.submits.len().to_string(),
        ];
        for samples in [&mut frames.draws, &mut frames.submits, &mut frames.works] {
            cells.extend([50, 99, 100].map(|percent| format!("{:.2}", at(samples, percent))));
        }
        let intervals = &mut frames.intervals;
        cells.extend([50, 99, 100].map(|percent| format!("{:.2}", at(intervals, percent))));
        cells.extend([late.to_string(), stuck.to_string(), cpu]);
        cells.push(memory.map_or(String::new(), u64::to_string));
        (self.print)(cells.join(","));
    }

    fn paint(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let Some(picture) = &self.picture else {
            return;
        };
        let area = place(self.session.spec, bounds, window.scale_factor());
        let shown = window.paint_image(area, area, Corners::default(), picture.clone(), 0, false);
        if let Err(error) = shown {
            // The numbers would be those of an empty window.
            eprintln!("The picture cannot be shown: {error:#}");
            return cx.quit();
        }
        // Something over it, like the controls of a player.
        let unit = area.size.width / UNITS as f32;
        let bar = Bounds::new(
            point(area.left() + unit * 8., area.bottom() - unit * 4.5),
            size(unit * 24., unit * 2.),
        );
        window.paint_quad(fill(bar, gpui::black().opacity(0.5)));
        let text = "A line of text over the picture";
        let run = TextRun {
            len: text.len(),
            font: window.text_style().font(),
            color: gpui::white(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let system = window.text_system().clone();
        let line = system.shape_line(text.into(), unit, &[run], None);
        // Glyphs that cannot be rasterized are skipped; nothing to recover.
        let _ = line.paint(bar.origin, unit * 2., TextAlign::Left, None, window, cx);
    }
}

impl Render for Present {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let present = cx.entity();
        div()
            .size_full()
            .relative()
            .bg(rgb(BACKGROUND))
            .children(self.is_full.then(|| self.workspace.clone()))
            .child(
                gpui::canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        present.update(cx, |present, cx| present.paint(bounds, window, cx));
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}

/// The largest place for a picture, in whole pixels of the display.
fn place(spec: Spec, bounds: Bounds<Pixels>, scale: f32) -> Bounds<Pixels> {
    let (width, height) = (spec.width as f32, spec.height as f32);
    let room = |length: Pixels| (length.as_f32() - 2.0 * MARGIN) * scale;
    let (across, down) = (room(bounds.size.width), room(bounds.size.height));
    let fit = (across / width).min(down / height).min(1.0);
    let whole = |length: f32| px(length.round().max(1.0) / scale);
    let shown = size(whole(width * fit), whole(height * fit));
    let start = |from: Pixels, room: Pixels, length: Pixels| {
        px(((from + (room - length) / 2.0).as_f32() * scale).round() / scale)
    };
    let origin = point(
        start(bounds.origin.x, bounds.size.width, shown.width),
        start(bounds.origin.y, bounds.size.height, shown.height),
    );
    Bounds::new(origin, shown)
}

/// Draws pictures on another thread until nobody takes them any more. Each has a new
/// buffer, because GPUI never gives one back.
fn produce(spec: Spec) -> Receiver<Image> {
    let (sender, receiver) = sync_channel(QUEUE);
    thread::spawn(move || {
        for counter in 0.. {
            let pixels = draw(spec.width, spec.height, counter);
            // Named for RGBA, but GPUI reads the bytes as BGRA.
            let Some(pixels) = RgbaImage::from_raw(spec.width, spec.height, pixels) else {
                break;
            };
            if sender
                .send(Arc::new(RenderImage::new([Frame::new(pixels)])))
                .is_err()
            {
                break;
            }
        }
    });
    receiver
}

/// The gray of a picture. That of the next one is so different that no part of it can
/// be taken for this one.
fn shade(counter: u32) -> u8 {
    40 + (counter.wrapping_mul(37) % 128) as u8
}

/// A picture that can be recognized on the screen, in BGRA.
///
/// - A square of four units in each corner: red, green, blue and yellow, by rows.
/// - Between them, along the top and again along the bottom, the 32 bits of the
///   counter from the highest one. White is 1. Each is a unit wide and two high.
/// - An orange circle in the middle, half as high as the picture.
/// - [`shade`] everywhere else.
fn draw(width: u32, height: u32, counter: u32) -> Vec<u8> {
    let unit = |count: u32| count * width / UNITS;
    let gray = shade(counter);
    let empty = [gray, gray, gray, 255].repeat(width as usize);
    let mut pixels = Vec::with_capacity(empty.len() * height as usize);
    let (center, middle) = (f64::from(width) / 2.0, f64::from(height) / 2.0);
    let radius = f64::from(height) / 4.0;
    for y in 0..height {
        let start = pixels.len();
        pixels.extend_from_slice(&empty);
        let row = &mut pixels[start..];
        let mut span = |from: u32, to: u32, color: [u8; 4]| {
            let bytes = &mut row[from as usize * 4..to as usize * 4];
            bytes.as_chunks_mut().0.fill(color);
        };
        let from_edge = y.min(height - 1 - y);
        if from_edge < unit(4) {
            let (left, right) = match y < height / 2 {
                true => (RED, GREEN),
                false => (BLUE, YELLOW),
            };
            span(0, unit(4), left);
            span(unit(36), width, right);
        }
        if from_edge < unit(2) {
            for bit in 0..32 {
                let is_set = counter >> (31 - bit) & 1 == 1;
                span(
                    unit(4 + bit),
                    unit(5 + bit),
                    if is_set { WHITE } else { BLACK },
                );
            }
        }
        let away = f64::from(y) + 0.5 - middle;
        if away.abs() < radius {
            let half = (radius * radius - away * away).sqrt();
            span(
                (center - half).round() as u32,
                (center + half).round() as u32,
                ORANGE,
            );
        }
    }
    pixels
}

/// For how long the main thread has run on a processor.
fn main_thread_time() -> Option<Duration> {
    let path = format!("/proc/self/task/{}/schedstat", std::process::id());
    let text = std::fs::read_to_string(path).ok()?;
    let nanoseconds = text.split(' ').next()?.parse().ok()?;
    Some(Duration::from_nanos(nanoseconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::tests::open_view;
    use gpui::{TestAppContext, VisualTestContext};
    use std::{
        cell::RefCell,
        io::Write,
        process::{Command, Stdio},
        rc::Rc,
    };

    const SMALL: Spec = Spec {
        width: 960,
        height: 540,
        rate: 60,
    };

    #[test]
    fn a_size_and_a_rate_are_read_and_nothing_else() {
        let full = Spec {
            width: 1920,
            height: 1080,
            rate: 30,
        };
        assert_eq!(Spec::parse("1920x1080@30"), Some(full));
        for text in [
            "",
            "1920x1080",
            "1920@60",
            "x@",
            "1920x1080@0",
            "1920x-1080@60",
            "0x0@60",
            "1080x1920@60",
            "99999x99999@60",
        ] {
            assert_eq!(Spec::parse(text), None, "{text}");
        }
    }

    /// How many pictures are due in 600 frames of a display at 60 Hz whose timer comes
    /// up to 3 ms too early or too late.
    fn due_in_ten_seconds(rate: u32) -> usize {
        let started = Instant::now();
        let mut pace = Pace {
            interval: Duration::from_secs(1) / rate,
            due: None,
        };
        let frames = (0..600_u64).filter(|frame| {
            // The first one is the latest, so that all others are early.
            let jitter = 5999 - frame * 7919 % 6000;
            let time = frame * 16_667 + jitter;
            pace.is_due(started + Duration::from_micros(time))
        });
        frames.count()
    }

    #[test]
    fn jitter_neither_drops_nor_repeats_a_picture() {
        assert_eq!(due_in_ten_seconds(60), 600);
        assert_eq!(due_in_ten_seconds(30), 300);
    }

    #[test]
    fn a_long_interruption_is_not_made_up_for() {
        let started = Instant::now();
        let mut pace = Pace {
            interval: Duration::from_millis(33),
            due: None,
        };
        let mut is_due = |millis| pace.is_due(started + Duration::from_millis(millis));
        assert!(is_due(0));
        assert!(is_due(1000));
        assert!(!is_due(1016));
        assert!(is_due(1032));
        assert!(!is_due(1048));
    }

    #[test]
    fn a_picture_lies_in_the_middle_on_whole_pixels() {
        let spec = Spec::parse("1920x1080@60").unwrap();
        let window = Bounds::new(point(px(0.), px(0.)), size(px(1200.), px(800.)));
        let area = place(spec, window, 1.0);
        assert_eq!(area.origin, point(px(20.), px(74.)));
        assert_eq!(area.size, size(px(1160.), px(653.)));
        // Never larger than it is.
        let window = Bounds::new(point(px(0.), px(0.)), size(px(4000.), px(3000.)));
        assert_eq!(place(spec, window, 1.0).size, size(px(1920.), px(1080.)));
        let area = place(spec, window, 2.0);
        assert_eq!(area.size, size(px(960.), px(540.)));
    }

    /// What a grab of a window with this picture has: RGB, the background around it,
    /// and something over it.
    fn screen(picture: &[u8]) -> Vec<u8> {
        let (left, top) = (20, 50);
        let unit = SMALL.width / UNITS;
        let bottom = SMALL.height;
        let mut grab = Vec::new();
        for y in 0..640_u32 {
            for x in 0..1000_u32 {
                let (x, y) = (x.wrapping_sub(left), y.wrapping_sub(top));
                if x >= SMALL.width || y >= SMALL.height {
                    grab.extend([255, 0, 255]);
                    continue;
                }
                let start = (y * SMALL.width + x) as usize * 4;
                let mut color = [picture[start + 2], picture[start + 1], picture[start]];
                let bar = bottom - unit * 9 / 2..bottom - unit * 5 / 2;
                if bar.contains(&y) && (unit * 8..unit * 32).contains(&x) {
                    let is_text = x < unit * 20 && x % 7 < 2;
                    color = color.map(|channel| if is_text { 255 } else { channel / 2 });
                }
                grab.extend(color);
            }
        }
        grab
    }

    /// Lets the script read these grabs. Returns whether it accepts them, and why.
    fn check(grabs: &[Vec<u8>]) -> (bool, String) {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/present-check.py");
        let mut script = Command::new("python3")
            .args([script, "recording", "--picture", "960x540"])
            .args(["--raw", "1000x640", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("Python 3");
        let mut input = script.stdin.take().unwrap();
        for grab in grabs {
            input.write_all(grab).unwrap();
        }
        drop(input);
        let output = script.wait_with_output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (output.status.success(), text)
    }

    #[test]
    fn the_script_finds_every_picture_whole_and_in_order() {
        let counters = [0xABCD_1234, 0xABCD_1234, 0xABCD_1235, 0xABCD_1236];
        let grabs = counters.map(|counter| screen(&draw(960, 540, counter)));
        let (is_good, text) = check(&grabs);
        assert!(is_good, "{text}");
        assert!(
            text.contains("pictures 3, from 2882343476 to 2882343478"),
            "{text}"
        );
    }

    #[test]
    fn the_script_refuses_a_grab_made_of_two_pictures() {
        let [first, second, third] = [6, 7, 8].map(|counter| draw(960, 540, counter));
        // The rows in the middle are too late, those at the edges are not.
        let row = 960 * 4;
        let mut mixed = second.clone();
        mixed[200 * row..240 * row].copy_from_slice(&first[200 * row..240 * row]);
        let (is_good, text) = check(&[&first, &mixed, &second, &third].map(|it| screen(it)));
        assert!(!is_good);
        assert!(
            text.contains("WRONG mixed: 1 grabs, the first is 1"),
            "{text}"
        );
        assert_eq!(text.matches("WRONG").count(), 1, "{text}");
    }

    type Lines = Rc<RefCell<Vec<String>>>;

    /// Begins a session in a window, as the app does. Nothing ticks by itself.
    fn present(
        objects: usize,
        cx: &mut TestAppContext,
    ) -> (Entity<Present>, Lines, &mut VisualTestContext) {
        let (workspace, cx) = open_view(None, cx);
        let lines = Lines::default();
        let print = Box::new({
            let lines = lines.clone();
            move |line| lines.borrow_mut().push(line)
        });
        let session = Session {
            spec: SMALL,
            modes: [Mode::Still, Mode::Play].into(),
            warm_up: Duration::from_millis(20),
            length: Duration::from_millis(100),
        };
        let present = cx.update(|window, cx| {
            window.activate_window();
            let options = Options {
                objects,
                images: 0,
                live: 0,
            };
            session.begin(workspace, &options, print, window, cx);
            window.simulate_next_frame(cx);
            window.root::<Present>().flatten().expect("a new root")
        });
        cx.run_until_parked();
        (present, lines, cx)
    }

    /// The claim that a player does not have to tell GPUI which images are over.
    #[gpui::test]
    fn a_replaced_picture_leaves_the_atlas(cx: &mut TestAppContext) {
        let (present, _, cx) = present(0, cx);
        let mut show = |counter| {
            let pixels = RgbaImage::from_raw(960, 540, draw(960, 540, counter)).unwrap();
            let picture = Arc::new(RenderImage::new([Frame::new(pixels)]));
            // Has the same id, but does not keep the picture.
            let mut name = RenderImage::new([Frame::new(RgbaImage::new(1, 1))]);
            name.id = picture.id;
            present.update(cx, |present, cx| {
                present.picture = Some(picture);
                cx.notify();
            });
            cx.run_until_parked();
            name
        };
        let (first, second) = (show(1), show(2));
        let is_held = |name: &RenderImage, cx: &mut VisualTestContext| {
            cx.update(|window, _| window.has_image_atlas_entry(name))
        };
        assert!(!is_held(&first, cx));
        assert!(is_held(&second, cx));
    }

    #[gpui::test]
    fn both_modes_are_reported_with_a_workspace_behind(cx: &mut TestAppContext) {
        let (present, lines, cx) = present(1000, cx);
        let started = Instant::now();
        while !present.read_with(cx, |present, _| present.session.modes.is_empty()) {
            assert!(started.elapsed().as_secs() < 60, "{:?}", lines.borrow());
            thread::sleep(Duration::from_millis(4));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        let lines = lines.borrow();
        let cells: Vec<Vec<_>> = lines.iter().map(|line| line.split(',').collect()).collect();
        let [names, still, play] = &cells[..] else {
            panic!("{lines:?}");
        };
        let cell = |row: &[&str], name| {
            assert_eq!(row.len(), names.len(), "{row:?}");
            let place = names.iter().position(|it| *it == name).unwrap();
            row[place].to_owned()
        };
        let starved = |row| cell(row, "starved").parse::<u64>().unwrap();
        for (row, mode) in [(still, "Still"), (play, "Play")] {
            assert_eq!(cell(row, "mode"), mode);
            assert_eq!(cell(row, "active"), "true");
            assert_eq!(cell(row, "visible"), "1000");
            assert!(cell(row, "main_cpu").parse::<f64>().is_ok());
            assert!(cell(row, "rss_mib").parse::<u64>().unwrap() > 0);
        }
        // Its only picture can be late for the short warm-up of this test.
        let pictures = |row| cell(row, "pictures").parse::<u64>().unwrap();
        assert!(pictures(still) <= 1, "{still:?}");
        assert!(pictures(play) + starved(play) > 1, "{play:?}");
    }
}

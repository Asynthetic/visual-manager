//! Playback of small synthetic videos with a clock that the test turns. The first tests
//! are those of the macOS crate.
#![cfg(target_os = "linux")]

#[allow(dead_code)]
mod support;

use std::{
    fs,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use support::{Copy, assert_close, at, fixture, poster, quarters};
use visual_manager_video_linux::{
    Fingerprint, MediaError, Pixels, memory,
    player::{self, Options, QUEUE},
    probe,
};

const MS: Duration = Duration::from_millis(1);
const DAY: Duration = Duration::from_secs(86_400);
const RED: [u8; 3] = [198, 35, 35];
const GREEN: [u8; 3] = [35, 169, 73];
const BLUE: [u8; 3] = [35, 72, 198];
const GRAY: [u8; 3] = [139, 139, 139];
const UPRIGHT: [[u8; 3]; 4] = [RED, GREEN, BLUE, GRAY];

type Surface = Arc<Pixels>;
type Player = player::Player<Surface>;
type Picture = player::Picture<Surface>;

fn start(path: &Path, options: Options) -> Player {
    Player::open(path.into(), options, |width, height, bgra| {
        assert_eq!(bgra.len(), width as usize * height as usize * 4);
        // Only so that the helpers for posters can look at it.
        let fingerprint = Fingerprint {
            volume: 0,
            file: 0,
            size: 0,
            modified_ns: 0,
            changed_ns: 0,
        };
        Arc::new(Pixels {
            width,
            height,
            bgra,
            fingerprint,
        })
    })
}

fn open(name: &str) -> Player {
    start(&fixture(name), Options::default())
}

/// Waits for the decoding thread, which works in real time.
fn wait(what: &str, mut until: impl FnMut() -> bool) {
    let start = Instant::now();
    while !until() {
        assert!(start.elapsed() < 20_000 * MS, "waited too long: {what}");
        thread::sleep(MS / 4);
    }
}

/// Waits until everything is there that can be decoded without showing a frame.
fn settle(player: &Player) {
    wait("a full queue", || {
        player.queued() == QUEUE || player.is_fully_decoded()
    });
}

fn first(player: &mut Player, now: Instant) -> Picture {
    let mut picture = None;
    wait("a frame", || {
        picture = player.advance(now).cloned();
        assert!(picture.is_some() || player.failure().is_none() || player.queued() > 0);
        picture.is_some()
    });
    picture.unwrap()
}

/// Plays to the end with a clock that never outruns the decoder, and returns the frames.
fn play_through(player: &mut Player, start: Instant) -> Vec<Picture> {
    player.play(start);
    let mut frames = vec![first(player, start)];
    let mut now = start;
    while !player.has_ended() {
        settle(player);
        now += 8 * MS;
        frames.extend(player.advance(now).cloned());
        assert!(now < start + 200_000 * MS, "nothing moves");
    }
    let times: Vec<_> = frames.iter().map(|frame| frame.time).collect();
    assert!(times.is_sorted_by(|a, b| a < b), "{times:?}");
    let stats = player.stats();
    assert_eq!((stats.dropped, stats.unordered, stats.stalls), (0, 0, 0));
    frames
}

/// The number that a frame carries: eight bars across the upper half, white for a one.
fn number(picture: &Picture) -> u32 {
    let pixels = &picture.surface;
    let light =
        |bit: u32| at(pixels, pixels.width * (2 * bit + 1) / 16, pixels.height / 4)[1] > 128;
    (0..8).map(|bit| u32::from(light(bit)) << bit).sum()
}

fn near(time: Duration, ms: u32) -> bool {
    time.abs_diff(ms * MS) < MS
}

#[test]
fn every_frame_is_shown_once_and_in_order() {
    // The trimmed file has 36 samples, and the first six are only for others.
    for (name, count) in [
        ("h264.mkv", 48),
        ("h264.mp4", 48),
        ("trimmed.mp4", 30),
        ("fragmented.mp4", 48),
        ("listed.mp4", 48),
        ("live.mkv", 48),
        ("av1.mkv", 24),
        ("vp9.mkv", 24),
    ] {
        let mut player = open(name);
        let frames = play_through(&mut player, Instant::now());
        assert_eq!(frames.len(), count, "{name}");
        let stats = player.stats();
        assert_eq!((stats.shown, stats.failed), (count as u64, 0), "{name}");
        assert_eq!(player.failure(), None, "{name}");
    }
}

/// Matroska does not say it either.
#[test]
fn a_stream_that_does_not_say_how_far_it_reorders_shows_every_frame() {
    let mut bytes = fs::read(fixture("h264.mkv")).unwrap();
    // The last flag of its parameters and the numbers behind it, which are optional.
    let said = [0x1E, 0x2C, 0x5B, 0x08, 0xC0];
    let at = bytes.windows(5).position(|five| five == said).unwrap();
    bytes[at..at + 5].copy_from_slice(&[0x08, 0, 0, 0, 0]);
    let copy = Copy::with("silent.mkv", &bytes);
    let mut player = start(&copy.0, Options::default());
    assert_eq!(play_through(&mut player, Instant::now()).len(), 48);
}

#[test]
fn every_counter_is_shown_in_order() {
    for (name, count) in [
        ("count-h264-1080p60.mkv", 120),
        ("count-hevc-1080p60.mov", 120),
        ("count-h264-4k60.mp4", 60),
        ("count-vfr.mp4", 50),
        ("count-vfr.mkv", 50),
    ] {
        let options = Options {
            max_pixel: 160,
            ..Options::default()
        };
        let mut player = start(&fixture(name), options);
        let frames = play_through(&mut player, Instant::now());
        let numbers: Vec<u32> = frames.iter().map(number).collect();
        assert_eq!(numbers, (0..count).collect::<Vec<u32>>(), "{name}");
        if name.starts_with("count-vfr") {
            for (n, frame) in (0..).zip(&frames) {
                let time = (40 * n + 20 * (n % 2)) * MS;
                assert!(frame.time.abs_diff(time) <= MS, "{name} {n}");
            }
        }
    }
}

/// Without the list that says which frames are whole, all of them pass for keyframes, and
/// each try from a wrong one gives nothing but errors.
#[test]
fn a_seek_finds_the_only_keyframe_if_all_frames_pass_for_one() {
    let mut bytes = fs::read(fixture("one-key-av1.mp4")).unwrap();
    let at = bytes.windows(4).position(|name| name == b"stss").unwrap();
    bytes[at..at + 4].copy_from_slice(b"free");
    let copy = Copy::with("one-key.mp4", &bytes);
    let mut player = start(&copy.0, Options::default());
    let now = Instant::now();
    first(&mut player, now);
    for time in [3_900, 2_000, 700, 100] {
        player.seek(time * MS);
        let shown = first(&mut player, now);
        assert!(shown.time <= time * MS, "{:?} for {time} ms", shown.time);
        assert!(
            shown.time + 34 * MS > time * MS,
            "{:?} for {time} ms",
            shown.time
        );
    }
}

/// Also between two keyframes, on them, and to and fro.
#[test]
fn a_seek_leads_to_the_same_frame_as_playing() {
    for name in [
        "count-h264-1080p60.mkv",
        "count-hevc-1080p60.mov",
        "count-vfr.mp4",
        "count-vfr.mkv",
    ] {
        let options = Options {
            max_pixel: 160,
            ..Options::default()
        };
        let mut player = start(&fixture(name), options);
        let now = Instant::now();
        let frames = play_through(&mut player, now);
        player.pause(now);
        for step in 0..frames.len() {
            let place = step * 37 % frames.len();
            let time = frames[place].time;
            for target in [time, time + 5 * MS] {
                player.seek(target);
                let shown = first(&mut player, now);
                let found = (number(&shown), shown.time);
                assert_eq!(found, (place as u32, time), "{name} {target:?}");
            }
        }
    }
}

#[test]
fn a_seek_finds_its_way_in_every_kind_of_file() {
    // Films in parts with and without a list, one without an index, and edits. Then films
    // whose keyframes are not whole pictures. Most parts of the last one do not begin with a
    // keyframe.
    for name in [
        "h264.mp4",
        "fragmented.mp4",
        "listed.mp4",
        "listed-sound.mp4",
        "live.mkv",
        "black-live.mkv",
        "trimmed.mp4",
        "cut-end.mp4",
        "cut-bars.mp4",
        "between-keys.webm",
        "one-key.mp4",
        "refreshed.mp4",
        "refreshed.mkv",
        "two-lists-black.mp4",
    ] {
        let now = Instant::now();
        let mut whole = open(name);
        let frames = play_through(&mut whole, now);
        assert_eq!(whole.failure(), None, "{name}");
        // Once from the start and once from the last place, so that nothing depends on what
        // was read before.
        let mut player = open(name);
        for step in 0..frames.len().min(60) {
            let place = step * 101 % frames.len();
            if step % 5 == 0 {
                player = open(name);
            }
            player.seek(frames[place].time);
            let shown = first(&mut player, now);
            let name = format!("{name} {place} of {}", frames.len());
            assert_eq!(shown.time, frames[place].time, "{name}");
            assert!(shown.surface.bgra == frames[place].surface.bgra, "{name}");
        }
        player.seek(9_000_000 * MS);
        let last = frames.last().unwrap().time;
        assert_eq!(first(&mut player, now).time, last, "{name}");
        wait("the end", || player.has_ended());
        assert_eq!(player.failure(), None, "{name}");
    }
}

#[test]
fn a_late_presenter_gets_the_newest_frame_that_is_due() {
    let mut player = open("h264.mkv");
    let start = Instant::now();
    player.play(start);
    first(&mut player, start);
    settle(&player);
    // Four frames are due by now.
    let picture = player.advance(start + 170 * MS).unwrap();
    assert_eq!(picture.time, 167 * MS);
    assert_eq!(player.stats().dropped, 3);
    assert!(player.advance(start + 171 * MS).is_none());
}

#[test]
fn a_pause_holds_the_frame_and_the_time() {
    let mut player = open("h264.mkv");
    let start = Instant::now();
    assert_eq!(first(&mut player, start).time, Duration::ZERO);
    settle(&player);
    // It opens paused.
    assert!(player.advance(start + 5_000 * MS).is_none());
    player.play(start);
    assert!(player.advance(start + 50 * MS).is_some());
    player.pause(start + 60 * MS);
    assert!(player.advance(start + 900 * MS).is_none());
    assert_eq!(player.position(start + 900 * MS), 60 * MS);
    player.play(start + 1_000 * MS);
    assert!(player.advance(start + 1_010 * MS).is_none());
    let picture = player.advance(start + 1_030 * MS).unwrap();
    assert_eq!(picture.time, 83 * MS);
}

#[test]
fn a_seek_shows_the_frame_of_that_time() {
    for name in ["h264.mkv", "live.mkv", "h264.mp4"] {
        let mut player = open(name);
        let now = Instant::now();
        first(&mut player, now);
        // Between two frames, on one, after the last one, and back at the start.
        for (target, expected) in [(1_270, 1_250), (500, 500), (60_000, 1_958), (0, 0)] {
            player.seek(target * MS);
            assert!(player.is_waiting());
            assert_eq!(player.position(now), target * MS);
            let time = first(&mut player, now).time;
            assert!(near(time, expected), "{name} {target}: {time:?}");
            assert!(!player.is_waiting());
        }
    }
}

#[test]
fn the_clock_starts_with_the_first_frame_after_a_seek() {
    let mut player = open("h264.mkv");
    let start = Instant::now();
    player.play(start);
    first(&mut player, start);
    player.seek(1_000 * MS);
    // The disk takes three seconds.
    let late = start + 3_000 * MS;
    assert_eq!(player.position(late), 1_000 * MS);
    assert_eq!(first(&mut player, late).time, 1_000 * MS);
    settle(&player);
    assert_eq!(player.position(late + 40 * MS), 1_040 * MS);
    assert_eq!(player.stats().dropped, 0);
}

#[test]
fn only_the_last_of_many_seeks_is_shown() {
    for name in ["h264.mkv", "live.mkv", "listed.mp4", "count-h264-4k60.mp4"] {
        let mut player = open(name);
        let now = Instant::now();
        player.play(now);
        for round in 0..200_u32 {
            player.seek(round * 7 % 1_900 * MS);
            if round % 5 == 0 {
                thread::sleep(MS);
                let _ = player.advance(now);
            }
        }
        player.seek(500 * MS);
        let picture = first(&mut player, now);
        assert_eq!(picture.generation, 201, "{name}");
        // The first frame of the third one is at 83 ms.
        let time = picture.time;
        assert!(near(time, 500) || near(time, 458 + 42), "{name}: {time:?}");
    }
}

#[test]
fn a_long_delay_sets_the_clock_back_instead_of_dropping_on() {
    let mut player = open("h264.mkv");
    let start = Instant::now();
    player.play(start);
    first(&mut player, start);
    settle(&player);
    let late = start + 1_500 * MS;
    let time = player.advance(late).unwrap().time;
    assert!(time < 300 * MS);
    assert_eq!(player.position(late), time);
    assert_eq!(player.stats().stalls, 1);
}

#[test]
fn a_frame_looks_like_the_poster() {
    let left = [BLUE, RED, GRAY, GREEN];
    for (name, expected) in [
        ("h264.mkv", UPRIGHT),
        ("h264.mp4", UPRIGHT),
        ("full-range.mp4", UPRIGHT),
        ("hevc10.mkv", UPRIGHT),
        ("rgb-wide.mp4", UPRIGHT),
        ("untagged-wide.mkv", UPRIGHT),
        ("turned-90.mov", left),
        ("mirrored.mov", [GREEN, RED, GRAY, BLUE]),
    ] {
        for side in [4_000, 100, 33] {
            let options = Options {
                max_pixel: side,
                ..Options::default()
            };
            let mut player = start(&fixture(name), options);
            player.seek(700 * MS);
            let shown = first(&mut player, Instant::now());
            assert_close(quarters(&shown.surface), expected, 4, name);
            // Every one is made from the same colors.
            let still = poster(&fixture(name), side).unwrap();
            assert_eq!(shown.size(), (still.width, still.height), "{name}");
            let far = |(a, b): (&u8, &u8)| a.abs_diff(*b) > 6;
            let pairs = shown.surface.bgra.iter().zip(&still.bgra);
            let differing = pairs.filter(|pair| far(*pair)).count();
            assert!(differing * 50 < still.bgra.len(), "{name}: {differing}");
        }
    }
}

#[test]
fn a_surface_has_the_size_and_the_turn_that_were_asked_for() {
    let options = Options {
        max_pixel: 100,
        turn: 1,
    };
    let mut player = start(&fixture("turned-90.mov"), options);
    let now = Instant::now();
    player.seek(700 * MS);
    let picture = first(&mut player, now);
    // Upside down altogether.
    assert_eq!(picture.size(), (100, 60));
    let half = [GRAY, BLUE, GREEN, RED];
    assert_close(quarters(&picture.surface), half, 4, "turned twice");
    player.reshape(100, 3, now);
    let picture = first(&mut player, now);
    assert_eq!((picture.size(), picture.time), ((100, 60), 667 * MS));
    assert_close(quarters(&picture.surface), UPRIGHT, 4, "turned back");
}

/// A frame that was queued before the size changed stays on screen after a pause.
#[test]
fn a_still_frame_has_the_size_that_was_asked_for_last() {
    let options = Options {
        max_pixel: 480,
        ..Options::default()
    };
    let mut player = start(&fixture("count-h264-1080p30.mp4"), options);
    let start = Instant::now();
    player.play(start);
    assert_eq!(first(&mut player, start).size().0, 480);
    settle(&player);
    player.reshape(1920, 0, start);
    assert!(player.advance(start + 40 * MS).is_some());
    player.pause(start + 40 * MS);
    let still = first(&mut player, start);
    assert_eq!((still.size().0, still.time.as_millis()), (1920, 33));
    // Once, and not again and again.
    assert!(!player.is_waiting());
    player.pause(start);
    assert!(!player.is_waiting() && player.advance(start + 80 * MS).is_none());
}

#[test]
fn failures_reach_the_presenter() {
    let garbage = Copy::with("garbage.mkv", b"nothing that could be played");
    let missing = MediaError::Unavailable(std::io::ErrorKind::NotFound);
    for (path, expected) in [
        (fixture("missing.mp4"), missing),
        (garbage.0.clone(), MediaError::Unsupported),
        // Nothing here maps it to SDR yet.
        (fixture("pq.mkv"), MediaError::Unsupported),
        (fixture("hlg.mp4"), MediaError::Unsupported),
        (fixture("protected.mp4"), MediaError::Unsupported),
    ] {
        let mut player = start(&path, Options::default());
        wait("a failure", || player.failure().is_some());
        for _ in 0..2 {
            assert_eq!(player.failure(), Some(expected), "{path:?}");
            assert!(player.has_ended() && player.probe().is_none());
            assert!(player.advance(Instant::now()).is_none());
            player.seek(MS);
            player.play(Instant::now());
        }
    }
}

#[test]
fn a_seek_into_a_long_frame_shows_that_frame() {
    // The last red frame starts at 0.97 seconds and the next one at 10.
    for name in ["hold.mp4", "hold.mkv"] {
        for playing in [false, true] {
            let mut player = open(name);
            let now = Instant::now();
            if playing {
                player.play(now);
            }
            first(&mut player, now);
            player.seek(5_000 * MS);
            let time = first(&mut player, now).time;
            assert!(near(time, 967), "{name}: {time:?}");
            assert_eq!(player.position(now), 5_000 * MS);
        }
    }
}

#[test]
fn a_clip_cut_inside_a_long_frame_begins_with_that_frame() {
    // The green frames start after five seconds, or not before the end.
    for (name, count) in [("hold-part.mp4", 31), ("hold-still.mp4", 1)] {
        let mut player = open(name);
        let start = Instant::now();
        let picture = first(&mut player, start);
        assert_eq!(picture.time, Duration::ZERO, "{name}");
        assert_close(quarters(&picture.surface), [RED; 4], 5, name);
        player.seek(Duration::ZERO);
        let frames = play_through(&mut player, start);
        assert_eq!((frames.len(), frames[0].time), (count, Duration::ZERO));
        if let Some(next) = frames.get(1) {
            assert!(near(next.time, 5_000), "{:?}", next.time);
        }
    }
}

#[test]
fn a_seek_beyond_the_end_of_a_cut_clip_shows_its_last_frame() {
    let mut player = open("cut-end.mp4");
    let now = Instant::now();
    first(&mut player, now);
    for target in [470, 500, 1_100, 60_000] {
        player.seek(target * MS);
        let time = first(&mut player, now).time;
        assert!(near(time, 458), "{target}: {time:?}");
        wait("the end", || player.has_ended());
        assert_eq!(player.failure(), None);
    }
}

#[test]
fn a_video_of_which_nothing_can_be_decoded_fails() {
    let mut player = open("spoiled.mp4");
    for _ in 0..2 {
        wait("a failure", || player.failure().is_some());
        assert_eq!(player.failure(), Some(MediaError::Corrupt));
        assert!(player.has_ended());
        assert!(player.advance(Instant::now()).is_none());
        // Another place is tried, and the same happens there.
        player.seek(1_000 * MS);
    }
}

#[test]
fn a_file_that_starts_late_moves_as_soon_as_it_is_played() {
    for (name, begin) in [("late.mkv", 10_000), ("late.mp4", 1_000)] {
        let mut player = open(name);
        let start = Instant::now();
        // The first frame is there before anybody presses play.
        assert_eq!(first(&mut player, start).time, begin * MS, "{name}");
        assert_eq!(player.position(start), begin * MS);
        settle(&player);
        player.play(start);
        let next = player.advance(start + 50 * MS).unwrap().time;
        assert!(near(next, begin + 42), "{name}: {next:?}");
        player.seek(200 * MS);
        assert_eq!(first(&mut player, start).time, begin * MS, "{name}");
    }
}

#[test]
fn a_recording_that_ends_in_zeros_or_within_a_frame_plays_to_its_end() {
    let whole = fs::read(fixture("live.mkv")).unwrap();
    let zeros = [&whole[..], &[0; 4096]].concat();
    for (bytes, count) in [(&zeros[..], 48), (&whole[..whole.len() - 3], 47)] {
        let copy = Copy::with("interrupted.mkv", bytes);
        let mut player = start(&copy.0, Options::default());
        let start = Instant::now();
        assert_eq!(play_through(&mut player, start).len(), count);
        assert_eq!(player.failure(), None);
        player.seek(200 * MS);
        let time = first(&mut player, start).time;
        assert!(near(time, 167), "{time:?}");
        player.seek(60_000 * MS);
        assert!(first(&mut player, start).time > 1_900 * MS);
    }
}

#[test]
fn a_film_with_less_than_its_index_says_plays_and_is_damaged() {
    let whole = fs::read(fixture("count-h264-1080p30.mp4")).unwrap();
    // The index is in front.
    let copy = Copy::with("half.mp4", &whole[..whole.len() / 2]);
    let mut player = start(&copy.0, Options::default());
    let start = Instant::now();
    let frames = play_through(&mut player, start);
    assert!((10..50).contains(&frames.len()), "{}", frames.len());
    assert_eq!(player.failure(), Some(MediaError::Corrupt));
    player.seek(200 * MS);
    assert_eq!(player.failure(), None);
    assert!(near(first(&mut player, start).time, 200));
}

/// Development builds check for overflow, and the player could not be used again.
#[test]
fn times_that_no_clock_has_do_not_end_the_player() {
    let mut bytes = fs::read(fixture("fragmented.mp4")).unwrap();
    let starts = bytes.windows(4).enumerate();
    let mut starts = starts.filter(|(_, kind)| kind == b"tfdt");
    // Where the second part begins, behind the version.
    let at = starts.nth(1).unwrap().0 + 8;
    bytes[at..at + 8].copy_from_slice(&(i64::MIN / 2).to_be_bytes());
    let copy = Copy::with("times.mp4", &bytes);
    let mut player = start(&copy.0, Options::default());
    let now = Instant::now();
    first(&mut player, now);
    player.seek(1_000 * MS);
    wait("an answer", || player.queued() > 0 || player.has_ended());
    player.seek(200 * MS);
    assert!(near(first(&mut player, now).time, 166));
}

#[test]
fn damage_in_the_middle_shows_what_is_before_and_a_seek_goes_on() {
    let mut bytes = fs::read(fixture("h264.mkv")).unwrap();
    // No element starts like this.
    let blocks: Vec<usize> = (40..bytes.len() - 6)
        .filter(|at| match bytes[*at..at + 4] {
            // Sizes of one and of two bytes, and then the track.
            [0xA3, 0x80..=0xFF, 0x81, _] | [0xA3, 0x40..0x80, _, 0x81] => true,
            _ => false,
        })
        .collect();
    assert_eq!(blocks.len(), 48);
    bytes[blocks[30]] = 0;
    let copy = Copy::with("damaged.mkv", &bytes);
    let mut player = start(&copy.0, Options::default());
    let start = Instant::now();
    let frames = play_through(&mut player, start);
    // FFmpeg finds the next cluster by itself.
    assert!(frames.len() >= 30, "{}", frames.len());
    player.seek(500 * MS);
    assert_eq!(player.failure(), None);
    assert_eq!(first(&mut player, start).time, 500 * MS);
}

#[test]
fn closing_never_waits_and_ends_the_thread_whatever_it_is_doing() {
    for name in ["h264.mp4", "count-h264-4k60.mp4", "live.mkv"] {
        for delay in [0, 1, 3, 10, 40, 100] {
            let mut player = open(name);
            thread::sleep(delay * MS);
            if delay % 2 == 0 {
                player.seek(1_000 * MS);
            }
            let start = Instant::now();
            let thread = player.close().unwrap();
            assert!(start.elapsed() < 5 * MS, "closing waited");
            wait("the thread", || thread.is_finished());
            thread.join().unwrap();
        }
    }
}

#[test]
fn a_file_that_was_cut_short_has_changed_and_is_not_damaged() {
    let mut failed = 0;
    for name in [
        "cut-to-black.mp4",
        "count-h264-4k60.mp4",
        "count-h264-1080p60.mkv",
    ] {
        for round in 0..4 {
            let copy = Copy::of(name);
            let options = Options {
                max_pixel: 160,
                ..Options::default()
            };
            let mut player = start(&copy.0, options);
            let start = Instant::now();
            first(&mut player, start);
            player.play(start);
            thread::sleep(MS * round * 4);
            let file = fs::File::options().write(true).open(&copy.0);
            file.unwrap().set_len(100).unwrap();
            wait("the end", || {
                player.advance(start + start.elapsed() * 10);
                player.has_ended()
            });
            if let Some(error) = player.failure() {
                assert_eq!(error, MediaError::ChangedWhileReading, "{name} {round}");
                failed += 1;
            }
        }
    }
    // Some are in memory before they are cut.
    assert!(failed > 0);
}

#[test]
fn another_file_under_the_same_name_is_noticed_by_a_seek() {
    let copy = Copy::of("h264.mp4");
    let mut player = start(&copy.0, Options::default());
    let now = Instant::now();
    first(&mut player, now);
    let other = copy.0.with_extension("new");
    fs::copy(fixture("h264.mp4"), &other).unwrap();
    fs::rename(&other, &copy.0).unwrap();
    player.seek(1_000 * MS);
    wait("a failure", || player.failure().is_some());
    assert_eq!(player.failure(), Some(MediaError::ChangedWhileReading));
    assert!(player.advance(now).is_none());
    fs::remove_file(&copy.0).unwrap();
    player.seek(1_000 * MS);
    wait("a failure", || player.failure().is_some());
    let missing = MediaError::Unavailable(std::io::ErrorKind::NotFound);
    assert_eq!(player.failure(), Some(missing));
}

/// `live.mkv` and behind it 800 MiB of a track that nobody described. They are a hole.
fn with_much_behind(name: &str) -> Copy {
    const BLOCK: u32 = 4 << 20;
    let copy = Copy::with(name, &fs::read(fixture("live.mkv")).unwrap());
    let file = fs::File::options().write(true).open(&copy.0).unwrap();
    let mut end = file.metadata().unwrap().len();
    let mut add = |bytes: &[u8], hole: u32| {
        file.write_all_at(bytes, end).unwrap();
        end += bytes.len() as u64 + u64::from(hole);
        file.set_len(end).unwrap();
    };
    // A cluster without a length, at two seconds.
    add(&[0x1F, 0x43, 0xB6, 0x75, 0xFF, 0xE7, 0x82, 0x07, 0xD0], 0);
    for _ in 0..200 {
        let length = (0x1000_0000 | (BLOCK + 4)).to_be_bytes();
        let head = [&[0xA3], &length[..], &[0x85, 0, 0, 0x80]].concat();
        add(&head, BLOCK);
    }
    copy
}

#[test]
fn a_film_that_goes_on_without_pictures_is_not_read_whole() {
    let copy = with_much_behind("sound.mkv");
    let mut player = start(&copy.0, Options::default());
    let now = Instant::now();
    assert_eq!(play_through(&mut player, now).len(), 48);
    assert_eq!(player.failure(), Some(MediaError::TooLarge));
    let read = player.stats().read_bytes >> 20;
    assert!((200..300).contains(&read), "{read} MiB");
    // A seek looks for a keyframe there, and has its own limit.
    player.seek(60_000 * MS);
    wait("the end", || player.is_fully_decoded());
    assert_eq!(player.failure(), Some(MediaError::TooLarge));
    let more = (player.stats().read_bytes >> 20) - read;
    assert!(more < 600, "{more} MiB");
    // It is not over for the rest of the film.
    player.seek(500 * MS);
    assert_eq!(first(&mut player, now).time, 500 * MS);
}

/// Plays the file that [`support::alone`] gives and goes to many places in it.
#[test]
#[ignore = "started by other tests"]
fn play_a_file() {
    let path = support::given();
    let options = Options {
        max_pixel: 1920,
        ..Options::default()
    };
    let mut player = player::Player::open(path, options, |_, _, bgra| bgra);
    let now = Instant::now();
    for round in 0..5 {
        player.seek(round * 370 % 1_000 * MS);
        for _ in 0..8 {
            wait("a full queue", || {
                player.queued() == QUEUE || player.is_fully_decoded()
            });
            player.play(now);
            player.advance(now + round * 50 * MS);
        }
        player.pause(now);
    }
    assert!(player.stats().shown >= 5 && player.failure().is_none());
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let peak = status.lines().find(|line| line.starts_with("VmHWM"));
    println!("{}", peak.unwrap());
}

#[cfg(target_env = "gnu")]
fn anonymous_mib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let mut lines = status.lines();
    let used = lines.find_map(|line| line.strip_prefix("RssAnon:"));
    let used = used.unwrap().trim().trim_end_matches(" kB");
    used.parse::<u64>().unwrap() >> 10
}

/// As previews that load while a film is open. Their threads live on.
#[cfg(target_env = "gnu")]
#[test]
#[ignore = "started by another test"]
fn free_frames_on_other_threads() {
    memory::give_back();
    let player = start(&support::given(), Options::default());
    settle(&player);
    let before = anonymous_mib();
    let freed = Arc::new(Barrier::new(5));
    for _ in 0..4 {
        let freed = Arc::clone(&freed);
        thread::spawn(move || {
            let frames: Vec<_> = (0..6).map(|_| vec![1_u8; 8 << 20]).collect();
            // Behind them, so that they leave a gap and not the end of the heap.
            let _used = std::hint::black_box(vec![1_u8; 1 << 10]);
            drop(frames);
            freed.wait();
            loop {
                thread::park();
            }
        });
    }
    freed.wait();
    player.close().unwrap().join().unwrap();
    let left = anonymous_mib().saturating_sub(before);
    assert!(left < 48, "{left} MiB of 192 are left");
}

#[cfg(target_env = "gnu")]
#[test]
fn previews_beside_a_film_leave_nothing() {
    let output = support::alone("free_frames_on_other_threads", &fixture("h264.mp4"));
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
}

/// Whether a new block of the size of a frame comes from the system, which gets it back as
/// soon as it is freed.
#[cfg(target_env = "gnu")]
fn is_from_the_system() -> bool {
    // SAFETY: only counts blocks.
    let blocks = || unsafe { libc::mallinfo2() }.hblks;
    let before = blocks();
    let frame = std::hint::black_box(vec![1_u8; 8 << 20]);
    let is_new = blocks() > before;
    drop(frame);
    is_new
}

#[cfg(target_env = "gnu")]
#[test]
#[ignore = "started by another test"]
fn free_frames_around_a_player() {
    memory::give_back();
    // From the first, glibc would learn to keep those after it.
    assert!(is_from_the_system() && is_from_the_system());
    let player = start(&support::given(), Options::default());
    settle(&player);
    assert!(!is_from_the_system(), "it keeps them while a film is open");
    player.close().unwrap().join().unwrap();
    // The first ones may still fit into gaps that the film has left.
    let frames: Vec<_> = (0..20).map(|_| vec![1_u8; 8 << 20]).collect();
    assert!(is_from_the_system());
    drop(frames);

    // The thread of a player can wait for a disk without end. The limits do not wait for it.
    static IS_STUCK: AtomicBool = AtomicBool::new(false);
    let stuck = player::Player::<()>::open(support::given(), Options::default(), |_, _, _| {
        IS_STUCK.store(true, Ordering::Release);
        loop {
            thread::park();
        }
    });
    while !IS_STUCK.load(Ordering::Acquire) {
        thread::sleep(MS);
    }
    drop(stuck);
    let frames: Vec<_> = (0..20).map(|_| vec![1_u8; 8 << 20]).collect();
    assert!(is_from_the_system(), "they waited for the thread");
    drop(frames);
}

#[cfg(target_env = "gnu")]
#[test]
fn freed_frames_go_back_to_the_system_unless_a_film_is_open() {
    let output = support::alone("free_frames_around_a_player", &fixture("h264.mp4"));
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
}

#[test]
fn a_player_stays_below_its_estimate() {
    for name in ["count-h264-4k60.mp4", "h264.mp4"] {
        let path = fixture(name);
        let output = support::alone("play_a_file", &path);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{name}: {text}");
        let peak = text.lines().find_map(|line| line.strip_prefix("VmHWM:"));
        let used = peak.unwrap().trim().trim_end_matches(" kB");
        let used = used.parse::<u64>().unwrap() >> 10;
        let probe = probe(&path, &AtomicBool::new(false)).unwrap();
        let estimate = player::working_bytes(&probe, 1920) >> 20;
        assert!(used <= estimate, "{name}: {used} of {estimate} MiB");
    }
}

/// Some values let a frame refer to itself, and each thread of the decoder waits for the one
/// that it refers to.
#[test]
fn no_header_of_hevc_makes_the_decoder_wait_for_itself() {
    let mut bytes = fs::read(fixture("header-hevc.mp4")).unwrap();
    let header = [0x44, 0x01, 0xc1, 0x72, 0xb4, 0x22, 0x40];
    let at = bytes.windows(7).position(|it| it == header).unwrap();
    for value in 0..=255 {
        bytes[at + 6] = value;
        let copy = Copy::with("header.mp4", &bytes);
        let mut player = start(&copy.0, Options::default());
        let mut now = Instant::now();
        player.play(now);
        wait(&format!("an answer to {value:#x}"), || {
            now += DAY;
            player.advance(now);
            player.has_ended()
        });
    }
}

/// The demuxer and the decoder may refuse or show something, but must return.
#[test]
fn damaged_files_end_in_an_answer() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = move |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    let mut answers = [0; 2];
    for name in [
        "h264.mkv",
        "live.mkv",
        "hevc10.mkv",
        "h264.mp4",
        "cut-end.mp4",
        "hold-part.mp4",
        "fragmented.mp4",
        "listed.mp4",
        "vp9.mkv",
        "av1.mkv",
    ] {
        let whole = fs::read(fixture(name)).unwrap();
        for _ in 0..40 {
            let mut bytes = whole.clone();
            for _ in 0..=random(12) {
                let at = random(bytes.len());
                bytes[at] = random(256) as u8;
            }
            if random(4) == 0 {
                bytes.truncate(random(whole.len()) + 1);
            }
            let copy = Copy::with(name, &bytes);
            let options = Options {
                max_pixel: 64,
                ..Options::default()
            };
            let mut player = start(&copy.0, options);
            let mut now = Instant::now();
            player.play(now);
            for target in [None, Some(random(2_500) as u32), Some(random(500) as u32)] {
                if let Some(target) = target {
                    player.seek(target * MS);
                }
                wait("an answer", || {
                    // Damage can make a frame last for years.
                    now += 100 * DAY;
                    player.advance(now);
                    player.has_ended()
                });
            }
            answers[usize::from(player.shown().is_some())] += 1;
        }
    }
    assert!(answers[0] > 20 && answers[1] > 20, "{answers:?}");
}

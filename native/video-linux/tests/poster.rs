//! Probes and posters of small synthetic videos, checked against the colors they
//! were made from. The constants are those of the tests for macOS.
#![cfg(target_os = "linux")]

mod support;

use std::{
    cell::Cell,
    ffi::CString,
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
    os::unix::{ffi::OsStrExt, fs::FileExt},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use support::{Copy, assert_close, at, find_box, fixture, grow_boxes, poster, quarters};
use visual_manager_core::{details::Origin, geometry::Turn};
use visual_manager_video_linux::{
    self as video, Codec, Color, Matrix, MediaError, Orientation, Primaries, Probe, Stage,
    Transfer, details, poster_observed, supported, working_bytes,
};

const RED: [u8; 3] = [198, 35, 35];
const GREEN: [u8; 3] = [35, 169, 73];
const BLUE: [u8; 3] = [35, 72, 198];
const GRAY: [u8; 3] = [139, 139, 139];
const UPRIGHT: [[u8; 3]; 4] = [RED, GREEN, BLUE, GRAY];
const BUDGET: u64 = 128 << 20;

fn probe(name: &str) -> Result<Probe, MediaError> {
    video::probe(&fixture(name), &AtomicBool::new(false))
}

#[test]
fn only_video_extensions_are_supported() {
    for name in ["a.mp4", "b.MOV", "c.m4v", "d.mkv", "e.WebM"] {
        assert!(supported(name.as_ref()), "{name}");
    }
    for name in ["b.avi", "mp4", "c.jpg", ".mkv", ""] {
        assert!(!supported(name.as_ref()), "{name}");
    }
}

#[test]
fn both_containers_describe_a_stream_the_same_way() {
    let bt709 = Color {
        primaries: Primaries::Bt709,
        transfer: Transfer::Bt709,
        matrix: Matrix::Bt709,
        full_range: false,
    };
    for name in ["h264.mp4", "h264.mov", "h264.mkv"] {
        let probe = probe(name).unwrap();
        assert_eq!((probe.width, probe.height), (320, 192), "{name}");
        assert_eq!((probe.coded_width, probe.coded_height), (320, 192));
        assert_eq!((probe.codec, probe.color), (Codec::H264, bt709));
        assert_eq!(probe.orientation, Orientation::default());
        assert_eq!(probe.duration, Some(Duration::from_secs(2)));
        assert!((probe.frame_rate.unwrap() - 24.0).abs() < 0.001);
    }
    // Only what the edit list shows counts.
    let trimmed = probe("trimmed.mp4").unwrap().duration.unwrap();
    assert!(trimmed.abs_diff(Duration::from_millis(1_250)) < Duration::from_millis(2));
    // Nobody knows how long a recording is that was never finished.
    assert_eq!(probe("live.mkv").unwrap().duration, None);
}

#[test]
fn range_and_codec_are_recognized() {
    assert!(probe("full-range.mp4").unwrap().color.full_range);
    for (name, codec) in [
        ("av1.mkv", Codec::Av1),
        ("vp9.mkv", Codec::Vp9),
        ("hevc10.mkv", Codec::Hevc),
    ] {
        assert_eq!(probe(name).unwrap().codec, codec, "{name}");
    }
}

#[test]
fn hdr_has_no_poster_yet_instead_of_wrong_colors() {
    for name in ["pq.mkv", "pq.mp4", "hlg.mkv", "hlg.mp4"] {
        let unsupported = Some(MediaError::Unsupported);
        assert_eq!(probe(name).err(), unsupported, "{name}");
        assert_eq!(poster(&fixture(name), 64).err(), unsupported, "{name}");
    }
}

#[test]
fn a_poster_skips_the_black_start_and_keeps_the_colors() {
    for name in [
        "h264.mp4",
        "h264.mov",
        "h264.mkv",
        "live.mkv",
        // Black until its 12th frame, and only the first is a keyframe.
        "one-key.mp4",
        "full-range.mp4",
        "hevc10.mkv",
        "untagged-wide.mp4",
        "untagged-wide.mkv",
        "av1.mkv",
        "vp9.mkv",
        "fragmented.mp4",
        "listed-sound.mp4",
        "late.mkv",
        "late.mp4",
    ] {
        let picture = poster(&fixture(name), 4000).unwrap();
        assert_close(quarters(&picture), UPRIGHT, 3, name);
    }
    let webm = Copy::with("vp9.webm", &fs::read(fixture("vp9.mkv")).unwrap());
    let picture = poster(&webm.0, 4000).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, "vp9.webm");
}

#[test]
fn rgb_in_high_definition_keeps_its_colors() {
    // It has no matrix, and the scaler must not get one because of the size.
    let picture = poster(&fixture("rgb-wide.mp4"), 256).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 2, "rgb-wide.mp4");
}

#[test]
fn a_film_that_begins_between_two_keyframes_has_a_poster() {
    let picture = poster(&fixture("between-keys.webm"), 4000).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, "between-keys.webm");
    assert_eq!(probe("between-keys.webm").unwrap().codec, Codec::Vp9);
}

#[test]
fn damage_in_the_first_frame_does_not_spoil_the_others() {
    let mut bytes = fs::read(fixture("h264.mp4")).unwrap();
    let (at, _) = find_box(&bytes, b"mdat");
    // The first frame has 750 bytes. There are three more keyframes.
    for byte in &mut bytes[at + 8..at + 8 + 750] {
        *byte = !*byte;
    }
    let copy = Copy::with("damaged-start.mp4", &bytes);
    assert!(video::probe(&copy.0, &AtomicBool::new(false)).is_ok());
    let picture = poster(&copy.0, 4000).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, "damaged-start.mp4");
}

#[test]
fn a_good_keyframe_is_the_only_one_that_is_decoded() {
    for name in ["count-hevc-1080p60.mov", "count-h264-1080p30.mp4"] {
        let cancelled = AtomicBool::new(false);
        let (picture, cost) = poster_observed(&fixture(name), 256, &cancelled, BUDGET, |_| {});
        assert!(picture.is_ok());
        assert_eq!((cost.packets, cost.decoded), (1, 1), "{name}");
    }
}

#[test]
fn the_parts_of_a_film_are_found_by_their_list() {
    // The first keyframe is black, and the second one is in the second part. Without
    // the list, all frames up to there would be decoded.
    let cancelled = AtomicBool::new(false);
    let path = fixture("listed.mp4");
    let (picture, cost) = poster_observed(&path, 4000, &cancelled, BUDGET, |_| {});
    assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, "listed.mp4");
    assert_eq!((cost.packets, cost.decoded), (2, 2));
}

#[test]
fn a_poster_is_upright() {
    let half = [GRAY, BLUE, GREEN, RED];
    let left = [BLUE, RED, GRAY, GREEN];
    let right = [GREEN, GRAY, RED, BLUE];
    for (name, turn, size, expected) in [
        ("turned-90.mov", Turn::Right, (192, 320), left),
        ("turned-90.mkv", Turn::Right, (192, 320), left),
        ("turned-180.mov", Turn::Half, (320, 192), half),
        ("turned-270.mov", Turn::Left, (192, 320), right),
    ] {
        let probe = probe(name).unwrap();
        assert_eq!((probe.width, probe.height), size, "{name}");
        assert_eq!(probe.orientation.turn, turn, "{name}");
        let picture = poster(&fixture(name), 4000).unwrap();
        assert_eq!((picture.width, picture.height), size, "{name}");
        assert_close(quarters(&picture), expected, 3, name);
    }
}

#[test]
fn a_mirrored_video_is_mirrored() {
    // Reading only the angle of its matrix would turn it by half.
    let picture = poster(&fixture("mirrored.mov"), 4000).unwrap();
    let expected = [GREEN, RED, GRAY, BLUE];
    assert_close(quarters(&picture), expected, 3, "mirrored.mov");
}

#[test]
fn wide_pixels_become_square() {
    // In the last one only the stream says so, and the container says nothing.
    for name in ["untagged-wide.mp4", "untagged-wide.mkv", "stream-wide.mkv"] {
        let probe = probe(name).unwrap();
        assert_eq!((probe.width, probe.height), (512, 288), "{name}");
        assert_eq!((probe.coded_width, probe.coded_height), (352, 288));
        let picture = poster(&fixture(name), 256).unwrap();
        assert_eq!((picture.width, picture.height), (256, 144));
    }
}

#[test]
fn the_primaries_of_pal_and_ntsc_are_told_apart() {
    // Computed from the matrices, apart from this code.
    let pal = [[203, 35, 35], [1, 170, 75], [33, 73, 198], GRAY];
    let ntsc = [[194, 46, 34], [54, 167, 72], [44, 77, 200], GRAY];
    for (name, primaries, expected) in [
        ("pal.mp4", Primaries::Bt601Pal, pal),
        ("pal.mkv", Primaries::Bt601Pal, pal),
        ("ntsc.mp4", Primaries::Bt601, ntsc),
    ] {
        assert_eq!(probe(name).unwrap().color.primaries, primaries, "{name}");
        let picture = poster(&fixture(name), 4000).unwrap();
        assert_close(quarters(&picture), expected, 3, name);
    }
}

#[test]
fn what_the_file_crops_is_neither_shown_nor_squeezed() {
    if cfg!(not(container_crop)) {
        eprintln!("SKIPPED: this FFmpeg does not tell what a container crops");
        return;
    }
    for name in ["cropped-full-size.mp4", "cropped.mkv"] {
        let probe = probe(name).unwrap();
        assert_eq!((probe.width, probe.height), (320, 192), "{name}");
        assert_eq!((probe.coded_width, probe.coded_height), (352, 240));
        let picture = poster(&fixture(name), 4000).unwrap();
        assert_eq!((picture.width, picture.height), (320, 192), "{name}");
        assert_close(quarters(&picture), UPRIGHT, 3, name);
        // The colors reach into the corners, so the frame around them is gone.
        let corners = [(3, 3), (316, 3), (3, 188), (316, 188)].map(|(x, y)| at(&picture, x, y));
        assert_close(corners, UPRIGHT, 6, name);
    }
}

#[test]
fn a_poster_never_shows_what_was_cut_away() {
    // The bright bars before the cut would win against a black clip.
    for (name, expected) in [
        ("cut-bars.mp4", UPRIGHT),
        ("cut-to-black.mp4", [[0; 3]; 4]),
        ("cut-end.mp4", [[0; 3]; 4]),
    ] {
        let picture = poster(&fixture(name), 4000).unwrap();
        assert_close(quarters(&picture), expected, 3, name);
    }
    // The cut is too far from the only keyframe.
    let result = poster(&fixture("cut-late.mp4"), 64).err();
    assert_eq!(result, Some(MediaError::TooLarge));
}

#[test]
fn a_frame_that_stays_during_the_whole_clip_is_shown() {
    // It begins before the cut, so FFmpeg hides all frames. Green comes after the end.
    let picture = poster(&fixture("hold-still.mp4"), 4000).unwrap();
    assert_close(quarters(&picture), [RED; 4], 5, "hold-still.mp4");
}

#[test]
fn a_recording_without_an_index_gets_no_black_poster() {
    let name = "black-live.mkv";
    assert_eq!(probe(name).unwrap().duration, None);
    let picture = poster(&fixture(name), 4000).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, name);
}

#[test]
fn the_longest_side_is_limited_and_never_enlarged() {
    for (name, side, size) in [
        ("h264.mkv", 100, (100, 60)),
        ("turned-90.mov", 100, (60, 100)),
        ("h264.mp4", 9000, (320, 192)),
        ("h264.mp4", 0, (1, 1)),
    ] {
        let picture = poster(&fixture(name), side).unwrap();
        assert_eq!((picture.width, picture.height), size, "{name} at {side}");
    }
}

#[test]
fn failures_are_told_apart() {
    let missing = MediaError::Unavailable(std::io::ErrorKind::NotFound);
    assert_eq!(poster(&fixture("missing.mp4"), 64).err(), Some(missing));
    // Files with only sound or in another format are not damaged.
    let unsupported = Some(MediaError::Unsupported);
    for name in ["sound-only.mp4", "sound-only.mkv", "dnxhr.mov", "edit.py"] {
        assert_eq!(probe(name).err(), unsupported, "{name}");
        assert_eq!(poster(&fixture(name), 64).err(), unsupported, "{name}");
    }
    let corrupt = Some(MediaError::Corrupt);
    let text = b"plain text, and long enough to look at";
    let whole = fs::read(fixture("h264.mp4")).unwrap();
    let matroska = fs::read(fixture("h264.mkv")).unwrap();
    // Its index is in front, and says where the frames would be.
    let indexed = fs::read(fixture("count-h264-1080p30.mp4")).unwrap();
    let (mdat, _) = find_box(&indexed, b"mdat");
    let (moov, _) = find_box(&whole, b"moov");
    let packed = [&whole[..moov], b"\0\0\0\x10moov\0\0\0\x08cmov"].concat();
    for (name, bytes, expected) in [
        ("text.mkv", &text[..], unsupported),
        ("text.mp4", text, corrupt),
        ("empty.mkv", b"", corrupt),
        ("empty.mov", b"", corrupt),
        ("without-index.mp4", &whole[..moov], corrupt),
        ("start-only.mkv", &matroska[..40], corrupt),
        ("packed-index.mov", &packed, unsupported),
        ("index-only.mp4", &indexed[..mdat + 8], corrupt),
        (
            "spoiled.mp4",
            &fs::read(fixture("spoiled.mp4")).unwrap(),
            corrupt,
        ),
    ] {
        let copy = Copy::with(name, bytes);
        assert_eq!(poster(&copy.0, 64).err(), expected, "{name}");
        let probed = video::probe(&copy.0, &AtomicBool::new(false));
        assert_eq!(probed.err(), expected, "{name}");
    }
    let link = Copy::of("h264.mp4");
    fs::remove_file(&link.0).unwrap();
    std::os::unix::fs::symlink(fixture("h264.mp4"), &link.0).unwrap();
    assert_eq!(poster(&link.0, 64).err(), unsupported);
}

#[test]
fn a_protected_film_is_not_called_damaged() {
    // Its frames look like damage to the decoder.
    let unsupported = Some(MediaError::Unsupported);
    assert_eq!(probe("protected.mp4").err(), unsupported);
    assert_eq!(poster(&fixture("protected.mp4"), 64).err(), unsupported);
}

/// Adds an empty frame after the first `after` ones of a film without reordering,
/// which has all of them in one piece and with the same duration at first.
fn with_empty_frame(name: &str, after: usize) -> Vec<u8> {
    let mut bytes = fs::read(fixture(name)).unwrap();
    let around: [&[u8; 4]; 6] = [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsz"];
    grow_boxes(&mut bytes, &around, &[0; 4]);
    let (sizes, length) = find_box(&bytes, b"stsz");
    let entry = sizes + 20 + 4 * after;
    bytes[entry..sizes + length].rotate_right(4);
    let number = |bytes: &[u8], at: usize| u32::from_be_bytes(*bytes[at..].first_chunk().unwrap());
    // How many there are, in the piece, and with the first duration.
    let (pieces, _) = find_box(&bytes, b"stsc");
    let (times, _) = find_box(&bytes, b"stts");
    for at in [sizes + 16, pieces + 20, times + 16] {
        let more = number(&bytes, at) + 1;
        bytes[at..at + 4].copy_from_slice(&more.to_be_bytes());
    }
    bytes
}

#[test]
fn an_empty_frame_does_not_end_the_film() {
    // FFmpeg takes a packet without bytes for the end. This film has one color at a
    // time, so all 60 frames are looked at.
    let copy = Copy::with("empty-frame.mp4", &with_empty_frame("hold.mp4", 20));
    let cancelled = AtomicBool::new(false);
    let (picture, cost) = poster_observed(&copy.0, 64, &cancelled, BUDGET, |_| {});
    assert!(picture.is_ok());
    assert!(cost.decoded >= 60, "{cost:?}");
}

#[test]
fn a_film_without_an_index_is_read_twice_at_most() {
    // One keyframe, and a length. Only the end tells that there is not another.
    let mut bytes = fs::read(fixture("hold.mkv")).unwrap();
    let segment = bytes
        .windows(4)
        .position(|id| id == [0x18, 0x53, 0x80, 0x67]);
    let length = segment.unwrap() + 4;
    // Unknown, so that more can follow: empty elements.
    bytes[length..length + 8].copy_from_slice(&[1, 255, 255, 255, 255, 255, 255, 255]);
    bytes.extend([0xEC, 0x80].repeat(1 << 20));
    let copy = Copy::with("long.mkv", &bytes);
    let cancelled = AtomicBool::new(false);
    let (picture, cost) = poster_observed(&copy.0, 64, &cancelled, BUDGET, |_| {});
    assert!(picture.is_ok());
    assert!(cost.bytes < 2 * bytes.len() as u64 + (1 << 20), "{cost:?}");
}

#[test]
fn a_file_that_was_cut_off_shows_what_is_there() {
    // Its index is in front.
    let whole = fs::read(fixture("count-h264-1080p30.mp4")).unwrap();
    let copy = Copy::with("half.mp4", &whole[..whole.len() / 2]);
    assert!(poster(&copy.0, 256).is_ok());
    // The table counts all frames, also if it has one size for them and most are gone.
    let mut same = fs::read(fixture("count-h264-1080p30.mp4")).unwrap();
    let (at, _) = find_box(&same, b"stsz");
    let first: [u8; 4] = *same[at + 20..].first_chunk().unwrap();
    same[at + 12..at + 16].copy_from_slice(&first);
    let copy = Copy::with("same-size.mp4", &same[..same.len() / 2]);
    let frames = 60 * u32::from_be_bytes(first) as usize;
    assert!(frames > same.len() / 2, "{frames}");
    assert!(poster(&copy.0, 256).is_ok());
}

#[test]
fn a_large_file_is_not_read_whole() {
    const HOLE: u64 = 4 << 30;
    let whole = fs::read(fixture("h264.mp4")).unwrap();
    let (moov, _) = find_box(&whole, b"moov");
    let copy = Copy::with("large.mp4", &whole[..moov]);
    let mut file = File::options().append(true).open(&copy.0).unwrap();
    // A box that nobody needs, with its length in 64 bits.
    file.write_all(&[&1_u32.to_be_bytes()[..], b"free", &HOLE.to_be_bytes()].concat())
        .unwrap();
    file.set_len(moov as u64 + HOLE).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(&whole[moov..]).unwrap();
    let cancelled = AtomicBool::new(false);
    let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
    assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, "large.mp4");
    assert!(cost.bytes < 1 << 20, "{cost:?}");
}

#[test]
fn a_budget_ends_the_search() {
    let path = fixture("count-h264-4k60.mp4");
    let cancelled = AtomicBool::new(false);
    let (result, cost) = poster_observed(&path, 64, &cancelled, 10 << 10, |_| {});
    assert_eq!(result.err(), Some(MediaError::TooLarge));
    assert!(cost.bytes <= 10 << 10, "{cost:?}");
}

#[test]
fn a_file_that_changes_meanwhile_gives_no_poster() {
    let append = |path: &Path| {
        let mut file = File::options().append(true).open(path).unwrap();
        file.write_all(&[0]).unwrap();
    };
    let replace = |path: &Path| {
        let other = path.with_extension("new");
        fs::copy(path, &other).unwrap();
        fs::rename(&other, path).unwrap();
    };
    let changes: [&dyn Fn(&Path); 2] = [&append, &replace];
    for change in changes {
        for name in ["h264.mp4", "h264.mkv"] {
            let copy = Copy::of(name);
            let mut is_first = true;
            let cancelled = AtomicBool::new(false);
            let (result, _) = poster_observed(&copy.0, 64, &cancelled, BUDGET, |stage| {
                if stage == Stage::Packet && std::mem::take(&mut is_first) {
                    change(&copy.0);
                }
            });
            assert_eq!(
                result.err(),
                Some(MediaError::ChangedWhileReading),
                "{name}"
            );
            assert!(poster(&copy.0, 64).is_ok());
        }
    }
}

#[test]
fn cancelling_ends_at_the_next_step() {
    let stopped = AtomicBool::new(true);
    for name in ["h264.mp4", "one-key.mp4", "live.mkv"] {
        let path = fixture(name);
        let result = video::probe(&path, &stopped);
        assert_eq!(result.err(), Some(MediaError::Cancelled));
        for stage in [Stage::Opened, Stage::Packet, Stage::Decoded] {
            let (cancelled, later) = (AtomicBool::new(false), Cell::new(0));
            let (result, cost) = poster_observed(&path, 64, &cancelled, BUDGET, |reached| {
                later.set(later.get() + u32::from(cancelled.load(Ordering::Relaxed)));
                if reached == stage {
                    cancelled.store(true, Ordering::Relaxed);
                }
            });
            assert_eq!(
                result.err(),
                Some(MediaError::Cancelled),
                "{name} {stage:?}"
            );
            assert_eq!(later.get(), 0, "{name} {stage:?} went on");
            assert_eq!(cost.decoded, u64::from(stage == Stage::Decoded), "{name}");
        }
    }
}

/// Names that were opened in a folder since this was made.
struct Watch(File);

impl Watch {
    fn new(folder: &Path) -> Self {
        let folder = CString::new(folder.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path ends with a zero, and the descriptor is new and owned.
        unsafe {
            let watch = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            assert!(watch >= 0);
            assert!(libc::inotify_add_watch(watch, folder.as_ptr(), libc::IN_OPEN) >= 0);
            Self(std::os::fd::FromRawFd::from_raw_fd(watch))
        }
    }

    /// The names of all events, one after another.
    fn opened(&mut self) -> String {
        let mut events = vec![0; 64 << 10];
        let length = std::io::Read::read(&mut self.0, &mut events).unwrap_or(0);
        String::from_utf8_lossy(&events[..length]).into_owned()
    }
}

#[test]
fn only_the_given_file_is_opened() {
    let copy = Copy::of("h264.mov");
    let folder = copy.0.parent().unwrap();
    let other = folder.join("other.mov");
    fs::copy(&copy.0, &other).unwrap();
    // An alias as QuickTime writes it, with an absolute path as the entry of kind 2.
    let target = other.to_str().unwrap().replace('/', ":");
    let mut alias = vec![0; 150];
    alias.extend([0, 2]);
    alias.extend((target.len() as u16).to_be_bytes());
    alias.extend(target.as_bytes());
    alias.resize(alias.len() + target.len() % 2, 0);
    alias.extend([0xFF, 0xFF, 0, 0]);
    let mut bytes = fs::read(&copy.0).unwrap();
    let (at, length) = find_box(&bytes, b"dref");
    let mut entry = ((alias.len() + 12) as u32).to_be_bytes().to_vec();
    entry.extend(b"alis\0\0\0\0");
    entry.extend(alias);
    // In place of the one that says that everything is in this file.
    let around: [&[u8; 4]; 6] = [b"moov", b"trak", b"mdia", b"minf", b"dinf", b"dref"];
    grow_boxes(&mut bytes, &around, &entry);
    let first = at + 16;
    let old = at + length - first;
    bytes.drain(first..first + old);
    for kind in around {
        let (at, length) = find_box(&bytes, kind);
        bytes[at..at + 4].copy_from_slice(&((length - old) as u32).to_be_bytes());
    }
    // The other file can be longer than this one, which does not mean a cut.
    let mut far = bytes.clone();
    let (at, _) = find_box(&far, b"stco");
    far[at + 16..at + 20].copy_from_slice(&(1_u32 << 30).to_be_bytes());
    for bytes in [bytes, far] {
        fs::write(&copy.0, bytes).unwrap();
        let mut watch = Watch::new(folder);
        assert_eq!(poster(&copy.0, 64).err(), Some(MediaError::Unsupported));
        let opened = watch.opened();
        assert!(
            opened.contains("h264.mov") && !opened.contains("other.mov"),
            "{opened:?}"
        );
    }
}

/// Not a test. Others run it in a process of its own.
#[test]
#[ignore = "other tests start it with a file"]
fn tell_about_a_file() {
    let path = support::given();
    let cancelled = AtomicBool::new(false);
    let lines = details(&path, &cancelled).map(|details| details.lines());
    println!("{lines:?}");
    println!("{:?}", video::probe(&path, &cancelled));
    println!("{:?}", poster(&path, 64).map(|_| ()));
    let status = fs::read_to_string("/proc/self/status").unwrap();
    // Of what was asked for, and of what was used.
    let is_peak = |line: &&str| line.starts_with("VmPeak") || line.starts_with("VmHWM");
    let peaks = status.lines().filter(is_peak);
    peaks.for_each(|line| println!("{line}"));
}

#[test]
fn the_place_where_a_video_was_taken_goes_nowhere() {
    const PLACE: &str = "+48.8584+002.2945/";
    let mut bytes = fs::read(fixture("h264.mov")).unwrap();
    let mut place = (12 + PLACE.len() as u32).to_be_bytes().to_vec();
    place.extend(b"\xA9xyz");
    place.extend((PLACE.len() as u16).to_be_bytes());
    place.extend([0x15, 0xC7]);
    place.extend(PLACE.as_bytes());
    let mut data = (8 + place.len() as u32).to_be_bytes().to_vec();
    data.extend(b"udta");
    data.extend(place);
    grow_boxes(&mut bytes, &[b"moov"], &data);
    let copy = Copy::with("taken.mov", &bytes);
    let output = support::alone("tell_about_a_file", &copy.0);
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(
        output.status.success() && text.contains("QuickTime video"),
        "{text}"
    );
    assert!(text.contains("Ok(())"), "{text}");
    assert!(!text.contains("48.8") && !text.contains("2.29"), "{text}");
}

/// What `tell_about_a_file` says, and its peak in MiB of `VmPeak` or `VmHWM`.
fn peak(path: &Path, kind: &str) -> (u64, String) {
    let output = support::alone("tell_about_a_file", path);
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{text}");
    let peak = text.lines().find_map(|line| line.strip_prefix(kind));
    let kib = peak.unwrap().trim_matches([':', ' ', '\t', 'k', 'B']);
    (kib.parse::<u64>().unwrap() >> 10, text)
}

#[test]
fn an_index_that_claims_millions_of_frames_does_not_get_their_memory() {
    let mut bytes = fs::read(fixture("h264.mp4")).unwrap();
    let (at, _) = find_box(&bytes, b"stsz");
    // One size for all, and how many there are.
    bytes[at + 12..at + 16].copy_from_slice(&1_u32.to_be_bytes());
    bytes[at + 16..at + 20].copy_from_slice(&80_000_000_u32.to_be_bytes());
    let copy = Copy::with("claims.mp4", &bytes);
    let (claimed, text) = peak(&copy.0, "VmPeak");
    assert!(text.contains("Err(Corrupt)"), "{text}");
    // Few enough, but far more than fit into the file.
    let (at, _) = find_box(&bytes, b"stsz");
    bytes[at + 12..at + 16].copy_from_slice(&750_u32.to_be_bytes());
    bytes[at + 16..at + 20].copy_from_slice(&1_000_000_u32.to_be_bytes());
    let shorter = Copy::with("claims-less.mp4", &bytes);
    let corrupt = Some(MediaError::Corrupt);
    assert_eq!(poster(&shorter.0, 64).err(), corrupt);
    let (usual, _) = peak(&fixture("h264.mp4"), "VmPeak");
    // The index would take 1,831 MiB, which is less than what
    // FFmpeg allows by itself.
    assert!(claimed < usual + 512, "{claimed} MiB instead of {usual}");
}

/// Writes a number over the one at a place in the first box of this kind.
fn put(bytes: &mut [u8], kind: &[u8; 4], place: usize, number: u32) {
    let at = find_box(bytes, kind).0 + place;
    bytes[at..at + 4].copy_from_slice(&number.to_be_bytes());
}

fn boxed(kind: &[u8; 4], contents: &[u8]) -> Vec<u8> {
    let length = (contents.len() + 8) as u32;
    [&length.to_be_bytes()[..], kind, contents].concat()
}

fn numbers(numbers: &[u32]) -> Vec<u8> {
    let bytes = numbers.iter().flat_map(|number| number.to_be_bytes());
    bytes.collect()
}

const TABLES: [&[u8; 4]; 5] = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];

/// `h264.mp4` with many more frames behind the end of its edit. None is a keyframe.
fn with_cut_frames(more: u32) -> Vec<u8> {
    let mut film = fs::read(fixture("h264.mp4")).unwrap();
    let sizes = numbers(&vec![16; more as usize]);
    let around = [&TABLES[..], &[b"stsz"]].concat();
    grow_boxes(&mut film, &around, &sizes);
    put(&mut film, b"stsz", 16, 48 + more);
    put(&mut film, b"stsc", 20, 48 + more);
    // The last of 33 durations, which one frame has.
    put(&mut film, b"stts", 16 + 32 * 8, 1 + more);
    film
}

#[test]
fn many_frames_behind_the_end_are_not_searched() {
    // FFmpeg would pass all of them again for each of them, a minute and more for a
    // million. The first keyframe is black, and the others are found by the index.
    let cost_with = |more| {
        let copy = Copy::with("cut.mp4", &with_cut_frames(more));
        let cancelled = AtomicBool::new(false);
        let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
        assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, "cut.mp4");
        cost
    };
    assert_eq!(cost_with(9_000).packets, 2);
    // Everything from the start.
    assert!(cost_with(11_000).packets > 12);
    assert!(cost_with(1_000_000).packets > 12);
}

#[test]
fn a_part_with_many_frames_is_not_searched() {
    // The second part begins before the end of the first one, so its frames are cut.
    const FRAMES: u32 = 60_000;
    let listed = fs::read(fixture("listed.mp4")).unwrap();
    let (list, _) = find_box(&listed, b"sidx");
    let (part, length) = find_box(&listed, b"moof");
    let data = part + length;
    let (_, more) = find_box(&listed[data..], b"mdat");
    let mut first = listed[part..data + more].to_vec();
    // The time from its second last frame to the last one.
    const LONG: u32 = 1 << 29;
    put(&mut first, b"trun", 20 + 10 * 12, LONG);
    let track = boxed(b"tfhd", &numbers(&[0x20038, 1, 0, 16, 0x0101_0000]));
    let time = boxed(b"tfdt", &numbers(&[0, LONG]));
    let frames = boxed(b"trun", &numbers(&[1, FRAMES, 0]));
    let track = boxed(b"traf", &[track, time, frames].concat());
    let second = boxed(
        b"moof",
        &[boxed(b"mfhd", &numbers(&[0, 2])), track].concat(),
    );
    // FFmpeg believes no more frames than the file has bytes.
    let second = [second, boxed(b"mdat", &vec![0; FRAMES as usize])].concat();
    const SECOND: u32 = 16_000;
    let parts = [
        [first.len() as u32, SECOND, 0x9000_0000],
        [second.len() as u32, 100 * SECOND, 0x9000_0000],
    ];
    let head = numbers(&[0, 1, SECOND, 0, 0, 2]);
    let list_of_parts = boxed(b"sidx", &[head, numbers(parts.as_flattened())].concat());
    let film = [&listed[..list], &list_of_parts, &first, &second].concat();
    let copy = Copy::with("parts.mp4", &film);
    let cancelled = AtomicBool::new(false);
    let (picture, cost) = poster_observed(&copy.0, 64, &cancelled, BUDGET, |_| {});
    assert!(picture.is_ok());
    // The twelve of the first part and one behind them. Any place that was looked for in
    // the second part would give another one.
    assert_eq!(cost.packets, 13);
}

/// Makes the lists in front of a film from the length of each part.
type Lists = dyn Fn(&[u32]) -> Vec<u8>;

/// `listed.mp4` with its four parts of half a second again and again, each with this many
/// bytes for its frames. Most of them are holes. Their `lists` are in front.
fn in_parts(name: &str, count: u32, bytes: u32, lists: &Lists) -> Copy {
    let listed = fs::read(fixture("listed.mp4")).unwrap();
    let (list, _) = find_box(&listed, b"sidx");
    let mut parts = Vec::new();
    let mut rest = &listed[find_box(&listed, b"moof").0..];
    while !rest.is_empty() {
        let (data, length) = find_box(rest, b"mdat");
        let (part, others) = rest.split_at(data + length);
        let mut part = part.to_vec();
        put(&mut part, b"mdat", 0, 8 + bytes);
        parts.push((data as u32 + 8, part));
        rest = others;
    }
    let kinds = parts.len();
    let kind = |number: u32| number as usize % kinds;
    let lengths: Vec<u32> = (0..count)
        .map(|number| parts[kind(number)].0 + bytes)
        .collect();
    let front = [&listed[..list], &lists(&lengths)].concat();
    let copy = Copy::with(name, &front);
    let file = File::options().write(true).open(&copy.0).unwrap();
    let mut at = front.len() as u64;
    for (number, length) in (0..count).zip(lengths) {
        let part = &mut parts[kind(number)].1;
        put(part, b"tfdt", 16, number * 8_000);
        file.write_all_at(part, at).unwrap();
        at += u64::from(length);
    }
    file.set_len(at).unwrap();
    copy
}

/// A list of parts of half a second, which begin so many bytes behind it.
fn list_of(version: u32, track: u32, distance: u32, lengths: &[u32]) -> Vec<u8> {
    let times = match version {
        0 => numbers(&[0, distance]),
        _ => numbers(&[0, 0, 0, distance]),
    };
    let head = numbers(&[version << 24, track, 16_000]);
    let entries = lengths.iter().flat_map(|length| [*length, 8_000, 9 << 28]);
    let entries: Vec<u32> = [lengths.len() as u32].into_iter().chain(entries).collect();
    boxed(b"sidx", &[head, times, numbers(&entries)].concat())
}

#[test]
fn only_a_list_of_the_film_itself_is_a_list_of_its_parts() {
    // FFmpeg writes one for each track, and that of the sound last. Reading all parts
    // would take 80 MiB.
    let cancelled = AtomicBool::new(false);
    const PARTS: u32 = 2_600;
    // The last ones can have only sound.
    for (version, last) in [(0, 0), (1, 0), (1, 2)] {
        let copy = in_parts("both-lists.mp4", PARTS, 32_000, &move |lengths| {
            let sound = list_of(version, 2, 0, lengths);
            let lengths = &lengths[..lengths.len() - last as usize];
            let film = list_of(version, 1, sound.len() as u32, lengths);
            [film, sound].concat()
        });
        let name = format!("{version} {last}");
        let probe = video::probe(&copy.0, &cancelled).unwrap();
        let parts = Duration::from_millis(u64::from(PARTS - last) * 500);
        assert_eq!(probe.duration, Some(parts), "{name}");
        let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
        assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, &name);
        assert!(cost.bytes < 1 << 20, "{name}: {cost:?}");
    }
    // Nothing leads to the other parts here. One for the film that is nested, or not
    // complete, is of no use either.
    let nested = |lengths: &[u32]| {
        let mut list = list_of(0, 1, 0, lengths);
        put(&mut list, b"sidx", 32, 1 << 31 | lengths[0]);
        list
    };
    let lists: [&Lists; 3] = [
        &|lengths| list_of(0, 2, 0, lengths),
        &|lengths| list_of(0, 1, 0, &lengths[1..]),
        &nested,
    ];
    for (number, list) in lists.into_iter().enumerate() {
        let copy = in_parts("sound-list.mp4", 2_600, 32_000, list);
        let probe = video::probe(&copy.0, &cancelled);
        assert_eq!(probe.unwrap().duration, None, "{number}");
        let picture = poster(&copy.0, 4000).unwrap();
        assert_close(quarters(&picture), UPRIGHT, 3, "sound-list.mp4");
    }
}

#[test]
fn a_film_in_many_parts_without_a_list_of_them_has_a_poster() {
    // Five minutes. FFmpeg reads the head of every part.
    let copy = in_parts("parts.mp4", 600, 150_000, &|_| vec![]);
    let cancelled = AtomicBool::new(false);
    let long = video::probe(&copy.0, &cancelled).unwrap().duration.unwrap();
    assert!(long.abs_diff(Duration::from_secs(300)) < Duration::from_millis(2));
    let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
    assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, "parts.mp4");
    assert_eq!(cost.packets, 2, "{cost:?}");
    assert!(cost.bytes < 8 << 20, "{cost:?}");
}

#[test]
fn a_film_in_too_many_parts_shows_its_beginning() {
    // So little data for each part that FFmpeg reads it to get to the next one, 80 MiB
    // in all.
    let copy = in_parts("small-parts.mp4", 2_600, 32_000, &|_| vec![]);
    let cancelled = AtomicBool::new(false);
    let probe = video::probe(&copy.0, &cancelled).unwrap();
    // Nobody knows how long it is, and the length of the beginning would be wrong.
    assert_eq!(probe.duration, None);
    let lines = details(&copy.0, &cancelled).unwrap();
    assert_eq!(lines.video.unwrap().duration, None);
    let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
    assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, "small-parts.mp4");
    assert_eq!(cost.packets, 2, "{cost:?}");
}

/// Most parts of it do not begin with a keyframe, and its start is black.
#[test]
fn a_short_film_is_searched_whole_although_it_has_a_list_of_parts() {
    let picture = poster(&fixture("two-lists-black.mp4"), 4000).unwrap();
    let is_black = |[red, green, blue]: [u8; 3]| red.max(green).max(blue) < 30;
    assert!(!quarters(&picture).into_iter().all(is_black));
}

#[test]
fn only_so_many_listed_parts_are_believed() {
    // FFmpeg puts each part in front of all that come later in the file, so it would
    // move 130,000 of them again and again.
    const MOST: usize = 65_535;
    let listed = fs::read(fixture("listed.mp4")).unwrap();
    let (list, length) = find_box(&listed, b"sidx");
    let (first, more) = find_box(&listed, b"mdat");
    let list_of = |after: u32, duration: u32| {
        let head = numbers(&[0, 1, 16_000, 0, after, MOST as u32]);
        let parts = numbers(&[16, duration, 0]).repeat(MOST);
        boxed(b"sidx", &[head, parts].concat())
    };
    let lists = [list_of(1 << 28, 1), list_of(1 << 27, 2)].concat();
    let in_front = [&listed[..list], &lists, &listed[list + length..]].concat();
    let copy = Copy::with("lists.mp4", &in_front);
    let probe = video::probe(&copy.0, &AtomicBool::new(false)).unwrap();
    // That of the first list. FFmpeg would take the one of the second.
    let long = probe.duration.unwrap();
    assert!(long < Duration::from_secs(5), "{long:?}");
    assert!(poster(&copy.0, 64).is_ok());
    // The film ends there if they come later.
    let behind = first + more;
    let parts = [&listed[list + length..behind], &lists, &listed[behind..]].concat();
    let copy = Copy::with("later-lists.mp4", &[&listed[..list], &parts].concat());
    let probe = video::probe(&copy.0, &AtomicBool::new(false)).unwrap();
    assert_eq!(probe.duration, None);
    assert!(poster(&copy.0, 64).is_ok());
}

#[test]
fn lists_of_parts_count_wherever_they_are() {
    // Each says that its parts are in front of those of the one before.
    let lists = |count: u32| -> Vec<u8> {
        let list = |number| list_of(0, 1, (count - number) << 22, &[16; 65_535]);
        (0..count).flat_map(list).collect()
    };
    let listed = fs::read(fixture("listed.mp4")).unwrap();
    let head = &listed[..find_box(&listed, b"sidx").0];
    let (part, length) = find_box(&listed, b"moof");
    let (header, rest) = listed[part..].split_at(length);
    let (_, length) = find_box(rest, b"mdat");
    let data = &rest[..length];
    let cancelled = AtomicBool::new(false);

    // Within the first part, where the film cannot end yet.
    let inside = [head, header, &lists(2), data].concat();
    let copy = Copy::with("inside.mp4", &inside);
    let too_large = Some(MediaError::TooLarge);
    assert_eq!(video::probe(&copy.0, &cancelled).err(), too_large);
    assert_eq!(poster(&copy.0, 64).err(), too_large);

    // Behind a list for a track that is not there.
    let first = [header, data].concat();
    let parts = [&first[..], &lists(2), &first].concat();
    let other = list_of(0, 9, 0, &[parts.len() as u32]);
    let copy = Copy::with("other.mp4", &[head, &other, &parts].concat());
    assert_eq!(video::probe(&copy.0, &cancelled).unwrap().duration, None);
    assert!(poster(&copy.0, 64).is_ok());

    // In a later part, where a seek leads.
    let second = [header, &lists(2), data].concat();
    let list = list_of(0, 1, 0, &[first.len() as u32, second.len() as u32]);
    let copy = Copy::with("later.mp4", &[head, &list, &first, &second].concat());
    let (picture, cost) = poster_observed(&copy.0, 64, &cancelled, BUDGET, |_| {});
    assert!(picture.is_ok());
    assert!(cost.packets > 12 && cost.bytes < 1 << 20, "{cost:?}");
}

/// `h264.mp4` with other tables and edits.
fn with_tables(tables: &[Vec<u8>], edits: &[u32]) -> Vec<u8> {
    let mut film = fs::read(fixture("h264.mp4")).unwrap();
    for table in tables {
        let kind = table[4..8].first_chunk().unwrap();
        let kind = if kind == b"stz2" { b"stsz" } else { kind };
        let (at, _) = find_box(&film, kind);
        film[at + 4..at + 8].copy_from_slice(b"skip");
    }
    grow_boxes(&mut film, &TABLES, &tables.concat());
    let (at, _) = find_box(&film, b"edts");
    film[at + 4..at + 8].copy_from_slice(b"skip");
    let count = numbers(&[0, edits.len() as u32 / 3]);
    let edits = boxed(b"elst", &[count, numbers(edits)].concat());
    grow_boxes(&mut film, &[b"moov", b"trak"], &boxed(b"edts", &edits));
    film
}

#[test]
fn a_film_with_many_edits_is_refused_only_if_they_take_long() {
    // All of the film, which lasts two seconds, and again.
    let edit = [2_000, 0x530, 0x10000];
    let copy = Copy::with("edits.mp4", &with_tables(&[], &edit.repeat(100)));
    let picture = poster(&copy.0, 4000).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, "edits.mp4");
    // The only keyframe is shown late, so FFmpeg goes back through all frames for each
    // edit, and nobody can stop it. The size is that of a real film with such a table.
    let late = |frames: u32, edits: usize| {
        let tables = [
            boxed(b"stts", &numbers(&[0, 1, frames, 1])),
            boxed(b"ctts", &numbers(&[0, 2, 1, 1 << 30, frames - 1, 0])),
            boxed(b"stss", &numbers(&[0, 1, 1])),
            boxed(b"stsc", &numbers(&[0, 1, 1, frames, 1])),
            boxed(b"stsz", &numbers(&[0, 1, frames])),
        ];
        let mut film = with_tables(&tables, &[1, frames - 1, 0x10000].repeat(edits));
        film.resize(film.len().max(4 * frames as usize + 8), 0);
        film
    };
    for (name, film) in [
        ("many-edits.mp4", late(20_000, 20_000)),
        // Each of these repeats all frames in the index.
        ("long-index.mp4", late(1_000_000, 16)),
    ] {
        let copy = Copy::with(name, &film);
        let probed = video::probe(&copy.0, &AtomicBool::new(false));
        assert_eq!(probed.err(), Some(MediaError::Unsupported), "{name}");
        assert_eq!(
            poster(&copy.0, 64).err(),
            Some(MediaError::Unsupported),
            "{name}"
        );
    }
}

#[test]
fn an_edit_that_only_waits_does_not_count() {
    // Ten hours with 60 frames per second, whose picture begins after the sound.
    const WAIT: [u32; 3] = [100, u32::MAX, 0x10000];
    const SHOW: [u32; 3] = [2_000, 0x530, 0x10000];
    let film = with_cut_frames(2_160_000);
    let with = |edits: &[[u32; 3]]| {
        let mut film = film.clone();
        let (at, _) = find_box(&film, b"edts");
        film[at + 4..at + 8].copy_from_slice(b"skip");
        let list = numbers(&[&[0, edits.len() as u32], edits.as_flattened()].concat());
        let list = boxed(b"edts", &boxed(b"elst", &list));
        grow_boxes(&mut film, &[b"moov", b"trak"], &list);
        poster(&Copy::with("late-picture.mp4", &film).0, 4000)
    };
    let picture = with(&[WAIT, SHOW]).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, "late-picture.mp4");
    // These could have all frames twice in the index. In FFmpeg 8.0, that is also so for
    // an edit that waits behind another one.
    for edits in [[SHOW, SHOW], [SHOW, WAIT]] {
        assert_eq!(with(&edits).err(), Some(MediaError::Unsupported));
    }
}

#[test]
fn edits_count_only_at_their_place() {
    let mut film = fs::read(fixture("h264.mp4")).unwrap();
    let (at, _) = find_box(&film, b"edts");
    film[at + 4..at + 8].copy_from_slice(b"skip");
    let edits = boxed(b"elst", &numbers(&[0, 1, 500, 0, 0x10000]));
    let entry = find_box(&film, b"stsd").0 + 16;
    let length = u32::from_be_bytes(*film[entry..].first_chunk().unwrap());
    grow_boxes(&mut film, &[&TABLES[..], &[b"stsd"]].concat(), &edits);
    let longer = length + edits.len() as u32;
    film[entry..entry + 4].copy_from_slice(&longer.to_be_bytes());
    let copy = Copy::with("inside.mp4", &film);
    let probe = video::probe(&copy.0, &AtomicBool::new(false)).unwrap();
    // FFmpeg would take half a second from there.
    assert_eq!(probe.duration, Some(Duration::from_secs(2)));
}

#[test]
fn packed_sizes_of_frames_do_not_get_the_memory_of_millions() {
    // Half a byte for each in the file, and more than sixty in the index.
    const FRAMES: u32 = 5_000_000;
    let sizes = [numbers(&[0, 4, FRAMES]), vec![0x11; FRAMES as usize / 2]].concat();
    let tables = [
        boxed(b"stts", &numbers(&[0, 1, FRAMES, 1])),
        boxed(b"ctts", &numbers(&[0, 1, FRAMES, 0])),
        boxed(b"stsc", &numbers(&[0, 1, 1, FRAMES, 1])),
        boxed(b"stz2", &sizes),
    ];
    let film = with_tables(&tables, &[FRAMES, 0, 0x10000]);
    let copy = Copy::with("packed.mp4", &film);
    let (usual, _) = peak(&fixture("h264.mp4"), "VmPeak");
    let (claimed, text) = peak(&copy.0, "VmPeak");
    assert!(text.contains("Err(Corrupt)"), "{text}");
    assert!(claimed < usual + 100, "{claimed}, usually {usual}");
}

#[test]
fn a_keyframe_that_is_shown_late_is_found_without_going_back_in_steps() {
    // With these groups, FFmpeg takes one unit of time after another off the place it
    // looks for until it is in front of this keyframe, for hours if the film is made so.
    const LONG: u32 = 1_000_000;
    let mut film = fs::read(fixture("count-hevc-1080p60.mov")).unwrap();
    for kind in [b"ctts", b"stts", b"edts"] {
        let (at, _) = find_box(&film, kind);
        film[at + 4..at + 8].copy_from_slice(b"skip");
    }
    // The 31st frame, a keyframe, stays until almost the end, and is shown at the end.
    let tables = [
        boxed(b"stts", &numbers(&[0, 3, 30, 1, 1, LONG, 89, 1])),
        boxed(b"ctts", &numbers(&[0, 3, 30, 0, 1, LONG, 89, 0])),
        // It is of the kind with number 21, behind which some frames need earlier ones.
        boxed(
            b"sgpd",
            &[b"\x01\0\0\0sync", &numbers(&[1, 1])[..], &[21]].concat(),
        ),
        boxed(
            b"sbgp",
            &[&[0; 4], b"sync", &numbers(&[3, 30, 0, 1, 1, 89, 0])[..]].concat(),
        ),
    ];
    put(&mut film, b"mdhd", 24, LONG);
    let mut inside = film.clone();
    grow_boxes(&mut film, &TABLES, &tables.concat());
    // FFmpeg finds the groups there as well.
    let (times, groups) = tables.split_at(2);
    let (stsd, _) = find_box(&inside, b"stsd");
    let entry = stsd + 16;
    grow_boxes(
        &mut inside,
        &[&TABLES[..], &[b"stsd"]].concat(),
        &groups.concat(),
    );
    let length = u32::from_be_bytes(*inside[entry..].first_chunk().unwrap());
    let longer = length + groups.concat().len() as u32;
    inside[entry..entry + 4].copy_from_slice(&longer.to_be_bytes());
    grow_boxes(&mut inside, &TABLES, &times.concat());
    for (name, bytes) in [("late.mov", film), ("inside.mov", inside)] {
        let copy = Copy::with(name, &bytes);
        let picture = poster(&copy.0, 256).unwrap();
        // Eight bars with the bits of its number.
        let bits = (0..8).map(|bit| u32::from(at(&picture, 16 + 32 * bit, 30)[0] > 128) << bit);
        assert_eq!(bits.sum::<u32>(), 30, "{name}");
    }
}

#[test]
fn a_table_of_frames_counts_only_at_its_place() {
    let film = fs::read(fixture("h264.mp4")).unwrap();
    // One size for ten million frames.
    let claim = boxed(b"stsz", &numbers(&[0, 1, 10_000_000]));
    let around = |depth: usize| [&TABLES[..], &[b"stsd"]].concat()[..depth].to_vec();
    let mut files = vec![];
    for (depth, name) in [(2, "trak"), (3, "mdia"), (4, "minf"), (6, "stsd")] {
        let mut film = film.clone();
        grow_boxes(&mut film, &around(depth), &claim);
        if name == "stsd" {
            let entry = find_box(&film, b"stsd").0 + 16;
            let length = u32::from_be_bytes(*film[entry..].first_chunk().unwrap());
            let longer = length + claim.len() as u32;
            film[entry..entry + 4].copy_from_slice(&longer.to_be_bytes());
            // The one at its place comes later and would win.
            let last = film.windows(4).rposition(|four| four == b"stsz").unwrap();
            film[last..last + 4].copy_from_slice(b"skip");
        }
        // So that all frames would be in one piece.
        put(&mut film, b"stsc", 20, 10_000_000);
        let expected = if name == "stsd" {
            "Err(Corrupt)"
        } else {
            "Ok(())"
        };
        files.push((name, film, expected));
    }
    // The track that claims, under other names of the header and in other boxes.
    let (moov, length) = find_box(&film, b"moov");
    let (head, header) = (&film[..moov], &film[moov + 8..moov + length]);
    let (at, length) = find_box(header, b"trak");
    let (start, end) = (&header[..at], &header[at + length..]);
    let header = [start, &track(&film, 1, true), end].concat();
    let within = |kind| [head, &boxed(kind, &header)].concat();
    files.push(("hoov", within(b"hoov"), "Err(Corrupt)"));
    files.push(("free", within(b"free"), "Err(Corrupt)"));
    let real = &film[moov..];
    let nested = boxed(b"edts", &boxed(b"moov", &header));
    files.push(("edts", [head, &nested, real].concat(), "Ok(())"));
    let part = boxed(b"moof", b"");
    files.push((
        "moof",
        [&part, &within(b"moov")[..]].concat(),
        "Err(Corrupt)",
    ));
    let (usual, _) = peak(&fixture("h264.mp4"), "VmPeak");
    for (name, bytes, expected) in files {
        let copy = Copy::with(&format!("{name}.mp4"), &bytes);
        let (claimed, text) = peak(&copy.0, "VmPeak");
        assert!(text.contains(expected), "{name}: {text}");
        // The index alone would take 229 MiB.
        assert!(claimed < usual + 100, "{name}: {claimed}, usually {usual}");
    }
}

#[test]
fn a_header_under_another_name_is_understood() {
    // Some recorders write its name only at the end. Its sound is not the film.
    let mut film = fs::read(fixture("h264.mp4")).unwrap();
    let mut sound = track(&fs::read(fixture("sound-only.mp4")).unwrap(), 2, false);
    put(&mut sound, b"stco", 16, 48);
    grow_boxes(&mut film, &[b"moov"], &sound);
    let (moov, _) = find_box(&film, b"moov");
    for name in [b"moov", b"hoov", b"free"] {
        film[moov + 4..moov + 8].copy_from_slice(name);
        let copy = Copy::with("renamed.mp4", &film);
        let picture = poster(&copy.0, 4000).unwrap();
        assert_close(quarters(&picture), UPRIGHT, 3, "renamed.mp4");
    }
}

/// The first track of a film with another number, and an index of ten million frames
/// if it `claims` them.
fn track(film: &[u8], id: u32, claims: bool) -> Vec<u8> {
    let (at, length) = find_box(film, b"trak");
    let mut track = film[at..at + length].to_vec();
    let (at, _) = find_box(&track, b"tkhd");
    track[at + 20..at + 24].copy_from_slice(&id.to_be_bytes());
    if claims {
        // All of one size, in one piece and with one duration.
        for (kind, at, number) in [
            (b"stsz", 12, 1),
            (b"stsz", 16, 10_000_000),
            (b"stsc", 20, 10_000_000),
            (b"stts", 16, 10_000_000_u32),
        ] {
            let at = find_box(&track, kind).0 + at;
            track[at..at + 4].copy_from_slice(&number.to_be_bytes());
        }
    }
    track
}

#[test]
fn many_tracks_do_not_add_up() {
    let film = fs::read(fixture("h264.mp4")).unwrap();
    let tracks: Vec<u8> = (2..10).flat_map(|id| track(&film, id, true)).collect();
    let mut inside = film.clone();
    grow_boxes(&mut inside, &[b"moov"], &tracks);
    // FFmpeg takes them there as well.
    let behind = [&film[..], &tracks].concat();
    let nested = ((tracks.len() + 8) as u32).to_be_bytes();
    let nested = [&nested[..], b"moov", &tracks].concat();
    let mut twice = film.clone();
    grow_boxes(&mut twice, &[b"moov"], &nested);
    let (usual, _) = peak(&fixture("h264.mp4"), "VmPeak");
    for (name, bytes) in [
        ("inside.mp4", inside),
        ("behind.mp4", behind),
        ("twice.mp4", twice),
    ] {
        let copy = Copy::with(name, &bytes);
        let (claimed, text) = peak(&copy.0, "VmPeak");
        assert!(text.contains("Ok(())"), "{name}: {text}");
        // Each of the indexes would take 343 MiB.
        assert!(claimed < usual + 100, "{name}: {claimed}, usually {usual}");
        let picture = poster(&copy.0, 4000).unwrap();
        assert_close(quarters(&picture), UPRIGHT, 3, name);
    }
}

#[test]
fn the_pictures_of_chapters_are_not_the_film() {
    // They come first here, and lie on their side.
    let chapters = track(&fs::read(fixture("turned-90.mov")).unwrap(), 9, false);
    let mut film = fs::read(fixture("h264.mov")).unwrap();
    let list = [&12_u32.to_be_bytes()[..], b"chap", &9_u32.to_be_bytes()].concat();
    let list = [&20_u32.to_be_bytes()[..], b"tref", &list].concat();
    grow_boxes(&mut film, &[b"moov", b"trak"], &list);
    let turn_of = |bytes: &[u8]| {
        let copy = Copy::with("chapters.mov", bytes);
        let probe = video::probe(&copy.0, &AtomicBool::new(false)).unwrap();
        probe.orientation.turn
    };
    let with_chapters = |mut film: Vec<u8>| {
        let (moov, length) = find_box(&film, b"moov");
        let longer = (length + chapters.len()) as u32;
        film[moov..moov + 4].copy_from_slice(&longer.to_be_bytes());
        let (first, _) = find_box(&film, b"trak");
        film.splice(first..first, chapters.iter().copied());
        film
    };
    assert_eq!(turn_of(&with_chapters(film)), Turn::None);
    // Without the list, the first video is the film.
    let film = fs::read(fixture("h264.mov")).unwrap();
    assert_eq!(turn_of(&with_chapters(film)), Turn::Right);
}

/// An element of Matroska with its length in eight bytes.
fn element(id: &[u8], length: u64, contents: &[u8]) -> Vec<u8> {
    [id, &(length | 1 << 56).to_be_bytes(), contents].concat()
}

#[test]
fn attachments_are_not_read() {
    const FONT: u64 = 70 << 20;
    let whole = fs::read(fixture("live.mkv")).unwrap();
    let find = |id: &[u8]| whole.windows(4).position(|four| four == id).unwrap();
    let origin = find(&[0x18, 0x53, 0x80, 0x67]) + 12;
    let frames = find(&[0x1F, 0x43, 0xB6, 0x75]);
    // One file with a name, a type and a number. Its contents follow.
    let mut font = element(&[0x46, 0x6E], 5, b"a.ttf");
    font.extend(element(&[0x46, 0x60], 8, b"font/ttf"));
    font.extend(element(&[0x46, 0xAE], 1, &[1]));
    font.extend(element(&[0x46, 0x5C], FONT, &[]));
    let font = element(&[0x61, 0xA7], font.len() as u64 + FONT, &font);
    let font = element(&[0x19, 0x41, 0xA4, 0x69], font.len() as u64 + FONT, &font);
    // A list in front, which says that they are behind the frames.
    let entry = |place: u64| {
        let mut entry = element(&[0x53, 0xAB], 4, &[0x19, 0x41, 0xA4, 0x69]);
        entry.extend(element(&[0x53, 0xAC], 8, &place.to_be_bytes()));
        let entry = element(&[0x4D, 0xBB], entry.len() as u64, &entry);
        element(&[0x11, 0x4D, 0x9B, 0x74], entry.len() as u64, &entry)
    };
    let behind = whole.len() - origin + entry(0).len();
    for (name, front, length, end) in [
        ("fonts-first.mkv", font.clone(), FONT, vec![]),
        ("fonts-last.mkv", entry(behind as u64), 0, font),
    ] {
        let copy = Copy::with(name, &[&whole[..frames], &front].concat());
        let mut file = File::options().write(true).open(&copy.0).unwrap();
        file.seek(SeekFrom::Start((frames + front.len()) as u64 + length))
            .unwrap();
        file.write_all(&[&whole[frames..], &end].concat()).unwrap();
        if !end.is_empty() {
            let size = file.metadata().unwrap().len();
            file.set_len(size + FONT).unwrap();
        }
        let cancelled = AtomicBool::new(false);
        let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
        assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, name);
        assert!(cost.bytes < 2 << 20, "{name}: {cost:?}");
    }
}

/// `live.mkv` with something in front of its frames, and more behind them.
fn matroska(name: &str, front: &[u8], end: &[u8]) -> Copy {
    let whole = fs::read(fixture("live.mkv")).unwrap();
    let frames = whole
        .windows(4)
        .position(|id| id == [0x1F, 0x43, 0xB6, 0x75]);
    let (head, frames) = whole.split_at(frames.unwrap());
    Copy::with(name, &[head, front, frames, end].concat())
}

/// Where the contents of the segment of `live.mkv` begin, and its length.
fn origin() -> (usize, usize) {
    let whole = fs::read(fixture("live.mkv")).unwrap();
    let segment = whole
        .windows(4)
        .position(|id| id == [0x18, 0x53, 0x80, 0x67]);
    (segment.unwrap() + 12, whole.len())
}

/// A list that says that the element with this number is at a place in the segment.
fn listing(id: &[u8; 4], place: usize) -> Vec<u8> {
    let mut entry = element(&[0x53, 0xAB], 4, id);
    entry.extend(element(&[0x53, 0xAC], 8, &(place as u64).to_be_bytes()));
    let entry = element(&[0x4D, 0xBB], entry.len() as u64, &entry);
    element(&SEEK_HEAD, entry.len() as u64, &entry)
}

const SEEK_HEAD: [u8; 4] = [0x11, 0x4D, 0x9B, 0x74];
const CHAPTERS: [u8; 4] = [0x10, 0x43, 0xA7, 0x70];
const TAGS: [u8; 4] = [0x12, 0x54, 0xC3, 0x67];
const TRACKS: [u8; 4] = [0x16, 0x54, 0xAE, 0x6B];

#[test]
fn chapters_and_tags_are_not_read() {
    // FFmpeg looks through all chapters for each of them, and an empty tag takes 26
    // times as much memory as in the file.
    let chapter: Vec<u8> = [0xB6, 0x86, 0x73, 0xC4, 0x81, 1, 0x91, 0x80].repeat(400_000);
    let chapters = element(&[0x45, 0xB9], chapter.len() as u64, &chapter);
    let tag = [0x67, 0xC8, 0x80].repeat(1_000_000);
    let tags = element(&[0x73, 0x73], tag.len() as u64, &tag);
    let (origin, length) = origin();
    for (kind, id, contents) in [("chapters", CHAPTERS, chapters), ("tags", TAGS, tags)] {
        let large = element(&id, contents.len() as u64, &contents);
        let list = |id| listing(id, length - origin + listing(id, 0).len());
        // The list in front leads to another one behind the frames.
        let second = listing(&id, length - origin + 2 * listing(&id, 0).len());
        // Its length is not known, so it ends where something else begins.
        let mut open = [&[0x15, 0x49, 0xA9, 0x66, 1][..], &[255; 7]].concat();
        open.extend(&large);
        for (place, front, end) in [
            ("first", large.clone(), vec![]),
            ("last", list(&id), large.clone()),
            ("renamed", list(&[0x19, 0x41, 0xA4, 0x69]), large.clone()),
            (
                "listed twice",
                list(&SEEK_HEAD),
                [second, large.clone()].concat(),
            ),
            ("after an open one", open, vec![]),
        ] {
            let copy = matroska("film.mkv", &front, &end);
            let cancelled = AtomicBool::new(false);
            let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
            let name = format!("{kind} {place}");
            assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, &name);
            assert!(cost.bytes < 1 << 20, "{name}: {cost:?}");
        }
    }
}

#[test]
fn descriptions_of_tracks_and_an_index_can_be_too_long() {
    // One track with many empty ways to pack its frames, at 26 times their memory.
    let packed = [0x62, 0x40, 0x80].repeat(2_000_000);
    let packed = element(&[0x6D, 0x80], packed.len() as u64, &packed);
    let track = element(&[0xAE], packed.len() as u64, &packed);
    let tracks = element(&TRACKS, track.len() as u64, &track);
    // The same without its length, which says that it has none.
    let mut open = tracks.clone();
    open[5..12].fill(255);
    let (origin, length) = origin();
    let list = listing(&TRACKS, 0);
    let list = listing(&TRACKS, length - origin + list.len());
    for (name, front, end) in [
        ("first", &tracks, &vec![]),
        ("open", &open, &vec![]),
        ("last", &list, &tracks),
        ("last and open", &list, &open),
    ] {
        let copy = matroska("tracks.mkv", front, end);
        if !end.is_empty() {
            // FFmpeg only follows the list if it has not seen any tracks yet, or another
            // list of them. Both are in front of it.
            let mut film = fs::read(&copy.0).unwrap();
            let list = film.windows(front.len()).position(|bytes| bytes == front);
            for at in 0..list.unwrap() {
                if film[at..at + 4] == TRACKS {
                    film[at + 3] -= 1;
                }
            }
            fs::write(&copy.0, film).unwrap();
        }
        let unsupported = Some(MediaError::Unsupported);
        assert_eq!(poster(&copy.0, 64).err(), unsupported, "{name}");
        let probed = video::probe(&copy.0, &AtomicBool::new(false));
        assert_eq!(probed.err(), unsupported, "{name}");
    }
    // A list that leads into the frames is only wrong.
    let copy = matroska(
        "wrong-list.mkv",
        &listing(&TAGS, length - origin - 200),
        &[],
    );
    let picture = poster(&copy.0, 4000).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, "wrong-list.mkv");
    // A film can do without its index.
    let points = [0xBB, 0x80].repeat(5_000_000);
    let index = element(&[0x1C, 0x53, 0xBB, 0x6B], points.len() as u64, &points);
    let copy = matroska("index.mkv", &index, &[]);
    let cancelled = AtomicBool::new(false);
    let (picture, cost) = poster_observed(&copy.0, 4000, &cancelled, BUDGET, |_| {});
    assert_close(quarters(&picture.unwrap()), UPRIGHT, 3, "index.mkv");
    assert!(cost.bytes < 1 << 20, "{cost:?}");
}

/// `live.mkv` with something in front of its segment, and at the start of it.
fn damaged(before: &[u8], front: &[u8]) -> Copy {
    let whole = fs::read(fixture("live.mkv")).unwrap();
    let origin = origin().0;
    let film = [
        &whole[..origin - 12],
        before,
        &whole[origin - 12..origin],
        front,
        &whole[origin..],
    ];
    Copy::with("damaged.mkv", &film.concat())
}

#[test]
fn damage_does_not_show_what_was_hidden() {
    // FFmpeg goes back to the start then, and looks at every byte for a name that it knows.
    const VOID: [u8; 1] = [0xEC];
    const INFO: [u8; 4] = [0x15, 0x49, 0xA9, 0x66];
    let tag = [0x67, 0xC8, 0x80].repeat(2_500_000);
    let tags = element(&[0x73, 0x73], tag.len() as u64, &tag);
    let tags = element(&TAGS, tags.len() as u64, &tags);
    let within = element(&VOID, tags.len() as u64, &tags);
    // A factor for times of nine bytes.
    let info = element(&[0x2A, 0xD7, 0xB1], 9, &[0; 9]);
    let info = element(&INFO, info.len() as u64, &info);
    // More than there is in the file.
    let long = element(&VOID, 1 << 40, &[]);
    let (usual, _) = peak(&fixture("live.mkv"), "VmPeak");
    for (name, before, front) in [
        ("a byte", vec![], [&[0], &tags[..]].concat()),
        ("a long element", vec![], [long, tags.clone()].concat()),
        (
            "in another one",
            vec![],
            [info.clone(), within.clone()].concat(),
        ),
        ("before the segment", tags.clone(), vec![]),
        ("in one before the segment", within, vec![]),
        (
            "a byte before the segment",
            [&[0], &tags[..]].concat(),
            vec![],
        ),
    ] {
        let copy = damaged(&before, &front);
        let picture = poster(&copy.0, 4000).unwrap();
        assert_close(quarters(&picture), UPRIGHT, 3, name);
        let (used, text) = peak(&copy.0, "VmPeak");
        assert!(text.contains("Ok(())"), "{name}: {text}");
        // They would take about 200 MiB.
        assert!(used < usual + 100, "{name}: {used}, usually {usual}");
    }
    // What describes the tracks has its limit there as well, and the index.
    let packed = [0x62, 0x40, 0x80].repeat(2_000_000);
    let packed = element(&[0x6D, 0x80], packed.len() as u64, &packed);
    let track = element(&[0xAE], packed.len() as u64, &packed);
    let tracks = element(&TRACKS, track.len() as u64, &track);
    let tracks = element(&VOID, tracks.len() as u64, &tracks);
    let copy = damaged(&[], &[info.clone(), tracks].concat());
    assert_eq!(poster(&copy.0, 64).err(), Some(MediaError::Unsupported));
    let points = [0xBB, 0x80].repeat(5_000_000);
    let index = element(&[0x1C, 0x53, 0xBB, 0x6B], points.len() as u64, &points);
    let index = element(&VOID, index.len() as u64, &index);
    let copy = damaged(&[], &[info, index].concat());
    let picture = poster(&copy.0, 4000).unwrap();
    assert_close(quarters(&picture), UPRIGHT, 3, "index");
    let (used, _) = peak(&copy.0, "VmPeak");
    assert!(used < usual + 60, "index: {used}, usually {usual}");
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
        "hevc10.mkv",
        "h264.mp4",
        "one-key.mp4",
        "fragmented.mp4",
        "vp9.mkv",
        "av1.mkv",
    ] {
        let whole = fs::read(fixture(name)).unwrap();
        for _ in 0..60 {
            let mut bytes = whole.clone();
            for _ in 0..=random(12) {
                let at = random(bytes.len());
                bytes[at] = random(256) as u8;
            }
            if random(4) == 0 {
                bytes.truncate(random(whole.len()) + 1);
            }
            let copy = Copy::with(name, &bytes);
            let _ = video::probe(&copy.0, &AtomicBool::new(false));
            answers[usize::from(poster(&copy.0, 64).is_ok())] += 1;
        }
    }
    assert!(answers[0] > 20 && answers[1] > 20, "{answers:?}");
}

#[test]
fn two_posters_of_4k_fit_into_the_memory_of_the_loader() {
    let probe = probe("count-hevc-4k30.mkv").unwrap();
    let mib = working_bytes(&probe, 256) >> 20;
    assert!((90..128).contains(&mib), "{mib} MiB");
    assert!(working_bytes(&probe, 4096) > working_bytes(&probe, 256));
}

#[test]
fn the_estimate_counts_every_frame_that_is_kept() {
    let estimate = working_bytes(&probe("references.mp4").unwrap(), 64) >> 20;
    let (used, text) = peak(&fixture("references.mp4"), "VmHWM");
    assert!(text.contains("Ok(())"), "{text}");
    // A tiny video, for what the libraries take.
    let (libraries, _) = peak(&fixture("h264.mp4"), "VmHWM");
    let used = used - libraries;
    assert!(
        (used..used + 64).contains(&estimate),
        "{estimate} MiB, and {used} are used"
    );
}

#[test]
fn the_estimate_counts_every_copy_of_a_large_poster() {
    // The scaled frame, the copy, the turned one and the best so far.
    for (name, copies) in [("h264.mov", 3), ("turned-90.mov", 4)] {
        let probe = probe(name).unwrap();
        let more = working_bytes(&probe, 320) - working_bytes(&probe, 1);
        assert_eq!(more, copies * 4 * (320 * 192 - 1), "{name}");
    }
}

#[test]
fn a_video_is_described_by_its_headers() {
    let lines = |path: &Path| {
        let details = details(path, &AtomicBool::new(false)).unwrap();
        assert_eq!(details.origin, Origin::Frame);
        let lines = details.lines().into_iter();
        let lines = lines.map(|line| format!("{}: {}", line.label, line.value.unwrap_or_default()));
        lines.collect::<Vec<_>>().join("; ")
    };
    let mp4 = lines(&fixture("h264.mp4"));
    assert!(mp4.starts_with("Kind: MPEG-4 video; Size: "), "{mp4}");
    assert!(
        mp4.contains("Codec: H.264") && mp4.contains("Length: 0:0"),
        "{mp4}"
    );
    assert!(lines(&fixture("h264.mov")).contains("QuickTime"));
    assert!(lines(&fixture("av1.mkv")).contains("Matroska video"));
    let webm = Copy::with("vp9.webm", &fs::read(fixture("vp9.mkv")).unwrap());
    let webm = lines(&webm.0);
    assert!(
        webm.contains("WebM video") && webm.contains("VP9"),
        "{webm}"
    );
}

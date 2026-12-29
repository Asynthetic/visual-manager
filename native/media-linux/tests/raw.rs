//! RAW files, which are shown by the JPEG in them. They are put together from the
//! fixtures that core shares.
#![cfg(target_os = "linux")]

mod support;

#[path = "../../core/tests/support/raw.rs"]
#[allow(dead_code)]
mod raw;

use std::{fs, os::unix::fs::FileExt, path::Path, sync::atomic::AtomicBool, time::Duration};

use moxcms::ColorProfile;
use raw::{LONG, SHORT, Tiff, arw, dng};
use support::{
    CORNERS, Directory, assert_close, assert_corners, corners, decode, exif, jpeg, jpeg_with,
    probe, with_segment,
};
use visual_manager_core::{
    identity::{Catalog, Locator, Observation, Reconciled},
    previews::{self, Demand, Limits, Outcome, Previews, TIERS, Work},
};
use visual_manager_media_linux::{
    self as media, Details, Embedded, Format, MediaError, Origin, working_bytes,
};

fn details(path: &Path) -> Result<Details, MediaError> {
    media::details(path, &AtomicBool::new(false))
}

/// The corners of an image by its orientation, in reading order.
fn turned(orientation: u32) -> [[u8; 3]; 4] {
    let [red, green, blue, white] = CORNERS;
    match orientation {
        1 => [red, green, blue, white],
        2 => [green, red, white, blue],
        3 => [white, blue, green, red],
        4 => [blue, white, red, green],
        5 => [red, blue, green, white],
        6 => [blue, red, white, green],
        7 => [white, green, blue, red],
        _ => [green, white, red, blue],
    }
}

fn thumbnail() -> Vec<u8> {
    raw::jpeg(160, 120)
}

#[test]
fn a_hand_made_jpeg_is_a_real_one() {
    let directory = Directory::new();
    // The last size needs bits that fill up the last byte.
    for (width, height) in [(600, 400), (300, 200), (257, 9)] {
        let path = directory.file("a.jpg", raw::jpeg(width, height));
        assert_eq!(probe(&path).unwrap().format, Format::Jpeg);
        let pixels = decode(&path, 600).unwrap();
        assert_eq!((pixels.width, pixels.height), (width, height));
        let gray = [128, 128, 128, 255];
        assert!(pixels.bgra.as_chunks::<4>().0.iter().all(|&at| at == gray));
    }
}

#[test]
fn the_preview_of_a_raw_file_is_shown_upright() {
    let directory = Directory::new();
    let preview = jpeg(600, 400);
    for orientation in 1..=8 {
        for (name, bytes) in [
            ("a.arw", arw(orientation, &preview, &thumbnail())),
            ("a.DNG", dng(orientation, &[&preview], 2)),
        ] {
            let path = directory.file(name, bytes);
            let upright = |size: (u32, u32)| match orientation {
                5.. => (size.1, size.0),
                _ => size,
            };
            let probed = probe(&path).unwrap();
            assert_eq!((probed.width, probed.height), upright((600, 400)));
            assert_eq!(probed.format, Format::Raw);
            assert!(!probed.has_alpha && !probed.interlaced);
            let described = details(&path).unwrap();
            assert_eq!(
                (described.width, described.height),
                (probed.width, probed.height)
            );
            assert_eq!(described.fingerprint, probed.fingerprint);
            // The thumbnail has another shape, so it is not used for 64 either.
            for (side, expected) in [
                (64, (64, 43)),
                (300, (300, 200)),
                (600, (600, 400)),
                (4096, (600, 400)),
            ] {
                let pixels = decode(&path, side).unwrap();
                let size = (pixels.width, pixels.height);
                assert_eq!(size, upright(expected), "{name} {orientation}");
                assert_corners(&pixels, turned(orientation));
                assert_eq!(pixels.fingerprint, probed.fingerprint);
            }
        }
    }
}

#[test]
fn the_orientation_of_the_raw_file_counts_and_not_that_of_its_preview() {
    let directory = Directory::new();
    let app1 = [b"Exif\0\0", exif(6).as_slice()].concat();
    let preview = with_segment(&jpeg(600, 400), 0xe1, &app1);
    for (orientation, size) in [(1, (600, 400)), (8, (400, 600))] {
        let path = directory.file("a.arw", arw(orientation, &preview, &thumbnail()));
        let probed = probe(&path).unwrap();
        assert_eq!((probed.width, probed.height), size);
        let pixels = decode(&path, 600).unwrap();
        assert_eq!((pixels.width, pixels.height), size);
        assert_corners(&pixels, turned(orientation));
    }
}

#[test]
fn the_smallest_raw_preview_that_is_large_enough_is_used() {
    let directory = Directory::new();
    let (large, small) = (jpeg(1200, 800), raw::jpeg(300, 200));
    for previews in [[&large[..], &small], [&small, &large]] {
        let path = directory.file("a.dng", dng(1, &previews, 2));
        assert_eq!(probe(&path).unwrap().width, 1200);
        for (side, is_small) in [(64, true), (300, true), (301, false), (4096, false)] {
            let pixels = decode(&path, side).unwrap();
            assert_eq!(pixels.width, side.min(1200));
            let expected = if is_small { [[128; 3]; 4] } else { CORNERS };
            assert_corners(&pixels, expected);
        }
        let found = details(&path).unwrap();
        assert!(matches!(found.origin, Origin::Embedded { previews: 2, .. }));
    }
}

#[test]
fn a_damaged_small_raw_preview_does_not_hide_the_large_one() {
    let directory = Directory::new();
    let (large, mut small) = (jpeg(1200, 800), raw::jpeg(300, 200));
    let end = small.len();
    // Without its end it is not complete.
    small[end - 2..].fill(0);
    let path = directory.file("a.dng", dng(1, &[&large, &small], 2));
    let pixels = decode(&path, 256).unwrap();
    assert_eq!((pixels.width, pixels.height), (256, 171));
    assert_corners(&pixels, CORNERS);
    // There is no other one to fall back on.
    let path = directory.file("b.dng", dng(1, &[&small], 2));
    assert_eq!(decode(&path, 256).err(), Some(MediaError::Corrupt));
}

const SRGB: &str = "sRGB IEC61966-2.1";
const ADOBE: &str = "Adobe RGB (1998)";
const PROPHOTO: &str = "sRGB IEC61966-2.1 (the file says ProPhoto RGB)";
const UNUSABLE: &str = "sRGB IEC61966-2.1 (embedded profile not usable)";

#[test]
fn the_colors_of_a_raw_preview_are_converted_and_named_by_the_same_rule() {
    let directory = Directory::new();
    let plain = jpeg_with(600, 400, &[200, 60, 40].repeat(600 * 400), false);
    let part =
        |at: u8, count: u8, profile: &[u8]| [b"ICC_PROFILE\0", &[at, count][..], profile].concat();
    let tagged = |parts: &[Vec<u8>]| {
        let add = |jpeg: Vec<u8>, part: &Vec<u8>| with_segment(&jpeg, 0xe2, part);
        // Each one is put in front of the others.
        parts.iter().rev().fold(plain.clone(), add)
    };
    let p3 = ColorProfile::new_display_p3().encode().unwrap();
    let gray = ColorProfile::new_gray_with_gamma(2.2).encode().unwrap();
    let nameless = {
        let mut profile = p3.clone();
        let at = profile.windows(4).position(|tag| tag == b"desc").unwrap();
        profile[at..at + 4].copy_from_slice(b"none");
        profile
    };
    let (one, two) = p3.split_at(p3.len() / 2);
    let notes = [
        b"Exif\0\0",
        &exif(1)[..],
        &tagged(&[part(1, 1, &p3)])[..200],
    ]
    .concat();

    // Worked out from the primaries of each space.
    let (as_srgb, as_adobe, as_p3) = ([200, 60, 40], [232, 57, 34], [217, 42, 23]);
    let own = |name, color| [(name, color); 2];
    let flag = [(SRGB, as_srgb), (ADOBE, as_adobe)];
    let unusable = own(UNUSABLE, as_srgb);
    for (what, preview, expected) in [
        ("none", plain.clone(), flag),
        ("P3", tagged(&[part(1, 1, &p3)]), own("Display P3", as_p3)),
        (
            "in parts",
            tagged(&[part(1, 2, one), part(2, 2, two)]),
            own("Display P3", as_p3),
        ),
        (
            "without a name",
            tagged(&[part(1, 1, &nameless)]),
            own("Embedded, without a name", as_p3),
        ),
        ("garbage", tagged(&[part(1, 1, &[0x41; 500])]), unusable),
        ("empty", tagged(&[part(1, 1, &[])]), unusable),
        (
            "only a mark",
            tagged(&[b"ICC_PROFILE\0".to_vec()]),
            unusable,
        ),
        ("cut short", tagged(&[part(1, 1, one)]), unusable),
        ("half", tagged(&[part(1, 2, one)]), unusable),
        ("for gray", tagged(&[part(1, 1, &gray)]), unusable),
        // This one is not about the pixels.
        ("in the notes", with_segment(&plain, 0xe1, &notes), flag),
    ] {
        for (space, (name, [r, g, b])) in [2, 3].into_iter().zip(expected) {
            let path = directory.file("a.dng", dng(1, &[&preview], space));
            let found = details(&path).unwrap().profile;
            assert_eq!(found.as_deref(), Some(name), "{what} with {space}");
            let pixels = decode(&path, 256).unwrap();
            assert_close(pixels.bgra[..4].try_into().unwrap(), [b, g, r, 255]);
        }
    }
}

#[test]
fn a_raw_preview_said_to_be_in_prophoto_rgb_is_not_simply_called_srgb() {
    let directory = Directory::new();
    let plain = jpeg_with(600, 400, &[200, 60, 40].repeat(600 * 400), false);
    let p3 = ColorProfile::new_display_p3().encode().unwrap();
    let tagged = with_segment(&plain, 0xe2, &[&b"ICC_PROFILE\0\x01\x01"[..], &p3].concat());
    // The colors are not converted from it, but a profile counts more.
    for (preview, name, [r, g, b]) in [
        (&plain, PROPHOTO, [200, 60, 40]),
        (&tagged, "Display P3", [217, 42, 23]),
    ] {
        let path = directory.file("a.dng", dng(1, &[preview], 4));
        assert_eq!(details(&path).unwrap().profile.as_deref(), Some(name));
        let pixels = decode(&path, 256).unwrap();
        assert_close(pixels.bgra[..4].try_into().unwrap(), [b, g, r, 255]);
    }
}

#[test]
fn a_profile_far_into_a_raw_preview_is_found_or_said_to_be_unknown() {
    let directory = Directory::new();
    let p3 = ColorProfile::new_display_p3().encode().unwrap();
    let mut far = with_segment(
        &raw::jpeg(600, 400),
        0xe2,
        &[&b"ICC_PROFILE\0\x01\x01"[..], &p3].concat(),
    );
    let named = |preview: &[u8]| {
        let path = directory.file("a.dng", dng(1, &[preview], 2));
        details(&path).unwrap().profile
    };
    for _ in 0..10 {
        far = with_segment(&far, 0xe3, &[0; 65_000]);
    }
    assert_eq!(named(&far).as_deref(), Some("Display P3"));

    // More than is read, between the size and the pixels.
    let mut preview = raw::jpeg(600, 400);
    let pixels = preview
        .windows(2)
        .position(|at| at == [0xff, 0xda])
        .unwrap();
    let filler = [&[0xff, 0xe3, 0xff, 0xff][..], &[0; 0xfffd]].concat();
    preview.splice(pixels..pixels, filler.repeat(70));
    assert_eq!(named(&preview), None, "nothing is claimed about the rest");
}

#[test]
fn a_raw_file_tells_its_preview_from_its_sensor() {
    let directory = Directory::new();
    let path = directory.file("a.arw", arw(8, &jpeg(600, 400), &thumbnail()));
    let found = details(&path).unwrap();
    assert_eq!(found.format, "ARW RAW");
    let raw = Some((2648, 3968));
    assert_eq!(found.origin, Origin::Embedded { raw, previews: 1 });
    assert_eq!(found.shot.camera().unwrap(), "Maker Model 1");
    assert_eq!(found.shot.time().unwrap(), "2026-01-02 03:04:05");
}

#[test]
fn a_raw_file_without_a_usable_preview_is_unsupported() {
    let directory = Directory::new();
    for (name, bytes) in [
        ("none.dng", dng(1, &[], 2)),
        ("small.arw", arw(1, &thumbnail(), &thumbnail())),
        ("not-a-jpeg.dng", dng(1, &[&[0x55; 4096]], 2)),
        // Some cameras store one of fixed shape, with bars around the image.
        ("bars.arw", arw(1, &jpeg(640, 480), &thumbnail())),
    ] {
        let path = directory.file(name, bytes);
        assert!(media::supported(&path) && media::is_raw(&path));
        let unsupported = Some(MediaError::Unsupported);
        assert_eq!(probe(&path).err(), unsupported, "{name}");
        assert_eq!(decode(&path, 64).err(), unsupported, "{name}");
        assert_eq!(details(&path).err(), unsupported, "{name}");
    }
}

#[test]
fn a_raw_file_cut_short_before_the_end_of_its_preview_is_corrupt() {
    let directory = Directory::new();
    // The preview comes last.
    let mut tiff = Tiff::new(false);
    let preview = jpeg(600, 400);
    let entries = |at: u32| {
        [
            (259, SHORT, vec![6]),
            (513, LONG, vec![at]),
            (514, LONG, vec![preview.len() as u32]),
        ]
    };
    let first = tiff.directory(&entries(8 + 42), 0);
    assert_eq!(tiff.data(&preview), 8 + 42);
    let bytes = tiff.finish(first);
    let whole = directory.file("a.arw", &bytes);
    assert_corners(&decode(&whole, 600).unwrap(), CORNERS);
    for kept in [0, 8, 20, 60, 400, bytes.len() - 1] {
        let path = directory.file("a.arw", &bytes[..kept]);
        let corrupt = Some(MediaError::Corrupt);
        assert_eq!(probe(&path).err(), corrupt, "{kept}");
        assert_eq!(decode(&path, 64).err(), corrupt, "{kept}");
        assert_eq!(details(&path).err(), corrupt, "{kept}");
    }
}

#[test]
fn a_raw_file_over_the_encoded_limit_shows_its_preview() {
    let directory = Directory::new();
    let path = directory.file("a.arw", arw(8, &jpeg(600, 400), &thumbnail()));
    let file = fs::File::options().write(true).open(&path).unwrap();
    // It has a hole of that size.
    file.write_all_at(&[1], 3 << 30).unwrap();
    let probed = probe(&path).unwrap();
    assert_eq!((probed.width, probed.height), (400, 600));
    assert_eq!(probed.embedded.unwrap().side, 600);
    assert!(probed.embedded.unwrap().bytes < 1 << 20);
    assert!(working_bytes(&probed, 4096) < 8 << 20);
    assert_corners(&decode(&path, 512).unwrap(), turned(8));
    assert_eq!(details(&path).unwrap().height, 600);
}

#[test]
fn a_small_raw_preview_with_more_bytes_than_the_largest_counts() {
    let directory = Directory::new();
    let (large, mut small) = (raw::jpeg(600, 400), raw::jpeg(300, 200));
    // Behind its end, where cameras append data.
    small.resize(3 << 20, 0);
    let path = directory.file("a.dng", dng(1, &[&large, &small], 2));
    assert_eq!(decode(&path, 256).unwrap().width, 256);
    let probed = probe(&path).unwrap();
    assert_eq!(probed.embedded.unwrap().side, 600);
    assert!(probed.embedded.unwrap().bytes > 3 << 20);
    assert!(working_bytes(&probed, 256) > 3 << 20);
}

#[test]
fn a_progressive_raw_preview_counts_its_coefficients() {
    let directory = Directory::new();
    let estimate = |progressive| {
        let preview = jpeg_with(600, 400, &corners(600, 400), progressive);
        let path = directory.file("a.arw", arw(1, &preview, &thumbnail()));
        let probed = probe(&path).unwrap();
        assert_eq!(probed.interlaced, progressive);
        assert_corners(&decode(&path, 600).unwrap(), CORNERS);
        working_bytes(&probed, 600) - probed.embedded.unwrap().bytes
    };
    assert_eq!(estimate(true) - estimate(false), 6 * 600 * 400);

    // The smaller one may be decoded, so it counts if only that one is progressive.
    let large = jpeg_with(600, 400, &corners(600, 400), false);
    let small = jpeg_with(300, 200, &corners(300, 200), true);
    let path = directory.file("a.dng", dng(1, &[&large, &small], 2));
    assert!(probe(&path).unwrap().interlaced);
}

#[test]
fn a_jpeg_whose_first_scan_lacks_components_counts_its_coefficients() {
    let directory = Directory::new();
    let plain = raw::jpeg(600, 400);
    let estimate = |name, bytes: Vec<u8>| {
        let path = directory.file(name, bytes);
        let pixels = decode(&path, 600).unwrap();
        assert_corners(&pixels, [[128; 3]; 4]);
        let probed = probe(&path).unwrap();
        let encoded = probed.embedded.map(|embedded| embedded.bytes);
        let rest = working_bytes(&probed, 600) - encoded.unwrap_or(probed.fingerprint.size);
        (probed.interlaced, rest)
    };
    let files = |jpeg: Vec<u8>| {
        [
            ("a.arw", arw(1, &jpeg, &thumbnail())),
            ("a.dng", dng(1, &[&jpeg], 2)),
            ("a.jpg", jpeg),
        ]
    };
    let scans = files(raw::in_scans(&plain));
    for ((name, plain), (_, scans)) in files(plain).into_iter().zip(scans) {
        let (is_whole, least) = estimate(name, plain);
        assert!(!is_whole, "{name}");
        let more = least + 6 * 600 * 400;
        assert_eq!(estimate(name, scans), (true, more), "{name}");
    }
}

#[test]
fn a_raw_preview_that_is_just_too_small_to_be_shrunk_counts_in_full() {
    let directory = Directory::new();
    let (large, small) = (raw::jpeg(1200, 800), raw::jpeg(1020, 680));
    let work = |previews: &[&[u8]], side| {
        let path = directory.file("a.dng", dng(1, previews, 2));
        let probed = probe(&path).unwrap();
        working_bytes(&probed, side) - probed.embedded.unwrap().bytes
    };
    // It is decoded at its own size and shrunk afterwards.
    let least = (2 << 20) + 4 * (1020 * 680 + 512 * 341);
    assert!(work(&[&large, &small], 512) >= least);
    // Two of them never count for more than the largest in full.
    let most = |side: u64| 4 * (1200 * 800 + side * side) + (2 << 20);
    for side in [64, 256, 512, 1024] {
        assert!(work(&[&large, &small], side) <= most(side.into()));
    }
    // The only one is shrunk by two while it is decoded.
    assert!(work(&[&large], 512) < least);
}

#[test]
fn a_raw_preview_is_decoded_at_the_size_that_its_probe_states() {
    let directory = Directory::new();
    let preview = raw::misleading(&jpeg(600, 400), 0x01);
    let path = directory.file("a.arw", arw(1, &preview, &thumbnail()));
    let probed = probe(&path).unwrap();
    assert_eq!((probed.width, probed.height), (600, 400));
    let pixels = decode(&path, 4096).unwrap();
    assert_eq!((pixels.width, pixels.height), (600, 400));
    assert_corners(&pixels, CORNERS);
}

#[test]
fn a_file_only_named_like_a_raw_file_is_read_by_its_contents() {
    let directory = Directory::new();
    let path = directory.file("a.arw", jpeg(600, 400));
    let probed = probe(&path).unwrap();
    assert_eq!(
        (probed.format, probed.embedded),
        (Format::Jpeg, None::<Embedded>)
    );
    assert_corners(&decode(&path, 100).unwrap(), CORNERS);
    assert_eq!(details(&path).unwrap().origin, Origin::Image);
}

#[test]
fn altered_raw_files_never_panic() {
    let directory = Directory::new();
    // A fixed sequence, so that a failure can be repeated.
    let mut state = 1_u32;
    let mut random = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as usize
    };
    let (large, small) = (jpeg(300, 200), raw::jpeg(264, 176));
    for original in [arw(8, &large, &small), dng(6, &[&large, &small], 3)] {
        for _ in 0..200 {
            let mut bytes = original.clone();
            for _ in 0..=random() % 4 {
                // The directories are at the end, and changes there matter most.
                let length = bytes.len();
                let at = match random() % 2 {
                    0 => length - 1 - random() % 600,
                    _ => random() % length,
                };
                bytes[at] = random() as u8;
            }
            let path = directory.file("altered.arw", bytes);
            let _ = (probe(&path), details(&path), decode(&path, 32));
        }
    }
}

/// Runs the scheduler of the app until nothing is left to do for one image shown
/// at this size, and returns what it decoded and the size of the result.
fn load(path: &Path, pixels: f64) -> (Vec<u32>, (u32, u32)) {
    const MIB: u64 = 1 << 20;
    let observation = Observation {
        locator: Locator::new(path.to_owned()),
        file_key: None,
        revision: None,
    };
    let Reconciled::New { id: asset, .. } = Catalog::default().observe(observation) else {
        panic!("a new asset");
    };
    let mut previews = Previews::new(Limits {
        held_bytes: 256 * MIB,
        working_bytes: 256 * MIB,
        patience: Duration::from_secs(60),
        jobs: 1,
        threads: 1,
        upload_bytes: 8 * MIB,
        parked_bytes: 48 * MIB,
    });
    let mut decoded = Vec::new();
    for _ in 0..10 {
        previews.want([Demand {
            asset,
            pixels,
            distance: 0.,
            selected: false,
            visible: true,
        }]);
        while let Some(job) = previews.dispatch() {
            let outcome = match job.work {
                Work::Probe => {
                    let probed = probe(path).unwrap();
                    let mib = |side| working_bytes(&probed, side).div_ceil(MIB) as u16;
                    Outcome::Probed(previews::Source {
                        width: probed.width,
                        height: probed.height,
                        fingerprint: probed.fingerprint,
                        decode_mib: TIERS.map(mib),
                    })
                }
                Work::Load(_) => Outcome::Missing,
                Work::Decode(side) => {
                    decoded.push(side);
                    assert!(decoded.len() < 10, "asks again and again");
                    let preview = decode(path, side).unwrap();
                    Outcome::Decoded {
                        fingerprint: preview.fingerprint,
                        bytes: preview.bgra.len() as u64,
                        preview: (preview.width, preview.height),
                    }
                }
            };
            previews.complete(job.id, outcome);
        }
    }
    assert!(previews.is_settled());
    let shown = *previews.paint(asset, pixels).unwrap();
    (decoded, shown)
}

#[test]
fn the_scheduler_is_content_with_the_largest_embedded_preview() {
    let directory = Directory::new();
    let path = directory.file("a.arw", arw(8, &jpeg(600, 400), &thumbnail()));
    assert_eq!(load(&path, 200.), (vec![256], (171, 256)));
    // The first request is made before the size is known.
    assert_eq!(load(&path, 9000.), (vec![4096, 1024], (400, 600)));
}

//! What the app relies on, tested with files encoded here.
#![cfg(target_os = "linux")]

mod support;

use std::{
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    },
    path::Path,
    process::Command,
    sync::atomic::AtomicBool,
    thread,
};

use moxcms::ColorProfile;
use support::{
    CORNERS, Directory, assert_close, assert_corners, corners, decode, exif, jpeg, jpeg_with,
    probe, with_segment,
};
use turbojpeg::{PixelFormat, Subsamp};
use visual_manager_media_linux::{self as media, Format, MediaError, working_bytes};

fn png_with(
    (width, height): (u32, u32),
    color: png::ColorType,
    pixels: &[u8],
    adjust: impl FnOnce(&mut png::Info),
) -> Vec<u8> {
    let mut info = png::Info::with_size(width, height);
    info.color_type = color;
    adjust(&mut info);
    let mut bytes = Vec::new();
    let mut writer = png::Encoder::with_info(&mut bytes, info)
        .unwrap()
        .write_header()
        .unwrap();
    writer.write_image_data(pixels).unwrap();
    writer.finish().unwrap();
    bytes
}

fn png(width: u32, height: u32) -> Vec<u8> {
    png_with(
        (width, height),
        png::ColorType::Rgb,
        &corners(width, height),
        |_| {},
    )
}

#[test]
fn both_formats_probe_and_decode_to_the_same_picture() {
    let directory = Directory::new();
    let progressive = jpeg_with(320, 240, &corners(320, 240), true);
    for (name, format, whole, bytes) in [
        ("a.jpg", Format::Jpeg, false, jpeg(320, 240)),
        ("b.JPEG", Format::Jpeg, true, progressive),
        ("c.png", Format::Png, false, png(320, 240)),
        // The contents decide.
        ("d.png", Format::Jpeg, false, jpeg(320, 240)),
    ] {
        let path = directory.file(name, bytes);
        let probe = probe(&path).unwrap();
        assert_eq!((probe.width, probe.height), (320, 240), "{name}");
        assert_eq!((probe.format, probe.interlaced), (format, whole), "{name}");
        assert!(!probe.has_alpha);
        for side in [320, 200, 100, 64, 16] {
            let pixels = decode(&path, side).unwrap();
            assert_eq!(
                (pixels.width, pixels.height),
                (side, side * 3 / 4),
                "{name}"
            );
            assert_eq!(pixels.fingerprint, probe.fingerprint);
            assert_corners(&pixels, CORNERS);
        }
    }
}

#[test]
fn an_image_is_never_enlarged_nor_empty() {
    let directory = Directory::new();
    let path = directory.file("wide.jpg", jpeg(400, 2));
    let size = |side| decode(&path, side).map(|pixels| (pixels.width, pixels.height));
    assert_eq!(size(u32::MAX), Ok((400, 2)));
    assert_eq!(size(50), Ok((50, 1)));
    assert_eq!(size(0), Ok((1, 1)));
}

#[test]
fn every_exif_orientation_is_applied_to_size_and_pixels() {
    let directory = Directory::new();
    let [red, green, blue, white] = CORNERS;
    for (orientation, expected) in [
        (1, [red, green, blue, white]),
        (2, [green, red, white, blue]),
        (3, [white, blue, green, red]),
        (4, [blue, white, red, green]),
        (5, [red, blue, green, white]),
        (6, [blue, red, white, green]),
        (7, [white, green, blue, red]),
        (8, [green, white, red, blue]),
    ] {
        let exif = exif(orientation);
        let app1 = [b"Exif\0\0", exif.as_slice()].concat();
        let picture = corners(64, 32);
        let png = png_with((64, 32), png::ColorType::Rgb, &picture, |info| {
            info.exif_metadata = Some(exif.into());
        });
        for (name, bytes) in [
            ("a.jpg", with_segment(&jpeg(64, 32), 0xe1, &app1)),
            ("a.png", png),
        ] {
            let path = directory.file(name, bytes);
            let (probe, pixels) = (probe(&path).unwrap(), decode(&path, 64).unwrap());
            let size = if orientation < 5 { (64, 32) } else { (32, 64) };
            assert_eq!((probe.width, probe.height), size, "{name} {orientation}");
            assert_eq!((pixels.width, pixels.height), size, "{name} {orientation}");
            assert_corners(&pixels, expected);
        }
    }
}

#[test]
fn display_p3_is_converted_and_unusable_profiles_are_ignored() {
    let directory = Directory::new();
    let profile = ColorProfile::new_display_p3().encode().unwrap();
    // By the matrices of both spaces, this red of Display P3 is (229, 43, 38) in sRGB.
    let red = [212, 63, 51].repeat(64 * 64);
    let tagged = |profile: &[u8], count| {
        let segment = [b"ICC_PROFILE\0\x01", &[count][..], profile].concat();
        with_segment(&jpeg_with(64, 64, &red, false), 0xe2, &segment)
    };
    let png = png_with((64, 64), png::ColorType::Rgb, &red, |info| {
        info.icc_profile = Some(profile.clone().into());
    });
    let first = |bytes: &[u8]| {
        let pixels = decode(&directory.file("p3.jpg", bytes), 32).unwrap();
        <[u8; 4]>::try_from(&pixels.bgra[..4]).unwrap()
    };
    assert_close(first(&tagged(&profile, 1)), [38, 43, 229, 255]);
    assert_close(first(&png), [38, 43, 229, 255]);
    // Part of a profile is missing, or it is garbage.
    assert_close(first(&tagged(&profile, 2)), [51, 63, 212, 255]);
    assert_close(first(&tagged(&[7; 300], 1)), [51, 63, 212, 255]);
}

#[test]
fn every_kind_of_png_becomes_straight_bgra() {
    let directory = Directory::new();
    let first = |bytes: Vec<u8>| {
        let path = directory.file("kind.png", bytes);
        let alpha = probe(&path).unwrap().has_alpha;
        let pixels = decode(&path, 4).unwrap();
        (alpha, <[u8; 4]>::try_from(&pixels.bgra[..4]).unwrap())
    };
    let plain = |color, pixel: &[u8]| png_with((8, 8), color, &pixel.repeat(64), |_| {});
    use png::ColorType::{Grayscale, GrayscaleAlpha, Indexed, Rgb, Rgba};
    assert_eq!(first(plain(Grayscale, &[90])), (false, [90, 90, 90, 255]));
    assert_eq!(
        first(plain(GrayscaleAlpha, &[90, 40])),
        (true, [90, 90, 90, 40])
    );
    assert_eq!(first(plain(Rgb, &[1, 2, 3])), (false, [3, 2, 1, 255]));
    assert_eq!(
        first(plain(Rgba, &[200, 100, 50, 128])),
        (true, [50, 100, 200, 128])
    );
    let deep = png_with((8, 8), Rgb, &[200, 9, 100, 9, 50, 9].repeat(64), |info| {
        info.bit_depth = png::BitDepth::Sixteen;
    });
    assert_eq!(first(deep), (false, [50, 100, 200, 255]));
    let palette = png_with((8, 8), Indexed, &[1; 64], |info| {
        info.palette = Some(vec![0, 0, 0, 10, 20, 30].into());
        info.trns = Some(vec![255, 77].into());
    });
    assert_eq!(first(palette), (true, [30, 20, 10, 77]));
}

#[test]
fn an_interlaced_png_is_decoded_as_a_whole() {
    let directory = Directory::new();
    // The `png` crate only reads these. One pixel per pass is enough to test it.
    let path = directory.file("adam7.png", include_bytes!("adam7.png"));
    let probe = probe(&path).unwrap();
    assert!(probe.interlaced);
    assert_corners(&decode(&path, probe.width).unwrap(), CORNERS);
    assert_corners(&decode(&path, probe.width / 2).unwrap(), CORNERS);
}

/// Inverted: no cyan, half magenta, full yellow, no black.
fn inks(width: usize, height: usize, progressive: bool) -> Vec<u8> {
    let mut encoder = turbojpeg::Compressor::new().unwrap();
    encoder.set_quality(95).unwrap();
    encoder.set_subsamp(Subsamp::None).unwrap();
    encoder.set_progressive(progressive).unwrap();
    let image = turbojpeg::Image {
        pixels: &*[255, 128, 0, 255].repeat(width * height),
        width,
        pitch: 4 * width,
        height,
        format: PixelFormat::CMYK,
    };
    encoder.compress_to_vec(image).unwrap()
}

#[test]
fn inks_are_converted() {
    let directory = Directory::new();
    for progressive in [false, true] {
        let path = directory.file("cmyk.jpg", inks(64, 64, progressive));
        let pixels = decode(&path, 64).unwrap();
        assert_close(pixels.bgra[..4].try_into().unwrap(), [0, 128, 255, 255]);
    }
}

#[test]
fn a_jpeg_that_is_kept_whole_counts_the_coefficients_of_every_component() {
    let directory = Directory::new();
    let work = |bytes: Vec<u8>| {
        let probed = probe(&directory.file("a.jpg", bytes)).unwrap();
        working_bytes(&probed, 64) - probed.fingerprint.size
    };
    let colors = |progressive| jpeg_with(320, 240, &corners(320, 240), progressive);
    assert_eq!(work(colors(true)) - work(colors(false)), 3 * 2 * 320 * 240);
    let inks = |progressive| inks(320, 240, progressive);
    assert_eq!(work(inks(true)) - work(inks(false)), 4 * 2 * 320 * 240);
    // The rest does not depend on the number of components.
    assert_eq!(work(inks(false)), work(colors(false)));
}

#[test]
fn a_profile_in_as_many_parts_as_there_can_be_is_used() {
    let directory = Directory::new();
    let mut profile = ColorProfile::new_display_p3().encode().unwrap();
    // What follows the profile does not matter.
    profile.resize(profile.len().next_multiple_of(255), 0);
    let red = [212, 63, 51].repeat(64 * 64);
    let mut bytes = jpeg_with(64, 64, &red, false);
    for (part, at) in profile.chunks(profile.len() / 255).zip(1..=u8::MAX).rev() {
        let segment = [&b"ICC_PROFILE\0"[..], &[at, 255], part].concat();
        bytes = with_segment(&bytes, 0xe2, &segment);
    }
    let pixels = decode(&directory.file("a.jpg", bytes), 64).unwrap();
    assert_close(pixels.bgra[..4].try_into().unwrap(), [38, 43, 229, 255]);
}

#[test]
fn a_file_cut_short_is_corrupt_and_one_with_a_tail_is_not() {
    let directory = Directory::new();
    for (name, bytes) in [("a.jpg", jpeg(320, 240)), ("a.png", png(320, 240))] {
        for keep in [0, 1, 30, bytes.len() / 2, bytes.len() - 13] {
            let path = directory.file(name, &bytes[..keep]);
            let error = decode(&path, 64).err();
            // Too short to tell what it was.
            let expected = match keep {
                1 => MediaError::Unsupported,
                _ => MediaError::Corrupt,
            };
            assert_eq!(error, Some(expected), "{name} {keep}");
        }
        let path = directory.file(name, [&bytes[..], b"appended by a camera"].concat());
        assert_corners(&decode(&path, 64).unwrap(), CORNERS);
    }
}

#[test]
fn oddities_that_only_cause_a_warning_are_accepted() {
    let directory = Directory::new();
    let bytes = jpeg(64, 64);
    let end = bytes.len() - 2;
    // Extra bytes before the end marker.
    let odd = [&bytes[..end], &[0, 0, 0, 0], &bytes[end..]].concat();
    assert_corners(
        &decode(&directory.file("odd.jpg", odd), 64).unwrap(),
        CORNERS,
    );
}

#[test]
fn a_header_beyond_the_first_read_is_still_found() {
    let directory = Directory::new();
    let mut bytes = jpeg(64, 32);
    for _ in 0..6 {
        bytes = with_segment(&bytes, 0xe5, &[1; 60_000]);
    }
    let probe = probe(&directory.file("late.jpg", bytes)).unwrap();
    assert_eq!((probe.width, probe.height), (64, 32));
}

#[test]
fn altered_bytes_never_panic() {
    let directory = Directory::new();
    // A fixed sequence, so that a failure can be repeated.
    let mut state = 1_u32;
    let mut random = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as usize
    };
    let progressive = jpeg_with(64, 48, &corners(64, 48), true);
    for original in [jpeg(64, 48), progressive, png(64, 48)] {
        for _ in 0..400 {
            let mut bytes = original.clone();
            for _ in 0..=random() % 4 {
                let at = random() % bytes.len();
                bytes[at] = random() as u8;
            }
            let path = directory.file("altered.png", bytes);
            let _ = (probe(&path), decode(&path, 32));
        }
    }
}

#[test]
fn declared_sizes_are_checked_before_decoding() {
    let directory = Directory::new();
    let mut huge = jpeg(64, 64);
    let frame = huge.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    huge[frame + 5..frame + 9].copy_from_slice(&[0xff; 4]);
    let path = directory.file("huge.jpg", huge);
    assert_eq!(probe(&path).err(), Some(MediaError::TooLarge));
    assert_eq!(decode(&path, 64).err(), Some(MediaError::TooLarge));

    let path = directory.0.join("large.jpg");
    let file = fs::File::create(&path).unwrap();
    file.set_len(media::MAX_ENCODED_BYTES + 1).unwrap();
    assert_eq!(probe(&path).err(), Some(MediaError::TooLarge));
    assert_eq!(decode(&path, 64).err(), Some(MediaError::TooLarge));
}

#[test]
fn only_regular_files_are_opened() {
    let directory = Directory::new();
    let real = directory.file("real.jpg", jpeg(8, 8));
    let link = directory.0.join("link.jpg");
    symlink(&real, &link).unwrap();
    let folder = directory.0.join("folder.jpg");
    fs::create_dir(&folder).unwrap();
    let pipe = directory.0.join("pipe.jpg");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    for path in [link, folder, pipe, directory.file("text.jpg", "text")] {
        assert_eq!(
            probe(&path).err(),
            Some(MediaError::Unsupported),
            "{path:?}"
        );
        assert_eq!(decode(&path, 8).err(), Some(MediaError::Unsupported));
    }
}

#[test]
fn missing_and_unreadable_files_are_unavailable() {
    let directory = Directory::new();
    let missing = directory.0.join("missing.png");
    assert!(matches!(probe(&missing), Err(MediaError::Unavailable(_))));
    let path = directory.file("locked.png", png(8, 8));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    // The superuser may read it anyway.
    if fs::File::open(&path).is_err() {
        assert!(matches!(decode(&path, 8), Err(MediaError::Unavailable(_))));
    }
}

#[test]
fn a_cancelled_call_stops() {
    let directory = Directory::new();
    let path = directory.file("a.png", png(64, 64));
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        media::probe(&path, &cancelled).err(),
        Some(MediaError::Cancelled)
    );
    assert_eq!(
        media::decode(&path, 64, &cancelled).err(),
        Some(MediaError::Cancelled)
    );
}

#[test]
fn threads_can_decode_at_the_same_time() {
    let directory = Directory::new();
    let path = directory.file("a.jpg", jpeg(640, 480));
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| assert_corners(&decode(&path, 100).unwrap(), CORNERS));
        }
    });
}

#[test]
fn names_need_not_be_text() {
    let directory = Directory::new();
    let path = directory.file(OsStr::from_bytes(b"\xff\xfe.jpg"), jpeg(32, 32));
    assert!(media::supported(&path));
    assert_corners(&decode(&path, 32).unwrap(), CORNERS);
    // An extension that is not text names no format.
    assert!(!media::supported(Path::new(OsStr::from_bytes(b"a.jp\xff"))));
    // A RAW file of a kind that nothing here can read.
    for name in ["a.heic", "a.raf"] {
        assert!(!media::supported(Path::new(name)), "{name}");
    }
}

#[test]
fn a_rewrite_changes_the_fingerprint_and_reading_does_not() {
    let directory = Directory::new();
    let path = directory.file("a.png", png(16, 16));
    let before = media::fingerprint(&path).unwrap();
    decode(&path, 16).unwrap();
    assert_eq!(media::fingerprint(&path), Ok(before));
    fs::write(&path, png(16, 17)).unwrap();
    assert_ne!(media::fingerprint(&path), Ok(before));
}

#[test]
fn an_open_file_tells_whether_it_is_still_the_same() {
    let directory = Directory::new();
    // The extension does not matter to it.
    let path = directory.file("a.other", "first");
    let (file, fingerprint) = media::open(&path).unwrap();
    assert_eq!(media::fingerprint(&path), Ok(fingerprint));
    assert_eq!(media::unchanged(&file, fingerprint), Ok(()));
    // Another size, because the clock of the file system may not have moved on.
    fs::write(&path, "longer than before").unwrap();
    assert_eq!(
        media::unchanged(&file, fingerprint),
        Err(MediaError::ChangedWhileReading)
    );

    let link = directory.0.join("link");
    symlink(&path, &link).unwrap();
    for path in [link, directory.0.clone()] {
        let error = media::open(&path).err();
        assert_eq!(error, Some(MediaError::Unsupported), "{path:?}");
    }
}

#[test]
fn the_notes_of_the_camera_are_read_from_both_formats() {
    use visual_manager_media_linux::Origin;
    let directory = Directory::new();
    let picture = corners(64, 32);
    let exif = exif(6);
    let app1 = [b"Exif\0\0", exif.as_slice()].concat();
    let jpeg = with_segment(&jpeg(64, 32), 0xe1, &app1);
    let png = png_with((64, 32), png::ColorType::Rgb, &picture, |info| {
        info.exif_metadata = Some(exif.into());
    });
    let read = |path: &Path| media::details(path, &AtomicBool::new(false));
    for (name, bytes, format) in [("a.jpg", &jpeg, "JPEG"), ("a.png", &png, "PNG")] {
        let path = directory.file(name, bytes);
        let found = read(&path).unwrap();
        assert_eq!((found.width, found.height), (32, 64), "upright");
        assert_eq!(
            (found.format.as_str(), found.origin),
            (format, Origin::Image)
        );
        assert_eq!(found.shot.orientation, Some(6));
        assert_eq!((found.shot.camera(), found.shot.time()), (None, None));
        assert_eq!(found.fingerprint, probe(&path).unwrap().fingerprint);
    }
    let path = directory.file("b.jpg", &jpeg[..20]);
    assert_eq!(read(&path), Err(MediaError::Corrupt));
    let path = directory.file("c.jpg", b"text");
    assert_eq!(read(&path), Err(MediaError::Unsupported));
}

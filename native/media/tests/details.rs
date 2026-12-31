//! What the inspector learns about a file, against files made for it.
#![cfg(target_os = "macos")]

mod support;

use std::{fs, path::Path, sync::atomic::AtomicBool};

use objc2_core_foundation::CFString;
use objc2_core_graphics::{
    CGColorSpace, kCGColorSpaceAdobeRGB1998, kCGColorSpaceDisplayP3,
    kCGColorSpaceGenericGrayGamma2_2, kCGColorSpaceSRGB,
};
use support::{
    Directory, Source, encode,
    raw::{self, ASCII, Entry, LONG, RATIO, SHORT, Tiff},
};
use visual_manager_media::{
    Details, Format, MAX_ENCODED_BYTES, MediaError, Origin, Shot, decode, details, probe,
};

static NEVER: AtomicBool = AtomicBool::new(false);

fn read(path: &Path) -> Details {
    details(path, &NEVER).unwrap()
}

fn text(tag: u16, text: &str) -> Entry {
    let characters = text.bytes().chain([0]).map(u32::from);
    (tag, ASCII, characters.collect())
}

/// What a camera writes, with these entries added to the first directory.
fn notes(tiff: &mut Tiff, orientation: u32, more: &[Entry]) -> u32 {
    let camera = tiff.directory(
        &[
            (0x829a, RATIO, vec![1, 320]),
            (0x829d, RATIO, vec![18, 10]),
            (0x8827, SHORT, vec![125]),
            text(0x9003, "2026:12:18 17:03:22"),
            text(0x9011, "-08:00"),
            (0x920a, RATIO, vec![24, 1]),
            (0xa405, SHORT, vec![36]),
            text(0xa434, "24mm F1.8"),
        ],
        0,
    );
    let place = tiff.directory(
        &[
            text(1, "N"),
            (2, RATIO, vec![37, 1, 47, 1, 0, 1]),
            text(3, "W"),
            (4, RATIO, vec![122, 1, 24, 1, 0, 1]),
        ],
        0,
    );
    let mut main = vec![
        text(0x010f, "Maker"),
        text(0x0110, "Model 1"),
        (0x0112, SHORT, vec![orientation]),
        (0x8769, LONG, vec![camera]),
        (0x8825, LONG, vec![place]),
    ];
    main.extend_from_slice(more);
    main.sort_by_key(|entry| entry.0);
    tiff.directory(&main, 0)
}

fn exif(orientation: u32) -> Vec<u8> {
    let mut tiff = Tiff::new(false);
    let first = notes(&mut tiff, orientation, &[]);
    tiff.finish(first)
}

/// A gray JPEG with these segments after its start.
fn jpeg(width: u32, height: u32, segments: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let rgba = vec![128; (width * height * 4) as usize];
    let plain = encode("public.jpeg", &Source::opaque(width, height, &rgba));
    let mut file = plain[..2].to_vec();
    for (marker, body) in segments {
        file.extend([0xff, *marker]);
        file.extend((body.len() as u16 + 2).to_be_bytes());
        file.extend(body);
    }
    file.extend(&plain[2..]);
    file
}

fn with_exif(width: u32, height: u32, orientation: u32) -> Vec<u8> {
    let body = [b"Exif\0\0", &exif(orientation)[..]].concat();
    jpeg(width, height, &[(0xe1, body)])
}

fn assert_shot(shot: &Shot, orientation: u8) {
    assert_eq!(shot.camera().unwrap(), "Maker Model 1");
    assert_eq!(shot.lens.as_deref(), Some("24mm F1.8"));
    assert_eq!(shot.settings().unwrap(), "1/320 s · ƒ/1.8 · ISO 125");
    assert_eq!(shot.focal().unwrap(), "24 mm (36 mm equivalent)");
    assert_eq!(shot.time().unwrap(), "2026-12-18 17:03:22 (-08:00)");
    assert_eq!(shot.orientation, Some(orientation));
    assert!(shot.has_location);
}

#[test]
fn a_photo_is_described_like_the_portable_reader_would() {
    let directory = Directory::new();
    let bytes = with_exif(60, 40, 6);
    let path = directory.file("a.jpg", &bytes);
    let found = read(&path);
    assert_eq!((found.width, found.height), (40, 60), "upright");
    assert_eq!(
        (found.format.as_str(), found.origin),
        ("JPEG", Origin::Image)
    );
    assert_shot(&found.shot, 6);
    let exif = visual_manager_core::details::exif_in_jpeg(&bytes).unwrap();
    assert_eq!(Shot::parse(exif), found.shot);
    assert!(found.profile.unwrap().contains("sRGB"));
    assert_eq!(found.fingerprint, probe(&path, &NEVER).unwrap().fingerprint);
    assert_eq!(fs::read(&path).unwrap(), bytes, "only read");
    // The place is known to the file, and nobody else.
    let shown = format!("{:?}", read(&path).lines());
    assert!(
        !shown.contains("122") && shown.contains("Location"),
        "{shown}"
    );
}

#[test]
fn what_a_file_does_not_say_is_missing_and_not_made_up() {
    let directory = Directory::new();
    let rgba = vec![200; 30 * 20 * 4];
    for (kind, name, format) in [
        ("public.png", "a.png", "PNG"),
        ("public.heic", "a.heic", "HEIC"),
        ("public.tiff", "a.tiff", "TIFF"),
        ("com.compuserve.gif", "a.gif", "GIF"),
    ] {
        let mut source = Source::opaque(30, 20, &rgba);
        source.orientation = matches!(format, "HEIC" | "TIFF").then_some(8);
        let found = read(&directory.file(name, encode(kind, &source)));
        assert_eq!(found.format, format);
        let expected = match source.orientation {
            Some(_) => (20, 30),
            None => (30, 20),
        };
        assert_eq!((found.width, found.height), expected, "{format}");
        let shot = &found.shot;
        assert_eq!(
            (shot.camera(), shot.settings(), shot.time()),
            (None, None, None)
        );
        assert!(!shot.has_location);
    }
}

#[test]
fn a_raw_file_tells_its_preview_from_its_sensor() {
    let directory = Directory::new();
    let preview = jpeg(600, 400, &[]);
    let thumbnail = jpeg(160, 120, &[]);
    let path = directory.file("a.arw", raw::arw(8, &preview, &thumbnail));
    let found = read(&path);
    assert_eq!(found.format, "ARW RAW");
    assert_eq!((found.width, found.height), (400, 600));
    let raw = Some((2648, 3968));
    assert_eq!(found.origin, Origin::Embedded { raw, previews: 1 });
    assert_eq!(found.shot.camera().unwrap(), "Maker Model 1");
    // The same size that the canvas gets.
    let probe = probe(&path, &NEVER).unwrap();
    assert_eq!((probe.width, probe.height), (found.width, found.height));
    assert_eq!(probe.format, Format::Raw);

    let bare = directory.file("b.arw", raw::arw(1, &jpeg(160, 120, &[]), &thumbnail));
    assert_eq!(details(&bare, &NEVER), Err(MediaError::Unsupported));
    let photo = directory.file("c.dng", with_exif(60, 40, 1));
    assert_eq!(read(&photo).origin, Origin::Image, "only named like one");
}

#[test]
fn a_huge_tiff_with_its_directory_far_behind_is_not_read_whole() {
    let directory = Directory::new();
    let mut tiff = Tiff::new(true);
    // Behind everything that is read at once.
    tiff.bytes.resize(5 << 20, 0);
    let first = notes(
        &mut tiff,
        3,
        &[
            (256, LONG, vec![9_000]),
            (257, LONG, vec![7_000]),
            (258, SHORT, vec![8]),
        ],
    );
    let path = directory.file("a.tif", tiff.finish(first));
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(MAX_ENCODED_BYTES + 1).unwrap();
    // This one has to read all of it.
    assert_eq!(probe(&path, &NEVER), Err(MediaError::TooLarge));
    let found = read(&path);
    assert_eq!((found.width, found.height), (9_000, 7_000));
    assert_shot(&found.shot, 3);
}

#[test]
fn damage_and_changes_are_errors_and_cancelling_stops() {
    let directory = Directory::new();
    let bytes = with_exif(60, 40, 1);
    for (name, length) in [("empty.jpg", 0), ("start.jpg", 20)] {
        let path = directory.file(name, &bytes[..length]);
        let error = details(&path, &NEVER).unwrap_err();
        assert!(
            matches!(error, MediaError::Corrupt | MediaError::Unsupported),
            "{name}: {error:?}"
        );
    }
    let path = directory.file("a.jpg", &bytes);
    let cancelled = AtomicBool::new(true);
    assert_eq!(details(&path, &cancelled), Err(MediaError::Cancelled));
    let missing = details(&directory.path("b.jpg"), &NEVER);
    assert!(matches!(missing, Err(MediaError::Unavailable(_))));
    let note = directory.file("a.txt", "text");
    assert_eq!(details(&note, &NEVER), Err(MediaError::Unsupported));
}

const SRGB: &str = "sRGB IEC61966-2.1";
const ADOBE: &str = "Adobe RGB (1998)";
const UNUSABLE: &str = "sRGB IEC61966-2.1 (embedded profile not usable)";

/// The profile that CoreGraphics has for a color space.
fn icc(name: &'static CFString) -> Vec<u8> {
    let space = CGColorSpace::with_name(Some(name)).unwrap();
    CGColorSpace::icc_data(Some(&space)).unwrap().to_vec()
}

fn display_p3() -> Vec<u8> {
    // SAFETY: an immutable string exported by CoreGraphics.
    icc(unsafe { kCGColorSpaceDisplayP3 })
}

/// A JPEG with the same red in all its pixels, which has other colors in other
/// spaces, and with these segments and no others.
fn red(width: u32, height: u32, segments: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let rgb = [200, 60, 40].repeat((width * height) as usize);
    let mut plain = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut plain, 95)
        .encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
        .unwrap();
    let mut file = plain[..2].to_vec();
    for (marker, body) in segments {
        file.extend([0xff, *marker]);
        file.extend((body.len() as u16 + 2).to_be_bytes());
        file.extend(body);
    }
    file.extend(&plain[2..]);
    file
}

fn part(at: u8, count: u8, profile: &[u8]) -> (u8, Vec<u8>) {
    let body = [b"ICC_PROFILE\0", &[at, count][..], profile].concat();
    (0xe2, body)
}

/// The name that is shown, and the color that is drawn.
fn seen(directory: &Directory, name: &str, bytes: &[u8]) -> (Option<String>, [u8; 3]) {
    let path = directory.file(name, bytes);
    let pixels = decode(&path, 256, &NEVER).unwrap();
    let color = [pixels.bgra[2], pixels.bgra[1], pixels.bgra[0]];
    (read(&path).profile, color)
}

#[test]
fn the_profile_of_a_raw_preview_is_the_one_it_is_drawn_with() {
    let directory = Directory::new();
    let thumbnail = red(160, 120, &[]);
    let p3 = display_p3();
    // SAFETY: immutable strings exported by CoreGraphics.
    let (srgb, adobe, gray) = unsafe {
        (
            icc(kCGColorSpaceSRGB),
            icc(kCGColorSpaceAdobeRGB1998),
            icc(kCGColorSpaceGenericGrayGamma2_2),
        )
    };
    let nameless = {
        let mut profile = p3.clone();
        let at = profile.windows(4).position(|tag| tag == b"desc").unwrap();
        profile[at..at + 4].copy_from_slice(b"none");
        profile
    };
    let (one, two) = p3.split_at(p3.len() / 2);
    let notes = {
        let small = red(16, 16, &[part(1, 1, &p3)]);
        [b"Exif\0\0", &exif(1)[..], &small].concat()
    };

    let (as_srgb, as_adobe, as_p3) = ([201, 61, 40], [233, 58, 34], [219, 43, 23]);
    let own = |name, color| [(name, color); 2];
    let flag = [(SRGB, as_srgb), (ADOBE, as_adobe)];
    for (what, segments, [srgb_flag, adobe_flag]) in [
        ("none", vec![], flag),
        ("P3", vec![part(1, 1, &p3)], own("Display P3", as_p3)),
        ("sRGB", vec![part(1, 1, &srgb)], own(SRGB, as_srgb)),
        ("Adobe RGB", vec![part(1, 1, &adobe)], own(ADOBE, as_adobe)),
        (
            "in parts",
            vec![part(1, 2, one), part(2, 2, two)],
            own("Display P3", as_p3),
        ),
        (
            "without a name",
            vec![part(1, 1, &nameless)],
            own("Embedded, without a name", as_p3),
        ),
        (
            "garbage",
            vec![part(1, 1, &[0x41; 500])],
            own(UNUSABLE, as_srgb),
        ),
        ("empty", vec![part(1, 1, &[])], own(UNUSABLE, as_srgb)),
        ("cut short", vec![part(1, 1, one)], own(UNUSABLE, as_srgb)),
        ("for gray", vec![part(1, 1, &gray)], own(UNUSABLE, as_srgb)),
        // Neither of these is about the pixels.
        ("in the thumbnail", vec![(0xe1, notes)], flag),
        ("in a comment", vec![(0xfe, part(1, 1, &p3).1)], flag),
    ] {
        let preview = red(600, 400, &segments);
        let near = |(name, color): (Option<String>, [u8; 3]), expected: (&str, [u8; 3])| {
            // macOS 15 knows this profile by what is in it, and names it.
            let is_known = what == "without a name" && name.as_deref() == Some("Display P3");
            assert!(
                is_known || name.as_deref() == Some(expected.0),
                "{what}: {name:?} instead of {:?}",
                expected.0
            );
            let is_near = (0..3).all(|at| color[at].abs_diff(expected.1[at]) <= 3);
            assert!(is_near, "{what}: {color:?} instead of {:?}", expected.1);
        };
        let dng = |space| raw::dng(1, &[&preview], space);
        near(seen(&directory, "a.dng", &dng(2)), srgb_flag);
        near(seen(&directory, "b.dng", &dng(3)), adobe_flag);
        // This one has no flag, which means sRGB.
        let arw = raw::arw(1, &preview, &thumbnail);
        near(seen(&directory, "c.arw", &arw), srgb_flag);
    }

    // The same as for the picture on its own.
    let photo = red(600, 400, &[part(1, 1, &p3)]);
    let arw = raw::arw(6, &photo, &thumbnail);
    assert_eq!(
        seen(&directory, "a.jpg", &photo),
        seen(&directory, "a.arw", &arw)
    );
}

#[test]
fn a_raw_preview_said_to_be_in_prophoto_rgb_is_not_simply_called_srgb() {
    let directory = Directory::new();
    let named = |preview: &[u8]| {
        let path = directory.file("a.dng", raw::dng(1, &[preview], 4));
        read(&path).profile
    };
    assert_eq!(
        named(&red(600, 400, &[])).as_deref(),
        Some("sRGB IEC61966-2.1 (the file says ProPhoto RGB)")
    );
    let tagged = red(600, 400, &[part(1, 1, &display_p3())]);
    assert_eq!(named(&tagged).as_deref(), Some("Display P3"));
}

#[test]
fn the_largest_of_several_raw_previews_is_described() {
    let directory = Directory::new();
    let p3 = red(1200, 800, &[part(1, 1, &display_p3())]);
    let plain = red(600, 400, &[]);
    for previews in [[&p3[..], &plain], [&plain, &p3]] {
        let path = directory.file("a.dng", raw::dng(1, &previews, 3));
        let found = read(&path);
        assert_eq!(found.width, 1200);
        assert!(matches!(found.origin, Origin::Embedded { previews: 2, .. }));
        assert_eq!(found.profile.as_deref(), Some("Display P3"));
    }
    let large = red(1200, 800, &[]);
    let small = red(600, 400, &[part(1, 1, &display_p3())]);
    let path = directory.file("a.dng", raw::dng(1, &[&small, &large], 3));
    assert_eq!(read(&path).profile.as_deref(), Some(ADOBE));
}

#[test]
fn a_profile_far_into_a_raw_preview_is_found_or_said_to_be_unknown() {
    let directory = Directory::new();
    let named = |preview: &[u8]| {
        let path = directory.file("a.dng", raw::dng(1, &[preview], 2));
        read(&path).profile
    };
    let mut segments = vec![(0xe3, vec![0; 65_000]); 10];
    segments.push(part(1, 1, &display_p3()));
    assert_eq!(
        named(&red(600, 400, &segments)).as_deref(),
        Some("Display P3")
    );

    // More than is read, between the size and the pixels.
    let mut preview = red(600, 400, &[]);
    let pixels = preview
        .windows(2)
        .position(|at| at == [0xff, 0xda])
        .unwrap();
    let filler = [&[0xff, 0xe3, 0xff, 0xff][..], &[0; 0xfffd]].concat();
    preview.splice(pixels..pixels, filler.repeat(70));
    assert_eq!(named(&preview), None, "nothing is claimed about the rest");
}

/// CoreGraphics uses a profile of its own for one that means the same, so that the
/// bytes differ.
#[test]
fn a_raw_preview_profile_in_use_is_not_called_unusable() {
    let directory = Directory::new();
    let p3 = display_p3();
    let changed = |at: usize| {
        let mut profile = p3.clone();
        profile[at] ^= 1;
        profile
    };
    let padded = [&p3[..], &[0; 2]].concat();
    let sized = |size: usize| [&(size as u32).to_be_bytes(), &p3[4..]].concat();
    let half = p3.len() / 2;
    let cases = [
        ("padding", vec![part(1, 1, &padded)]),
        ("no size", vec![part(1, 1, &sized(0))]),
        ("a short size", vec![part(1, 1, &sized(p3.len() - 4))]),
        ("intent", vec![part(1, 1, &changed(67))]),
        ("flags", vec![part(1, 1, &changed(47))]),
        ("identifier", vec![part(1, 1, &changed(84))]),
        ("twice", vec![part(1, 1, &p3), part(1, 1, &p3)]),
        (
            "two parts",
            vec![part(1, 2, &p3[..half]), part(2, 2, &p3[half..])],
        ),
    ];
    for (what, segments) in cases {
        let preview = red(600, 400, &segments);
        let (name, color) = seen(&directory, "a.dng", &raw::dng(1, &[&preview], 3));
        assert_eq!(name.as_deref(), Some("Display P3"), "{what}");
        assert_eq!(color, [219, 43, 23], "{what}");
    }
}

#[test]
fn the_name_of_a_profile_does_not_depend_on_what_else_is_open() {
    let directory = Directory::new();
    // One letter of the copyright: macOS does not know this profile.
    let mut own = display_p3();
    own[340] ^= 1;
    let mut other = own.clone();
    other[67] ^= 1;
    let preview = red(600, 400, &[part(1, 1, &own)]);
    let path = directory.file("a.dng", raw::dng(1, &[&preview], 2));
    let data = objc2_core_foundation::CFData::from_bytes(&other);
    // SAFETY: the data is a whole profile.
    let open = unsafe { CGColorSpace::with_icc_data(Some(&data)) }.unwrap();
    assert_eq!(read(&path).profile.as_deref(), Some("Display P3"));
    drop(open);
    assert_eq!(read(&path).profile.as_deref(), Some("Display P3"));
}

#[test]
fn a_raw_preview_whose_header_ends_after_the_first_read_is_described() {
    let directory = Directory::new();
    let plain = red(600, 400, &[]);
    let pixels = plain.windows(2).position(|at| at == [0xff, 0xda]).unwrap();
    for short in 1..=16 {
        let mut missing = 256 * 1024 - short - pixels;
        let mut filler = Vec::new();
        while missing > 0 {
            let size = if missing > 65_000 { 60_000 } else { missing };
            filler.extend([0xff, 0xe3]);
            filler.extend((size as u16 - 2).to_be_bytes());
            filler.resize(filler.len() + size - 4, 0);
            missing -= size;
        }
        let mut preview = plain.clone();
        preview.splice(pixels..pixels, filler);
        let path = directory.file("a.dng", raw::dng(1, &[&preview], 3));
        assert_eq!(read(&path).profile.as_deref(), Some(ADOBE), "{short}");
    }
}

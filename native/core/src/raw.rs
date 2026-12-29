//! Finds the JPEG previews that cameras and converters store in RAW files.
//!
//! The RAW image itself is never developed. ImageIO could return an embedded
//! preview as well, but it needs the whole file in memory for that, and a
//! preview of another shape than the image is not told apart.

use std::path::Path;

use crate::{
    details::{Details, Origin, Shot},
    identity::Fingerprint,
    media::{MAX_SOURCE_PIXELS, MediaError, same_shape},
    tiff::{Directory, Entry, ReadAt, Tiff},
};

/// Smaller previews are not shown as the image. The usual 160 by 120 thumbnail
/// has black bars, because its shape is fixed.
const MIN_SIDE: u32 = 256;
/// More than a JPEG of 102 megapixels takes at the best quality.
const MAX_PREVIEW_BYTES: u32 = 64 * 1024 * 1024;
/// Directories looked at, which ends cycles together with skipping known ones.
const MAX_DIRECTORIES: usize = 32;
/// Up to this size a 4:3 preview may be one of fixed shape, too.
const MAX_FIXED_SIDE: u32 = 640;
/// Previews tried for one picture while they turn out to be damaged. Each can take
/// seconds, and different ones may share their pixels.
const MAX_ATTEMPTS: usize = 3;
/// JPEG segments before the one with the size.
const MAX_SEGMENTS: usize = 64;

const WIDTH: u16 = 256;
const HEIGHT: u16 = 257;
const COMPRESSION: u16 = 259;
const PHOTOMETRIC: u16 = 262;
const STRIP_OFFSETS: u16 = 273;
const MAKE: u16 = 271;
const MODEL: u16 = 272;
const ORIENTATION: u16 = 274;
const STRIP_LENGTHS: u16 = 279;
const SUBDIRECTORIES: u16 = 330;
const JPEG_OFFSET: u16 = 513;
const JPEG_LENGTH: u16 = 514;
const EXIF: u16 = 34665;
const TIME: u16 = 0x9003;
const FRACTION: u16 = 0x9291;
const INTEROPERABILITY: u16 = 40965;
const PREVIEW_COLOR_SPACE: u16 = 50970;

/// A baseline or progressive JPEG inside the file. The size is as stored,
/// before orientation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preview {
    pub offset: u64,
    pub length: u64,
    pub width: u32,
    pub height: u32,
    /// Its colors are Adobe RGB unless the JPEG has a profile that says otherwise.
    pub adobe_rgb: bool,
    /// The file says that they are ProPhoto RGB. They are shown as sRGB all the same,
    /// so whoever names their colors has to say so.
    pub prophoto_rgb: bool,
    /// A decoder keeps all of it in memory, because no scan completes any part of it:
    /// it is progressive, or its first scan has only some of the components.
    pub kept_whole: bool,
}

impl Preview {
    pub fn side(&self) -> u32 {
        self.width.max(self.height)
    }
}

pub struct Raw {
    /// An EXIF orientation, 1 to 8, that applies to every preview.
    pub orientation: u8,
    /// From smallest to largest, never empty, and all of the same shape.
    pub previews: Vec<Preview>,
    /// Bytes read to find them.
    pub read: usize,
    /// The size of the RAW image before orientation, or zeros if it is not known.
    pub image: (u32, u32),
}

impl Raw {
    /// The size of the largest preview after orientation.
    pub fn shown(&self) -> (u32, u32) {
        let largest = self.largest();
        self.upright((largest.width, largest.height))
    }

    fn upright(&self, (width, height): (u32, u32)) -> (u32, u32) {
        match self.orientation {
            5..=8 => (height, width),
            _ => (width, height),
        }
    }

    /// How to draw a preview, whose own profile, even a damaged one, counts more than
    /// what the RAW file says about its colors.
    pub fn drawing(&self, preview: Preview, has_profile: bool) -> Drawing {
        Drawing {
            orientation: self.orientation,
            adobe_rgb: preview.adobe_rgb && !has_profile,
        }
    }

    pub fn largest(&self) -> Preview {
        *self.previews.last().expect("never empty")
    }

    /// The most that is read to show one of them. A smaller one may take more bytes
    /// than the largest.
    pub fn encoded_bytes(&self) -> u64 {
        let longest = self.previews.iter().map(|preview| preview.length).max();
        self.read as u64 + longest.unwrap_or(0)
    }

    /// The previews to try, in this order: the smallest ones with at least this many
    /// pixels on their longest side, and at last the largest.
    pub fn covering(&self, side: u32) -> impl Iterator<Item = Preview> {
        let enough = |preview: &Preview| preview.side() >= side;
        let first = self.previews.iter().position(enough);
        let last = self.previews.len() - 1;
        let enough = &self.previews[first.unwrap_or(last)..last];
        let smallest = enough.iter().take(MAX_ATTEMPTS - 1);
        smallest.chain([&self.previews[last]]).copied()
    }
}

/// How to draw a decoded picture.
#[derive(Clone, Copy)]
pub struct Drawing {
    /// An EXIF orientation, 1 to 8, that still has to be applied.
    pub orientation: u8,
    /// What colors without a profile mean. They are sRGB otherwise.
    pub adobe_rgb: bool,
}

impl Drawing {
    pub const PLAIN: Self = Self {
        orientation: 1,
        adobe_rgb: false,
    };
}

/// When and with what a picture was taken. It has no `Debug`, because it is private.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Capture {
    /// As in EXIF, in the local time of the camera.
    pub time: Option<String>,
    pub fraction: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub content_identifier: Option<String>,
}

/// Whether the file is named like a RAW file. Its contents look like any TIFF.
pub fn is_raw(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["arw", "dng"]
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// Finds the previews, or returns nothing if the file is not a TIFF. It is
/// unsupported without a usable preview, and corrupt if there would be one but
/// the file ends before it.
pub fn locate(file: &dyn ReadAt, size: u64) -> Result<Option<Raw>, MediaError> {
    let Some((mut tiff, first)) = Tiff::open(file, size)? else {
        return Ok(None);
    };
    let main = tiff.directory(first)?;
    let orientation = match first_integer(&mut tiff, main.get(ORIENTATION))? {
        Some(value @ 1..=8) => value as u8,
        _ => 1,
    };
    let adobe_rgb = shot_in_adobe_rgb(&mut tiff, &main)?;

    let mut previews = Vec::new();
    let mut damaged = None;
    let mut known = vec![first];
    let mut directories = vec![main];
    let mut image = (0, 0);
    while let Some(directory) = directories.pop() {
        let mut length = |tag| match self::known(first_integer(&mut tiff, directory.get(tag))) {
            Ok(value) => Ok(value.flatten().unwrap_or(0)),
            Err(error) => Err(error),
        };
        // The RAW image is the largest of all.
        image = image.max((length(WIDTH)?, length(HEIGHT)?));
        match preview(&mut tiff, &directory, adobe_rgb) {
            Ok(Some(preview)) => add(&mut previews, preview),
            Ok(None) => {}
            Err(error @ MediaError::Corrupt) => damaged = Some(error),
            Err(error) => return Err(error),
        }
        let mut offsets = vec![directory.next];
        if let Some(entry) = directory.get(SUBDIRECTORIES) {
            match tiff.integers(entry, MAX_DIRECTORIES as u32) {
                Ok(more) => offsets.extend(more),
                Err(error @ MediaError::Corrupt) => damaged = Some(error),
                Err(error) => return Err(error),
            }
        }
        for offset in offsets {
            if offset == 0 || known.contains(&offset) || known.len() == MAX_DIRECTORIES {
                continue;
            }
            known.push(offset);
            match tiff.directory(offset) {
                Ok(directory) => directories.push(directory),
                Err(error @ MediaError::Corrupt) => damaged = Some(error),
                Err(error) => return Err(error),
            }
        }
    }

    previews.sort_by_key(|preview| (preview.side(), preview.length));
    let Some(largest) = previews.last().copied() else {
        return Err(damaged.unwrap_or(MediaError::Unsupported));
    };
    let shape = (largest.width, largest.height);
    if largest.side() <= MAX_FIXED_SIDE && same_shape(shape, (4, 3)) && !is_near(shape, image) {
        // It has black bars.
        return Err(MediaError::Unsupported);
    }
    previews.retain(|preview| same_shape((preview.width, preview.height), shape));
    Ok(Some(Raw {
        orientation,
        previews,
        read: tiff.total,
        image,
    }))
}

/// Adds a preview, unless another directory has named the same JPEG. If they do not
/// agree about its length, the longer one has all of it, and more does no harm.
fn add(previews: &mut Vec<Preview>, preview: Preview) {
    match previews.iter_mut().find(|it| it.offset == preview.offset) {
        Some(known) if known.length < preview.length => *known = preview,
        Some(_) => {}
        None => previews.push(preview),
    }
}

/// Whether an image of this size, if it is known, has about the same shape. Its
/// borders are often left out of a preview.
fn is_near(shape: (u32, u32), image: (u32, u32)) -> bool {
    let ratio = |(width, height): (u32, u32)| f64::from(width) / f64::from(height);
    image.0 == 0 || image.1 == 0 || (ratio(image) / ratio(shape) - 1.0).abs() < 0.05
}

/// Reads when and with which camera the picture was taken. What is damaged or
/// missing is left out.
pub fn capture(file: &dyn ReadAt, size: u64) -> Result<Capture, MediaError> {
    let mut capture = Capture::default();
    let Some((mut tiff, first)) = known(Tiff::open(file, size))?.flatten() else {
        return Ok(capture);
    };
    let Some(main) = known(tiff.directory(first))? else {
        return Ok(capture);
    };
    let text = |tiff: &mut Tiff, directory: &Directory, tag| match directory.get(tag) {
        Some(entry) => known(tiff.text(entry)).map(Option::flatten),
        None => Ok(None),
    };
    capture.make = text(&mut tiff, &main, MAKE)?;
    capture.model = text(&mut tiff, &main, MODEL)?;
    if let Some(exif) = follow(&mut tiff, &main, EXIF)? {
        capture.time = text(&mut tiff, &exif, TIME)?;
        capture.fraction = text(&mut tiff, &exif, FRACTION)?;
    }
    Ok(capture)
}

/// What the inspector says about a RAW file. `profile` names the one of its largest
/// preview. The notes of the camera are read here, and what is damaged is left out.
pub fn describe(
    raw: &Raw,
    path: &Path,
    file: &dyn ReadAt,
    fingerprint: Fingerprint,
    profile: Option<String>,
) -> Result<Details, MediaError> {
    let (width, height) = raw.shown();
    let sensor = Some(raw.image).filter(|image| image.0 > 0 && image.1 > 0);
    let kind = path.extension().unwrap_or_default().to_string_lossy();
    Ok(Details {
        fingerprint,
        format: format!("{} RAW", kind.to_uppercase()),
        width,
        height,
        origin: Origin::Embedded {
            raw: sensor.map(|image| raw.upright(image)),
            previews: raw.previews.len(),
        },
        profile,
        shot: shot(file, fingerprint.size)?,
        video: None,
    })
}

fn shot(file: &dyn ReadAt, size: u64) -> Result<Shot, MediaError> {
    let Some((mut tiff, _)) = Tiff::open(file, size)? else {
        return Ok(Shot::default());
    };
    let mut failed = None;
    let shot = Shot::read(&mut |at, length| match tiff.bytes(at, length) {
        Ok(bytes) => Some(bytes.to_vec()),
        Err(error) => {
            // What is damaged is left out, but a disk that fails is no gap.
            if error != MediaError::Corrupt {
                failed.get_or_insert(error);
            }
            None
        }
    });
    failed.map_or(Ok(shot), Err)
}

/// Turns damage into nothing, but keeps the failure to read.
pub fn known<T>(result: Result<T, MediaError>) -> Result<Option<T>, MediaError> {
    match result {
        Err(MediaError::Corrupt) => Ok(None),
        other => other.map(Some),
    }
}

pub fn first_integer(tiff: &mut Tiff, entry: Option<Entry>) -> Result<Option<u32>, MediaError> {
    let values = entry.map(|entry| tiff.integers(entry, 1)).transpose()?;
    Ok(values.and_then(|values| values.first().copied()))
}

/// The preview a directory describes, unless it describes something else.
fn preview(
    tiff: &mut Tiff,
    directory: &Directory,
    shot_in_adobe_rgb: bool,
) -> Result<Option<Preview>, MediaError> {
    let mut value = |tag| first_integer(tiff, directory.get(tag));
    // Old and new style JPEG. The latter also stands for lossless RAW data.
    if !matches!(value(COMPRESSION)?, Some(6 | 7)) {
        return Ok(None);
    }
    // Gray, RGB or YCbCr rather than sensor data.
    if !matches!(value(PHOTOMETRIC)?, None | Some(1 | 2 | 6)) {
        return Ok(None);
    }
    // More than one strip counts as none.
    let place = match (value(JPEG_OFFSET)?, value(JPEG_LENGTH)?) {
        (Some(offset), Some(length)) => Some((offset, length)),
        _ => value(STRIP_OFFSETS)?.zip(value(STRIP_LENGTHS)?),
    };
    let color_space = value(PREVIEW_COLOR_SPACE)?;
    let Some((offset, length)) = place else {
        return Ok(None);
    };
    if length > MAX_PREVIEW_BYTES {
        return Ok(None);
    }
    let (offset, length) = (u64::from(offset), u64::from(length));
    let Some((width, height, kept_whole)) = jpeg_size(tiff, offset, length)? else {
        return Ok(None);
    };
    let fits = u64::from(width) * u64::from(height) <= MAX_SOURCE_PIXELS;
    Ok((fits && width.max(height) >= MIN_SIDE).then_some(Preview {
        offset,
        length,
        width,
        height,
        adobe_rgb: color_space.map_or(shot_in_adobe_rgb, |space| space == 3),
        prophoto_rgb: color_space == Some(4),
        kept_whole,
    }))
}

/// The size of an 8-bit gray or color JPEG that the decoders accept, and whether it
/// is kept whole, or nothing for lossless RAW data and whatever else is there.
fn jpeg_size(
    tiff: &mut Tiff,
    start: u64,
    length: u64,
) -> Result<Option<(u32, u32, bool)>, MediaError> {
    let end = start + length;
    // All of it has to be in the file, not only the part that is read here.
    if end > tiff.size {
        return Err(MediaError::Corrupt);
    }
    if length < 4 {
        return Ok(None);
    }
    if tiff.bytes(start, 2)? != [0xff, 0xd8] {
        return Ok(None);
    }
    let mut at = start + 2;
    let mut frame = None;
    for _ in 0..MAX_SEGMENTS {
        if at + 10 > end {
            break;
        }
        let bytes = match tiff.bytes(at, 10) {
            // Enough was read of this file, but the size is known.
            Err(MediaError::Corrupt) if frame.is_some() => break,
            bytes => bytes?,
        };
        let bytes: [u8; 10] = bytes.try_into().expect("ten bytes");
        let pair = |index| u32::from(u16::from_be_bytes([bytes[index], bytes[index + 1]]));
        match bytes[..2] {
            [0xff, 0xff] => at += 1,
            // These have no length, so what follows is the next marker.
            [0xff, 0x01 | 0xd0..=0xd7] => at += 2,
            [0xff, kind @ 0xc0..=0xc2] if frame.is_none() => {
                let (height, width, components) = (pair(5), pair(7), bytes[9]);
                let known = bytes[4] == 8 && matches!(components, 1 | 3);
                if !known || width == 0 || height == 0 {
                    return Ok(None);
                }
                if kind == 0xc2 {
                    return Ok(Some((width, height, true)));
                }
                frame = Some((width, height, components));
                at += 2 + u64::from(pair(2));
            }
            [0xff, 0xda] if let Some((width, height, components)) = frame => {
                return Ok(Some((width, height, bytes[4] < components)));
            }
            // Other encodings, pixels before a size, or no marker that belongs here.
            [0xff, 0x00 | 0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xda] => break,
            [0xff, _] if pair(2) >= 2 => at += 2 + u64::from(pair(2)),
            _ => break,
        }
    }
    // Without a look at its first scan it may need the most.
    Ok(frame.map(|(width, height, _)| (width, height, true)))
}

/// Whether the camera was set to Adobe RGB, which it records by the name of an
/// interoperability rule. Damage here is no reason to give up the preview, but a
/// disk that fails is no answer.
fn shot_in_adobe_rgb(tiff: &mut Tiff, main: &Directory) -> Result<bool, MediaError> {
    let mut rules = None;
    if let Some(exif) = follow(tiff, main, EXIF)? {
        rules = follow(tiff, &exif, INTEROPERABILITY)?;
    }
    let Some(rule) = rules.and_then(|rules| rules.get(1)) else {
        return Ok(false);
    };
    let name = known(tiff.text(rule))?.flatten();
    Ok(name.as_deref() == Some("R03"))
}

/// The directory that an entry refers to, unless it is missing or damaged.
fn follow(
    tiff: &mut Tiff,
    directory: &Directory,
    tag: u16,
) -> Result<Option<Directory>, MediaError> {
    match known(first_integer(tiff, directory.get(tag)))?.flatten() {
        Some(offset) => known(tiff.directory(offset)),
        None => Ok(None),
    }
}

#[cfg(test)]
#[path = "../tests/support/raw.rs"]
#[allow(dead_code)]
mod fixtures;

#[cfg(test)]
mod tests {
    use super::{
        fixtures::{LONG, SHORT, Tiff as Builder, arw, dng, in_scans, jpeg, misleading, sharing},
        *,
    };
    use crate::tiff::MAX_TOTAL;
    use std::{cell::Cell, io};

    /// A file in memory that checks what is read of it.
    struct Memory<'a> {
        bytes: &'a [u8],
        read: Cell<usize>,
    }

    impl ReadAt for Memory<'_> {
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            let end = offset + buffer.len() as u64;
            assert!(end <= self.bytes.len() as u64, "read beyond the end");
            buffer.copy_from_slice(&self.bytes[offset as usize..end as usize]);
            self.read.set(self.read.get() + buffer.len());
            assert!(self.read.get() <= MAX_TOTAL, "read too much");
            Ok(buffer.len())
        }
    }

    fn find(bytes: &[u8]) -> Result<Option<Raw>, MediaError> {
        let read = Cell::new(0);
        locate(&Memory { bytes, read }, bytes.len() as u64)
    }

    fn sizes(bytes: &[u8]) -> Vec<(u32, u32)> {
        let raw = find(bytes).unwrap().unwrap();
        let size = |preview: &Preview| (preview.width, preview.height);
        raw.previews.iter().map(size).collect()
    }

    #[test]
    fn a_raw_file_is_known_by_its_extension() {
        for (name, expected) in [
            ("a.arw", true),
            ("a.b.DNG", true),
            ("arw", false),
            (".dng", false),
            ("a.arw.jpg", false),
            ("a.raf", false),
        ] {
            assert_eq!(is_raw(Path::new(name)), expected, "{name}");
        }
    }

    #[test]
    fn previews_are_found_wherever_a_camera_or_converter_puts_them() {
        let (large, small, boxed) = (jpeg(600, 400), jpeg(300, 200), jpeg(400, 300));
        assert_eq!(sizes(&arw(8, &large, &boxed)), [(600, 400)]);
        assert_eq!(sizes(&arw(1, &small, &large)), [(300, 200), (600, 400)]);
        let both = dng(6, &[&large, &small], 3);
        assert_eq!(sizes(&both), [(300, 200), (600, 400)]);
        let raw = find(&both).unwrap().unwrap();
        assert_eq!(raw.orientation, 6);
        assert!(raw.previews.iter().all(|preview| preview.adobe_rgb));
        let side = |side| raw.covering(side).next().unwrap().side();
        assert_eq!(
            [side(1), side(300), side(301), side(9000)],
            [300, 300, 600, 600]
        );
    }

    #[test]
    fn a_preview_counts_once_however_many_directories_name_it() {
        let preview = jpeg(600, 400);
        let whole = preview.len();
        let data = [&preview[..], &[0; 100]].concat();
        // The JPEG says itself where it ends, so the longest part has all of it.
        for lengths in [
            [whole; 3],
            [whole - 9, whole, 700],
            [whole + 100, whole, 700],
        ] {
            let parts = lengths.map(|length| (0, length));
            let raw = find(&sharing(&data, &parts)).unwrap().unwrap();
            assert_eq!(raw.previews.len(), 1);
            let longest = lengths.into_iter().max().unwrap();
            assert_eq!(raw.largest().length, longest as u64);
        }
    }

    #[test]
    fn only_a_few_previews_are_tried_and_the_largest_is_one_of_them() {
        let previews = [300, 330, 360, 390, 420].map(|width| jpeg(width, width / 3 * 2));
        let bytes = dng(1, &previews.each_ref().map(|preview| &preview[..]), 2);
        let raw = find(&bytes).unwrap().unwrap();
        let tried = |side| -> Vec<_> { raw.covering(side).map(|it| it.side()).collect() };
        assert_eq!(tried(1), [300, 330, 420]);
        assert_eq!(tried(331), [360, 390, 420]);
        assert_eq!(tried(361), [390, 420]);
        assert_eq!(tried(400), [420]);
        assert_eq!(tried(9000), [420]);
    }

    #[test]
    fn a_camera_set_to_adobe_rgb_is_noticed() {
        let preview = jpeg(600, 400);
        for (rule, expected) in [("R03", true), ("R98", false)] {
            let mut tiff = Builder::new(true);
            let at = tiff.data(&preview);
            let rules = tiff.directory(&[(1, 2, fixtures::text(rule))], 0);
            let exif = tiff.directory(&[(INTEROPERABILITY, LONG, vec![rules])], 0);
            let first = tiff.directory(
                &[
                    (COMPRESSION, SHORT, vec![6]),
                    (JPEG_OFFSET, LONG, vec![at]),
                    (JPEG_LENGTH, LONG, vec![preview.len() as u32]),
                    (EXIF, LONG, vec![exif]),
                ],
                0,
            );
            let raw = find(&tiff.finish(first)).unwrap().unwrap();
            assert_eq!(raw.largest().adobe_rgb, expected);
        }
    }

    #[test]
    fn a_progressive_preview_is_told_apart() {
        let (large, mut small) = (jpeg(600, 400), jpeg(300, 200));
        let frame = small.windows(2).position(|at| at == [0xff, 0xc0]).unwrap();
        small[frame + 1] = 0xc2;
        let raw = find(&dng(1, &[&large, &small], 2)).unwrap().unwrap();
        let whole: Vec<_> = raw.previews.iter().map(|it| it.kept_whole).collect();
        assert_eq!(whole, [true, false]);
    }

    #[test]
    fn a_preview_whose_first_scan_lacks_components_is_told_apart() {
        let (large, small) = (jpeg(600, 400), in_scans(&jpeg(300, 200)));
        let raw = find(&dng(1, &[&large, &small], 2)).unwrap().unwrap();
        let whole: Vec<_> = raw.previews.iter().map(|it| it.kept_whole).collect();
        assert_eq!(whole, [true, false]);
    }

    #[test]
    fn a_preview_whose_scans_are_out_of_reach_counts_as_the_worst() {
        let mut far = jpeg(600, 400);
        let scan = far.windows(2).position(|at| at == [0xff, 0xda]).unwrap();
        let filler = [&[0xff, 0xe3, 0xff, 0xff][..], &[0; 0xfffd]].concat();
        far.splice(scan..scan, filler.repeat(70));
        // Together they need more than may be read of one file.
        let raw = find(&dng(1, &[&far, &far, &far], 2)).unwrap().unwrap();
        assert_eq!(raw.previews.len(), 3);
        for preview in &raw.previews {
            assert_eq!((preview.width, preview.height), (600, 400));
            assert!(preview.kept_whole);
        }
    }

    #[test]
    fn a_preview_has_the_size_that_a_decoder_finds() {
        for marker in [0x01, 0xd0, 0xd7] {
            let preview = misleading(&jpeg(600, 400), marker);
            assert_eq!(sizes(&dng(1, &[&preview], 2)), [(600, 400)], "{marker:x}");
        }
        // A zero stands for no marker, and nothing starts twice.
        for marker in [0x00, 0xd8] {
            let preview = misleading(&jpeg(600, 400), marker);
            let error = find(&dng(1, &[&preview], 2)).err();
            assert_eq!(error, Some(MediaError::Unsupported), "{marker:x}");
        }
    }

    #[test]
    fn a_raw_file_is_described_from_its_directories() {
        let preview = jpeg(600, 400);
        for (orientation, shown, sensor) in [
            (1, "600 × 400", "6048 × 4024"),
            (8, "400 × 600", "4024 × 6048"),
        ] {
            let mut tiff = Builder::new(true);
            let at = tiff.data(&preview);
            let image = [(WIDTH, LONG, vec![6048]), (HEIGHT, LONG, vec![4024])];
            let image = tiff.directory(&image, 0);
            let exif = tiff.directory(&fixtures::exif_entries(), 0);
            // Latitude and longitude, which nobody is to learn from here.
            let degrees = |degrees| vec![degrees, 1, 24, 1, 0, 1];
            let place = tiff.directory(
                &[
                    (2, fixtures::RATIO, degrees(37)),
                    (4, fixtures::RATIO, degrees(122)),
                ],
                0,
            );
            let first = tiff.directory(
                &[
                    (COMPRESSION, SHORT, vec![6]),
                    (MAKE, 2, fixtures::text("Maker")),
                    (MODEL, 2, fixtures::text("Model 1")),
                    (ORIENTATION, SHORT, vec![orientation]),
                    (SUBDIRECTORIES, LONG, vec![image]),
                    (JPEG_OFFSET, LONG, vec![at]),
                    (JPEG_LENGTH, LONG, vec![preview.len() as u32]),
                    (EXIF, LONG, vec![exif]),
                    (0x8825, LONG, vec![place]),
                ],
                0,
            );
            let bytes = tiff.finish(first);
            let fingerprint = Fingerprint {
                volume: 1,
                file: 2,
                size: bytes.len() as u64,
                modified_ns: 3,
                changed_ns: 4,
            };
            let raw = find(&bytes).unwrap().unwrap();
            let file = Failing(&bytes, 0..0);
            let profile = Some("A profile".into());
            let path = Path::new("a.arw");
            let details = describe(&raw, path, &file, fingerprint, profile).unwrap();
            assert_eq!(details.fingerprint, fingerprint);
            assert!(details.shot.has_location);
            assert!(matches!(
                details.origin,
                Origin::Embedded { previews: 1, .. }
            ));
            let lines = details.lines();
            let value = |label| {
                let line = lines.iter().find(|line| line.label == label);
                line.and_then(|line| line.value.as_deref()).unwrap()
            };
            assert_eq!(value("Kind"), "ARW RAW");
            assert_eq!(value("RAW image"), sensor);
            assert!(value("Shown at most").starts_with(shown));
            assert_eq!(value("Taken"), "2026-01-02 03:04:05");
            assert_eq!(value("Camera"), "Maker Model 1");
            assert_eq!(value("Color"), "A profile");
            assert_eq!(value("Location"), "In the file, not shown here");
            assert!(!format!("{details:?} {lines:?}").contains("122"));
        }
    }

    /// A disk that fails from this offset on, up to another one.
    struct Failing<'a>(&'a [u8], std::ops::Range<u64>);

    impl ReadAt for Failing<'_> {
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            if self.1.contains(&offset) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let rest = &self.0[offset as usize..];
            let count = rest.len().min(buffer.len());
            buffer[..count].copy_from_slice(&rest[..count]);
            Ok(count)
        }
    }

    #[test]
    fn a_disk_that_fails_while_looking_for_adobe_rgb_is_not_taken_for_srgb() {
        let preview = jpeg(600, 400);
        let mut tiff = Builder::new(false);
        // So far from everything else that it is read on its own.
        let gap = [0; 20 * 1024];
        tiff.data(&gap);
        let rules = tiff.directory(&[(1, 2, fixtures::text("R03"))], 0);
        let exif = tiff.directory(&[(INTEROPERABILITY, LONG, vec![rules])], 0);
        tiff.data(&gap);
        let at = tiff.data(&preview);
        let first = tiff.directory(
            &[
                (COMPRESSION, SHORT, vec![6]),
                (JPEG_OFFSET, LONG, vec![at]),
                (JPEG_LENGTH, LONG, vec![preview.len() as u32]),
                (EXIF, LONG, vec![exif]),
            ],
            0,
        );
        let mut bytes = tiff.finish(first);
        let size = bytes.len() as u64;
        let locate = |bytes: &[u8], failing| locate(&Failing(bytes, failing), size);
        let is_adobe_rgb = |raw: Option<Raw>| raw.unwrap().largest().adobe_rgb;
        assert_eq!(locate(&bytes, 0..0).map(is_adobe_rgb), Ok(true));
        for place in [exif, rules] {
            let failing = u64::from(place)..u64::from(place) + 1;
            assert_eq!(
                locate(&bytes, failing).map(is_adobe_rgb),
                Err(MediaError::Unavailable(io::ErrorKind::TimedOut))
            );
        }
        // Damage in the same place is no reason to give up the preview.
        bytes[exif as usize..exif as usize + 2].fill(0xff);
        assert_eq!(locate(&bytes, 0..0).map(is_adobe_rgb), Ok(false));
    }

    #[test]
    fn directories_in_a_circle_end() {
        let preview = jpeg(600, 400);
        let mut tiff = Builder::new(false);
        let at = tiff.data(&preview);
        let own = tiff.bytes.len().next_multiple_of(2) as u32;
        let first = tiff.directory(
            &[
                (COMPRESSION, SHORT, vec![7]),
                (STRIP_OFFSETS, LONG, vec![at]),
                (STRIP_LENGTHS, LONG, vec![preview.len() as u32]),
                (SUBDIRECTORIES, LONG, vec![own]),
            ],
            own,
        );
        assert_eq!(first, own, "it follows itself and is part of itself");
        let bytes = tiff.finish(first);
        assert_eq!(sizes(&bytes), [(600, 400)]);
    }

    #[test]
    fn hostile_numbers_are_refused() {
        let preview = jpeg(600, 400);
        let build = |offset: Option<u32>, length: u32, next: u32| {
            let mut tiff = Builder::new(false);
            let at = tiff.data(&preview);
            let first = tiff.directory(
                &[
                    (COMPRESSION, SHORT, vec![6]),
                    (JPEG_OFFSET, LONG, vec![offset.unwrap_or(at)]),
                    (JPEG_LENGTH, LONG, vec![length]),
                ],
                next,
            );
            tiff.finish(first)
        };
        let length = preview.len() as u32;
        let error = |bytes: &[u8]| find(bytes).err();
        assert_eq!(error(&build(None, length, 0)), None);
        // A next directory that is not there does not hide the preview.
        assert_eq!(error(&build(None, length, u32::MAX)), None);
        assert_eq!(
            error(&build(Some(u32::MAX), length, 0)),
            Some(MediaError::Corrupt)
        );
        assert_eq!(
            error(&build(None, MAX_PREVIEW_BYTES, 0)),
            Some(MediaError::Corrupt)
        );
        for length in [0, 3, u32::MAX] {
            assert_eq!(
                error(&build(None, length, 0)),
                Some(MediaError::Unsupported),
                "{length}"
            );
        }
        // A directory that claims 65,535 entries.
        assert_eq!(
            error(b"II*\0\x08\0\0\0\xff\xff\0\0\0\0\0\0"),
            Some(MediaError::Corrupt)
        );
    }

    #[test]
    fn altered_files_never_panic_or_read_out_of_bounds() {
        let (large, small) = (jpeg(600, 400), jpeg(300, 200));
        let mut random = 1_u32;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as usize % below
        };
        for original in [arw(8, &large, &small), dng(6, &[&large, &small], 3)] {
            // Everything but the pixels, where a change has no effect.
            let interesting: Vec<_> = (0..original.len())
                .filter(|&at| {
                    let near = |start: usize| at + 64 > start && at < start + 700;
                    let mut starts = original.windows(3).enumerate();
                    !original[at..].starts_with(&[0x55; 2])
                        && (at < 64
                            || at + 1400 > original.len()
                            || starts
                                .any(|(start, found)| found == [0xff, 0xd8, 0xff] && near(start)))
                })
                .collect();
            for _ in 0..30_000 {
                let mut bytes = original.clone();
                for _ in 0..1 + next(4) {
                    let at = interesting[next(interesting.len())];
                    bytes[at] = [0, 1, 0x7f, 0x80, 0xff, next(256) as u8][next(6)];
                }
                if next(4) == 0 {
                    bytes.truncate(next(original.len()));
                }
                if let Ok(Some(raw)) = find(&bytes) {
                    for preview in &raw.previews {
                        assert!(preview.offset + preview.length <= bytes.len() as u64);
                        assert!(preview.length <= MAX_PREVIEW_BYTES.into());
                        assert!((MIN_SIDE..=65_535).contains(&preview.side()));
                    }
                    assert!((1..=8).contains(&raw.orientation));
                }
            }
        }
    }
}

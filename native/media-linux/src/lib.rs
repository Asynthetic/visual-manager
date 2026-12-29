//! Probes and decodes still images on Linux: JPEG with libjpeg-turbo and PNG
//! with the `png` crate. RAW files are shown by the JPEG that the camera or a
//! converter stored in them, and are never developed.
//!
//! Presents the same functions and types as `visual-manager-media`, which uses
//! Apple's ImageIO, so the app uses either under one name. Every function blocks
//! and may be called from any thread. Nothing is cached or scheduled here, so
//! concurrency and memory use are the caller's to bound.
//!
//! The file, or the preview in it, is read from one descriptor into memory before a
//! decoder sees it.
//! Touching a memory map raises `SIGBUS` when another process truncates the file
//! or its volume disappears.
#![cfg(target_os = "linux")]

mod color;
mod jpeg;
mod png;
mod shrink;

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{
        Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use image::{DynamicImage, RgbaImage, metadata::Orientation};
pub use visual_manager_core::{
    details::{Details, Origin, Shot, Video},
    identity::Fingerprint,
    media::{MAX_SOURCE_PIXELS, MediaError},
    raw::is_raw,
};
use visual_manager_core::{
    details::{exif_in_jpeg, profile_name},
    raw::{self, Drawing, Preview, Raw},
};

/// Largest file that is read. RAW files may be larger, because only a preview in
/// them is read.
pub const MAX_ENCODED_BYTES: u64 = 256 * 1024 * 1024;
/// What [`probe`] reads before it falls back to the whole file.
const HEADER_BYTES: u64 = 256 * 1024;
/// Larger files are read whole by one [`probe`] at a time.
const SHARED_BYTES: u64 = 4 * 1024 * 1024;
/// Cancellation is checked between reads of this size.
const READ_BYTES: u64 = 4 * 1024 * 1024;

/// The encoding found in the file, whatever its extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Jpeg,
    Png,
    /// A camera's RAW file, shown by the JPEG stored in it.
    Raw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    /// Size after orientation, as [`decode`] presents it.
    pub width: u32,
    pub height: u32,
    pub format: Format,
    /// The encoding has an alpha channel, which may still be opaque throughout.
    pub has_alpha: bool,
    /// An interlaced PNG, or a JPEG that is progressive or has its colors in scans of
    /// their own. Either has to be in memory as a whole while it is decoded. For a RAW
    /// file, any of its previews.
    pub interlaced: bool,
    /// A JPEG with four components, as for CMYK, which take more memory than three.
    pub has_inks: bool,
    /// The largest preview in a RAW file.
    pub embedded: Option<Embedded>,
    pub fingerprint: Fingerprint,
}

/// A picture inside the file, which [`decode`] uses without reading the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Embedded {
    /// Its longest side.
    pub side: u32,
    /// What has to be read for it, or for a smaller one that takes more bytes.
    pub bytes: u64,
    /// How many there are to choose from.
    pub previews: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    /// Tight rows, top first, of 8-bit sRGB blue, green, red and alpha. Color is
    /// not premultiplied, because GPUI's sprite pipeline multiplies by alpha.
    pub bgra: Vec<u8>,
    pub fingerprint: Fingerprint,
}

/// Whether the extension is one [`probe`] and [`decode`] accept. No I/O.
pub fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["jpg", "jpeg", "png"]
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
        || is_raw(path)
}

/// Reads the current revision of a regular file.
pub fn fingerprint(path: &Path) -> Result<Fingerprint, MediaError> {
    open(path).map(|(_, fingerprint)| fingerprint)
}

/// Reads size and format without decoding pixels.
///
/// Usually only the start of the file is read, so truncation goes unnoticed
/// until [`decode`]. Large files that have to be read whole take turns, because
/// nobody can tell how much memory a probe needs before it has run.
///
/// Of a RAW file only the directories are read, up to 2 MiB in small pieces. It is
/// corrupt if its preview is not all there.
///
/// `cancelled` is checked between reads and while waiting for a turn.
pub fn probe(path: &Path, cancelled: &AtomicBool) -> Result<Probe, MediaError> {
    if !supported(path) {
        return Err(MediaError::Unsupported);
    }
    let (mut file, fingerprint) = open(path)?;
    let result = probe_open(path, &mut file, fingerprint, cancelled);
    if !matches!(result, Err(MediaError::Cancelled)) {
        unchanged(&file, fingerprint)?;
    }
    result
}

fn probe_open(
    path: &Path,
    file: &mut File,
    fingerprint: Fingerprint,
    cancelled: &AtomicBool,
) -> Result<Probe, MediaError> {
    proceed(cancelled)?;
    if let Some(raw) = previews(path, file, fingerprint.size)? {
        let largest = raw.largest();
        let (width, height) = raw.shown();
        return Ok(Probe {
            width,
            height,
            format: Format::Raw,
            has_alpha: false,
            interlaced: raw.previews.iter().any(|preview| preview.kept_whole),
            // Core finds no previews with four components.
            has_inks: false,
            embedded: Some(Embedded {
                side: largest.side(),
                bytes: raw.encoded_bytes(),
                previews: raw.previews.len(),
            }),
            fingerprint,
        });
    }
    let header = read_header(file, fingerprint.size, cancelled)?;
    let (width, height) = oriented(header.size(), header.orientation());
    Ok(Probe {
        width,
        height,
        format: header.format(),
        has_alpha: matches!(&header, Header::Png(png) if png.has_alpha),
        interlaced: match &header {
            Header::Jpeg(jpeg) => jpeg.kept_whole,
            Header::Png(png) => png.interlaced,
        },
        has_inks: matches!(&header, Header::Jpeg(jpeg) if jpeg.has_inks),
        embedded: None,
        fingerprint,
    })
}

/// The previews of a RAW file. A file that is only named like one is read by its
/// contents instead.
fn previews(path: &Path, file: &File, size: u64) -> Result<Option<Raw>, MediaError> {
    match is_raw(path) {
        true => raw::locate(file, size),
        false => Ok(None),
    }
}

/// Reads what [`probe`] does and what the camera noted, from at most the first few
/// MiB. `cancelled` is checked between reads.
pub fn details(path: &Path, cancelled: &AtomicBool) -> Result<Details, MediaError> {
    if !supported(path) {
        return Err(MediaError::Unsupported);
    }
    let (mut file, fingerprint) = open(path)?;
    let result = read_details(path, &mut file, fingerprint, cancelled);
    if !matches!(result, Err(MediaError::Cancelled)) {
        unchanged(&file, fingerprint)?;
    }
    result
}

fn read_details(
    path: &Path,
    file: &mut File,
    fingerprint: Fingerprint,
    cancelled: &AtomicBool,
) -> Result<Details, MediaError> {
    proceed(cancelled)?;
    let size = fingerprint.size;
    if let Some(raw) = previews(path, file, size)? {
        let profile = preview_profile(file, &raw, cancelled)?;
        return raw::describe(&raw, path, file, fingerprint, profile);
    }
    let mut found = Err(MediaError::Corrupt);
    for limit in [HEADER_BYTES, SHARED_BYTES] {
        file.rewind().map_err(unavailable)?;
        let start = read(file, size.min(limit), || proceed(cancelled))?;
        found = Header::new(&start).map(|header| {
            let (width, height) = oriented(header.size(), header.orientation());
            let (format, exif) = match &header {
                Header::Jpeg(_) => ("JPEG", exif_in_jpeg(&start)),
                Header::Png(png) => ("PNG", png.exif.as_deref()),
            };
            Details {
                fingerprint,
                format: format.into(),
                width,
                height,
                origin: Origin::Image,
                profile: header.profile().and_then(profile_name),
                shot: exif.map(Shot::parse).unwrap_or_default(),
                video: None,
            }
        });
        // More bytes may have the size.
        if !matches!(found, Err(MediaError::Corrupt)) || size <= limit {
            break;
        }
    }
    found
}

/// The name of the profile that the colors of the largest preview are converted
/// from. It comes from the same place as in [`decode`], but only the start of the
/// preview is read.
fn preview_profile(
    file: &mut File,
    raw: &Raw,
    cancelled: &AtomicBool,
) -> Result<Option<String>, MediaError> {
    let preview = raw.largest();
    for limit in [HEADER_BYTES, SHARED_BYTES] {
        file.seek(SeekFrom::Start(preview.offset))
            .map_err(unavailable)?;
        let start = read(file, preview.length.min(limit), || proceed(cancelled))?;
        if let Ok(header) = jpeg::header(&start) {
            return Ok(Some(color::describe(&header, &preview)));
        }
        // More bytes may have the rest of the header.
        if preview.length <= limit {
            break;
        }
    }
    Ok(None)
}

/// Decodes the image, oriented for display and converted to sRGB, with its
/// longest side at most `max_pixel`. It is never enlarged, and a `max_pixel` of
/// zero counts as one.
///
/// Of a RAW file it decodes the smallest preview that is large enough, or else the
/// largest: asking for more returns that as it is.
///
/// `cancelled` is checked before opening, between reads, before every row of a
/// PNG, and before and after decoding a JPEG. A system call or JPEG decode in
/// progress cannot be interrupted; its result is discarded afterwards.
pub fn decode(path: &Path, max_pixel: u32, cancelled: &AtomicBool) -> Result<Pixels, MediaError> {
    decode_observed(path, max_pixel, cancelled, |_| {})
}

/// Estimates the most memory that [`decode`] uses at once. The `compare` example
/// prints it next to measured peaks. A RAW file counts by the pixels of its
/// largest preview and the bytes of the longest, whatever the size of the file.
///
/// The color profile of a JPEG is not counted, though there are three copies of it: one
/// made here and two in libjpeg-turbo, whose Rust interface cannot turn them off. Most
/// have a few KB, and none can have more than 16 MiB.
pub fn working_bytes(probe: &Probe, max_pixel: u32) -> u64 {
    let pixels = u64::from(probe.width) * u64::from(probe.height);
    let longest = probe.width.max(probe.height).max(1);
    let side = max_pixel.clamp(1, longest);
    let square = |side: u32| u64::from(side) * u64::from(side);
    let result = pixels * square(side) / square(longest);
    let work = match probe.format {
        Format::Jpeg | Format::Raw => {
            let by = jpeg::reduction(longest, side);
            // Two bytes for each of them, and up to one of every component for each pixel.
            let components = if probe.has_inks { 4 } else { 3 };
            let coefficients = if probe.interlaced {
                2 * components * pixels
            } else {
                0
            };
            let mut decoded = pixels / square(by);
            if probe.embedded.is_some_and(|embedded| embedded.previews > 1) {
                // A smaller one may be just too small to be shrunk by two. Its sides
                // are less than twice as long as those of the result.
                decoded = decoded.max(pixels.min(4 * result));
            }
            coefficients + 4 * decoded + 4 * result
        }
        Format::Png if probe.interlaced => 4 * (pixels + result),
        Format::Png => 8 * result,
    };
    const OVERHEAD: u64 = 2 << 20;
    let encoded = probe
        .embedded
        .map_or(probe.fingerprint.size, |embedded| embedded.bytes);
    encoded + OVERHEAD + work
}

/// Points where a test can act on the file or cancel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Opened,
    Read,
    Decoded,
}

fn decode_observed(
    path: &Path,
    max_pixel: u32,
    cancelled: &AtomicBool,
    reached: impl FnMut(Stage),
) -> Result<Pixels, MediaError> {
    proceed(cancelled)?;
    if !supported(path) {
        return Err(MediaError::Unsupported);
    }
    let (mut file, fingerprint) = open(path)?;
    let result = decode_open(path, &mut file, fingerprint, max_pixel, cancelled, reached);
    if !matches!(result, Err(MediaError::Cancelled)) {
        // This also explains a failure to decode a file that is being written.
        unchanged(&file, fingerprint)?;
    }
    result
}

fn decode_open(
    path: &Path,
    file: &mut File,
    fingerprint: Fingerprint,
    max_pixel: u32,
    cancelled: &AtomicBool,
    mut reached: impl FnMut(Stage),
) -> Result<Pixels, MediaError> {
    let proceed = || proceed(cancelled);
    reached(Stage::Opened);
    let (decoded, drawing) = match previews(path, file, fingerprint.size)? {
        Some(raw) => {
            let mut result = Err(MediaError::Unsupported);
            for preview in raw.covering(max_pixel) {
                file.seek(SeekFrom::Start(preview.offset))
                    .map_err(unavailable)?;
                let bytes = read(file, preview.length, proceed)?;
                reached(Stage::Read);
                proceed()?;
                result = picture(bytes, max_pixel, Some(preview), proceed).map(|decoded| {
                    let has_profile = decoded.header.has_profile();
                    (decoded, Some(raw.drawing(preview, has_profile)))
                });
                // The next larger one may be intact.
                if !matches!(result, Err(MediaError::Corrupt)) {
                    break;
                }
            }
            result?
        }
        None => {
            let bytes = read(file, fingerprint.size, proceed)?;
            reached(Stage::Read);
            proceed()?;
            (picture(bytes, max_pixel, None, proceed)?, None)
        }
    };
    let Decoded {
        mut rgba,
        size: (width, height),
        header,
    } = decoded;
    reached(Stage::Decoded);
    proceed()?;
    if let Some(profile) = header.profile() {
        color::to_srgb(&mut rgba, width as usize, profile);
    } else if drawing.is_some_and(|drawing| drawing.adobe_rgb) {
        color::adobe_to_srgb(&mut rgba, width as usize);
    }
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let image = RgbaImage::from_raw(width, height, rgba).ok_or(MediaError::Corrupt)?;
    // The image only moves pixels here, so it does not matter that they are BGRA.
    let mut image = DynamicImage::ImageRgba8(image);
    // A preview may repeat the orientation, so its own does not count.
    let orientation = match drawing {
        Some(Drawing { orientation, .. }) => Orientation::from_exif(orientation),
        None => Some(header.orientation()),
    };
    image.apply_orientation(orientation.unwrap_or(Orientation::NoTransforms));
    Ok(Pixels {
        width: image.width(),
        height: image.height(),
        bgra: image.into_bytes(),
        fingerprint,
    })
}

/// A picture as it is stored, before color conversion and orientation.
struct Decoded {
    /// Tight rows of this size.
    rgba: Vec<u8>,
    size: (u32, u32),
    header: Header,
}

/// Decodes a whole file, or a preview taken out of one.
fn picture(
    bytes: Vec<u8>,
    max_pixel: u32,
    preview: Option<Preview>,
    proceed: impl Fn() -> Result<(), MediaError>,
) -> Result<Decoded, MediaError> {
    let header = Header::new(&bytes)?;
    // The memory was estimated for what was found, and may not be more than that.
    if preview.is_some_and(|preview| !header.fits(&preview)) {
        return Err(MediaError::Corrupt);
    }
    let size = fit(header.size(), max_pixel);
    let rgba = match &header {
        Header::Jpeg(jpeg) if jpeg::is_complete(&bytes) => jpeg::decode(&bytes, jpeg, size)?,
        Header::Png(_) if png::is_complete(&bytes) => png::decode(&bytes, size, proceed)?,
        _ => return Err(MediaError::Corrupt),
    };
    Ok(Decoded { rgba, size, header })
}

/// The size with the longest side at most `max_pixel`.
fn fit((width, height): (u32, u32), max_pixel: u32) -> (u32, u32) {
    let longest = width.max(height);
    let side = max_pixel.clamp(1, longest);
    let scale = |length: u32| {
        let rounded =
            (u64::from(length) * u64::from(side) + u64::from(longest) / 2) / u64::from(longest);
        (rounded as u32).max(1)
    };
    (scale(width), scale(height))
}

fn oriented((width, height): (u32, u32), orientation: Orientation) -> (u32, u32) {
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (height, width),
        _ => (width, height),
    }
}

enum Header {
    Jpeg(jpeg::Header),
    Png(png::Header),
}

impl Header {
    fn new(bytes: &[u8]) -> Result<Self, MediaError> {
        let header = match bytes {
            [] => return Err(MediaError::Corrupt),
            [0xff, 0xd8, ..] => Self::Jpeg(jpeg::header(bytes)?),
            _ if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => Self::Png(png::header(bytes)?),
            _ => return Err(MediaError::Unsupported),
        };
        let (width, height) = header.size();
        match u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS {
            true => Err(MediaError::TooLarge),
            false => Ok(header),
        }
    }

    fn format(&self) -> Format {
        match self {
            Self::Jpeg(_) => Format::Jpeg,
            Self::Png(_) => Format::Png,
        }
    }

    /// As stored, before orientation.
    fn size(&self) -> (u32, u32) {
        match self {
            Self::Jpeg(header) => (header.width, header.height),
            Self::Png(header) => (header.width, header.height),
        }
    }

    /// Whether the picture has the size that was found when somebody looked for
    /// previews, and takes no more memory than was expected then.
    fn fits(&self, preview: &Preview) -> bool {
        let kept_whole = matches!(self, Self::Jpeg(jpeg) if jpeg.kept_whole);
        self.size() == (preview.width, preview.height) && (preview.kept_whole || !kept_whole)
    }

    fn orientation(&self) -> Orientation {
        match self {
            Self::Jpeg(header) => header.orientation,
            Self::Png(header) => header.orientation,
        }
    }

    fn profile(&self) -> Option<&[u8]> {
        match self {
            Self::Jpeg(header) => header.profile.as_deref(),
            Self::Png(header) => header.profile.as_deref(),
        }
    }

    /// Whether there is a profile, even one that cannot be used.
    fn has_profile(&self) -> bool {
        match self {
            Self::Jpeg(header) => header.has_profile,
            Self::Png(header) => header.profile.is_some(),
        }
    }
}

fn proceed(cancelled: &AtomicBool) -> Result<(), MediaError> {
    match cancelled.load(Ordering::Relaxed) {
        true => Err(MediaError::Cancelled),
        false => Ok(()),
    }
}

fn read_header(file: &mut File, size: u64, cancelled: &AtomicBool) -> Result<Header, MediaError> {
    if size > MAX_ENCODED_BYTES {
        return Err(MediaError::TooLarge);
    }
    let start = read(file, size.min(HEADER_BYTES), || proceed(cancelled))?;
    let result = Header::new(&start);
    // A color profile or an embedded preview can push the size further back.
    if !matches!(result, Err(MediaError::Corrupt)) || size <= HEADER_BYTES {
        return result;
    }
    static TURN: Mutex<()> = Mutex::new(());
    let mut turn = None;
    while size > SHARED_BYTES && turn.is_none() {
        proceed(cancelled)?;
        turn = match TURN.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(guard)) => Some(guard.into_inner()),
            Err(TryLockError::WouldBlock) => {
                thread::sleep(Duration::from_millis(2));
                None
            }
        };
    }
    file.rewind().map_err(unavailable)?;
    Header::new(&read(file, size, || proceed(cancelled))?)
}

/// Opens a regular file for reading, whatever its extension, and tells which
/// revision of it that is. Links are not followed, and nothing waits for the
/// writer of a pipe. Pass both to [`unchanged`] after the last read.
pub fn open(path: &Path) -> Result<(File, Fingerprint), MediaError> {
    let file = OpenOptions::new()
        .read(true)
        // Opening a FIFO would otherwise wait for its writer.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP) => MediaError::Unsupported,
            _ => unavailable(error),
        })?;
    let fingerprint = stat(&file)?;
    Ok((file, fingerprint))
}

fn stat(file: &File) -> Result<Fingerprint, MediaError> {
    let metadata = file.metadata().map_err(unavailable)?;
    if !metadata.is_file() {
        return Err(MediaError::Unsupported);
    }
    let nanoseconds =
        |seconds: i64, rest: i64| i128::from(seconds) * 1_000_000_000 + i128::from(rest);
    Ok(Fingerprint {
        volume: metadata.dev(),
        file: metadata.ino(),
        size: metadata.size(),
        modified_ns: nanoseconds(metadata.mtime(), metadata.mtime_nsec()),
        changed_ns: nanoseconds(metadata.ctime(), metadata.ctime_nsec()),
    })
}

/// Fails with [`MediaError::ChangedWhileReading`] if an open file is not as it was
/// when [`open`] returned this fingerprint. Replacing or deleting it counts, too,
/// as far as the file system's clock is fine enough to tell.
pub fn unchanged(file: &File, fingerprint: Fingerprint) -> Result<(), MediaError> {
    match stat(file)? == fingerprint {
        true => Ok(()),
        false => Err(MediaError::ChangedWhileReading),
    }
}

/// Reads up to `size` bytes, fewer when the file has become shorter.
fn read(
    file: &mut File,
    size: u64,
    proceed: impl Fn() -> Result<(), MediaError>,
) -> Result<Vec<u8>, MediaError> {
    if size > MAX_ENCODED_BYTES {
        return Err(MediaError::TooLarge);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    while (bytes.len() as u64) < size {
        proceed()?;
        let next = READ_BYTES.min(size - bytes.len() as u64);
        if file
            .take(next)
            .read_to_end(&mut bytes)
            .map_err(unavailable)?
            == 0
        {
            break;
        }
    }
    Ok(bytes)
}

fn unavailable(error: io::Error) -> MediaError {
    MediaError::Unavailable(error.kind())
}

#[cfg(test)]
mod tests;

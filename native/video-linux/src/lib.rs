//! Probes videos, makes poster frames and plays on Linux, with the FFmpeg libraries of the
//! system. They are loaded when the first video is read, so the app also starts
//! without them; videos are [`MediaError::Unsupported`] then.
//!
//! [`supported`], [`probe`], [`details`], [`poster`] and [`working_bytes`] have the
//! shape of `visual-manager-video`, which uses Apple's frameworks, so the app uses
//! either under one name, and so has [`player`]. Every function here blocks and may be
//! called from any thread. Nothing is cached or scheduled here.
//!
//! A film can be many gigabytes. It is never read whole: a poster takes the headers,
//! the index and usually one keyframe. All of it comes from one descriptor, and no
//! other file is opened, whatever the film refers to.
//!
//! The decoders run in this process. A panic can be caught, but a fault in one of
//! them ends the app. `VISUAL_MANAGER_VIDEO=off` in the environment turns them off.
#![cfg(target_os = "linux")]

mod color;
mod ffi;
mod hevc;
mod input;
mod matroska;
pub mod memory;
mod outline;
pub mod player;
mod poster;
mod reader;

use std::{
    fs::File,
    ops::Deref,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use visual_manager_core::{details::Video, geometry::Turn};
use visual_manager_media_linux::{self as media, Details, Origin, Shot};

pub use color::{Color, Matrix, Primaries, Transfer};
#[doc(hidden)]
pub use input::Cost;
pub use media::{Fingerprint, MediaError, Pixels};
pub use poster::MAX_DECODED;

use ffi::{Cut, Demuxer, Handle, Info};
use input::{Input, Meter};
use outline::{Patch, Shown};

/// Most pixels a frame may have, enough for 8K. A file can claim any size.
pub const MAX_FRAME_PIXELS: u64 = 8192 * 4608;
/// Most that [`probe`] reads. The index of half an hour takes about 2 MiB.
const PROBE_BYTES: u64 = 64 << 20;
/// Most that [`poster`] reads.
const POSTER_BYTES: u64 = 128 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    Vp9,
    Vp8,
    ProRes,
}

impl Codec {
    /// In the order of `codecs` in `shim.c`.
    const ALL: [Self; 6] = [
        Self::H264,
        Self::Hevc,
        Self::Av1,
        Self::Vp9,
        Self::Vp8,
        Self::ProRes,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
            Self::Vp9 => "VP9",
            Self::Vp8 => "VP8",
            Self::ProRes => "ProRes",
        }
    }
}

/// How a decoded frame becomes upright: left and right trade places first, if it is
/// mirrored, and then it is turned clockwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Orientation {
    pub turn: Turn,
    pub mirrored: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Probe {
    /// Size to display, after cropping and turning and with square pixels.
    pub width: u32,
    pub height: u32,
    /// Size of a decoded frame, before cropping.
    pub coded_width: u32,
    pub coded_height: u32,
    /// Memory of a decoded frame.
    pub frame_bytes: u64,
    /// Most frames that a later one may refer to, if the stream says so. That of H.264
    /// does.
    pub references: Option<u32>,
    pub orientation: Orientation,
    pub codec: Codec,
    pub color: Color,
    /// `None` when the file does not say, as in an unfinished recording, or when it is
    /// too long to find out.
    pub duration: Option<Duration>,
    /// Average or nominal frames per second, if the file says.
    pub frame_rate: Option<f64>,
    pub fingerprint: Fingerprint,
}

/// Whether the extension is one [`probe`] and [`poster`] accept. No I/O, and it does
/// not load FFmpeg, because it is called while painting.
pub fn supported(path: &Path) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    extension.is_some_and(|extension| {
        ["mp4", "mov", "m4v", "mkv", "webm"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    })
}

/// Reads size, duration, codec and color from the headers and the first packet.
/// `cancelled` is checked as in [`poster`]. HDR is [`MediaError::Unsupported`],
/// because nothing here maps it to SDR yet.
pub fn probe(path: &Path, cancelled: &AtomicBool) -> Result<Probe, MediaError> {
    let meter = Arc::default();
    reading(path, cancelled, PROBE_BYTES, &meter, |film| film.probe())
}

/// Reads what [`probe`] does, for the user to read. Nothing else from the file gets
/// into it: phones write into a video where it was taken.
pub fn details(path: &Path, cancelled: &AtomicBool) -> Result<Details, MediaError> {
    let meter = Arc::default();
    let (demuxer, probe) = reading(path, cancelled, PROBE_BYTES, &meter, |film| {
        Ok((film.demuxer, film.probe()?))
    })?;
    let is = |kind: &str| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case(kind))
    };
    let kind = match demuxer {
        Demuxer::Matroska if is("webm") => "WebM",
        Demuxer::Matroska => "Matroska",
        Demuxer::Movie if is("mov") => "QuickTime",
        Demuxer::Movie => "MPEG-4",
    };
    Ok(Details {
        fingerprint: probe.fingerprint,
        format: format!("{kind} video"),
        width: probe.width,
        height: probe.height,
        origin: Origin::Frame,
        profile: None,
        shot: Shot::default(),
        video: Some(Video {
            codec: probe.codec.name().into(),
            duration: probe.duration,
            frame_rate: probe.frame_rate,
            is_hdr: probe.color.is_hdr(),
        }),
    })
}

/// Decodes a representative frame, upright, in sRGB, with its longest side at most
/// `max_pixel`. It is never enlarged, and a `max_pixel` of zero counts as one.
///
/// Keyframes a tenth into the film and later are tried until one is neither black
/// nor blank. At most [`MAX_DECODED`] frames are decoded. A frame that an edit cut
/// away is not returned, unless it is the one that stays on screen during all of the
/// edit.
///
/// `cancelled` is checked before every read, packet and frame. A system call, the
/// decoding of one frame and a search in the index cannot be interrupted. An index that
/// would make a search long is not used; the film is decoded from its start then. Of one
/// in more parts than can be read, without a list of them, only the beginning is tried.
pub fn poster(path: &Path, max_pixel: u32, cancelled: &AtomicBool) -> Result<Pixels, MediaError> {
    poster_observed(path, max_pixel, cancelled, POSTER_BYTES, |_| {}).0
}

/// Points where a test can act on the file or cancel.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Opened,
    Packet,
    Decoded,
}

/// [`poster`] with a limit of bytes to read, and what it took. For tests and
/// measurements.
#[doc(hidden)]
pub fn poster_observed(
    path: &Path,
    max_pixel: u32,
    cancelled: &AtomicBool,
    budget: u64,
    mut reached: impl FnMut(Stage),
) -> (Result<Pixels, MediaError>, Cost) {
    let meter = Arc::default();
    let result = reading(path, cancelled, budget, &meter, |film| {
        reached(Stage::Opened);
        poster::choose(&film, max_pixel, &mut reached)
    });
    (result, meter.cost())
}

/// Estimates the most memory that [`poster`] uses at once.
pub fn working_bytes(probe: &Probe, max_pixel: u32) -> u64 {
    let (width, height) = poster::fit(probe.width, probe.height, max_pixel);
    let result = 4 * u64::from(width) * u64::from(height);
    // The scaled frame, a copy of it and the best one so far. Turning takes another.
    let copies = match probe.orientation.turn {
        Turn::None => 3,
        _ => 4,
    };
    // Usual encoders leave a decoder with about six frames to keep at 4K. Those of
    // ProRes do not refer to each other.
    let usual = match probe.codec {
        Codec::ProRes => 2,
        _ => 8,
    };
    // H.264 allows sixteen at 4K from level 6 on. FFmpeg keeps 141 bytes with each block
    // of 16 x 16 pixels, most of it for motion. HEVC allows as many, but FFmpeg does not
    // tell how many a film has.
    let blocks = u64::from(probe.coded_width) * u64::from(probe.coded_height) / 256;
    let kept = u64::from(probe.references.unwrap_or(0)) + 1;
    let frames = (usual * probe.frame_bytes).max(kept * (probe.frame_bytes + 141 * blocks));
    const OVERHEAD: u64 = 16 << 20;
    OVERHEAD + frames + copies * result
}

/// An open file that is a video by its first bytes.
struct Film<C> {
    file: Arc<File>,
    fingerprint: Fingerprint,
    demuxer: Demuxer,
    cancelled: C,
    /// Those of the decoder.
    threads: i32,
    /// Most bytes to read with all handles together.
    budget: u64,
    meter: Arc<Meter>,
    /// Hides what FFmpeg must not see.
    patches: Arc<[Patch]>,
    /// Only the beginning is shown, because the film has too many parts.
    is_beginning: bool,
    /// How many edits show something. FFmpeg can also leave a single one to others.
    edits: u64,
}

impl<C: Deref<Target = AtomicBool> + Clone> Film<C> {
    fn probe(&self) -> Result<Probe, MediaError> {
        let (_, mut probe) = self.open(self.budget, Cut::Hide)?;
        if self.is_beginning {
            probe.duration = None;
        }
        Ok(probe)
    }

    /// Opens the video at its start. Reading ends when all handles have read `limit`
    /// bytes together.
    fn open(&self, limit: u64, cut: Cut) -> Result<(Handle<C>, Probe), MediaError> {
        let input = Input::new(
            self.file.clone(),
            self.fingerprint.size,
            self.demuxer,
            limit,
            self.cancelled.clone(),
            self.meter.clone(),
            self.patches.clone(),
        );
        let handle = Handle::open(input, self.threads, cut)?;
        let probe = describe(&handle.info, self.fingerprint)?;
        Ok((handle, probe))
    }
}

fn describe(info: &Info, fingerprint: Fingerprint) -> Result<Probe, MediaError> {
    let side = |side: i32| u32::try_from(side).ok().filter(|side| *side > 0);
    let size = side(info.width).zip(side(info.height));
    let coded = side(info.coded_width).zip(side(info.coded_height));
    let (size, coded) = size.zip(coded).ok_or(MediaError::Corrupt)?;
    let codec = usize::try_from(info.codec).ok();
    let codec = codec.and_then(|codec| Codec::ALL.get(codec).copied());
    let color = Color::new(info);
    if color.is_hdr() {
        return Err(MediaError::Unsupported);
    }
    let orientation = poster::orientation(info.matrix);
    let (width, height) = orientation.turn.sides(poster::square(size, info.shape));
    Ok(Probe {
        width,
        height,
        coded_width: coded.0,
        coded_height: coded.1,
        frame_bytes: info.frame_bytes.max(0) as u64,
        references: side(info.references),
        orientation,
        codec: codec.ok_or(MediaError::Unsupported)?,
        color,
        duration: u64::try_from(info.duration_ns)
            .ok()
            .filter(|length| *length > 0)
            .map(Duration::from_nanos),
        frame_rate: Some(info.frame_rate).filter(|rate| rate.is_finite() && *rate > 0.0),
        fingerprint,
    })
}

/// Runs `work` between two looks at the open file, and discards the result if it was
/// changed, replaced or deleted meanwhile.
fn reading<T, C: Deref<Target = AtomicBool> + Clone>(
    path: &Path,
    cancelled: C,
    budget: u64,
    meter: &Arc<Meter>,
    work: impl FnOnce(Film<C>) -> Result<T, MediaError>,
) -> Result<T, MediaError> {
    proceed(&cancelled)?;
    if !supported(path) {
        return Err(MediaError::Unsupported);
    }
    let (file, fingerprint) = media::open(path)?;
    let file = Arc::new(file);
    let result = demuxer(path, &file).and_then(|demuxer| {
        ffi::libraries()?;
        let size = fingerprint.size;
        let shown = match demuxer {
            Demuxer::Movie => {
                let (file, meter, nothing) = (file.clone(), meter.clone(), Arc::default());
                let input = Input::new(
                    file,
                    size,
                    demuxer,
                    budget,
                    cancelled.clone(),
                    meter,
                    nothing,
                );
                outline::shown(&input, size)?
            }
            // FFmpeg reads its headers through an [`Input`] that hides the rest.
            Demuxer::Matroska => Shown::default(),
        };
        work(Film {
            file: file.clone(),
            fingerprint,
            demuxer,
            cancelled,
            // Several files are decoded at the same time already.
            threads: 1,
            budget,
            meter: meter.clone(),
            patches: shown.patches.into(),
            is_beginning: shown.is_beginning,
            edits: shown.edits,
        })
    });
    if !matches!(result, Err(MediaError::Cancelled)) {
        // This also explains why a file that is being written cannot be decoded.
        media::unchanged(&file, fingerprint)?;
    }
    result
}

/// Which format this is, by the first bytes. FFmpeg could guess, but would try all
/// that it knows.
fn demuxer(path: &Path, file: &File) -> Result<Demuxer, MediaError> {
    let mut start = [0; 12];
    let mut length = 0;
    while let Some(rest) = start.get_mut(length..).filter(|rest| !rest.is_empty()) {
        match file.read_at(rest, length as u64) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    let is_matroska = ["mkv", "webm"].iter().any(|known| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case(known))
    });
    match start {
        _ if length == 0 => Err(MediaError::Corrupt),
        [0x1A, 0x45, 0xDF, 0xA3, ..] => Ok(Demuxer::Matroska),
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => Ok(Demuxer::Movie),
        _ if is_matroska => Err(MediaError::Unsupported),
        // Old films of QuickTime begin with something else.
        _ => Ok(Demuxer::Movie),
    }
}

fn proceed(cancelled: &AtomicBool) -> Result<(), MediaError> {
    match cancelled.load(Ordering::Relaxed) {
        true => Err(MediaError::Cancelled),
        false => Ok(()),
    }
}

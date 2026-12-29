//! The boundary to `shim.c`. All of the unsafe code is here and in `input.rs`.

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ops::Deref,
    ptr::{self, NonNull},
    slice,
    sync::{OnceLock, atomic::AtomicBool},
};

use visual_manager_core::media::MediaError;

use crate::{
    MAX_FRAME_PIXELS,
    input::{self, Input, Meter},
};

const END: c_int = 1;
const NO_INDEX: c_int = 2;
const UNSUPPORTED: c_int = -2;
const TOO_LARGE: c_int = -3;

#[repr(C)]
struct VmInput {
    of: *mut c_void,
    read: unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int,
    seek: unsafe extern "C" fn(*mut c_void, i64, c_int) -> i64,
    stop: unsafe extern "C" fn(*mut c_void) -> c_int,
}

/// `VmInfo`, where each field is described.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Info {
    pub duration_ns: i64,
    pub frame_rate: f64,
    pub frame_bytes: i64,
    pub width: i32,
    pub height: i32,
    pub coded_width: i32,
    pub coded_height: i32,
    pub shape: [i32; 2],
    pub matrix: [i32; 4],
    pub codec: i32,
    pub primaries: i32,
    pub transfer: i32,
    pub colors: i32,
    pub full_range: i32,
    pub references: i32,
}

/// `VmPacket`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct RawPacket {
    time_ns: i64,
    is_key: i32,
    is_hidden: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct Packet {
    pub time_ns: i64,
    pub is_key: bool,
    /// Cut away by an edit. The decoder needs it, but gives no frame for it.
    pub is_hidden: bool,
}

/// `VmVideo`, which only C looks into.
#[repr(C)]
struct Video {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    fn vm_load() -> *const c_char;
    #[cfg(test)]
    fn vm_info_size() -> usize;
    fn vm_open(
        input: *const VmInput,
        format: *const c_char,
        max_pixels: i64,
        threads: c_int,
        keep_cut: c_int,
        out: *mut *mut Video,
        info: *mut Info,
    ) -> c_int;
    fn vm_seek(video: *mut Video, after_ns: i64) -> c_int;
    fn vm_packet(video: *mut Video, only_keys: c_int, out: *mut RawPacket) -> c_int;
    fn vm_send(video: *mut Video, alone: c_int) -> c_int;
    fn vm_drain(video: *mut Video) -> c_int;
    fn vm_frame(video: *mut Video, time_ns: *mut i64) -> c_int;
    fn vm_picture(
        video: *mut Video,
        width: c_int,
        height: c_int,
        colors: c_int,
        full_range: c_int,
        rows: *mut *const u8,
        stride: *mut c_int,
    ) -> c_int;
    fn vm_close(video: *mut Video);
}

/// Turns the reading of videos off. A fault in a decoder ends the whole process,
/// and the same folder would do so again at the next start.
const SWITCH: &str = "VISUAL_MANAGER_VIDEO";

/// Loads FFmpeg at the first call. Fails if it is not installed in the version that
/// this was built for, or if the user has turned videos off.
pub fn libraries() -> Result<(), MediaError> {
    static LOADED: OnceLock<bool> = OnceLock::new();
    let loaded = LOADED.get_or_init(|| {
        if std::env::var_os(SWITCH).is_some_and(|value| value == "off") {
            eprintln!("Videos have no previews: {SWITCH} is off.");
            return false;
        }
        // SAFETY: nobody else calls this, and it returns null or a constant.
        let missing = unsafe {
            let name = vm_load();
            (!name.is_null()).then(|| CStr::from_ptr(name).to_string_lossy())
        };
        if let Some(name) = &missing {
            eprintln!("Videos have no previews: {name} cannot be loaded.");
        }
        missing.is_none()
    });
    match loaded {
        true => Ok(()),
        false => Err(MediaError::Unsupported),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Demuxer {
    Movie,
    Matroska,
}

impl Demuxer {
    fn name(self) -> &'static CStr {
        match self {
            Self::Movie => c"mov",
            Self::Matroska => c"matroska",
        }
    }
}

/// What to do with frames that an edit of the film cut away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    Hide,
    /// Gives them times before the start.
    Show,
}

/// One open video. Used by one thread at a time.
pub struct Handle<C: Deref<Target = AtomicBool>> {
    video: NonNull<Video>,
    /// Made by [`Box::into_raw`], because C has a pointer to it as well. Freed after
    /// the video is closed.
    input: NonNull<Input<C>>,
    demuxer: Demuxer,
    pub info: Info,
}

impl<C: Deref<Target = AtomicBool>> Handle<C> {
    /// Reads the headers and the first packet. `threads` are those of the decoder.
    pub fn open(
        input: Input<C>,
        demuxer: Demuxer,
        threads: i32,
        cut: Cut,
    ) -> Result<Self, MediaError> {
        libraries()?;
        input.proceed()?;
        let input = NonNull::from(Box::leak(Box::new(input)));
        let callbacks = VmInput {
            of: input.as_ptr().cast(),
            read: input::read::<C>,
            seek: input::seek::<C>,
            stop: input::stop::<C>,
        };
        let (mut video, mut info) = (ptr::null_mut(), Info::default());
        // SAFETY: the libraries are loaded and the pointers are valid. The callbacks
        // belong to this type of input, which stays where it is until the video is
        // closed. If this fails, C has closed it.
        let code = unsafe {
            vm_open(
                &callbacks,
                demuxer.name().as_ptr(),
                MAX_FRAME_PIXELS as i64,
                threads,
                c_int::from(cut == Cut::Show),
                &mut video,
                &mut info,
            )
        };
        // SAFETY: `input` is valid until it is freed below or in `drop`.
        let result = check(unsafe { input.as_ref() }, code);
        match (result, NonNull::new(video)) {
            (Ok(0), Some(video)) => Ok(Self {
                video,
                input,
                demuxer,
                info,
            }),
            (result, video) => {
                // SAFETY: nobody uses the video, and then nobody uses the input.
                unsafe {
                    if let Some(video) = video {
                        vm_close(video.as_ptr());
                    }
                    drop(Box::from_raw(input.as_ptr()));
                }
                Err(result.err().unwrap_or(MediaError::Corrupt))
            }
        }
    }

    fn input(&self) -> &Input<C> {
        // SAFETY: valid until `drop`. C only reads it through shared references, in
        // calls that this thread makes.
        unsafe { self.input.as_ref() }
    }

    fn check(&self, code: c_int) -> Result<c_int, MediaError> {
        check(self.input(), code)
    }

    /// Goes to the last keyframe at this time after the start or before it. False if
    /// the file has no index that reaches so far, or one that would take long to search;
    /// the place is undefined then.
    pub fn seek(&mut self, after_ns: i64) -> Result<bool, MediaError> {
        self.input().limit_added(self.demuxer == Demuxer::Movie);
        // SAFETY: the video is open, here and below.
        let code = unsafe { vm_seek(self.video.as_ptr(), after_ns) };
        self.input().limit_added(false);
        Ok(self.check(code)? == 0)
    }

    /// The next packet in the order of the file, or `None` at the end.
    pub fn packet(&mut self, only_keys: bool) -> Result<Option<Packet>, MediaError> {
        let mut packet = RawPacket::default();
        // SAFETY: `packet` is writable.
        let code = unsafe { vm_packet(self.video.as_ptr(), c_int::from(only_keys), &mut packet) };
        if self.check(code)? != 0 {
            return Ok(None);
        }
        Meter::add(&self.input().meter().packets, 1);
        Ok(Some(Packet {
            time_ns: packet.time_ns,
            is_key: packet.is_key != 0,
            is_hidden: packet.is_hidden != 0,
        }))
    }

    /// Decodes the last packet. Take all frames afterwards. `alone` is for a keyframe
    /// whose neighbors are of no interest.
    pub fn send(&mut self, alone: bool) -> Result<(), MediaError> {
        // SAFETY: see above.
        let code = unsafe { vm_send(self.video.as_ptr(), c_int::from(alone)) };
        self.check(code).map(drop)
    }

    /// Lets the decoder give back what it holds after the last packet.
    pub fn drain(&mut self) -> Result<(), MediaError> {
        // SAFETY: see above.
        let code = unsafe { vm_drain(self.video.as_ptr()) };
        self.check(code).map(drop)
    }

    /// The time of the next decoded frame, or `None` if it takes more packets.
    pub fn frame(&mut self) -> Result<Option<i64>, MediaError> {
        let mut time_ns = 0;
        // SAFETY: `time_ns` is writable.
        let code = unsafe { vm_frame(self.video.as_ptr(), &mut time_ns) };
        if self.check(code)? != 0 {
            return Ok(None);
        }
        Meter::add(&self.input().meter().decoded, 1);
        Ok(Some(time_ns))
    }

    /// Scales the last frame. `colors` is a matrix of ISO/IEC 23091-2. All calls want
    /// the same size. Returns blue, green, red and an unused byte for each pixel, in
    /// rows of the second number of bytes.
    pub fn picture(
        &mut self,
        (width, height): (u32, u32),
        colors: i32,
        full_range: bool,
    ) -> Result<(&[u8], usize), MediaError> {
        let side = |side: u32| c_int::try_from(side).map_err(|_| MediaError::TooLarge);
        let (mut rows, mut stride) = (ptr::null(), 0);
        // SAFETY: the pointers are writable.
        let code = unsafe {
            vm_picture(
                self.video.as_ptr(),
                side(width)?,
                side(height)?,
                colors,
                c_int::from(full_range),
                &mut rows,
                &mut stride,
            )
        };
        self.check(code)?;
        let stride = usize::try_from(stride).map_err(|_| MediaError::Corrupt)?;
        if rows.is_null() || stride < width as usize * 4 {
            return Err(MediaError::Corrupt);
        }
        // SAFETY: the scaler has `height` rows of `stride` bytes, which stay as they
        // are until this handle is borrowed again.
        Ok((
            unsafe { slice::from_raw_parts(rows, stride * height as usize) },
            stride,
        ))
    }
}

impl<C: Deref<Target = AtomicBool>> Drop for Handle<C> {
    fn drop(&mut self) {
        // SAFETY: both are valid and not used afterwards. The video goes first,
        // because closing it may still call the input.
        unsafe {
            vm_close(self.video.as_ptr());
            drop(Box::from_raw(self.input.as_ptr()));
        }
    }
}

/// Whether there was something (0) or not (1, 2). What went wrong while reading
/// comes first, since FFmpeg takes it for damage.
fn check<C: Deref<Target = AtomicBool>>(
    input: &Input<C>,
    code: c_int,
) -> Result<c_int, MediaError> {
    input.proceed()?;
    match code {
        0 | END | NO_INDEX => Ok(code),
        UNSUPPORTED => Err(MediaError::Unsupported),
        TOO_LARGE => Err(MediaError::TooLarge),
        _ => Err(MediaError::Corrupt),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structs_match() {
        // SAFETY: returns a constant.
        assert_eq!(size_of::<Info>(), unsafe { vm_info_size() });
    }
}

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
    MAX_FRAME_PIXELS, hevc,
    input::{self, Input, Meter},
};

const END: c_int = 1;
const NO_INDEX: c_int = 2;
const LAST: c_int = 3;
const UNSUPPORTED: c_int = -2;
const TOO_LARGE: c_int = -3;

#[repr(C)]
struct VmInput {
    of: *mut c_void,
    read: unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int,
    seek: unsafe extern "C" fn(*mut c_void, i64, c_int) -> i64,
    stop: unsafe extern "C" fn(*mut c_void) -> c_int,
    unit_length: unsafe extern "C" fn(*const u8, c_int) -> c_int,
    is_usual: unsafe extern "C" fn(*const u8, c_int, c_int) -> c_int,
}

/// What C says is there.
///
/// # Safety
///
/// `bytes` is null or points to at least this many bytes.
unsafe fn slice<'a>(bytes: *const u8, size: c_int) -> &'a [u8] {
    match usize::try_from(size) {
        // SAFETY: the caller promises it.
        Ok(size) if !bytes.is_null() => unsafe { std::slice::from_raw_parts(bytes, size) },
        _ => &[],
    }
}

/// See [`hevc::unit_length`]. Zero if there is none.
///
/// # Safety
///
/// As for [`slice`].
unsafe extern "C" fn unit_length(bytes: *const u8, size: c_int) -> c_int {
    // SAFETY: the caller promises it.
    let configuration = unsafe { slice(bytes, size) };
    hevc::unit_length(configuration).map_or(0, |length| length as c_int)
}

/// See [`hevc::is_usual_packet`].
///
/// # Safety
///
/// As for [`slice`].
unsafe extern "C" fn is_usual(bytes: *const u8, size: c_int, unit_length: c_int) -> c_int {
    // SAFETY: the caller promises it.
    let packet = unsafe { slice(bytes, size) };
    // It is what the function above has returned.
    let length = usize::try_from(unit_length).unwrap_or(0).max(1);
    c_int::from(hevc::is_usual_packet(packet, length))
}

/// `VmInfo`, where each field is described.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Info {
    pub duration_ns: i64,
    pub start_ns: i64,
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
    pub is_cut: i32,
}

/// `VmPacket`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct RawPacket {
    time_ns: i64,
    order_ns: i64,
    is_key: i32,
    is_hidden: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct Packet {
    pub time_ns: i64,
    /// When it is decoded, by which an MP4 file is searched.
    pub order_ns: i64,
    pub is_key: bool,
    /// Cut away by an edit. The decoder needs it, but gives no frame for it.
    pub is_hidden: bool,
}

/// Where [`Handle::go`] has led.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Found,
    /// To the last keyframe that is known. More may follow, which are known as soon as
    /// their packets were read.
    Last,
    /// Nowhere. The file has to be read from its start.
    NotIndexed,
}

/// `VmVideo`, which only C looks into.
#[repr(C)]
struct Video {
    _opaque: [u8; 0],
}

/// `AVFrame`, the same.
#[repr(C)]
struct RawFrame {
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
    fn vm_go(video: *mut Video, time_ns: i64) -> c_int;
    fn vm_allow(video: *mut Video, packets: c_int);
    fn vm_packet(video: *mut Video, only_keys: c_int, out: *mut RawPacket) -> c_int;
    fn vm_send(video: *mut Video, alone: c_int) -> c_int;
    fn vm_drain(video: *mut Video) -> c_int;
    fn vm_frame(video: *mut Video, time_ns: *mut i64) -> c_int;
    fn vm_take(video: *mut Video) -> *mut RawFrame;
    fn vm_drop(frame: *mut RawFrame);
    fn vm_picture(
        video: *mut Video,
        frame: *const RawFrame,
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

/// A decoded frame, which stays good when others are decoded.
pub struct Frame {
    frame: NonNull<RawFrame>,
    pub time_ns: i64,
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: nobody else has it.
        unsafe { vm_drop(self.frame.as_ptr()) }
    }
}

/// One open video. Used by one thread at a time.
pub struct Handle<C: Deref<Target = AtomicBool>> {
    video: NonNull<Video>,
    /// Made by [`Box::into_raw`], because C has a pointer to it as well. Freed after
    /// the video is closed.
    input: NonNull<Input<C>>,
    pub info: Info,
}

impl<C: Deref<Target = AtomicBool>> Handle<C> {
    /// Reads the headers and the first packet. `threads` are those of the decoder.
    pub fn open(input: Input<C>, threads: i32, cut: Cut) -> Result<Self, MediaError> {
        libraries()?;
        input.proceed()?;
        let demuxer = input.demuxer();
        let input = NonNull::from(Box::leak(Box::new(input)));
        let callbacks = VmInput {
            of: input.as_ptr().cast(),
            read: input::read::<C>,
            seek: input::seek::<C>,
            stop: input::stop::<C>,
            unit_length,
            is_usual,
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
            (Ok(0), Some(video)) => {
                let handle = Self { video, input, info };
                handle.input().look_for_place(false);
                Ok(handle)
            }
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
        self.input().look_for_place(true);
        // SAFETY: the video is open, here and below.
        let code = unsafe { vm_seek(self.video.as_ptr(), after_ns) };
        self.input().look_for_place(false);
        Ok(self.check(code)? == 0)
    }

    /// Goes to the last known keyframe at this time or before it, or to the first one, and
    /// empties the decoder. The time is that of a packet. Not together with
    /// [`seek`](Self::seek).
    pub fn go(&mut self, time_ns: i64) -> Result<Place, MediaError> {
        self.input().look_for_place(true);
        // SAFETY: see above.
        let code = unsafe { vm_go(self.video.as_ptr(), time_ns) };
        self.input().look_for_place(false);
        Ok(match self.check(code)? {
            NO_INDEX => Place::NotIndexed,
            LAST => Place::Last,
            _ => Place::Found,
        })
    }

    /// From now on, so many packets and bytes may be read.
    pub fn allow(&mut self, packets: i32, bytes: u64) {
        // SAFETY: see above.
        unsafe { vm_allow(self.video.as_ptr(), packets) };
        self.input().allow(bytes);
    }

    /// Whether FFmpeg was stopped within a call, and may be in the middle of something.
    pub fn is_broken(&self) -> bool {
        self.input().is_broken()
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
            order_ns: packet.order_ns,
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

    /// Lets the decoder give back what it holds after the last packet, also if that is the
    /// last one because reading failed.
    pub fn drain(&mut self) -> Result<(), MediaError> {
        self.input().forgive();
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

    /// The next decoded frame, for longer than until the one after it.
    pub fn take(&mut self) -> Result<Option<Frame>, MediaError> {
        let Some(time_ns) = self.frame()? else {
            return Ok(None);
        };
        // SAFETY: see above. The frame belongs to nobody else.
        let frame = unsafe { vm_take(self.video.as_ptr()) };
        let frame = NonNull::new(frame).ok_or(MediaError::TooLarge)?;
        Ok(Some(Frame { frame, time_ns }))
    }

    /// Scales a frame, or the last one. `colors` is a matrix of ISO/IEC 23091-2. It is
    /// faster if all calls want the same size. Returns blue, green, red and an unused byte
    /// for each pixel, in rows of the second number of bytes.
    pub fn picture(
        &mut self,
        frame: Option<&Frame>,
        (width, height): (u32, u32),
        colors: i32,
        full_range: bool,
    ) -> Result<(&[u8], usize), MediaError> {
        let side = |side: u32| c_int::try_from(side).map_err(|_| MediaError::TooLarge);
        let (mut rows, mut stride) = (ptr::null(), 0);
        let frame = frame.map_or(ptr::null(), |frame| frame.frame.as_ptr().cast_const());
        // SAFETY: the pointers are writable, and the frame is valid or null.
        let code = unsafe {
            vm_picture(
                self.video.as_ptr(),
                frame,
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

/// Has the allocator return to the system what this process has freed. It keeps blocks of
/// the size of a frame otherwise. Threads that allocate wait meanwhile. That is longer the
/// more free blocks there are: up to 2.3 ms in the app with 2,000 photos and 2,300 blocks,
/// but 17 ms with 20,000.
pub fn return_memory() {
    // SAFETY: may be called at any time, and touches only free memory.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Whether there was something (0, 3) or not (1, 2). What went wrong while reading
/// comes first, since FFmpeg takes it for damage.
fn check<C: Deref<Target = AtomicBool>>(
    input: &Input<C>,
    code: c_int,
) -> Result<c_int, MediaError> {
    input.proceed()?;
    match code {
        0 | END | NO_INDEX | LAST => Ok(code),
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

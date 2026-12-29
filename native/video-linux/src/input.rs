//! What FFmpeg reads from: one open descriptor, with a limit and a flag to stop.

use std::{
    cell::Cell,
    ffi::{c_int, c_void},
    fs::File,
    ops::Deref,
    os::unix::fs::FileExt,
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use visual_manager_core::media::MediaError;

use crate::outline::Patch;

/// What a call took, for tests and measurements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub bytes: u64,
    pub reads: u64,
    pub seeks: u64,
    pub packets: u64,
    /// Without those that an edit cut away, which the decoder keeps for itself.
    pub decoded: u64,
}

/// Counts the [`Cost`] of all handles of one call.
#[derive(Default)]
pub struct Meter {
    pub bytes: AtomicU64,
    pub reads: AtomicU64,
    pub seeks: AtomicU64,
    pub packets: AtomicU64,
    pub decoded: AtomicU64,
}

impl Meter {
    pub fn add(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    pub fn cost(&self) -> Cost {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Cost {
            bytes: read(&self.bytes),
            reads: read(&self.reads),
            seeks: read(&self.seeks),
            packets: read(&self.packets),
            decoded: read(&self.decoded),
        }
    }
}

/// Most frames that the parts of a fragmented film may add to its index while FFmpeg
/// looks for a place. It searches them at once, and nothing can stop it. These take up
/// to 0.3 seconds, and four times as many take five. Usual parts have a few hundred.
const MAX_ADDED: u32 = 50_000;

/// Owned by a handle. `C` is a reference for a call that waits for its result, and
/// can be an [`Arc`] for a handle that outlives one.
pub struct Input<C> {
    file: Arc<File>,
    size: u64,
    at: Cell<u64>,
    /// Reading ends when the meter has counted this many bytes.
    limit: u64,
    /// The first thing that went wrong here. FFmpeg would only say that the file
    /// ended or is damaged. Nothing is read after it.
    failure: Cell<Option<MediaError>>,
    cancelled: C,
    meter: Arc<Meter>,
    /// What FFmpeg reads instead of the bytes at some places.
    patches: Arc<[Patch]>,
    /// How many of [`MAX_ADDED`] are left, while it looks for a place.
    left: Cell<Option<u32>>,
    /// The end of the last read, and where the next one goes on.
    tail: Cell<([u8; TABLE - 1], u64)>,
}

/// How much of a table of frames says how many it has: its length, name, version with
/// flags, and their number.
const TABLE: usize = 16;

impl<C: Deref<Target = AtomicBool>> Input<C> {
    pub fn new(
        file: Arc<File>,
        size: u64,
        limit: u64,
        cancelled: C,
        meter: Arc<Meter>,
        patches: Arc<[Patch]>,
    ) -> Self {
        Self {
            file,
            size,
            at: Cell::new(0),
            limit,
            failure: Cell::new(None),
            cancelled,
            meter,
            patches,
            left: Cell::new(None),
            tail: Cell::default(),
        }
    }

    /// Limits what is added to the index until `false`. The buffer of FFmpeg must be
    /// empty at first.
    pub fn limit_added(&self, is_limited: bool) {
        self.left.set(is_limited.then_some(MAX_ADDED));
    }

    /// Counts the frames in the tables that are read. FFmpeg goes through them without
    /// leaving anything out, so none is missed.
    fn count_added(&self, start: u64, bytes: &[u8]) -> Result<(), MediaError> {
        let Some(mut left) = self.left.get() else {
            return Ok(());
        };
        let (tail, end) = self.tail.get();
        let tail = match end == start {
            true => tail,
            false => Default::default(),
        };
        let bytes = [&tail, bytes].concat();
        for table in bytes.array_windows::<TABLE>() {
            let [length @ .., b't', b'r', b'u', b'n', _, _, _, _, a, b, c, d] = *table else {
                continue;
            };
            let count = match length {
                // The real one comes next, and moves the rest. Nobody needs that many bits.
                [0, 0, 0, 1] => u32::MAX,
                _ => u32::from_be_bytes([a, b, c, d]),
            };
            left = left.checked_sub(count).ok_or(MediaError::TooLarge)?;
        }
        self.left.set(Some(left));
        let tail = bytes.last_chunk().copied().unwrap_or_default();
        self.tail
            .set((tail, start + (bytes.len() - tail.len()) as u64));
        Ok(())
    }

    pub fn meter(&self) -> &Meter {
        &self.meter
    }

    /// Why nothing more is read, if so.
    pub fn proceed(&self) -> Result<(), MediaError> {
        if self.cancelled.load(Ordering::Relaxed) {
            self.failure.set(Some(MediaError::Cancelled));
        }
        self.failure.get().map_or(Ok(()), Err)
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize, MediaError> {
        self.proceed()?;
        let left = self
            .limit
            .saturating_sub(self.meter.bytes.load(Ordering::Relaxed));
        if left == 0 {
            return Err(MediaError::TooLarge);
        }
        let wanted = buffer.len().min(left.try_into().unwrap_or(usize::MAX));
        let buffer = buffer.get_mut(..wanted).unwrap_or_default();
        loop {
            match self.file.read_at(buffer, self.at.get()) {
                Ok(count) => {
                    let start = self.at.get();
                    patch(
                        buffer.get_mut(..count).unwrap_or_default(),
                        start,
                        &self.patches,
                    );
                    self.count_added(start, buffer.get(..count).unwrap_or_default())?;
                    self.at.set(start.saturating_add(count as u64));
                    Meter::add(&self.meter.bytes, count as u64);
                    Meter::add(&self.meter.reads, 1);
                    return Ok(count);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(MediaError::Unavailable(error.kind())),
            }
        }
    }

    /// Reads from a place until the buffer is full or the file ends.
    pub fn read_from(&self, at: u64, buffer: &mut [u8]) -> Result<usize, MediaError> {
        self.at.set(at);
        let mut length = 0;
        while let Some(rest) = buffer.get_mut(length..).filter(|rest| !rest.is_empty()) {
            match self.read(rest)? {
                0 => break,
                count => length += count,
            }
        }
        Ok(length)
    }

    fn seek(&self, offset: i64, whence: c_int) -> Option<u64> {
        /// Asks for the size only.
        const AVSEEK_SIZE: c_int = 0x10000;
        /// May be added to any of the others and means nothing here.
        const AVSEEK_FORCE: c_int = 0x20000;
        let from = match whence & !AVSEEK_FORCE {
            AVSEEK_SIZE => return Some(self.size),
            libc::SEEK_SET => 0,
            libc::SEEK_CUR => self.at.get(),
            libc::SEEK_END => self.size,
            _ => return None,
        };
        let to = from.checked_add_signed(offset)?;
        i64::try_from(to).ok()?;
        self.at.set(to);
        Meter::add(&self.meter.seeks, 1);
        Some(to)
    }
}

/// Writes over what was read from `start` on.
fn patch(bytes: &mut [u8], start: u64, patches: &[Patch]) {
    for (first, with) in patches {
        for (at, byte) in (*first..).zip(with) {
            let at = at
                .checked_sub(start)
                .and_then(|at| usize::try_from(at).ok());
            if let Some(old) = at.and_then(|at| bytes.get_mut(at)) {
                *old = *byte;
            }
        }
    }
}

// A panic in any of these would end the process, so they index and unwrap nothing.

/// Returns the number of bytes, or a negative error.
///
/// # Safety
///
/// `of` is a valid `Input<C>`, and `bytes` has room for `size` bytes that nobody
/// else uses meanwhile.
pub unsafe extern "C" fn read<C: Deref<Target = AtomicBool>>(
    of: *mut c_void,
    bytes: *mut u8,
    size: c_int,
) -> c_int {
    /// `AVERROR_EOF`, the tag "EOF ".
    const END: c_int = -c_int::from_le_bytes(*b"EOF ");
    let size = usize::try_from(size).unwrap_or(0);
    if size == 0 {
        return -libc::EINVAL;
    }
    // SAFETY: the caller promises both.
    let (input, buffer) = unsafe {
        (
            &*of.cast::<Input<C>>(),
            slice::from_raw_parts_mut(bytes, size),
        )
    };
    match input.read(buffer) {
        Ok(0) => END,
        // No more than `size`, which came as this type.
        Ok(count) => count as c_int,
        Err(error) => {
            input.failure.set(Some(error));
            -libc::EIO
        }
    }
}

/// Returns the new place, or a negative error.
///
/// # Safety
///
/// `of` is a valid `Input<C>`.
pub unsafe extern "C" fn seek<C: Deref<Target = AtomicBool>>(
    of: *mut c_void,
    offset: i64,
    whence: c_int,
) -> i64 {
    // SAFETY: the caller promises it.
    let input = unsafe { &*of.cast::<Input<C>>() };
    let to = input.seek(offset, whence).map(i64::try_from);
    to.and_then(Result::ok).unwrap_or(-i64::from(libc::EINVAL))
}

/// Whether FFmpeg should give up. It asks between reads.
///
/// # Safety
///
/// `of` is a valid `Input<C>`.
pub unsafe extern "C" fn stop<C: Deref<Target = AtomicBool>>(of: *mut c_void) -> c_int {
    // SAFETY: the caller promises it.
    let input = unsafe { &*of.cast::<Input<C>>() };
    c_int::from(input.proceed().is_err())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_with_too_many_frames_is_noticed_wherever_the_reads_begin() {
        let table = |length: u32, count: u32| {
            [
                &length.to_be_bytes()[..],
                b"trun",
                &[0; 4],
                &count.to_be_bytes(),
            ]
            .concat()
        };
        // Together they have as many as may be added, and one more in the second case.
        let whole = |last| [table(16, 40_000), vec![7; 5], table(0, last)].concat();
        let long = [&table(1, 0)[..], &[0; 8]].concat();
        for (bytes, is_fine) in [(whole(10_000), true), (whole(10_001), false), (long, false)] {
            for length in 1..=bytes.len() {
                let cancelled = AtomicBool::new(false);
                let file = Arc::new(File::open("/dev/null").unwrap());
                let nothing = Arc::default();
                let input = Input::new(file, 0, 0, &cancelled, Arc::default(), nothing);
                let count = || {
                    let starts = (100..).step_by(length);
                    let mut pieces = starts.zip(bytes.chunks(length));
                    pieces.try_for_each(|(start, piece)| input.count_added(start, piece))
                };
                assert_eq!(count(), Ok(()), "nothing is looked for");
                input.limit_added(true);
                let expected = match is_fine {
                    true => Ok(()),
                    false => Err(MediaError::TooLarge),
                };
                assert_eq!(count(), expected, "{length}");
            }
        }
    }

    #[test]
    fn a_patch_is_complete_wherever_the_reads_begin() {
        for length in 1..12 {
            let mut bytes: Vec<u8> = (0..12).collect();
            for (number, piece) in bytes.chunks_mut(length).enumerate() {
                let start = 100 + (number * length) as u64;
                patch(
                    piece,
                    start,
                    &[(98, [70; 4]), (104, [80; 4]), (111, [90; 4])],
                );
            }
            let expected = [70, 70, 2, 3, 80, 80, 80, 80, 8, 9, 10, 90];
            assert_eq!(bytes, expected, "{length}");
        }
    }
}

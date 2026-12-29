//! What FFmpeg reads from: one open descriptor, with a limit and a flag to stop.

use std::{
    cell::Cell,
    collections::BTreeSet,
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

use crate::{ffi::Demuxer, matroska::Names, outline::Patch};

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

/// Most parts that the lists of a fragmented film may have together, wherever a handle comes
/// across them. For a part that it did not know, FFmpeg moves all behind it, which takes up
/// to 0.6 seconds for so many. outline.rs lets 65,535 through where it looks. A few more can
/// be behind the place where it ends the film, or within a part.
const MAX_LISTED: u32 = 70_000;

/// Owned by a handle. `C` is a reference for a call that waits for its result, and
/// can be an [`Arc`] for a handle that outlives one.
pub struct Input<C> {
    file: Arc<File>,
    size: u64,
    demuxer: Demuxer,
    at: Cell<u64>,
    /// Reading ends when the meter has counted this many bytes.
    limit: Cell<u64>,
    /// The first thing that went wrong here. FFmpeg would only say that the file
    /// ended or is damaged. Nothing is read after it.
    failure: Cell<Option<MediaError>>,
    /// FFmpeg was told of the failure while it read something.
    is_broken: Cell<bool>,
    cancelled: C,
    meter: Arc<Meter>,
    /// What FFmpeg reads instead of the bytes at some places.
    patches: Arc<[Patch]>,
    /// How many of [`MAX_ADDED`] are left, while it looks for a place.
    left: Cell<Option<u32>>,
    /// How many of [`MAX_LISTED`] are left.
    listed: Cell<u32>,
    /// The lists that were counted. FFmpeg can read one again, and knows its parts then.
    lists: Cell<BTreeSet<u64>>,
    /// The end of the last read, and where the next one goes on.
    tail: Cell<([u8; HEAD - 1], u64)>,
    /// Those in the headers of a Matroska file, while FFmpeg reads some.
    names: Cell<Names>,
    has_headers: Cell<bool>,
}

/// So much of an index is read at once, before looking whether to stop.
const PIECE: usize = 64 << 10;

/// How much of a list of parts says how many it has, at most: its length and name, and 32
/// bytes with their number at the end. A table of frames says it within 16 bytes.
const HEAD: usize = 40;

impl<C: Deref<Target = AtomicBool>> Input<C> {
    pub fn new(
        file: Arc<File>,
        size: u64,
        demuxer: Demuxer,
        limit: u64,
        cancelled: C,
        meter: Arc<Meter>,
        patches: Arc<[Patch]>,
    ) -> Self {
        Self {
            file,
            size,
            demuxer,
            at: Cell::new(0),
            limit: Cell::new(limit),
            failure: Cell::new(None),
            is_broken: Cell::new(false),
            cancelled,
            meter,
            patches,
            left: Cell::new(None),
            listed: Cell::new(MAX_LISTED),
            lists: Cell::default(),
            tail: Cell::new(([0; HEAD - 1], 0)),
            names: Cell::default(),
            has_headers: Cell::new(true),
        }
    }

    /// FFmpeg looks for a place until `false`. It reads headers then, as while it opens the
    /// film: that of a part of a fragmented film, for which its buffer must be empty at
    /// first, or the index of a Matroska file, but only the first time.
    pub fn look_for_place(&self, is_looking: bool) {
        self.left.set(is_looking.then_some(MAX_ADDED));
        self.has_headers.set(is_looking);
        let mut names = self.names.take();
        names.close();
        self.names.set(names);
    }

    /// Hides or counts what FFmpeg must not have too much of.
    fn inspect(&self, start: u64, bytes: &mut [u8]) -> Result<(), MediaError> {
        match self.demuxer {
            Demuxer::Movie => self.count_added(start, bytes),
            Demuxer::Matroska if self.has_headers.get() => {
                let mut names = self.names.take();
                let result = names.look(start, bytes, self.size, |at, bytes| {
                    let mut at = at;
                    for bytes in bytes.chunks_mut(PIECE) {
                        let mut length = 0;
                        while length < bytes.len() {
                            match self.read_at(&mut bytes[length..], at)? {
                                0 => return Ok(()), // What is missing are zeros.
                                count => (length, at) = (length + count, at + count as u64),
                            }
                        }
                    }
                    Ok(())
                });
                self.names.set(names);
                result
            }
            Demuxer::Matroska => Ok(()),
        }
    }

    /// Counts the frames in the tables that are read, and the parts in the lists. FFmpeg
    /// goes through them without leaving anything out, so none is missed.
    fn count_added(&self, start: u64, bytes: &[u8]) -> Result<(), MediaError> {
        let (tail, end) = self.tail.get();
        let tail = match end == start {
            true => tail,
            false => [0; HEAD - 1],
        };
        let old = tail.len();
        let bytes = [&tail, bytes].concat();
        for (at, name) in bytes.array_windows().enumerate() {
            let is_list = match name {
                b"sidx" => true,
                b"trun" => false,
                _ => continue,
            };
            // Behind the version and flags. In a list, it is behind four numbers, two of
            // which can have 64 bits.
            let version = bytes.get(at + 4).copied();
            let count = match (is_list, version) {
                (false, _) => at + 8..at + 12,
                (true, Some(0)) => at + 26..at + 28,
                (true, Some(1)) => at + 34..at + 36,
                // FFmpeg passes others.
                _ => continue,
            };
            // Nobody needs a length of 64 bits, which would move the number.
            let is_long =
                at.checked_sub(4).and_then(|at| bytes.get(at..at + 4)) == Some(&[0, 0, 0, 1]);
            let count = match bytes.get(count.clone()).filter(|_| count.end > old) {
                Some(_) if is_long => u32::MAX,
                Some(count) => count
                    .iter()
                    .fold(0, |sum, byte| sum << 8 | u32::from(*byte)),
                // It comes with the next read, or came with the last one.
                None => continue,
            };
            match is_list {
                true => self.add_listed((start + at as u64).saturating_sub(old as u64), count)?,
                false => self.add_frames(count)?,
            }
        }
        let tail = bytes.last_chunk().copied().unwrap_or([0; HEAD - 1]);
        self.tail.set((tail, start + (bytes.len() - old) as u64));
        Ok(())
    }

    fn add_frames(&self, count: u32) -> Result<(), MediaError> {
        if let Some(left) = self.left.get() {
            let left = left.checked_sub(count).ok_or(MediaError::TooLarge)?;
            self.left.set(Some(left));
        }
        Ok(())
    }

    fn add_listed(&self, place: u64, count: u32) -> Result<(), MediaError> {
        let mut lists = self.lists.take();
        let is_new = lists.insert(place);
        self.lists.set(lists);
        if is_new {
            // Remembering an empty one costs something, too.
            let left = self.listed.get().checked_sub(count.max(1));
            self.listed.set(left.ok_or(MediaError::TooLarge)?);
        }
        Ok(())
    }

    pub fn demuxer(&self) -> Demuxer {
        self.demuxer
    }

    pub fn meter(&self) -> &Meter {
        &self.meter
    }

    /// From now on, so many bytes may be read. What went wrong is forgotten, unless FFmpeg
    /// knows of it.
    pub fn allow(&self, bytes: u64) {
        self.limit
            .set(self.meter.cost().bytes.saturating_add(bytes));
        if !self.is_broken() {
            self.failure.set(None);
        }
    }

    /// Lets the decoder go on with what was read before the failure.
    pub fn forgive(&self) {
        self.failure.set(None);
    }

    pub fn is_broken(&self) -> bool {
        self.is_broken.get()
    }

    /// Why nothing more is read, if so.
    pub fn proceed(&self) -> Result<(), MediaError> {
        if self.cancelled.load(Ordering::Relaxed) {
            self.failure.set(Some(MediaError::Cancelled));
        }
        self.failure.get().map_or(Ok(()), Err)
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize, MediaError> {
        let start = self.at.get();
        let count = self.read_at(buffer, start)?;
        let bytes = buffer.get_mut(..count).unwrap_or_default();
        patch(bytes, start, &self.patches);
        self.inspect(start, bytes)?;
        self.at.set(start.saturating_add(count as u64));
        Ok(count)
    }

    /// Reads once, as the file has it, unless that is too much or nobody waits for it.
    fn read_at(&self, buffer: &mut [u8], at: u64) -> Result<usize, MediaError> {
        self.proceed()?;
        let left = self
            .limit
            .get()
            .saturating_sub(self.meter.bytes.load(Ordering::Relaxed));
        if left == 0 {
            return Err(MediaError::TooLarge);
        }
        let wanted = buffer.len().min(left.try_into().unwrap_or(usize::MAX));
        let buffer = buffer.get_mut(..wanted).unwrap_or_default();
        loop {
            match self.file.read_at(buffer, at) {
                Ok(count) => {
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
            input.is_broken.set(true);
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
    let is_over = input.proceed().is_err();
    input.is_broken.set(input.is_broken() || is_over);
    c_int::from(is_over)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_changed_in_headers_and_not_in_frames() {
        let (cancelled, file) = (AtomicBool::new(false), File::open("/dev/null").unwrap());
        let (file, demuxer) = (Arc::new(file), Demuxer::Matroska);
        let counts = (Arc::default(), Arc::default());
        let input = Input::new(file, 1 << 20, demuxer, 0, &cancelled, counts.0, counts.1);
        // Those of the chapters of a film.
        let film = [0x10, 0x43, 0xA7, 0x70, 0x81, 0];
        let is_changed = || {
            let mut bytes = film;
            input.inspect(0, &mut bytes).unwrap();
            bytes != film
        };
        assert!(is_changed(), "while it is opened");
        for is_looking in [false, true, false] {
            input.look_for_place(is_looking);
            assert_eq!(is_changed(), is_looking);
        }
    }

    #[test]
    fn looking_through_an_index_counts_and_can_be_stopped() {
        const POINTS: usize = 100_000;
        let point = |time: usize| {
            let [a, b, c, d] = (time as u32).to_be_bytes();
            [0xBB, 0x86, 0xB3, 0x84, a, b, c, d]
        };
        let points: Vec<u8> = (0..POINTS).flat_map(point).collect();
        let length = (1 << 28 | points.len() as u32).to_be_bytes();
        let film = [&[0x1C, 0x53, 0xBB, 0x6B][..], &length, &points].concat();
        let name = format!("vm-index-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, &film).unwrap();
        let file = Arc::new(File::open(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        for (is_cancelled, limit, expected) in [
            (false, 1 << 30, Ok(())),
            (true, 1 << 30, Err(MediaError::Cancelled)),
            (false, 1 << 16, Err(MediaError::TooLarge)),
        ] {
            let (cancelled, meter) = (AtomicBool::new(is_cancelled), Arc::<Meter>::default());
            let size = film.len() as u64;
            let demuxer = Demuxer::Matroska;
            let file = file.clone();
            let input = Input::new(
                file,
                size,
                demuxer,
                limit,
                &cancelled,
                meter,
                Arc::default(),
            );
            let mut bytes = film[..100].to_vec();
            assert_eq!(input.inspect(0, &mut bytes), expected);
            if expected.is_ok() {
                assert_eq!(bytes, film[..100]);
                assert!(input.meter().cost().bytes >= points.len() as u64);
            }
        }
    }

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
                let input = Input::new(
                    file,
                    0,
                    Demuxer::Movie,
                    0,
                    &cancelled,
                    Arc::default(),
                    nothing,
                );
                let count = || {
                    let starts = (100..).step_by(length);
                    let mut pieces = starts.zip(bytes.chunks(length));
                    pieces.try_for_each(|(start, piece)| input.count_added(start, piece))
                };
                assert_eq!(count(), Ok(()), "nothing is looked for");
                input.look_for_place(true);
                let expected = match is_fine {
                    true => Ok(()),
                    false => Err(MediaError::TooLarge),
                };
                assert_eq!(count(), expected, "{length}");
            }
        }
    }

    #[test]
    fn lists_of_parts_count_once_and_for_the_life_of_a_handle() {
        let list = |version: u8, count: u16| {
            let head = [&[0, 0, 0, 40], &b"sidx"[..], &[version, 0, 0, 0]].concat();
            let times = if version == 0 { 18 } else { 26 };
            [head, vec![0; times], count.to_be_bytes().to_vec()].concat()
        };
        let whole = |last| [list(0, 40_000), vec![7; 5], list(1, last)].concat();
        let too_large = Err(MediaError::TooLarge);
        for length in 1..80 {
            for (last, expected) in [(30_000, Ok(())), (30_001, too_large)] {
                let cancelled = AtomicBool::new(false);
                let file = Arc::new(File::open("/dev/null").unwrap());
                let nothing = Arc::default();
                let input = Input::new(
                    file,
                    0,
                    Demuxer::Movie,
                    0,
                    &cancelled,
                    Arc::default(),
                    nothing,
                );
                let count = |bytes: &[u8], start| {
                    let mut pieces = (start..).step_by(length).zip(bytes.chunks(length));
                    pieces.try_for_each(|(start, piece)| input.count_added(start, piece))
                };
                assert_eq!(count(&whole(last), 100), expected, "{length}");
                // FFmpeg passes one with another version.
                assert_eq!(count(&list(2, u16::MAX), 900), Ok(()), "{length}");
                if expected.is_ok() {
                    assert_eq!(count(&whole(last), 100), Ok(()), "again, {length}");
                    input.look_for_place(true);
                    input.look_for_place(false);
                    assert_eq!(count(&list(0, 1), 500), too_large, "{length}");
                }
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

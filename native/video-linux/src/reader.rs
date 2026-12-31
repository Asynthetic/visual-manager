//! Reads the frames of a video from any place on, for the player.
//!
//! # Limits
//!
//! A poster has a limit for everything it reads. That cannot hold for a film, which may
//! have 40 GB and is played to its end. So a [`Reader`] may read so much for each seek and
//! for each further frame, and may go on as long as frames come out of it.
//!
//! Nothing that it keeps grows with the length of the film, apart from the index:
//!
//! - One packet, one frame and what the decoder refers to are in memory. A packet cannot
//!   be larger than `MAX_BLOCK` in `shim.c`, and a frame has at most [`MAX_FRAME_PIXELS`].
//! - The headers and the index have the limits of a poster, in `outline.rs`, `matroska.rs`
//!   and `input.rs`. They are read once for each handle.
//! - FFmpeg adds to the index what it passes: 24 bytes for each keyframe of a Matroska
//!   film, and up to 40 for each frame of an MP4 film in parts, as if it had been in front.
//!   A film of ten hours gets to about 80 MiB that way, and `MAX_BLOCK` ends it for any
//!   other. Everything else in a Matroska file is passed without keeping it.
//!
//! [`MAX_FRAME_PIXELS`]: crate::MAX_FRAME_PIXELS

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use visual_manager_core::{cache::Picture, geometry::Turn};

use crate::{
    Codec, Film, MediaError, Probe,
    ffi::{Cut, Demuxer, Frame, Handle, Packet, Place},
    media,
    player::Source,
    poster::Finisher,
    reading,
};

/// Raised while nobody waits for what the reader does.
pub type Stop = Arc<AtomicBool>;

/// Most bytes that a handle reads before its first frame, as for a probe.
const OPEN_BYTES: u64 = 64 << 20;
/// Most bytes and packets from a keyframe to the frame that was asked for, and to find
/// that keyframe in a film without an index. These are 70 minutes with 60 frames per
/// second. Only a film with fewer keyframes, or a jump that is as long, needs more.
const SEEK_BYTES: u64 = 512 << 20;
const SEEK_PACKETS: i32 = 1 << 18;
/// Most bytes and packets up to the next frame. The sound can go on after the picture.
const NEXT_BYTES: u64 = 256 << 20;
const NEXT_PACKETS: i32 = 20_000;
/// Most memory for decoded frames that decides how many threads there are. 4K with eight
/// takes 500 MiB, and 8K gets three to five.
const FRAME_BYTES: u64 = 1_536 << 20;
/// Pixels of the largest frame at level 6.2.
const LARGEST_HEVC: u64 = 35_651_584;
/// How much earlier another keyframe is looked for at first. It is four times as much with
/// every try, and there are eight.
const STEP_NS: i64 = 100_000_000;
const STEP_END_NS: i64 = STEP_NS << 16;
/// Packets behind the target that are decoded before that, and errors. No decoder holds back
/// so many frames.
const MOST_IN_VAIN: u32 = 64;

/// Packets that cannot be read in a row before the film ends there.
const MAX_FAILURES: u32 = 30;

/// Belongs to one thread.
pub struct Reader {
    path: PathBuf,
    film: Film<Stop>,
    cut: Cut,
    /// What the edits of the film show. All of it, if FFmpeg sees to that.
    shown: Range<i64>,
    probe: Probe,
    /// `None` if beginning again failed.
    handle: Option<Handle<Stop>>,
    /// The time of the first packet.
    first_ns: i64,
    /// The packet that was read last, if it still has to be decoded.
    ahead: Option<Packet>,
    /// The decoder was told that no more will come.
    is_drained: bool,
    /// Packets in a row that could not be read, and why there are no more of them.
    failures: u32,
    failure: Option<MediaError>,
    /// All keyframes of this handle are known.
    knows_end: bool,
    target_ns: i64,
    /// A frame at the target or after it came out.
    has_arrived: bool,
    /// Until a frame came out: an earlier time to look for a keyframe, and the step from
    /// there to the next one.
    earlier: Option<(i64, i64)>,
    /// Packets behind the target and errors since the last keyframe that was looked for.
    in_vain: u32,
    finisher: Option<((u32, Turn), Finisher)>,
}

impl Reader {
    /// The decoder gets up to `threads`, and fewer for large frames. Every call gives up
    /// within one read or one frame once `stop` is raised.
    pub fn open(path: &Path, threads: i32, stop: Stop) -> Result<Self, MediaError> {
        let meter = Arc::default();
        reading(path, stop, OPEN_BYTES, &meter, |film| {
            let mut film = Film { threads, ..film };
            let (mut handle, mut probe) = film.open(film.budget, Cut::Hide)?;
            film.threads = threads_for(&probe, threads);
            if film.threads < threads {
                drop(handle);
                handle = again(&film, Cut::Hide)?;
            }
            let info = handle.info;
            let mut opened = (handle, Cut::Hide, i64::MIN..i64::MAX);
            // FFmpeg lets a film begin with the first frame after the cut, although one from
            // before can still be on screen. It can only tell when that was if it leaves the
            // edit alone, which it does only with a single one.
            if info.is_cut != 0 && film.edits == 1 && info.duration_ns > 0 {
                let end = info.start_ns.saturating_add(info.duration_ns);
                opened = (again(&film, Cut::Show)?, Cut::Show, info.start_ns..end);
            }
            if film.is_beginning {
                probe.duration = None;
            }
            let (mut handle, cut, shown) = opened;
            let first = handle.packet(false)?.ok_or(MediaError::Corrupt)?;
            Ok(Self {
                path: path.into(),
                film,
                cut,
                shown,
                probe,
                handle: Some(handle),
                first_ns: first.time_ns,
                ahead: Some(first),
                is_drained: false,
                failures: 0,
                failure: None,
                knows_end: false,
                target_ns: 0,
                has_arrived: false,
                earlier: None,
                in_vain: 0,
                finisher: None,
            })
        })
    }

    /// Begins again at the start of the film.
    fn restart(&mut self) -> Result<(), MediaError> {
        self.ahead = None;
        // First, because the frames of both would take twice the memory.
        self.handle = None;
        let handle = self.handle.insert(again(&self.film, self.cut)?);
        self.knows_end = false;
        handle.allow(SEEK_PACKETS, SEEK_BYTES);
        self.ahead = handle.packet(false)?;
        Ok(())
    }

    fn handle(&mut self) -> Result<&mut Handle<Stop>, MediaError> {
        self.handle.as_mut().ok_or(MediaError::Corrupt)
    }

    /// Makes the next packet a keyframe from which the target can be decoded.
    fn find(&mut self) -> Result<(), MediaError> {
        let mut time = self.target_ns.max(self.first_ns);
        if self.cut == Cut::Show {
            // FFmpeg takes off what lies in front of the edit, although the times of the
            // packets are already without it.
            time = time.saturating_add(self.shown.start.saturating_sub(self.first_ns));
        }
        self.find_from(time, STEP_NS)
    }

    fn find_from(&mut self, mut time: i64, mut step: i64) -> Result<(), MediaError> {
        self.ahead = None;
        self.in_vain = 0;
        let target = self.target_ns.max(self.first_ns);
        while step < STEP_END_NS {
            let mut place = self.handle()?.go(time)?;
            if place == Place::Last && !self.knows_end {
                self.explore()?;
                place = self.handle()?.go(time)?;
            }
            if place == Place::NotIndexed {
                return self.restart();
            }
            self.ahead = self.handle()?.packet(false)?;
            let Some(first) = self.ahead else {
                return Ok(());
            };
            // Hidden ones behind the end lead nowhere. Those in front of the start do, but
            // an earlier keyframe does as well.
            let late = first.time_ns.saturating_sub(target);
            let before = first.order_ns.min(time);
            time = time
                .saturating_sub(late.max(0))
                .min(before)
                .saturating_sub(step);
            step *= 4;
            if late <= 0 && !first.is_hidden {
                let is_last = first.time_ns <= self.first_ns || step == STEP_END_NS;
                self.earlier = (!is_last).then_some((time, step));
                return Ok(());
            }
        }
        Ok(())
    }

    /// Reads on until FFmpeg has seen all keyframes up to the target.
    fn explore(&mut self) -> Result<(), MediaError> {
        loop {
            match self.handle()?.packet(false) {
                Ok(Some(packet)) if packet.time_ns > self.target_ns => return Ok(()),
                Ok(Some(_)) => {}
                // What is behind the damage is decoded from the last one in front of it.
                Ok(None) | Err(MediaError::Corrupt) => {
                    self.knows_end = true;
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// How many frames a decoder keeps, at most: those that others refer to, and for each
/// thread the one that it works on, those it waits for and one that is ready. H.264 can refer
/// to sixteen, or keep that many to put them in order.
pub fn kept_frames(probe: &Probe, threads: i32) -> u64 {
    let threads = u64::from(threads.unsigned_abs());
    match probe.codec {
        Codec::H264 => 20 + 3 * threads,
        Codec::Hevc => {
            // Fewer the closer it is to the largest frame of the standard (H.265, A.4.2).
            let quarters = 4 * u64::from(probe.coded_width) * u64::from(probe.coded_height);
            let kept = match quarters.div_ceil(LARGEST_HEVC) {
                0..=1 => 16,
                2 => 12,
                3 => 8,
                _ => 6,
            };
            4 + kept + 3 * threads
        }
        _ => 8 + 4 * threads,
    }
}

/// How many threads may decode a video.
pub fn threads_for(probe: &Probe, most: i32) -> i32 {
    let fits = |threads: &i32| kept_frames(probe, *threads) * probe.frame_bytes <= FRAME_BYTES;
    (2..=most).rev().find(fits).unwrap_or(1)
}

/// Another handle, at the start of the film.
fn again(film: &Film<Stop>, cut: Cut) -> Result<Handle<Stop>, MediaError> {
    let limit = film.meter.cost().bytes.saturating_add(OPEN_BYTES);
    film.open(limit, cut).map(|(handle, _)| handle)
}

impl Source for Reader {
    type Frame = Frame;

    fn probe(&self) -> Probe {
        self.probe
    }

    fn look(&self) -> Result<(), MediaError> {
        match media::fingerprint(&self.path)? == self.probe.fingerprint {
            true => Ok(()),
            false => Err(MediaError::ChangedWhileReading),
        }
    }

    fn seek(&mut self, target_ns: i64) -> Result<i64, MediaError> {
        self.target_ns = target_ns.min(self.shown.end - 1).max(self.shown.start);
        self.has_arrived = false;
        self.earlier = None;
        self.is_drained = false;
        self.failures = 0;
        self.failure = None;
        if self.handle.as_ref().is_none_or(Handle::is_broken) {
            self.restart()?;
        }
        self.handle()?.allow(SEEK_PACKETS, SEEK_BYTES);
        // Right after opening, this saves reading the index.
        let is_first = |packet: Packet| packet.time_ns == self.first_ns;
        if self.target_ns > self.first_ns || !self.ahead.is_some_and(is_first) {
            self.find()?;
        }
        Ok(self.target_ns)
    }

    fn next(&mut self) -> Result<Option<(i64, Frame)>, MediaError> {
        if self.has_arrived {
            self.handle()?.allow(NEXT_PACKETS, NEXT_BYTES);
        }
        loop {
            let frame = match self.handle()?.take() {
                // Nobody has to know of the damage if an earlier keyframe leads to a frame.
                // Some decoders say so again and again, whatever they get.
                Err(MediaError::Corrupt) if self.earlier.is_some() => {
                    self.in_vain += 1;
                    if self.in_vain <= MOST_IN_VAIN {
                        continue;
                    }
                    None
                }
                frame => frame?,
            };
            // Some films have keyframes that are not whole pictures. The decoder gives back
            // nothing until the frames behind them have added the rest.
            if (frame.is_some() || self.is_drained || self.in_vain > MOST_IN_VAIN)
                && let Some((time, step)) = self.earlier.take()
                && (frame.as_ref()).is_none_or(|frame| frame.time_ns > self.target_ns)
            {
                (self.is_drained, self.failures, self.failure) = (false, 0, None);
                self.find_from(time, step)?;
                continue;
            }
            if let Some(frame) = frame {
                self.has_arrived |= frame.time_ns >= self.target_ns;
                let is_shown = frame.time_ns < self.shown.end;
                return Ok(is_shown.then_some((frame.time_ns, frame)));
            }
            if self.is_drained {
                return self.failure.map_or(Ok(None), Err);
            }
            let packet = match self.ahead.take() {
                Some(packet) => Ok(Some(packet)),
                None => self.handle()?.packet(false),
            };
            match packet {
                Ok(Some(packet)) => {
                    self.failures = 0;
                    self.in_vain += u32::from(packet.order_ns > self.target_ns);
                    match self.handle()?.send(false) {
                        Err(MediaError::Corrupt) if self.earlier.is_some() => self.in_vain += 1,
                        result => result?,
                    }
                    continue;
                }
                // The index of an MP4 file says that there is another frame, so the file
                // was cut short. A Matroska file that ends like this is an unfinished
                // recording, of which nothing else is missing.
                Ok(None) if self.failures > 0 && self.film.demuxer == Demuxer::Movie => {
                    self.failure = Some(MediaError::Corrupt);
                }
                Ok(None) => {}
                Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
                // The next one may be good.
                Err(MediaError::Corrupt) if self.failures < MAX_FAILURES => {
                    self.failures += 1;
                    return Err(MediaError::Corrupt);
                }
                Err(error) => self.failure = Some(error),
            }
            // The threads still have the frames in front of the end.
            self.is_drained = true;
            self.handle()?.drain()?;
        }
    }

    fn picture(
        &mut self,
        frame: &Frame,
        max_pixel: u32,
        turn: Turn,
    ) -> Result<Picture, MediaError> {
        let asked = (max_pixel, turn);
        let last = self.finisher.take().filter(|(of, _)| *of == asked);
        let finisher = last.unwrap_or_else(|| (asked, Finisher::new(&self.probe, max_pixel, turn)));
        let (_, finisher) = self.finisher.insert(finisher);
        let handle = self.handle.as_mut().ok_or(MediaError::Corrupt)?;
        finisher.run(handle, Some(frame))
    }

    fn read_bytes(&self) -> u64 {
        self.film.meter.cost().bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn several_threads_make_the_same_pictures() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        for name in [
            "count-h264-1080p60.mkv",
            "count-hevc-1080p60.mov",
            "hevc10.mkv",
            "full-range.mp4",
            "rgb-wide.mp4",
            "av1.mkv",
        ] {
            let folders = ["tests/fixtures", "../video/tests/fixtures"];
            let paths = folders.map(|folder| root.join(folder).join(name));
            let path = paths.iter().find(|path| path.exists()).unwrap();
            for side in [4_000, 333] {
                let mut readers = [1, 8].map(|threads| Reader::open(path, threads, Arc::default()));
                let mut picture = |target| {
                    readers.each_mut().map(|reader| {
                        let reader = reader.as_mut().unwrap();
                        reader.seek(target).unwrap();
                        let (time, frame) = reader.next().unwrap().unwrap();
                        (time, reader.picture(&frame, side, Turn::None).unwrap())
                    })
                };
                for target in [0, 500_000_000] {
                    let [one, eight] = picture(target);
                    assert!(one == eight, "{name} {side} {target}");
                }
            }
        }
    }
}

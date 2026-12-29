//! Finds the parts of a file that FFmpeg must not see.
//!
//! Its demuxers take in everything that a file has before they say what is there.
//! That of MP4 builds a table for every track, and a track of 500 bytes can claim a
//! table of hundreds of MiB. That of Matroska reads all fonts into memory. So the
//! containers are walked here first, by their headers alone, and what a picture does
//! not need gets another name, which FFmpeg skips.

use std::{cell::Cell, ops::Deref, sync::atomic::AtomicBool};

use visual_manager_core::media::MediaError;

use crate::{ffi::Demuxer, input::Input};

/// Four bytes that are read instead of those at a place of the file.
pub type Patch = (u64, [u8; 4]);

/// Most boxes or elements to look at. Usual files have less than a hundred.
const MAX_PARTS: u32 = 10_000;
/// Most frames that may share one size. Others cost four bytes each in the file, but
/// these are only a number, and tables are made for it. They have to fit into the
/// file as well, because FFmpeg can search for hours among frames that are not there.
const MAX_EQUAL: u32 = 1 << 20;

/// The element of Matroska that has fonts and covers.
const ATTACHMENTS: u32 = 0x1941_A469;

/// What to read instead, so that FFmpeg sees one video and no attachments. A film
/// that this does not understand is left to FFmpeg as it is.
pub fn patches<C: Deref<Target = AtomicBool>>(
    input: &Input<C>,
    size: u64,
    demuxer: Demuxer,
) -> Result<Vec<Patch>, MediaError> {
    let outline = Outline {
        input,
        size,
        left: Cell::new(MAX_PARTS),
    };
    match demuxer {
        Demuxer::Movie => outline.movie(),
        Demuxer::Matroska => outline.matroska(),
    }
}

struct Outline<'a, C> {
    input: &'a Input<C>,
    size: u64,
    left: Cell<u32>,
}

/// A box of MP4 or an element of Matroska.
struct Part<T> {
    at: u64,
    kind: T,
    /// Where its contents begin and end.
    body: u64,
    end: u64,
}

#[derive(Default)]
struct Track {
    at: u64,
    id: u32,
    is_video: bool,
    /// The tracks that have its chapters. Their pictures are not the film.
    chapters: Vec<u32>,
    claims_too_much: bool,
    /// Covers, which would be streams of their own.
    extras: Vec<u64>,
}

impl<C: Deref<Target = AtomicBool>> Outline<'_, C> {
    /// Fewer than `N` bytes at the end of the file become zeros.
    fn bytes<const N: usize>(&self, at: u64) -> Result<([u8; N], usize), MediaError> {
        let mut bytes = [0; N];
        let count = self.input.read_from(at, &mut bytes)?;
        Ok((bytes, count))
    }

    fn number(&self, at: u64) -> Result<u32, MediaError> {
        Ok(u32::from_be_bytes(self.bytes(at)?.0))
    }

    fn count(&self) -> Result<(), MediaError> {
        let left = self.left.get().checked_sub(1);
        self.left.set(left.ok_or(MediaError::TooLarge)?);
        Ok(())
    }

    /// The box that begins at a place, if there is one before `end`.
    fn atom(&self, at: u64, end: u64) -> Result<Option<Part<[u8; 4]>>, MediaError> {
        if end.saturating_sub(at) < 8 {
            return Ok(None);
        }
        self.count()?;
        let ([a, b, c, d, kind @ .., _, _, _, _, _, _, _, _], count) = self.bytes::<16>(at)?;
        if count < 8 {
            return Ok(None);
        }
        let (header, length) = match u32::from_be_bytes([a, b, c, d]) {
            0 => (8, end - at),
            1 => (16, u64::from_be_bytes(self.bytes(at + 8)?.0)),
            length => (8, u64::from(length)),
        };
        Ok((length >= header).then(|| Part {
            at,
            kind,
            body: at + header,
            end: at.saturating_add(length).min(end),
        }))
    }

    /// Calls `each` for the boxes in a part of the file until it returns false.
    fn atoms(
        &self,
        mut at: u64,
        end: u64,
        each: &mut dyn FnMut(Part<[u8; 4]>) -> Result<bool, MediaError>,
    ) -> Result<(), MediaError> {
        while let Some(atom) = self.atom(at, end)? {
            at = atom.end;
            if !each(atom)? {
                break;
            }
        }
        Ok(())
    }

    fn movie(&self) -> Result<Vec<Patch>, MediaError> {
        let mut hidden = Vec::new();
        let mut has_header = false;
        self.atoms(0, self.size, &mut |atom| {
            match &atom.kind {
                // The parts of a fragmented film follow, which can be thousands.
                b"moof" => return Ok(false),
                b"moov" if !has_header => {
                    has_header = true;
                    self.header(&atom, &mut hidden)?;
                }
                b"trak" | b"meta" | b"udta" => hidden.push(atom.at),
                _ => {}
            }
            Ok(true)
        })?;
        // After the length. `skip` is a box without a meaning.
        Ok(hidden.into_iter().map(|at| (at + 4, *b"skip")).collect())
    }

    fn header(&self, moov: &Part<[u8; 4]>, hidden: &mut Vec<u64>) -> Result<(), MediaError> {
        let mut tracks = Vec::new();
        self.atoms(moov.body, moov.end, &mut |atom| {
            match &atom.kind {
                b"trak" => tracks.push(self.track(&atom)?),
                // The keys of a protected film are how it is recognized.
                b"mvhd" | b"mvex" | b"pssh" => {}
                // Packed, as some old films are. It could unpack to any claim.
                b"cmov" => return Err(MediaError::Unsupported),
                _ => hidden.push(atom.at),
            }
            Ok(true)
        })?;
        let chapters: Vec<u32> = tracks
            .iter()
            .flat_map(|track| &track.chapters)
            .copied()
            .collect();
        let is_shown = |track: &Track| track.is_video && !chapters.contains(&track.id);
        let Some(shown) = tracks.iter().position(is_shown) else {
            return match tracks.is_empty() {
                true => Ok(()),
                false => Err(MediaError::Unsupported),
            };
        };
        let film = tracks.swap_remove(shown);
        if film.claims_too_much {
            return Err(MediaError::Corrupt);
        }
        hidden.extend(film.extras);
        hidden.extend(tracks.iter().map(|track| track.at));
        Ok(())
    }

    fn track(&self, trak: &Part<[u8; 4]>) -> Result<Track, MediaError> {
        let mut track = Track {
            at: trak.at,
            ..Track::default()
        };
        self.inside(trak, *b"trak", &mut track)?;
        Ok(track)
    }

    fn inside(
        &self,
        parent: &Part<[u8; 4]>,
        kind: [u8; 4],
        track: &mut Track,
    ) -> Result<(), MediaError> {
        self.atoms(parent.body, parent.end, &mut |atom| {
            match (&kind, &atom.kind) {
                (b"trak", b"tkhd") => {
                    let ([version], _) = self.bytes(atom.body)?;
                    // Behind two times, which the second version has in 64 bits.
                    let id = if version == 1 { 20 } else { 12 };
                    track.id = self.number(atom.body + id)?;
                }
                (b"trak", b"udta" | b"meta") => track.extras.push(atom.at),
                (b"tref", b"chap") => {
                    let ids = (atom.end - atom.body.min(atom.end)) / 4;
                    for id in 0..ids.min(16) {
                        track.chapters.push(self.number(atom.body + 4 * id)?);
                    }
                }
                // There is another one in `minf`, about the data.
                (b"mdia", b"hdlr") => {
                    track.is_video = self.bytes(atom.body + 8)?.0 == *b"vide";
                }
                (b"stbl", b"stsz") => {
                    // Zero if each frame has a size of its own.
                    let each = u64::from(self.number(atom.body + 4)?);
                    let count = self.number(atom.body + 8)?;
                    let is_too_much = count > MAX_EQUAL || each * u64::from(count) > self.size;
                    track.claims_too_much |= each != 0 && is_too_much;
                }
                (b"trak", b"mdia" | b"tref") | (b"mdia", b"minf") | (b"minf", b"stbl") => {
                    self.inside(&atom, atom.kind, track)?;
                }
                _ => {}
            }
            Ok(true)
        })
    }

    /// The element that begins at a place, with its number. One of unknown length
    /// goes on to `end`.
    fn element(&self, at: u64, end: u64) -> Result<Option<Part<u32>>, MediaError> {
        if at >= end {
            return Ok(None);
        }
        self.count()?;
        let (start, count) = self.bytes::<12>(at)?;
        // The zeros in front of the first one say how many bytes follow.
        let id = start[0].leading_zeros() as usize + 1;
        let long = start.get(id).map_or(9, |first| first.leading_zeros() + 1) as usize;
        if id > 4 || long > 8 || count < id + long {
            return Ok(None);
        }
        let whole = |bytes: &[u8]| {
            let add = |sum, byte: &u8| sum << 8 | u64::from(*byte);
            bytes.iter().fold(0, add)
        };
        let most = (1_u64 << (7 * long)) - 1;
        let length = whole(&start[id..id + long]) & most;
        let body = at + (id + long) as u64;
        Ok(Some(Part {
            at,
            kind: whole(&start[..id]) as u32,
            body,
            end: match length == most {
                true => end,
                false => body.saturating_add(length).min(end),
            },
        }))
    }

    fn matroska(&self) -> Result<Vec<Patch>, MediaError> {
        const SEGMENT: u32 = 0x1853_8067;
        const CLUSTER: u32 = 0x1F43_B675;
        const SEEK_HEAD: u32 = 0x114D_9B74;
        /// Not the number of anything.
        const NOTHING: u32 = 0x1941_A468;

        let mut found = Vec::new();
        let mut at = 0;
        let segment = loop {
            match self.element(at, self.size)? {
                Some(element) if element.kind == SEGMENT => break element,
                Some(element) => at = element.end,
                None => return Ok(Vec::new()),
            }
        };
        at = segment.body;
        // The frames follow, and what is behind them is found by the list in front.
        while let Some(element) = self.element(at, segment.end)?
            && element.kind != CLUSTER
        {
            match element.kind {
                ATTACHMENTS => found.push(element.at),
                SEEK_HEAD => self.listed(&element, segment.body, &mut found)?,
                _ => {}
            }
            at = element.end;
        }
        found.sort_unstable();
        found.dedup();
        let mut patches = Vec::new();
        for at in found {
            if self.number(at)? == ATTACHMENTS {
                patches.push((at, NOTHING.to_be_bytes()));
            }
        }
        Ok(patches)
    }

    /// Adds the places of attachments in a list of what is where.
    fn listed(
        &self,
        list: &Part<u32>,
        origin: u64,
        found: &mut Vec<u64>,
    ) -> Result<(), MediaError> {
        const SEEK_ID: u32 = 0x53AB;
        const SEEK_POSITION: u32 = 0x53AC;
        let mut at = list.body;
        while let Some(entry) = self.element(at, list.end)? {
            at = entry.end;
            let (mut inner, mut place, mut is_wanted) = (entry.body, None, false);
            while let Some(element) = self.element(inner, entry.end)? {
                inner = element.end;
                let length = element.end - element.body.min(element.end);
                if element.kind == SEEK_ID {
                    is_wanted = length == 4 && self.number(element.body)? == ATTACHMENTS;
                } else if element.kind == SEEK_POSITION && (1..=8).contains(&length) {
                    let position = u64::from_be_bytes(self.bytes(element.body)?.0);
                    place = origin.checked_add(position >> (8 * (8 - length)));
                }
            }
            found.extend(place.filter(|_| is_wanted));
        }
        Ok(())
    }
}

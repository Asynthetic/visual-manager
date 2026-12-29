//! Finds the parts of a file that FFmpeg must not see.
//!
//! Its demuxers take in everything that a file has before they say what is there.
//! That of MP4 builds a table for every track, and a track of 500 bytes can claim a
//! table of hundreds of MiB. That of Matroska reads all fonts into memory, and goes
//! through all chapters for each of them, when nothing can stop it. So the
//! containers are walked here first, by their headers alone, and what a picture does
//! not need gets another name, which FFmpeg skips.
//!
//! The demuxer of MP4 also takes most boxes wherever they are, a table of frames in
//! the header of a track as well as in its place. So only what is at its place stays.

use std::{
    cell::Cell,
    collections::BTreeSet,
    ops::{Deref, Range},
    sync::atomic::AtomicBool,
};

use visual_manager_core::media::MediaError;

use crate::{ffi::Demuxer, input::Input};

/// Four bytes that are read instead of those at a place of the file.
pub type Patch = (u64, [u8; 4]);

/// Most boxes or elements to look at. Usual files have less than a hundred.
const MAX_PARTS: u32 = 10_000;
/// Most frames that may share one size, or have packed ones. Others cost four bytes each
/// in the file, but these are only a number or half a byte, and tables are made for it.
const MAX_EQUAL: u32 = 1 << 20;
/// Of those, how many any file may claim. The tables for them take a few MiB. For more,
/// the file has to be as large as a list of their sizes would be. It need not have the
/// frames themselves, because it can be the start of a film.
const FREE_EQUAL: u32 = 20_000;
/// Most entries that the index of a film may get, enough for 19 hours with 60 frames per
/// second. They take up to 300 MiB.
const MAX_ENTRIES: u64 = 1 << 22;
/// Most edits. FFmpeg can go through all frames for each of them, and nothing can stop
/// it. With this many and the frames that [`MAX_ENTRIES`] leaves, it takes 0.3 seconds.
const MAX_EDITS: u64 = 1_000;
/// How often FFmpeg lets edits repeat all frames in the index.
const MAX_REPEATS: u64 = 16;
/// Most bytes that describe the frames of a track. Usual are less than a thousand.
const MAX_DESCRIPTION: u64 = 512 << 10;

/// Most bytes that FFmpeg may read to find all parts of a fragmented film. A quarter
/// of what a probe may read is left for the rest.
const MAX_HEADS: u64 = 48 << 20;
/// What it reads behind a box that it jumps over, the size of its buffer in `shim.c`.
const JUMP: u64 = 4 << 10;
/// It does not jump over less than this and its buffer, but reads on.
const SHORT: u64 = (32 << 10) + JUMP;
/// Most parts that lists of them may have together, which is as many as one can have. A
/// list can say that its parts are in front of all others, and FFmpeg moves those then.
const MAX_LISTED: u64 = 65_535;
/// Most bytes of a listed part. With one more bit, it would be another list.
const MAX_PART: u32 = u32::MAX >> 1;

/// Most bytes of Matroska that describe a film and its tracks. In memory they can take
/// thirty times as much. Usual are a few thousand, and fonts are somewhere else.
const MAX_TRACKS: u64 = 4 << 20;
/// Most bytes of its index, which can take twelve times as much. That of ten hours with a
/// keyframe every second takes one MiB.
const MAX_INDEX: u64 = 8 << 20;

/// What FFmpeg may see of a file.
pub struct Shown {
    pub patches: Vec<Patch>,
    /// It is only the beginning of the film, so nobody knows how long that is.
    pub is_beginning: bool,
}

/// What to read instead, so that FFmpeg sees one video and nothing that a picture does
/// not need. A film that this does not understand is left to FFmpeg as it is.
pub fn shown<C: Deref<Target = AtomicBool>>(
    input: &Input<C>,
    size: u64,
    demuxer: Demuxer,
) -> Result<Shown, MediaError> {
    let outline = Outline {
        input,
        size,
        left: Cell::new(MAX_PARTS),
    };
    match demuxer {
        Demuxer::Movie => outline.movie(),
        Demuxer::Matroska => Ok(Shown {
            patches: outline.matroska()?,
            is_beginning: false,
        }),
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

/// A list of the parts of a fragmented film that have something of one track.
struct List {
    at: u64,
    track: u32,
    /// Whether its length has 32 bits.
    has_short_length: bool,
    /// Where it says how far the parts are.
    distances: [Option<u64>; 2],
    count: u64,
    /// The size of its last part, and where that is said.
    last: (u64, u32),
    end: u64,
    /// Where its parts begin and end.
    parts: Range<u64>,
}

/// Where the name of a box is, behind its length.
fn name(atom: &Part<[u8; 4]>) -> u64 {
    atom.at + 4
}

#[derive(Default)]
struct Track {
    /// Where its name is.
    name: u64,
    id: u32,
    is_video: bool,
    /// The tracks that have its chapters. Their pictures are not the film.
    chapters: Vec<u32>,
    frames: u64,
    edits: u64,
    /// Why FFmpeg must not see this track.
    problem: Option<MediaError>,
    /// Places of names to hide: of covers, which would be streams of their own, and of
    /// everything that is not where it belongs.
    hidden: Vec<u64>,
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

    fn movie(&self) -> Result<Shown, MediaError> {
        let (mut hidden, mut patches) = (Vec::new(), Vec::new());
        let (mut has_header, mut film, mut spare) = (false, None, None);
        let (mut parts, mut listed) = (None, 0);
        let (mut lists, mut others) = (Vec::new(), Vec::new());
        self.atoms(0, self.size, &mut |atom| {
            match &atom.kind {
                // The parts of a fragmented film follow, which can be thousands.
                b"moof" if has_header => {
                    parts = Some(atom.at);
                    return Ok(false);
                }
                b"sidx" => match self.list(&atom)? {
                    Some(list) if film == Some(list.track) && listed + list.count <= MAX_LISTED => {
                        listed += list.count;
                        lists.push(list);
                    }
                    // FFmpeg passes those of tracks that it does not see.
                    other => {
                        others.extend(other);
                        hidden.push(name(&atom));
                    }
                },
                b"moov" | b"hoov" if !has_header && self.is_header(&atom)? => {
                    has_header = true;
                    film = self.header(&atom, &mut hidden)?;
                }
                b"free" if spare.is_none() && self.is_header(&atom)? => spare = Some(atom),
                b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip" => {}
                _ => hidden.push(name(&atom)),
            }
            Ok(true)
        })?;
        // FFmpeg looks into it only if there is no other header at all.
        if let Some(atom) = spare.filter(|_| !has_header) {
            self.header(&atom, &mut hidden)?;
        }
        // With a complete list, FFmpeg reads only the first part now.
        let list = match parts {
            Some(first) => self.complete(&lists, &others, first)?,
            None => None,
        };
        let is_listed = list.is_some();
        patches.extend(list.into_iter().flatten());
        let rest = match parts.filter(|_| !is_listed) {
            Some(at) => self.rest(at, listed)?,
            None => None,
        };
        // A box without a meaning.
        let hide = |at| (at, *b"skip");
        patches.extend(hidden.into_iter().map(hide));
        // A box with a length of zero goes on to the end of the file.
        patches.extend(rest.into_iter().flat_map(|at| [(at, [0; 4]), hide(at + 4)]));
        Ok(Shown {
            patches,
            is_beginning: rest.is_some(),
        })
    }

    /// FFmpeg reads the heads of all parts of a fragmented film that has no complete list
    /// of them. Returns where it has to stop so that this ends, if it has to. The parts
    /// begin at `at`, and lists in front of them have `listed` ones.
    fn rest(&self, mut at: u64, mut listed: u64) -> Result<Option<u64>, MediaError> {
        // Every box is paid for.
        const LEAST: u64 = 64;
        self.left.set(u32::MAX);
        let (mut left, mut has_frames) = (MAX_HEADS, false);
        while let Some(atom) = self.atom(at, self.size)? {
            let length = atom.end - atom.at;
            let cost = match &atom.kind {
                b"moof" | b"sidx" => length,
                _ if length <= SHORT => length,
                _ => JUMP,
            };
            if atom.kind == *b"sidx" {
                listed += self.parts_in(&atom)?;
            }
            let rest = left.checked_sub(cost.max(LEAST));
            if has_frames && (rest.is_none() || listed > MAX_LISTED) {
                return Ok(Some(atom.at));
            }
            left = rest.unwrap_or(0);
            has_frames |= atom.kind == *b"mdat";
            at = atom.end;
        }
        Ok(None)
    }

    /// Where the entries of a list of parts begin. Two times in front of them have 64
    /// bits in the second version.
    fn entries(&self, sidx: &Part<[u8; 4]>) -> Result<u64, MediaError> {
        let ([version], _) = self.bytes(sidx.body)?;
        Ok(sidx.body + if version == 0 { 24 } else { 32 })
    }

    /// How many parts a list has.
    fn parts_in(&self, sidx: &Part<[u8; 4]>) -> Result<u64, MediaError> {
        let count = self.bytes(self.entries(sidx)? - 2)?.0;
        Ok(u16::from_be_bytes(count).into())
    }

    /// `None` for a list that FFmpeg passes, or that ends the film for it: without parts, or
    /// with other lists in it.
    fn list(&self, sidx: &Part<[u8; 4]>) -> Result<Option<List>, MediaError> {
        const ENTRY: usize = 12;
        let ([version], _) = self.bytes(sidx.body)?;
        let (first, count) = (self.entries(sidx)?, self.parts_in(sidx)?);
        let mut entries = vec![0; count as usize * ENTRY];
        self.input.read_from(first, &mut entries)?;
        let sizes = entries.as_chunks::<ENTRY>().0.iter();
        let sizes = sizes.map(|[a, b, c, d, ..]| u32::from_be_bytes([*a, *b, *c, *d]));
        let Some(last) = sizes.clone().next_back() else {
            return Ok(None);
        };
        if version > 1 || sizes.clone().any(|size| size > MAX_PART) {
            return Ok(None);
        }
        // How far the first part is from the list, in 64 bits in the second version.
        let (near, far) = (first - 8, (version == 1).then_some(first - 12));
        let distance = far.map_or(Ok(0), |at| self.number(at))?;
        let distance = u64::from(distance) << 32 | u64::from(self.number(near)?);
        let parts = sidx.end.saturating_add(distance);
        Ok(Some(List {
            at: sidx.at,
            track: self.number(sidx.body + 4)?,
            has_short_length: sidx.body == sidx.at + 8,
            distances: [Some(near), far],
            count,
            last: (first + (count - 1) * ENTRY as u64, last),
            end: sidx.end,
            parts: parts..parts.saturating_add(sizes.map(u64::from).sum()),
        }))
    }

    /// What makes FFmpeg find all parts of the film with one of its `lists`, if that can be.
    /// The parts begin at `first`.
    ///
    /// FFmpeg goes by a list only if its parts begin right behind it and go on to the end of
    /// the film. But those of other tracks can be between them, and the last parts can have
    /// nothing but sound. So such a list gets longer, and so does its last part.
    fn complete(
        &self,
        lists: &[List],
        others: &[List],
        first: u64,
    ) -> Result<Option<Vec<Patch>>, MediaError> {
        // Only another list may be behind all parts, which has its length at its end.
        let other = u64::from(self.number(self.size.saturating_sub(4))?);
        let ends = [self.size, self.size.saturating_sub(other)];
        let is_whole = |list: &&List| ends.contains(&list.parts.end);
        let is_used = |list: &&List| list.parts.start == list.end && is_whole(list);
        if lists.iter().any(|list| is_used(&list)) {
            return Ok(Some(Vec::new()));
        }
        let ([list], Some(whole)) = (lists, lists.iter().chain(others).find(is_whole)) else {
            return Ok(None);
        };
        let (last, size) = list.last;
        let length = first.checked_sub(list.at);
        let size = (whole.parts.end.checked_sub(list.parts.end)).map(|more| u64::from(size) + more);
        let short = |number: Option<u64>| number.and_then(|number| u32::try_from(number).ok());
        let (Some(length), Some(size)) = (short(length), short(size)) else {
            return Ok(None);
        };
        if list.parts.start != first || !list.has_short_length || size > MAX_PART {
            return Ok(None);
        }
        let mut patches = vec![(list.at, length.to_be_bytes()), (last, size.to_be_bytes())];
        let distances = list.distances.into_iter().flatten();
        patches.extend(distances.map(|at| (at, [0; 4])));
        Ok(Some(patches))
    }

    /// Whether FFmpeg takes this for the header of a film. Some recorders give it its
    /// name only at the end, so it goes by the first box in others.
    fn is_header(&self, atom: &Part<[u8; 4]>) -> Result<bool, MediaError> {
        Ok(atom.kind == *b"moov"
            || self.number(atom.at)? >= 8
                && matches!(&self.bytes(atom.at + 12)?.0, b"mvhd" | b"cmov"))
    }

    /// Hides all tracks but one, and returns its number.
    fn header(
        &self,
        moov: &Part<[u8; 4]>,
        hidden: &mut Vec<u64>,
    ) -> Result<Option<u32>, MediaError> {
        let mut tracks = Vec::new();
        self.atoms(moov.body, moov.end, &mut |atom| {
            match &atom.kind {
                b"trak" => tracks.push(self.track(&atom)?),
                // The keys of a protected film are how it is recognized.
                b"mvhd" | b"pssh" => {}
                b"mvex" => self.atoms(atom.body, atom.end, &mut |atom| {
                    if atom.kind != *b"trex" {
                        hidden.push(name(&atom));
                    }
                    Ok(true)
                })?,
                // Packed, as some old films are. It could unpack to any claim.
                b"cmov" => return Err(MediaError::Unsupported),
                _ => hidden.push(name(&atom)),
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
                true => Ok(None),
                false => Err(MediaError::Unsupported),
            };
        };
        let film = tracks.swap_remove(shown);
        if let Some(problem) = film.problem {
            return Err(problem);
        }
        hidden.extend(film.hidden);
        hidden.extend(tracks.iter().map(|track| track.name));
        Ok(Some(film.id))
    }

    fn track(&self, trak: &Part<[u8; 4]>) -> Result<Track, MediaError> {
        let mut track = Track {
            name: name(trak),
            ..Track::default()
        };
        self.inside(trak, *b"trak", &mut track)?;
        let entries = track.frames * track.edits.clamp(1, MAX_REPEATS);
        if track.edits > MAX_EDITS || entries > MAX_ENTRIES {
            track.problem.get_or_insert(MediaError::Unsupported);
        }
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
                (b"tref", b"chap") => {
                    let ids = (atom.end - atom.body.min(atom.end)) / 4;
                    for id in 0..ids.min(16) {
                        track.chapters.push(self.number(atom.body + 4 * id)?);
                    }
                }
                // Only needed here.
                (b"trak", b"tref") => {
                    self.inside(&atom, atom.kind, track)?;
                    track.hidden.push(name(&atom));
                }
                // There is another one in `minf`, about the data.
                (b"mdia", b"hdlr") => {
                    track.is_video = self.bytes(atom.body + 8)?.0 == *b"vide";
                }
                (b"stbl", b"stsz" | b"stz2") => {
                    // Zero if each frame has a size of its own, which the other table packs.
                    let is_short = atom.kind == *b"stz2" || self.number(atom.body + 4)? != 0;
                    let count = self.number(atom.body + 8)?;
                    let is_too_much =
                        count > MAX_EQUAL || count > FREE_EQUAL && 4 * u64::from(count) > self.size;
                    if is_short && is_too_much {
                        track.problem = Some(MediaError::Corrupt);
                    }
                    track.frames = track.frames.max(count.into());
                }
                (b"edts", b"elst") => {
                    // FFmpeg goes by the length of the box, not by the number in it.
                    let ([version], _) = self.bytes(atom.body)?;
                    let each = if version == 1 { 20 } else { 12 };
                    let length = atom.end.saturating_sub(atom.body + 8);
                    track.edits = track.edits.max(length / each);
                }
                (b"stbl", b"stsd") => self.description(&atom, track)?,
                // With the groups named `sync`, FFmpeg goes back from the time it looks for
                // in steps of one unit, of which there can be billions. They only say which
                // frames behind a keyframe need earlier ones.
                (b"stbl", b"sbgp") if self.bytes(atom.body + 4)?.0 == *b"rap " => {}
                (b"trak", b"mdia" | b"edts")
                | (b"mdia", b"minf")
                | (b"minf", b"stbl" | b"dinf") => {
                    self.inside(&atom, atom.kind, track)?;
                }
                (b"mdia", b"mdhd")
                | (b"minf", b"hdlr" | b"vmhd")
                | (b"dinf", b"dref")
                | (b"stbl", b"stts" | b"ctts" | b"stss" | b"stps" | b"sdtp")
                | (b"stbl", b"stsc" | b"stco" | b"co64")
                | (b"stbl", b"senc" | b"saiz" | b"saio") => {}
                _ => track.hidden.push(name(&atom)),
            }
            Ok(true)
        })
    }

    /// Hides tables in the description of the frames. FFmpeg would take them from there,
    /// too, but boxes are not easy to find in it, because what is in front of them
    /// depends on the format. So the names are looked for.
    fn description(&self, stsd: &Part<[u8; 4]>, track: &mut Track) -> Result<(), MediaError> {
        /// Tables, edits, a packed header, and what makes FFmpeg lose its place.
        const NAMES: [&[u8; 4]; 8] = [
            b"stsz", b"stz2", b"sbgp", b"sgpd", b"elst", b"cmov", b"trak", b"mdat",
        ];
        /// What a video has in front of its boxes.
        const FIXED: usize = 86;
        let length = stsd.end - stsd.body.min(stsd.end);
        if length > MAX_DESCRIPTION {
            track.problem = Some(MediaError::Unsupported);
            return Ok(());
        }
        let mut bytes = vec![0; length as usize];
        self.input.read_from(stsd.body, &mut bytes)?;
        for (at, four) in (stsd.body..).zip(bytes.windows(4)) {
            if NAMES.iter().any(|name| four == *name) {
                track.hidden.push(at);
            }
        }
        // FFmpeg would read on behind the box if an entry said so.
        let whole = |four: &[u8; 4]| u32::from_be_bytes(*four) as usize;
        let count = bytes[4.min(bytes.len())..].first_chunk().map_or(0, whole);
        let mut rest = bytes.get(8..).unwrap_or_default();
        for _ in 0..count {
            let length = rest.first_chunk().map_or(0, whole);
            let entry = rest.split_at_checked(length);
            let Some((entry, others)) = entry.filter(|(entry, _)| entry.len() >= FIXED) else {
                track.problem = Some(MediaError::Corrupt);
                break;
            };
            // A list of a few colors, which FFmpeg takes from the next entry if this one
            // is too short for it.
            let has_colors = matches!(entry[83] & 31, 1 | 2 | 4 | 8) && entry[84..86] == [0; 2];
            if count > 1 && has_colors {
                track.problem = Some(MediaError::Unsupported);
            }
            rest = others;
        }
        Ok(())
    }

    /// The element that begins at a place, with its number. A segment of unknown length
    /// goes on to `end`. What is in any other of unknown length comes next, as if it were
    /// behind it, because FFmpeg leaves it where something begins that cannot be in it.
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
        let kind = whole(&start[..id]) as u32;
        Ok(Some(Part {
            at,
            kind,
            body,
            end: match length == most {
                true if kind == SEGMENT => end,
                true => body,
                false => body.saturating_add(length).min(end),
            },
        }))
    }

    fn matroska(&self) -> Result<Vec<Patch>, MediaError> {
        let mut at = 0;
        let segment = loop {
            match self.element(at, self.size)? {
                Some(element) if element.kind == SEGMENT => break element,
                Some(element) => at = element.end,
                None => return Ok(Vec::new()),
            }
        };
        let mut found = Found::default();
        at = segment.body;
        // The frames follow, and what is behind them is found by the lists.
        while let Some(element) = self.element(at, segment.end)?
            && element.kind != CLUSTER
        {
            at = element.end;
            self.look(&element, segment.body, &mut found)?;
        }
        while let Some(at) = found.listed.pop() {
            if let Some(element) = self.element(at, segment.end)? {
                // Its length is not known, so what is in it would not be counted.
                if element.kind == TRACKS && element.end == element.body {
                    return Err(MediaError::Unsupported);
                }
                self.look(&element, segment.body, &mut found)?;
            }
        }
        Ok(found.patches)
    }

    /// Hides an element that a picture does not need, or adds what it leads to.
    fn look(&self, element: &Part<u32>, origin: u64, found: &mut Found) -> Result<(), MediaError> {
        const ATTACHMENTS: u32 = 0x1941_A469;
        const CHAPTERS: u32 = 0x1043_A770;
        const TAGS: u32 = 0x1254_C367;
        const INDEX: u32 = 0x1C53_BB6B;
        const INFO: u32 = 0x1549_A966;
        const TRACK: u32 = 0xAE;
        /// Not the number of anything.
        const NOTHING: u32 = 0x1941_A468;
        const SEEK_HEAD: u32 = 0x114D_9B74;
        const SEEK: u32 = 0x4DBB;

        if !found.seen.insert(element.at) {
            return Ok(());
        }
        let length = element.end - element.body.min(element.end);
        let mut hide = || found.patches.push((element.at, NOTHING.to_be_bytes()));
        match element.kind {
            ATTACHMENTS | CHAPTERS | TAGS => hide(),
            INDEX => {
                found.index += length;
                if found.index > MAX_INDEX {
                    hide();
                }
            }
            SEEK_HEAD => {
                let mut at = element.body;
                while let Some(entry) = self.element(at, element.end)? {
                    at = entry.end;
                    self.listed(&entry, origin, found)?;
                }
            }
            SEEK => self.listed(element, origin, found)?,
            INFO | TRACKS | TRACK => {
                found.described += length;
                if found.described > MAX_TRACKS {
                    return Err(MediaError::Unsupported);
                }
            }
            // FFmpeg passes others. A wrong list can lead to anything.
            _ => {}
        }
        Ok(())
    }

    /// Adds the place in one entry of a list of what is where. FFmpeg takes what is
    /// there, and not what the entry says that it is.
    fn listed(&self, entry: &Part<u32>, origin: u64, found: &mut Found) -> Result<(), MediaError> {
        const SEEK_ID: u32 = 0x53AB;
        const SEEK_POSITION: u32 = 0x53AC;
        let (mut at, mut place, mut is_frames) = (entry.body, None, false);
        while let Some(element) = self.element(at, entry.end)? {
            at = element.end;
            let length = element.end - element.body.min(element.end);
            if element.kind == SEEK_ID {
                // Only these are left out by FFmpeg. Some files list all of them.
                is_frames = length == 4 && self.number(element.body)? == CLUSTER;
            } else if element.kind == SEEK_POSITION && (1..=8).contains(&length) {
                let position = u64::from_be_bytes(self.bytes(element.body)?.0);
                place = origin.checked_add(position >> (8 * (8 - length)));
            }
        }
        found.listed.extend(place.filter(|_| !is_frames));
        Ok(())
    }
}

const SEGMENT: u32 = 0x1853_8067;
const CLUSTER: u32 = 0x1F43_B675;
const TRACKS: u32 = 0x1654_AE6B;

/// What is known about a file of Matroska so far.
#[derive(Default)]
struct Found {
    patches: Vec<Patch>,
    /// Places of elements that lists lead to.
    listed: Vec<u64>,
    /// Those that were looked at. Lists can lead to each other.
    seen: BTreeSet<u64>,
    /// Bytes that describe the film, and those of its index.
    described: u64,
    index: u64,
}

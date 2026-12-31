//! Hides from FFmpeg what a picture does not need of a Matroska file.
//!
//! Its demuxer reads all fonts into memory, and goes through all chapters for each of
//! them, when nothing can stop it. Nobody can say in front where it finds them. After
//! any error in the headers, or if the segment does not come first, it goes back and
//! looks at every byte up to the frames for a name that it knows, also within other
//! elements. So the names are changed in what it reads, wherever they are, and it
//! passes elements that it does not know.

use std::collections::BTreeSet;

use visual_manager_core::media::MediaError;

const ATTACHMENTS: u32 = 0x1941_A469;
const CHAPTERS: u32 = 0x1043_A770;
const TAGS: u32 = 0x1254_C367;
const INDEX: u32 = 0x1C53_BB6B;
const INFO: u32 = 0x1549_A966;
const TRACKS: u32 = 0x1654_AE6B;
const SEEK_HEAD: u32 = 0x114D_9B74;

/// Most bytes that describe a film and its tracks, and say what is where. In memory they
/// can take thirty times as much. Usual are a few thousand, and fonts are somewhere else.
const MAX_DESCRIBED: u64 = 4 << 20;
/// Most bytes of its index, which can take twelve times as much. That of ten hours with a
/// keyframe every second takes one MiB, and that of two hours of nothing else takes eight.
const MAX_INDEX: u64 = 8 << 20;
/// Most bytes of one whose times do not ascend. FFmpeg moves all entries for each one that
/// belongs in front of them, and does not ask meanwhile whether to stop.
const MAX_MIXED: u64 = 256 << 10;
/// Most bytes in front of a long one. The list of what is where has the name as well, and
/// all entries would be moved for each of a long one if they belong behind it.
const MAX_ASIDE: u64 = 16 << 10;
/// So many times in a long one may be earlier than others in front of them.
const MOST_EARLIER: usize = 16;
/// What each element counts at least, since empty ones cost something as well.
const LEAST: u64 = 64;

/// The names in the headers that one handle has read.
#[derive(Default)]
pub struct Names {
    /// The last four bytes, and where the next read goes on.
    last: u32,
    end: u64,
    /// Where the elements begin that were counted. FFmpeg often reads some again.
    seen: BTreeSet<u64>,
    described: u64,
    index: u64,
    /// An element that describes something does not say how long it is. All that is read
    /// after it can belong to it.
    is_open: bool,
}

impl Names {
    /// Looks through `bytes`, which were read at `start`. `next` returns the eight bytes at
    /// a place of the file, which has this `size`, and `read` more of them.
    pub fn look(
        &mut self,
        start: u64,
        bytes: &mut [u8],
        size: u64,
        read: impl Fn(u64, &mut [u8]) -> Result<(), MediaError>,
    ) -> Result<(), MediaError> {
        let next = |at| {
            let mut next = [0; 8];
            read(at, &mut next).map(|()| next)
        };
        if self.end != start {
            self.last = 0;
        }
        self.end = start + bytes.len() as u64;
        if self.is_open {
            self.described += bytes.len() as u64;
        }
        for (after, byte) in (start + 1..).zip(&mut *bytes) {
            self.last = self.last << 8 | u32::from(*byte);
            // FFmpeg can have the first bytes of a name already, but the last one is enough.
            // It does not know the name that this makes.
            let mut hide = || *byte ^= 1;
            match self.last {
                ATTACHMENTS | CHAPTERS | TAGS => hide(),
                INDEX if !self.seen.contains(&after) => {
                    // One that does not say its length could be any. A film can do without.
                    let head = next(after)?;
                    let length = length(head).unwrap_or(u64::MAX);
                    let is_alone = self.index <= MAX_ASIDE;
                    self.index = self.index.saturating_add(length.min(size).max(LEAST));
                    let is_fast = self.index <= MAX_MIXED
                        || is_alone && self.index <= MAX_INDEX && length <= MAX_INDEX && {
                            let mut points = vec![0; length as usize];
                            read(after + width(head[0]) as u64, &mut points)?;
                            is_ascending(&points)
                        };
                    match is_fast {
                        true => drop(self.seen.insert(after)),
                        false => hide(),
                    }
                }
                INFO | TRACKS | SEEK_HEAD if self.seen.insert(after) => {
                    let length = length(next(after)?);
                    self.is_open |= length.is_none();
                    self.described += length.unwrap_or(0).min(size).max(LEAST);
                }
                _ => {}
            }
            if self.described > MAX_DESCRIBED {
                return Err(MediaError::Unsupported);
            }
        }
        Ok(())
    }

    /// The headers were read, and what follows does not belong to them.
    pub fn close(&mut self) {
        self.is_open = false;
    }
}

/// Whether the entries of an index follow one another in time, but for a few.
fn is_ascending(mut points: &[u8]) -> bool {
    const POINT: u8 = 0xBB;
    const TIME: u8 = 0xB3;
    let (mut latest, mut earlier) = (0, 0);
    while let Some((name, inside, rest)) = take(points) {
        points = rest;
        if name != POINT {
            continue; // Such as a checksum.
        }
        let Some((TIME, time @ [_, ..], mut others)) = take(inside) else {
            return false;
        };
        // FFmpeg takes the last time of an entry, as a signed number.
        while let Some((name, _, rest)) = take(others) {
            if name == TIME {
                return false;
            }
            others = rest;
        }
        let is_negative = time.len() == 8 && time[0] >= 0x80;
        if !others.is_empty() || time.len() > 8 || is_negative {
            return false;
        }
        let time = time
            .iter()
            .fold(0, |sum: u64, &byte| sum << 8 | u64::from(byte));
        earlier += usize::from(time < latest);
        latest = latest.max(time);
        if earlier > MOST_EARLIER {
            return false;
        }
    }
    points.is_empty()
}

/// Takes one element with a name of one byte apart, into the name, what is in it, and what
/// follows.
fn take(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    // Others have more bytes.
    let (&name, rest) = bytes.split_first().filter(|(name, _)| **name >= 0x80)?;
    let mut head = [0; 8];
    head.iter_mut().zip(rest).for_each(|(to, from)| *to = *from);
    let length = usize::try_from(length(head)?).ok()?;
    let (inside, rest) = rest.get(width(head[0])..)?.split_at_checked(length)?;
    Some((name, inside, rest))
}

/// How many bytes say a length that begins with this one.
fn width(first: u8) -> usize {
    first.leading_zeros() as usize + 1
}

/// The length of an element by the bytes behind its name, if it says one.
fn length(bytes: [u8; 8]) -> Option<u64> {
    // The zeros in front of the first one say how many bytes follow.
    let zeros = bytes[0].leading_zeros();
    if zeros == 8 {
        // FFmpeg passes this name.
        return Some(0);
    }
    let bits = 7 * (zeros + 1);
    let most = (1 << bits) - 1;
    let length = u64::from_be_bytes(bytes) >> (56 - 8 * zeros) & most;
    (length != most).then_some(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads all of it in pieces of this length. Returns what FFmpeg sees.
    fn seen(names: &mut Names, film: &[u8], piece: usize) -> Result<Vec<u8>, MediaError> {
        let mut seen = film.to_vec();
        for (number, bytes) in seen.chunks_mut(piece).enumerate() {
            let read = |at: u64, bytes: &mut [u8]| {
                let rest = film.get(at as usize..).unwrap_or_default();
                bytes
                    .iter_mut()
                    .zip(rest)
                    .for_each(|(to, from)| *to = *from);
                Ok(())
            };
            names.look((number * piece) as u64, bytes, 1 << 30, read)?;
        }
        Ok(seen)
    }

    fn element(name: u32, length: u32) -> Vec<u8> {
        let length = 1 << 28 | length;
        [name.to_be_bytes(), length.to_be_bytes()].concat()
    }

    #[test]
    fn a_name_is_hidden_wherever_it_is_and_the_reads_begin() {
        let film = [
            &element(INFO, 9)[..],
            &[0, 0x19, 0x41],
            &element(ATTACHMENTS, 3),
            &[0xEC, 0x10, 0x43, 0xA7],
            &element(CHAPTERS, 3),
            &element(TAGS, 3),
            &element(INDEX, 3),
        ]
        .concat();
        let mut expected = film.clone();
        for at in [14, 26, 34] {
            expected[at] ^= 1;
        }
        for piece in 1..=film.len() {
            let mut names = Names::default();
            for _ in 0..2 {
                assert_eq!(seen(&mut names, &film, piece).unwrap(), expected, "{piece}");
            }
        }
    }

    #[test]
    fn descriptions_and_indexes_count_together_and_once() {
        const HALF: u32 = MAX_DESCRIBED as u32 / 2;
        let two = |last| [element(INFO, HALF), element(TRACKS, last)].concat();
        let three = [two(HALF - 64), element(SEEK_HEAD, 0)].concat();
        let open = [&TRACKS.to_be_bytes()[..], &[0xFF], &[0; 100]].concat();
        for piece in [1, 5, 1000] {
            let mut names = Names::default();
            assert!(seen(&mut names, &three, piece).is_ok());
            assert!(seen(&mut names, &three, piece).is_ok(), "read again");
            let too_long = Some(MediaError::Unsupported);
            assert_eq!(
                seen(&mut Names::default(), &two(HALF + 1), piece).err(),
                too_long
            );
            // Everything that follows can belong to it.
            let mut names = Names::default();
            assert!(seen(&mut names, &open, piece).is_ok());
            let more = vec![0; MAX_DESCRIBED as usize];
            assert_eq!(seen(&mut names, &more, more.len()).err(), too_long);
            let mut names = Names::default();
            assert!(seen(&mut names, &open, piece).is_ok());
            names.close();
            assert!(seen(&mut names, &more, more.len()).is_ok());

            let all = MAX_MIXED as u32;
            let film = [
                element(INDEX, all - 64),
                element(INDEX, 0),
                element(INDEX, 0),
            ]
            .concat();
            let mut names = Names::default();
            for _ in 0..2 {
                let seen = seen(&mut names, &film, piece).unwrap();
                assert_eq!(seen[..16], film[..16]);
                assert_eq!(seen[19], film[19] ^ 1);
            }
        }
    }

    #[test]
    fn a_long_index_has_to_be_in_order() {
        let index = |times: &mut dyn Iterator<Item = u32>| {
            let point = |time: u32| {
                let [a, b, c, d] = time.to_be_bytes();
                [0xBB, 0x8A, 0xB3, 0x84, a, b, c, d, 0xB7, 0x82, 0xF7, 0x80]
            };
            let points: Vec<u8> = times.flat_map(point).collect();
            [index_of(points.len()), points].concat()
        };
        let checksum = [0xBF, 0x84, 1, 2, 3, 4];
        let is_shown = |film: &[u8]| {
            let seen = seen(&mut Names::default(), film, 1000).unwrap();
            seen[3] == film[3]
        };
        const MANY: u32 = 100_000;
        assert!(is_shown(&index(&mut (0..MANY))));
        assert!(is_shown(&index(&mut (0..MANY).map(|time| time / 7))));
        assert!(!is_shown(&index(&mut (0..MANY).rev())));
        assert!(is_shown(&index(&mut (0..1000).rev())), "a short one");
        assert!(!is_shown(&index(&mut (0..10 * MANY))), "too long");
        let few = |time: u32| time - time % 10_000 / 9_999 * 5;
        assert!(is_shown(&index(&mut (0..MANY).map(few))));
        let points = index(&mut (0..MANY))[8..].to_vec();
        let checked = [&checksum[..], &points].concat();
        let with = |points: &[u8]| [index_of(points.len()), points.to_vec()].concat();
        assert!(is_shown(&with(&checked)));
        assert!(!is_shown(&with(&points[..points.len() - 1])), "cut");
        assert!(!is_shown(&with(&[0xBB, 0x80].repeat(MANY as usize * 2))));
        // FFmpeg reads these in another way: it keeps the last time of an entry, a time can be
        // negative, and a name can have two bytes.
        let time = |name: &[u8], time: u64| [name, &[0x88], &time.to_be_bytes()].concat();
        let point = |inside: &[u8]| [&[0xBB, 0x80 | inside.len() as u8], inside].concat();
        let all = |entry: &dyn Fn(u64) -> Vec<u8>| {
            let points: Vec<u8> = (0..u64::from(MANY)).flat_map(entry).collect();
            with(&points)
        };
        let ordinary = |at: u64| point(&time(&[0xB3], at));
        assert!(is_shown(&all(&ordinary)));
        let last = |at: u64| point(&[time(&[0xB3], at), time(&[0xB3], 1 << 40 | !at)].concat());
        assert!(!is_shown(&all(&last)));
        let negative = |at: u64| point(&time(&[0xB3], at | (at & 1) << 63));
        assert!(!is_shown(&all(&negative)));
        let long_name = |at: u64| [vec![0x42, 0x81, 0x82, 0xEC, 0x8C], ordinary(!at)].concat();
        assert!(!is_shown(&all(&long_name)));
        // The list of what is where leads to it.
        let list = [
            &[0x53, 0xAB, 0x84][..],
            &INDEX.to_be_bytes(),
            &[0x53, 0xAC, 0x84],
        ]
        .concat();
        let film = [&list[..], &[0; 4], &with(&points)].concat();
        let both = seen(&mut Names::default(), &film, 1000).unwrap();
        assert!(both == film);
        // Entries of a second one would all belong in front of those of the first.
        let film = [with(&points), with(&points)].concat();
        let both = seen(&mut Names::default(), &film, 1000).unwrap();
        let second = film.len() / 2 + 3;
        assert_eq!((both[3], both[second]), (film[3], film[second] ^ 1));
    }

    #[test]
    fn an_index_that_claims_more_than_the_film_has_is_hidden() {
        for claimed in [
            &[0xFF][..],
            &[1, 4, 0, 0, 0, 0, 0, 0],
            &[1, 0, 0, 1, 0, 0, 0, 0],
        ] {
            let film = [&INDEX.to_be_bytes()[..], claimed, &[0; 100]].concat();
            let read = |at: u64, bytes: &mut [u8]| {
                assert!(bytes.len() as u64 <= MAX_INDEX, "{}", bytes.len());
                let rest = film.get(at as usize..).unwrap_or_default();
                (bytes.iter_mut().zip(rest)).for_each(|(to, from)| *to = *from);
                Ok(())
            };
            let mut seen = film.clone();
            // As long as an ordinary film.
            let result = Names::default().look(0, &mut seen, 1 << 20, read);
            assert_eq!((result, seen[3]), (Ok(()), film[3] ^ 1));
        }
    }

    fn index_of(length: usize) -> Vec<u8> {
        element(INDEX, length as u32)
    }

    #[test]
    fn a_length_has_up_to_eight_bytes() {
        for (bytes, expected) in [
            ([0x81, 9, 9, 9, 9, 9, 9, 9], Some(1)),
            ([0xFF, 9, 9, 9, 9, 9, 9, 9], None),
            ([0x40, 0x7F, 9, 9, 9, 9, 9, 9], Some(127)),
            ([0x7F, 0xFF, 9, 9, 9, 9, 9, 9], None),
            ([1, 0, 0, 0, 0, 0, 2, 3], Some(515)),
            ([1, 255, 255, 255, 255, 255, 255, 255], None),
            ([0, 1, 1, 1, 1, 1, 1, 1], Some(0)),
        ] {
            assert_eq!(length(bytes), expected, "{bytes:?}");
        }
    }
}

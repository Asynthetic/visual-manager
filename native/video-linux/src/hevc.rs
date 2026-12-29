//! Finds pictures that refer to themselves, a tool for recordings of a screen that films
//! do not use. One damaged bit can turn it on. FFmpeg then lets the thread that decodes such
//! a picture wait for itself without end, if there are several (seen in 6.1.1 and 9.1).
//!
//! Only the header of pictures (PPS) says so. It is read here as FFmpeg reads it. What does
//! not make sense counts as if it said so.

/// The type of a unit that is a header of pictures.
const PICTURE_HEADER: u8 = 34;
/// FFmpeg reads larger numbers than this in different ways.
const MOST: u32 = 8190;

/// How many bytes say the length of each unit in the packets of a film, if what comes with
/// its track (hvcC) is as usual and no picture refers to itself.
pub fn unit_length(configuration: &[u8]) -> Option<usize> {
    // Anything else may be units with start codes, and so are the packets then.
    // FFmpeg tells them apart like this. The first byte is zero in films from before the
    // format was final.
    if matches!(configuration, [0, 0, 0..=1, ..]) {
        return None;
    }
    let length = usize::from(configuration.get(21)? & 3) + 1;
    let mut rest = configuration.get(23..)?;
    for _ in 0..configuration[22] {
        let count = u16::from_be_bytes([*rest.get(1)?, *rest.get(2)?]);
        rest = &rest[3..];
        for _ in 0..count {
            let size = u16::from_be_bytes([*rest.first()?, *rest.get(1)?]);
            let unit = rest.get(2..2 + usize::from(size))?;
            if !is_usual(unit) {
                return None;
            }
            rest = &rest[2 + unit.len()..];
        }
    }
    Some(length)
}

/// Whether nothing in a packet lets a picture refer to itself.
pub fn is_usual_packet(mut packet: &[u8], length: usize) -> bool {
    while let Some((size, rest)) = packet.split_at_checked(length) {
        let size = size
            .iter()
            .fold(0_u64, |size, &byte| size << 8 | u64::from(byte));
        let size = usize::try_from(size).unwrap_or(usize::MAX).min(rest.len());
        let (unit, rest) = rest.split_at(size);
        if !is_usual(unit) {
            return false;
        }
        packet = rest;
    }
    true
}

/// A start code inside of a unit begins another one for FFmpeg.
fn is_usual(unit: &[u8]) -> bool {
    let is_header = |unit: &[u8]| {
        unit.first()
            .is_some_and(|it| it >> 1 & 63 == PICTURE_HEADER)
    };
    let is_fine =
        |unit: &[u8]| !is_header(unit) || unit.get(2..).and_then(refers_to_itself) == Some(false);
    let mut starts = unit.windows(3).enumerate();
    is_fine(unit) && starts.all(|(at, code)| code != [0, 0, 1] || is_fine(&unit[at + 3..]))
}

/// What a header of pictures says, without the two bytes that every unit begins with. None if
/// it ends too early or if FFmpeg would not take it.
fn refers_to_itself(header: &[u8]) -> Option<bool> {
    let mut bits = Bits {
        bytes: header,
        at: 0,
        zeros: 0,
    };
    let bits = &mut bits;
    // Its own number, and that of the header of the film.
    bits.number()?;
    bits.number()?;
    // Parts of pictures, output, further bits in slices, hidden signs, start of the coder.
    bits.skip(1 + 1 + 3 + 1 + 1)?;
    // How many pictures are referred to, and the quality.
    bits.number()?;
    bits.number()?;
    bits.number()?;
    // Prediction and skipped transforms.
    bits.skip(2)?;
    if bits.flag()? {
        bits.number()?;
    }
    // The quality of colors.
    bits.number()?;
    bits.number()?;
    // Whether slices say it, two weights, and blocks without loss.
    bits.skip(4)?;
    let has_tiles = bits.flag()?;
    // Rows at the same time.
    bits.skip(1)?;
    if has_tiles {
        let (columns, rows) = (bits.number()?, bits.number()?);
        if !bits.flag()? {
            for _ in 0..columns.checked_add(rows)? {
                bits.number()?;
            }
        }
        bits.skip(1)?;
    }
    bits.skip(1)?;
    // How edges are smoothed.
    if bits.flag()? {
        bits.skip(1)?;
        if !bits.flag()? {
            bits.number()?;
            bits.number()?;
        }
    }
    if bits.flag()? {
        skip_scaling(bits)?;
    }
    bits.skip(1)?;
    bits.number()?;
    bits.skip(1)?;
    let has_more = bits.flag()?;
    // For more colors, for several layers and for depth. Then the one for screens.
    Some(
        has_more && {
            bits.skip(3)?;
            bits.flag()?
        },
    )
}

/// How much each frequency counts: six tables for each of three sizes, and two for the
/// largest.
fn skip_scaling(bits: &mut Bits) -> Option<()> {
    for (coefficients, tables) in [(16, 6), (64, 6), (64, 6), (64, 2)]
        .into_iter()
        .enumerate()
        .map(|(size, (count, tables))| (count + u32::from(size > 1), tables))
    {
        for _ in 0..tables {
            let count = match bits.flag()? {
                true => coefficients,
                // As another table.
                false => 1,
            };
            for _ in 0..count {
                bits.number()?;
            }
        }
    }
    Some(())
}

struct Bits<'a> {
    bytes: &'a [u8],
    /// The next bit of the first byte.
    at: u32,
    /// How many bytes before that one are zero.
    zeros: u32,
}

impl Bits<'_> {
    fn flag(&mut self) -> Option<bool> {
        // A three after two zeros only keeps start codes away.
        if self.at == 0 && self.zeros >= 2 && self.bytes.first() == Some(&3) {
            (self.bytes, self.zeros) = (&self.bytes[1..], 0);
        }
        let byte = *self.bytes.first()?;
        let bit = byte >> (7 - self.at) & 1;
        self.at += 1;
        if self.at == 8 {
            self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
            (self.bytes, self.at) = (&self.bytes[1..], 0);
        }
        Some(bit == 1)
    }

    fn skip(&mut self, count: u32) -> Option<()> {
        (0..count).try_for_each(|_| self.flag().map(drop))
    }

    /// A number whose length is said by the zeros in front of it (Exp-Golomb). Signed ones
    /// are as long.
    fn number(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 12 {
                return None;
            }
        }
        let mut number = 1;
        for _ in 0..zeros {
            number = number << 1 | u32::from(self.flag()?);
        }
        Some(number - 1).filter(|&number| number <= MOST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As x265 writes it for a film with rows that are decoded at the same time.
    const USUAL: [u8; 7] = [0x44, 0x01, 0xc1, 0x72, 0xb4, 0x02, 0x40];
    /// One damaged byte.
    const ODD: [u8; 7] = [0x44, 0x01, 0xc1, 0x72, 0xb4, 0x02, 0xbf];

    fn configuration(unit: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; 23];
        (bytes[0], bytes[21], bytes[22]) = (1, 3, 1);
        bytes.extend([PICTURE_HEADER, 0, 1, 0, unit.len() as u8]);
        bytes.extend(unit);
        bytes
    }

    #[test]
    fn only_a_header_for_screens_is_odd() {
        assert!(is_usual(&USUAL));
        assert!(!is_usual(&ODD));
        assert!(!is_usual(&USUAL[..5]), "cut off");
        // Another kind of unit with the same bytes.
        assert!(is_usual(&[&[0x02], &ODD[1..]].concat()));
        assert!(!is_usual(&[&[0x02, 0x01, 9, 0, 0, 1][..], &ODD].concat()));
    }

    #[test]
    fn the_configuration_says_how_long_lengths_are() {
        assert_eq!(unit_length(&configuration(&USUAL)), Some(4));
        assert_eq!(unit_length(&configuration(&ODD)), None);
        let good = configuration(&USUAL);
        for end in 0..good.len() {
            assert_eq!(unit_length(&good[..end]), None, "{end}");
        }
        assert_eq!(unit_length(&[&[0, 0, 0, 1][..], &USUAL].concat()), None);
        assert_eq!(unit_length(&[&[0, 0, 1][..], &USUAL].concat()), None);
        let mut old = good;
        (old[0], old[1]) = (0, 2);
        assert_eq!(unit_length(&old), Some(4));
    }

    #[test]
    fn a_packet_is_searched_to_its_end() {
        let packet = |units: &[&[u8]]| {
            let with_length = |unit: &&[u8]| [&[0, 0, 0, unit.len() as u8], *unit].concat();
            units.iter().flat_map(with_length).collect::<Vec<_>>()
        };
        let slice = [0x02, 0x01, 1, 2, 3];
        assert!(is_usual_packet(&packet(&[&USUAL, &slice]), 4));
        assert!(!is_usual_packet(&packet(&[&slice, &ODD, &slice]), 4));
        // The length says more than there is.
        let mut cut = packet(&[&slice, &ODD]);
        cut[4 + 5 + 2] = 200;
        assert!(!is_usual_packet(&cut, 4));
        assert!(is_usual_packet(&[], 4) && is_usual_packet(&[0, 0], 4));
    }

    #[test]
    fn bytes_that_keep_start_codes_away_are_left_out() {
        let read = |bytes: &[u8]| {
            let (at, zeros) = (0, 0);
            let mut bits = Bits { bytes, at, zeros };
            std::iter::from_fn(|| bits.flag())
                .fold(String::new(), |all, bit| all + if bit { "1" } else { "0" })
        };
        assert_eq!(read(&[0, 0, 3, 1]), read(&[0, 0, 1]));
        assert_eq!(read(&[0, 3, 0, 3]).len(), 32);
        assert_eq!(read(&[0, 0, 3, 0, 0, 3, 7]).len(), 40);
    }
}

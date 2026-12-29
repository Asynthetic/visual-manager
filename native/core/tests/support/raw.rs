//! RAW files put together by hand around small JPEGs, because no RAW file can be
//! encoded and none may be committed.

/// Entry types.
pub const ASCII: u16 = 2;
pub const SHORT: u16 = 3;
pub const LONG: u16 = 4;
/// Given as two numbers for each value.
pub const RATIO: u16 = 5;

pub struct Tiff {
    pub bytes: Vec<u8>,
    big_endian: bool,
}

pub type Entry = (u16, u16, Vec<u32>);

impl Tiff {
    pub fn new(big_endian: bool) -> Self {
        let start = if big_endian { *b"MM\0*" } else { *b"II*\0" };
        Self {
            bytes: [start, [0; 4]].concat(),
            big_endian,
        }
    }

    pub fn number(&self, value: u32, size: usize) -> Vec<u8> {
        match self.big_endian {
            true => value.to_be_bytes()[4 - size..].to_vec(),
            false => value.to_le_bytes()[..size].to_vec(),
        }
    }

    /// Appends data and returns its offset.
    pub fn data(&mut self, data: &[u8]) -> u32 {
        self.bytes.resize(self.bytes.len().next_multiple_of(2), 0);
        self.bytes.extend(data);
        (self.bytes.len() - data.len()) as u32
    }

    /// Appends a directory and returns its offset. Text is given as one number
    /// per character.
    pub fn directory(&mut self, entries: &[Entry], next: u32) -> u32 {
        let mut directory = self.number(entries.len() as u32, 2);
        for (tag, kind, values) in entries {
            let size = match *kind {
                ASCII => 1,
                SHORT => 2,
                _ => 4,
            };
            let mut data: Vec<_> = values.iter().flat_map(|v| self.number(*v, size)).collect();
            if data.len() > 4 {
                let at = self.data(&data);
                data = self.number(at, 4);
            }
            data.resize(4, 0);
            directory.extend(self.number((*tag).into(), 2));
            directory.extend(self.number((*kind).into(), 2));
            let count = match *kind {
                RATIO => values.len() / 2,
                _ => values.len(),
            };
            directory.extend(self.number(count as u32, 4));
            directory.extend(data);
        }
        directory.extend(self.number(next, 4));
        self.data(&directory)
    }

    pub fn finish(mut self, first: u32) -> Vec<u8> {
        let first = self.number(first, 4);
        self.bytes[4..8].copy_from_slice(&first);
        self.bytes
    }
}

/// Structured like the files of a Sony camera: a preview in the first directory,
/// lossless data in a subdirectory, and a thumbnail in the second directory.
pub fn arw(orientation: u32, preview: &[u8], thumbnail: &[u8]) -> Vec<u8> {
    let mut tiff = Tiff::new(false);
    let sensor = tiff.data(&[0x55; 4096]);
    let raw = tiff.directory(
        &[
            (254, LONG, vec![0]),
            (256, SHORT, vec![3968]),
            (257, SHORT, vec![2648]),
            (259, SHORT, vec![32767]),
            (262, SHORT, vec![32803]),
            (273, LONG, vec![sensor]),
            (279, LONG, vec![4096]),
        ],
        0,
    );
    let small = tiff.data(thumbnail);
    let second = tiff.directory(
        &[
            (254, LONG, vec![1]),
            (259, SHORT, vec![6]),
            (274, SHORT, vec![orientation]),
            (513, LONG, vec![small]),
            (514, LONG, vec![thumbnail.len() as u32]),
        ],
        0,
    );
    let large = tiff.data(preview);
    let exif = tiff.directory(&exif_entries(), 0);
    let first = tiff.directory(
        &[
            (254, LONG, vec![1]),
            (259, SHORT, vec![6]),
            (271, ASCII, text("Maker")),
            (272, ASCII, text("Model 1")),
            (274, SHORT, vec![orientation]),
            (330, LONG, vec![raw]),
            (513, LONG, vec![large]),
            (514, LONG, vec![preview.len() as u32]),
            (34665, LONG, vec![exif]),
        ],
        second,
    );
    tiff.finish(first)
}

/// Structured like the files of a converter: an uncompressed thumbnail in the
/// first directory, and the sensor data and previews in subdirectories.
/// `color_space` is that of the previews, 2 for sRGB and 3 for Adobe RGB.
pub fn dng(orientation: u32, previews: &[&[u8]], color_space: u32) -> Vec<u8> {
    let mut tiff = Tiff::new(true);
    // Lossless JPEG, which has the same compression number as the preview.
    let lossless = [
        0xff, 0xd8, 0xff, 0xc3, 0, 11, 14, 15, 184, 23, 160, 1, 1, 17, 0, 0xff, 0xd9,
    ];
    let sensor = tiff.data(&lossless);
    let mut parts = vec![tiff.directory(
        &[
            (254, LONG, vec![0]),
            (259, SHORT, vec![7]),
            (262, SHORT, vec![32803]),
            (273, LONG, vec![sensor]),
            (279, LONG, vec![lossless.len() as u32]),
        ],
        0,
    )];
    for preview in previews {
        let at = tiff.data(preview);
        parts.push(tiff.directory(
            &[
                (254, LONG, vec![1]),
                (259, SHORT, vec![7]),
                (262, SHORT, vec![6]),
                (273, LONG, vec![at]),
                (279, LONG, vec![preview.len() as u32]),
                (50970, LONG, vec![color_space]),
            ],
            0,
        ));
    }
    let thumbnail = tiff.data(&[0; 18 * 12 * 3]);
    let first = tiff.directory(
        &[
            (254, LONG, vec![1]),
            (256, LONG, vec![18]),
            (257, LONG, vec![12]),
            (259, SHORT, vec![1]),
            (262, SHORT, vec![2]),
            (273, LONG, vec![thumbnail]),
            (274, SHORT, vec![orientation]),
            (279, LONG, vec![18 * 12 * 3]),
            (330, LONG, parts),
        ],
        0,
    );
    tiff.finish(first)
}

pub fn exif_entries() -> Vec<Entry> {
    vec![
        (0x9003, ASCII, text("2026:01:02 03:04:05")),
        (0x9291, ASCII, text("678")),
    ]
}

/// A gray baseline JPEG, written by hand because core has no encoder. Every block
/// has the same two bits: no difference in brightness, and nothing else.
pub fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let side = |length: u32| u16::try_from(length).unwrap().to_be_bytes();
    let ([top, bottom], [left, right]) = (side(height), side(width));
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
    bytes.extend([1; 64]);
    bytes.extend([
        0xff, 0xc0, 0, 11, 8, top, bottom, left, right, 1, 1, 0x11, 0,
    ]);
    // One table for the brightness and one for the rest. In both, a single zero
    // bit stands for symbol 0.
    for table in [0x00, 0x10] {
        bytes.extend([0xff, 0xc4, 0, 20, table, 1]);
        bytes.extend([0; 15 + 1]);
    }
    bytes.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
    let bits = 2 * width.div_ceil(8) as usize * height.div_ceil(8) as usize;
    bytes.resize(bytes.len() + bits / 8, 0);
    if !bits.is_multiple_of(8) {
        bytes.push(0xff >> (bits % 8));
    }
    bytes.extend([0xff, 0xd9]);
    bytes
}

/// Turns the gray JPEG from above into one in color, with a scan of its own for each
/// component. A decoder can only put the pixels together after the last one.
pub fn in_scans(gray: &[u8]) -> Vec<u8> {
    let find = |marker| gray.windows(2).position(|at| at == [0xff, marker]).unwrap();
    let (frame, tables, scan) = (find(0xc0), find(0xc4), find(0xda));
    let mut bytes = gray[..frame].to_vec();
    bytes.extend([0xff, 0xc0, 0, 17]);
    bytes.extend(&gray[frame + 4..frame + 9]);
    bytes.push(3);
    bytes.extend([1, 2, 3].map(|component| [component, 0x11, 0]).concat());
    bytes.extend(&gray[tables..scan]);
    for component in [1, 2, 3] {
        let start = bytes.len();
        bytes.extend(&gray[scan..gray.len() - 2]);
        bytes[start + 5] = component;
    }
    bytes.extend([0xff, 0xd9]);
    bytes
}

/// Puts a marker without a length in front of everything else in a JPEG. Whoever
/// takes the next marker for its length finds a size of 300 by 200 in the notes.
pub fn misleading(jpeg: &[u8], marker: u8) -> Vec<u8> {
    let mut start = vec![0xff, 0xd8, 0xff, marker, 0xff, 0xe3, 0xff, 0xff];
    start.resize(4 + 2 + 0xffff, 0);
    let at = 2 + 2 + 0xffe3;
    start[at..at + 10].copy_from_slice(&[0xff, 0xc0, 0, 17, 8, 0, 200, 1, 44, 3]);
    [&start, &jpeg[2..]].concat()
}

/// Directories that name parts of the same data as previews, by offset and length.
pub fn sharing(data: &[u8], parts: &[(usize, usize)]) -> Vec<u8> {
    let mut tiff = Tiff::new(false);
    let start = tiff.data(data);
    let directories = parts.iter().map(|&(offset, length)| {
        let place = [start + offset as u32, length as u32];
        tiff.directory(
            &[
                (259, SHORT, vec![7]),
                (262, SHORT, vec![6]),
                (273, LONG, vec![place[0]]),
                (279, LONG, vec![place[1]]),
            ],
            0,
        )
    });
    let directories = directories.collect();
    let first = tiff.directory(&[(259, SHORT, vec![1]), (330, LONG, directories)], 0);
    tiff.finish(first)
}

/// Puts a start and notes in front of a JPEG, again and again. Each start is that
/// of a JPEG that ends with the same pixels.
pub fn nested(jpeg: &[u8], times: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    for left in (0..times).rev() {
        let length = (2 + 6 * left as u16).to_be_bytes();
        bytes.extend([0xff, 0xd8, 0xff, 0xe3, length[0], length[1]]);
    }
    bytes.extend(&jpeg[2..]);
    bytes
}

/// With the terminating zero.
pub fn text(value: &str) -> Vec<u32> {
    value.bytes().chain([0]).map(u32::from).collect()
}

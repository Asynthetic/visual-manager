//! What the crates that read pictures and videos have in common, whatever
//! library decodes for them.

use std::io;

/// Most pixels an image may declare, enough for a 102 megapixel camera. The
/// working memory of some encodings, GIF for one, grows with this size rather
/// than with the size requested.
pub const MAX_SOURCE_PIXELS: u64 = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaError {
    /// The file cannot be opened or read now. It may be later.
    Unavailable(io::ErrorKind),
    /// Not a regular file, not in a supported format, or a RAW file without a
    /// usable embedded preview. Links are not followed.
    Unsupported,
    /// A supported format that is empty, truncated or cannot be decoded. Damage
    /// that still decodes, such as altered pixel data, is not detected.
    Corrupt,
    /// The file is larger than is read, or has over [`MAX_SOURCE_PIXELS`].
    TooLarge,
    /// The file changed during the call, so its result was discarded.
    ChangedWhileReading,
    Cancelled,
}

impl From<io::Error> for MediaError {
    fn from(error: io::Error) -> Self {
        Self::Unavailable(error.kind())
    }
}

/// Whether two sizes have the same proportions to within a hundredth, or a pixel
/// where that is more. Encoders round the sides of previews.
pub fn same_shape(a: (u32, u32), b: (u32, u32)) -> bool {
    let (a, b) = (
        (f64::from(a.0), f64::from(a.1)),
        (f64::from(b.0), f64::from(b.1)),
    );
    let scale = a.0.max(a.1) / b.0.max(b.1);
    let allowed = (a.0.max(a.1) / 100.).max(1.);
    (a.0 - b.0 * scale).abs() <= allowed && (a.1 - b.1 * scale).abs() <= allowed
}

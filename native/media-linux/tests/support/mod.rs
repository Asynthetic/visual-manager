//! Files made at run time, so that no binary media is committed.
// Not every test uses all of it.
#![allow(dead_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use turbojpeg::{PixelFormat, Subsamp};
use visual_manager_media_linux::{self as media, MediaError, Pixels, Probe};

/// A directory removed on drop.
pub struct Directory(pub PathBuf);

impl Directory {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "vm-media-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn file(&self, name: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn decode(path: &Path, max_pixel: u32) -> Result<Pixels, MediaError> {
    media::decode(path, max_pixel, &AtomicBool::new(false))
}

pub fn probe(path: &Path) -> Result<Probe, MediaError> {
    media::probe(path, &AtomicBool::new(false))
}

/// Red, green, blue and white quarters, as RGB.
pub const CORNERS: [[u8; 3]; 4] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];

pub fn corners(width: u32, height: u32) -> Vec<u8> {
    let color = |x, y| CORNERS[usize::from(x >= width / 2) + 2 * usize::from(y >= height / 2)];
    (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .flat_map(|(x, y)| color(x, y))
        .collect()
}

pub fn jpeg_with(width: u32, height: u32, rgb: &[u8], progressive: bool) -> Vec<u8> {
    let mut encoder = turbojpeg::Compressor::new().unwrap();
    encoder.set_quality(95).unwrap();
    encoder.set_subsamp(Subsamp::None).unwrap();
    encoder.set_progressive(progressive).unwrap();
    let image = turbojpeg::Image {
        pixels: rgb,
        width: width as usize,
        pitch: width as usize * 3,
        height: height as usize,
        format: PixelFormat::RGB,
    };
    encoder.compress_to_vec(image).unwrap()
}

pub fn jpeg(width: u32, height: u32) -> Vec<u8> {
    jpeg_with(width, height, &corners(width, height), false)
}

/// Adds a segment behind the start of a JPEG.
pub fn with_segment(jpeg: &[u8], marker: u8, contents: &[u8]) -> Vec<u8> {
    let length = (contents.len() as u16 + 2).to_be_bytes();
    [&jpeg[..2], &[0xff, marker], &length, contents, &jpeg[2..]].concat()
}

/// EXIF with nothing but an orientation.
pub fn exif(orientation: u8) -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    tiff.extend([orientation, 0, 0, 0, 0, 0, 0, 0]);
    tiff
}

#[track_caller]
pub fn assert_close(actual: [u8; 4], expected: [u8; 4]) {
    let close = actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 4);
    assert!(close, "{actual:?} instead of {expected:?}");
}

/// Compares the middles of the quarters, given as RGB.
#[track_caller]
pub fn assert_corners(pixels: &Pixels, expected: [[u8; 3]; 4]) {
    assert_eq!(pixels.bgra.len() as u32, pixels.width * pixels.height * 4);
    for (index, [r, g, b]) in expected.into_iter().enumerate() {
        let x = pixels.width as usize * (1 + 2 * (index % 2)) / 4;
        let y = pixels.height as usize * (1 + 2 * (index / 2)) / 4;
        let at = (y * pixels.width as usize + x) * 4;
        assert_close(pixels.bgra[at..at + 4].try_into().unwrap(), [b, g, r, 255]);
    }
}

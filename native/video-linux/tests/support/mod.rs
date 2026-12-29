use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use visual_manager_video_linux::{self as video, MediaError, Pixels};

/// Those of the macOS crate, and a few of our own.
pub fn fixture(name: &str) -> PathBuf {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let own = crate_root.join("tests/fixtures").join(name);
    match own.exists() {
        true => own,
        false => crate_root.join("../video/tests/fixtures").join(name),
    }
}

pub fn poster(path: &Path, side: u32) -> Result<Pixels, MediaError> {
    let pixels = video::poster(path, side, &AtomicBool::new(false))?;
    let count = pixels.width as usize * pixels.height as usize;
    assert_eq!(pixels.bgra.len(), count * 4);
    assert!(pixels.bgra.chunks(4).all(|pixel| pixel[3] == 255));
    Ok(pixels)
}

/// Red, green and blue at a place.
pub fn at(pixels: &Pixels, x: u32, y: u32) -> [u8; 3] {
    let at = (y * pixels.width + x) as usize * 4;
    [2, 1, 0].map(|channel| pixels.bgra[at + channel])
}

/// The colors in the middle of each quarter: top left, top right, bottom left,
/// bottom right.
pub fn quarters(pixels: &Pixels) -> [[u8; 3]; 4] {
    let (width, height) = (pixels.width, pixels.height);
    [(1, 1), (3, 1), (1, 3), (3, 3)].map(|(x, y)| at(pixels, width * x / 4, height * y / 4))
}

pub fn assert_close(found: [[u8; 3]; 4], expected: [[u8; 3]; 4], within: u8, name: &str) {
    let far = |(a, b): (&u8, &u8)| a.abs_diff(*b) > within;
    let is_far = found
        .as_flattened()
        .iter()
        .zip(expected.as_flattened())
        .any(far);
    assert!(!is_far, "{name}: {found:?} instead of {expected:?}");
}

/// A file in a folder of its own, which goes with it.
pub struct Copy(pub PathBuf);

impl Copy {
    pub fn with(name: &str, bytes: &[u8]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let folder = std::env::temp_dir().join(format!(
            "vm-video-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&folder).unwrap();
        let path = folder.join(name);
        fs::write(&path, bytes).unwrap();
        Self(path)
    }

    pub fn of(name: &str) -> Self {
        Self::with(name, &fs::read(fixture(name)).unwrap())
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

/// Runs one ignored test of this binary in a process of its own, with a file to look
/// at in the variable `VM_TEST_FILE`.
pub fn alone(test: &str, file: &Path) -> Output {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env("VM_TEST_FILE", file)
        .output()
        .unwrap()
}

pub fn given() -> PathBuf {
    std::env::var_os("VM_TEST_FILE").unwrap().into()
}

/// The first box of this kind that starts at one of the places that `inside` allows.
/// Returns where it begins and its length.
pub fn find_box(bytes: &[u8], kind: &[u8; 4]) -> (usize, usize) {
    let at = bytes.windows(4).position(|four| four == kind).unwrap() - 4;
    let length = u32::from_be_bytes(*bytes[at..].first_chunk().unwrap());
    (at, length as usize)
}

/// Inserts bytes at the end of a box and makes this and the boxes around it longer.
pub fn grow_boxes(bytes: &mut Vec<u8>, around: &[&[u8; 4]], insert: &[u8]) {
    let (at, length) = find_box(bytes, around.last().unwrap());
    for kind in around {
        let (at, length) = find_box(bytes, kind);
        let longer = (length + insert.len()) as u32;
        bytes[at..at + 4].copy_from_slice(&longer.to_be_bytes());
    }
    bytes.splice(at + length..at + length, insert.iter().copied());
}

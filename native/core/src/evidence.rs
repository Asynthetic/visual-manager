//! What tells the files that a workspace knows from others with the same names.

use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use crate::{cache::checksum, discovery, identity::Revision};

/// Files copied through FAT or an archive have times in steps of two seconds.
const SAME_TIME_NS: u64 = 2_000_000_000;
/// Paths that are tried to find out where the media is now.
pub(crate) const SAMPLE: usize = 32;
/// Read from the start, the middle and the end of a file to know its contents.
const PIECE: u64 = 64 << 10;

/// A sum over the start, the middle and the end of one revision of a file. Another
/// sum proves other contents. The same one proves nothing: what lies between the
/// samples can differ. Files up to three times [`PIECE`] are read as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Content {
    pub size: u64,
    pub modified_ns: i64,
    pub sum: u64,
}

impl Content {
    pub fn is_of(&self, revision: &Revision) -> bool {
        self.size == revision.size && self.modified_ns == revision.modified_ns
    }

    /// Reads a file that is expected to be this revision. None if it is another one,
    /// is empty, changes meanwhile or cannot be read. Blocks for as long as the disk
    /// does, but asks `is_cancelled` before each read.
    pub fn read(path: &Path, expected: &Revision, is_cancelled: impl Fn() -> bool) -> Option<Self> {
        let is_expected = |metadata: &Metadata| {
            let found = discovery::observation(PathBuf::new(), Some(metadata)).revision;
            let same = |found: Revision| {
                (found.size, found.modified_ns) == (expected.size, expected.modified_ns)
            };
            metadata.is_file() && found.is_some_and(same)
        };
        let is_sure = |metadata: &Metadata| is_expected(metadata) && !is_elsewhere(metadata);
        // Opening a pipe would wait for its writer.
        let metadata = fs::symlink_metadata(path).ok()?;
        if expected.size == 0 || !is_sure(&metadata) || is_cancelled() {
            return None;
        }
        let mut file = File::open(path).ok()?;
        if !is_sure(&file.metadata().ok()?) {
            return None;
        }
        let whole = [(0, expected.size)];
        let pieces = [
            0,
            (expected.size / 2) & !4095,
            expected.size - PIECE.min(expected.size),
        ];
        let pieces = pieces.map(|start| (start, PIECE));
        let pieces: &[_] = match expected.size <= 3 * PIECE {
            true => &whole,
            false => &pieces,
        };
        let mut bytes = Vec::new();
        for &(start, length) in pieces {
            if is_cancelled() {
                return None;
            }
            file.seek(SeekFrom::Start(start)).ok()?;
            if (&mut file).take(length).read_to_end(&mut bytes).ok()? as u64 != length {
                return None;
            }
        }
        is_expected(&file.metadata().ok()?).then(|| Self {
            size: expected.size,
            modified_ns: expected.modified_ns,
            sum: checksum(5, &bytes),
        })
    }
}

/// Whether reading the file would fetch it from a server first, as macOS does with
/// files in iCloud that have no local copy (`SF_DATALESS`).
#[cfg(target_os = "macos")]
fn is_elsewhere(metadata: &Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    metadata.st_flags() & 0x4000_0000 != 0
}

#[cfg(not(target_os = "macos"))]
fn is_elsewhere(_: &Metadata) -> bool {
    false
}

/// How well the files in a folder fit those that a workspace knows. Names prove
/// nothing, because cameras use them again: another folder may well hold other
/// photos called `DSCF0001.JPG`. Nor does the size of uncompressed files, which is
/// the same for all of them.
#[derive(Default)]
pub(crate) struct Evidence {
    /// Files whose size is known, which all of the others are compared to.
    known: usize,
    /// Have the same size and time.
    exact: usize,
    /// Have the same size.
    fits: usize,
    /// Different sizes among those.
    sizes: HashSet<u64>,
}

impl Evidence {
    pub fn gather(root: &Path, sample: &[(&Path, Option<Revision>)]) -> Self {
        let mut evidence = Self::default();
        for (path, revision) in sample {
            let Some(revision) = revision else { continue };
            evidence.known += 1;
            let Ok(metadata) = fs::symlink_metadata(root.join(path)) else {
                continue;
            };
            let found = discovery::observation(PathBuf::new(), Some(&metadata)).revision;
            let Some(found) = found.filter(|_| metadata.is_file()) else {
                continue;
            };
            if found.size == revision.size {
                let apart = found.modified_ns.abs_diff(revision.modified_ns);
                evidence.exact += usize::from(apart < SAME_TIME_NS);
                evidence.fits += 1;
                evidence.sizes.insert(found.size);
            }
        }
        evidence
    }

    /// Whether these can only be the same files, or copies of them.
    pub fn is_proof(&self) -> bool {
        let most = |count: usize| 2 * count > self.known;
        most(self.exact) || self.sizes.len() > 1 && most(self.sizes.len())
    }

    pub fn rank(&self) -> (usize, usize) {
        (self.exact, self.fits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, SystemTime},
    };

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("vm-evidence-{}-{next}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        /// Each with the same time.
        fn file(&self, name: &str, bytes: &[u8]) -> (PathBuf, Revision) {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
            file.set_modified(time).unwrap();
            let revision = crate::survey::look(&path).unwrap().revision.unwrap();
            (path, revision)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read(file: &(PathBuf, Revision)) -> Option<Content> {
        Content::read(&file.0, &file.1, || false)
    }

    #[test]
    fn contents_differ_in_the_start_the_middle_and_the_end() {
        let folder = Folder::new();
        let mut bytes: Vec<u8> = (0..1_000_000_u32).map(|n| (n ^ (n >> 7)) as u8).collect();
        let whole = read(&folder.file("a", &bytes)).unwrap();
        assert!(whole.is_of(&folder.file("a", &bytes).1));
        assert_eq!(read(&folder.file("b", &bytes)), Some(whole));
        // Nothing sees what changed between the samples.
        for (at, is_seen) in [
            (0, true),
            (500_000, true),
            (999_999, true),
            (200_000, false),
        ] {
            bytes[at] ^= 1;
            let other = read(&folder.file("c", &bytes)).unwrap();
            assert_eq!(other.sum != whole.sum, is_seen, "{at}");
            bytes[at] ^= 1;
        }
        for length in [1, 4096, 65_537, 196_608, 196_609] {
            let mut bytes = bytes[..length].to_vec();
            let before = read(&folder.file("d", &bytes)).unwrap();
            bytes[length - 1] ^= 1;
            assert_ne!(read(&folder.file("d", &bytes)), Some(before), "{length}");
        }
    }

    /// Saved workspaces hold such sums.
    #[test]
    fn the_sum_of_a_file_never_changes() {
        let folder = Folder::new();
        let bytes: Vec<u8> = (0..300_000_u32).map(|n| ((n * 31) >> 3) as u8).collect();
        assert_eq!(
            read(&folder.file("a", &bytes)).unwrap().sum,
            0xDCE6_4132_2A07_B335
        );
    }

    #[test]
    fn only_the_expected_revision_of_a_file_is_read() {
        let folder = Folder::new();
        let file = folder.file("a", b"photo");
        assert!(read(&file).is_some());
        for other in [
            Revision { size: 4, ..file.1 },
            Revision {
                modified_ns: file.1.modified_ns + 1,
                ..file.1
            },
        ] {
            assert_eq!(read(&(file.0.clone(), other)), None);
        }
        // The number says nothing on many volumes.
        let renumbered = Revision {
            file: Some(1),
            ..file.1
        };
        assert!(read(&(file.0.clone(), renumbered)).is_some());
        assert_eq!(read(&folder.file("empty", b"")), None);
        assert_eq!(read(&(folder.0.clone(), file.1)), None);
        assert_eq!(read(&(folder.0.join("none"), file.1)), None);
        #[cfg(unix)]
        {
            let link = folder.0.join("link");
            std::os::unix::fs::symlink(&file.0, &link).unwrap();
            assert_eq!(read(&(link, file.1)), None);
        }
    }

    #[test]
    fn reading_stops_between_two_pieces() {
        let folder = Folder::new();
        let (path, revision) = folder.file("a", &[7; 300_000]);
        let asked = Cell::new(0);
        let patience = |limit| {
            asked.set(0);
            Content::read(&path, &revision, || asked.replace(asked.get() + 1) >= limit)
        };
        assert!(patience(4).is_some());
        for limit in 0..4 {
            assert_eq!(patience(limit), None);
            assert_eq!(asked.get(), limit + 1);
        }
    }
}

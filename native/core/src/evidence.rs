//! What tells the files that a workspace knows from others with the same names.
//!
//! Cameras count from the start again, so another disk in the same place can have a
//! file for every name that is known. Nothing proves that a file is the one that was
//! saved, but four things speak for or against it: its size, its time, its number and
//! a sample of its contents. Each of them fails somewhere:
//!
//! - Uncompressed photos all have one size.
//! - FAT keeps times in steps of 2 s and exFAT in steps of 10 ms, archives and copies
//!   round them or lose them, and editors can keep the time of what they change.
//! - FAT and exFAT number their files anew whenever they are mounted. Elsewhere, two
//!   disks that were filled in the same order have equal numbers.
//! - Contents are known of a few files at most, and only since they were first read.
//!
//! So [`judge`] looks at all known files on a disk together.

use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use crate::{
    cache::checksum,
    discovery,
    identity::{AssetId, Fingerprint, Observation, Revision},
    survey::{self, Known},
};

/// Paths that are tried to find out where the media is now.
pub(crate) const SAMPLE: usize = 32;
/// The step of exFAT. A disk on which every time is a multiple of it may be FAT or
/// exFAT, whose numbers say nothing. Elsewhere, an edited file has a finer time.
const COARSE_NS: i64 = 10_000_000;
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

/// Whether two times can be those of one revision, of which a volume or an archive has
/// kept one in coarser steps. Two edits in quick succession are not that.
fn is_same_time(one: i64, other: i64) -> bool {
    /// Allow small timestamp differences introduced by tools and filesystems.
    const ERROR: u64 = 1_000_000;
    // exFAT, HFS+ and most archives, FAT and ZIP.
    const STEPS: [i64; 3] = [COARSE_NS, 1_000_000_000, 2_000_000_000];
    let apart = one.abs_diff(other);
    let is_rounded =
        |step: &i64| apart < step.unsigned_abs() && (one % step == 0 || other % step == 0);
    apart < ERROR || STEPS.iter().any(is_rounded)
}

/// Whether a file was read as the revision that a survey has seen. Where times are
/// coarse, the system may have given it another number since.
pub fn is_as_seen(read: &Fingerprint, seen: &Revision) -> bool {
    let is_numbered = seen.modified_ns % COARSE_NS != 0;
    let is_other = |file: u64| is_numbered && file != read.file;
    (read.size, read.modified_ns) == (seen.size, seen.modified_ns.into())
        && !seen.file.is_some_and(is_other)
}

/// This many of `count` positions, or all, spread over all of them.
pub(crate) fn spread(count: usize, wanted: usize) -> impl Iterator<Item = usize> {
    let wanted = wanted.min(count);
    (0..wanted).map(move |index| index * count / wanted)
}

impl Content {
    /// The same for a revision that has only another time because it was rounded.
    pub fn of_rounded(self, revision: &Revision) -> Option<Self> {
        let is_same =
            self.size == revision.size && is_same_time(self.modified_ns, revision.modified_ns);
        is_same.then_some(Self {
            modified_ns: revision.modified_ns,
            ..self
        })
    }

    /// Whether the file has the same contents. None if it has another size, which
    /// says enough by itself, or cannot be read.
    fn agrees(
        &self,
        path: &Path,
        found: &Revision,
        is_cancelled: impl Fn() -> bool,
    ) -> Option<bool> {
        let found = (self.size == found.size).then(|| Self::read(path, found, is_cancelled));
        Some(found.flatten()?.sum == self.sum)
    }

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

/// Takes the contents of files that are as their revisions say. Leaves out the others,
/// and the rest once it is cancelled.
pub fn read_all(files: Vec<Known>, is_cancelled: impl Fn() -> bool) -> Vec<(AssetId, Content)> {
    let read = |known: Known| {
        let path = known.locator.as_path();
        let content = Content::read(path, &known.revision?, &is_cancelled)?;
        Some((known.id, content))
    };
    files.into_iter().filter_map(read).collect()
}

/// What comparing some contents with those that were saved has shown.
#[derive(Clone, Copy, Default)]
struct Tally {
    agree: usize,
    contradict: usize,
}

impl Tally {
    fn add(&mut self, agrees: bool) {
        match agrees {
            true => self.agree += 1,
            false => self.contradict += 1,
        }
    }

    /// One file that was changed behind its time does not make another disk.
    fn is_another_disk(self) -> bool {
        self.contradict > 1 && self.contradict >= self.agree
    }
}

/// What [`judge`] thinks of a disk.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Judgement {
    /// For each file, whether it has to wait until the user says that it is the right
    /// one.
    pub held: Vec<bool>,
    /// It is another disk than the one that was saved, or a copy that is only partly the
    /// same. New files there have to wait, too: as known files they would speak for it
    /// at the next look.
    pub is_other: bool,
}

/// A known file and the one in its place.
struct Pair {
    size: u64,
    has_size: bool,
    has_time: bool,
    has_number: bool,
    has_fine_time: bool,
    /// Whether the contents are the same, if they were compared.
    agrees: Option<bool>,
}

impl Pair {
    /// Whether it still has the number that it was saved with, on a volume whose
    /// numbers last. A file that is written in place keeps it.
    fn has_lasting_number(&self) -> bool {
        self.has_number && self.has_fine_time
    }
}

/// Decides which files of one disk may be taken for those that are known.
///
/// If several are gone from there, which is what `gone` counts, something has to speak
/// for the disk: a file that fits and has its time, one with a number that lasts, or as
/// many that fit in another way as are gone. Cameras write small files that are equal
/// on every card. A reused file number alone cannot identify a changed file after
/// reopening. If several files do not fit and are at least half, this is another
/// disk. In between, the numbers tell an original with several edited files from a
/// copy or a collection that is only partly the same.
///
/// Reads up to [`SAMPLE`] files, and returns `None` if it is cancelled meanwhile.
pub(crate) fn judge(
    files: &[(Known, Observation)],
    gone: usize,
    is_cancelled: impl Fn() -> bool,
) -> Option<Judgement> {
    let mut pairs: Vec<_> = files
        .iter()
        .map(|(known, found)| {
            let (saved, found) = known.revision.zip(found.revision)?;
            Some(Pair {
                size: found.size,
                has_size: saved.size == found.size,
                has_time: is_same_time(saved.modified_ns, found.modified_ns),
                has_number: saved.file.is_some() && saved.file == found.file,
                has_fine_time: found.modified_ns % COARSE_NS != 0,
                agrees: None,
            })
        })
        .collect();

    let has_contents = |&index: &usize| {
        files[index].0.content.is_some() && pairs[index].as_ref().is_some_and(|it| it.has_size)
    };
    let comparable: Vec<_> = (0..files.len()).filter(has_contents).collect();
    let (mut tally, mut sums) = (Tally::default(), HashSet::new());
    for index in spread(comparable.len(), SAMPLE).map(|index| comparable[index]) {
        let (known, found) = &files[index];
        let (Some(content), Some(revision)) = (&known.content, &found.revision) else {
            continue;
        };
        let agrees = content.agrees(found.locator.as_path(), revision, &is_cancelled);
        if is_cancelled() {
            return None;
        }
        if let (Some(agrees), Some(pair)) = (agrees, &mut pairs[index]) {
            tally.add(agrees);
            pair.agrees = Some(agrees);
            if agrees {
                sums.insert(content.sum);
            }
        }
    }

    let known = || pairs.iter().flatten();
    let count = known().count();
    let sizes: HashSet<_> = known().filter(|it| it.has_size).map(|it| it.size).collect();
    // Different files that fit by their size or contents speak for all others, too. With
    // several other contents, it is no copy that has only lost its times.
    let sizes_tell = sizes.len() > 1 && 2 * sizes.len() > count;
    let contents_tell = sums.len() > 1 && tally.contradict < 2;
    let is_another_disk = tally.is_another_disk();
    let fits = |pair: &Pair| {
        pair.agrees.unwrap_or(
            !is_another_disk && pair.has_size && (pair.has_time || sizes_tell || contents_tell),
        )
    };
    // No ordinary edit keeps the time, so the user should know. It says nothing about
    // the others: tools that write a rating do that on request.
    let is_hidden = |pair: &Pair| pair.agrees == Some(false) && pair.has_time;

    let fitting = known().filter(|it| fits(it)).count();
    let edited = known().filter(|it| !fits(it) && !is_hidden(it)).count();
    let numbered = known().filter(|it| fits(it) && it.has_number).count();
    let numbers_last = known().any(|it| it.has_fine_time);
    let speaks = |pair: &Pair| pair.has_lasting_number() || fits(pair) && pair.has_time;
    let is_deserted = count > 0 && gone > 1 && gone > fitting && !known().any(speaks);
    let is_original = edited < 2 || numbers_last && 2 * numbered > fitting;
    let is_other =
        is_another_disk || is_deserted || edited > 1 && 2 * fitting <= count || !is_original;
    let is_held = |pair: &Option<Pair>| {
        let Some(pair) = pair else { return false };
        let matching_metadata = pair.has_size && pair.has_time;
        // A fast write or a replacement can keep a timestamp within tolerance.
        let corroborated_number = pair.has_lasting_number() && pair.has_size;
        let individually_supported =
            matching_metadata || corroborated_number || pair.agrees == Some(true);
        pair.agrees == Some(false) || !individually_supported || is_other && !fits(pair)
    };
    Some(Judgement {
        held: pairs.iter().map(is_held).collect(),
        is_other,
    })
}

/// Whether the files in a folder have other contents than those that were saved.
pub(crate) fn is_another_disk(root: &Path, contents: &[(&Path, Content)]) -> bool {
    let mut tally = Tally::default();
    for (path, content) in contents {
        let path = root.join(path);
        let found = survey::look(&path).ok().and_then(|found| found.revision);
        if let Some(agrees) = found.and_then(|found| content.agrees(&path, &found, || false)) {
            tally.add(agrees);
        }
    }
    tally.is_another_disk()
}

/// Compares some files of equal size in two folders. Without any, nothing speaks
/// against it.
pub(crate) fn have_same_contents(
    one: &Path,
    other: &Path,
    sample: &[(&Path, Option<Revision>)],
) -> bool {
    /// Another card differs in every photo.
    const FEW: usize = 4;
    let read = |path: PathBuf| {
        let revision = survey::look(&path).ok()?.revision?;
        Content::read(&path, &revision, || false)
    };
    let mut files = spread(sample.len(), FEW).map(|index| sample[index].0);
    files.all(|path| {
        let both = read(one.join(path)).zip(read(other.join(path)));
        both.is_none_or(|(one, other)| one.size != other.size || one.sum == other.sum)
    })
}

/// Whether a file is certainly not the one that was saved.
pub(crate) fn is_contradicted(
    known: &Known,
    found: &Observation,
    is_cancelled: impl Fn() -> bool,
) -> bool {
    let agrees = known
        .content
        .zip(found.revision)
        .and_then(|(content, revision)| {
            content.agrees(found.locator.as_path(), &revision, is_cancelled)
        });
    agrees == Some(false)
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
                let is_exact = is_same_time(found.modified_ns, revision.modified_ns);
                evidence.exact += usize::from(is_exact);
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
    use crate::identity::{Catalog, Locator, Reconciled};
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
            // FAT and exFAT have none.
            if std::os::unix::fs::symlink(&file.0, &link).is_ok() {
                assert_eq!(read(&(link, file.1)), None);
            }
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

    /// Forty files as they were saved and as they are found. Nothing is read.
    fn disk(change: impl Fn(usize, &mut Revision, &mut Revision)) -> (usize, bool) {
        rest_of_disk(40, 0, change)
    }

    /// The same for some of the files, if `gone` others are not there any more.
    fn rest_of_disk(
        count: usize,
        gone: usize,
        change: impl Fn(usize, &mut Revision, &mut Revision),
    ) -> (usize, bool) {
        let mut catalog = Catalog::default();
        let pair = |index: usize| {
            let locator = Locator::new(format!("/card/{index}").into());
            let mut saved = Revision {
                file: Some(index as u64),
                size: 1_000 + index as u64,
                modified_ns: 7_000_000_123 * index as i64,
            };
            let mut found = saved;
            change(index, &mut saved, &mut found);
            let seen = |revision| Observation {
                locator: locator.clone(),
                file_key: None,
                revision,
            };
            let Reconciled::New { id, .. } = catalog.observe(seen(None)) else {
                panic!("one path, one file");
            };
            let known = Known {
                id,
                locator: locator.clone(),
                revision: Some(saved),
                content: None,
            };
            (known, seen(Some(found)))
        };
        let files: Vec<_> = (0..count).map(pair).collect();
        let judgement = judge(&files, gone, || false).unwrap();
        let held = judgement.held.iter().filter(|&&held| held).count();
        (held, judgement.is_other)
    }

    const STEPS: [i64; 2] = [2_000_000_000, 10_000_000];

    /// As FAT and exFAT do.
    #[test]
    fn a_volume_that_numbers_anew_and_rounds_times_is_recognized() {
        for step in STEPS {
            for is_uncompressed in [false, true] {
                let found = disk(|index, saved, found| {
                    found.file = Some(1_000 - index as u64);
                    found.modified_ns -= found.modified_ns % step;
                    if is_uncompressed {
                        (saved.size, found.size) = (50_000_000, 50_000_000);
                    }
                });
                assert_eq!(found, (0, false), "{step} {is_uncompressed}");
            }
        }
    }

    #[test]
    fn a_file_number_alone_cannot_confirm_a_changed_revision() {
        let edited = |count: usize, step: i64, has_numbers: bool| {
            disk(|index, saved, found| {
                if index < count {
                    found.size += 1;
                    found.modified_ns += 3_600_000_000_001;
                }
                for revision in [saved, &mut *found] {
                    revision.modified_ns -= revision.modified_ns % step;
                }
                if !has_numbers {
                    found.file = Some(1_000 + index as u64);
                }
            })
        };
        for (step, has_numbers) in [(1, true), (1, false), (STEPS[0], true), (STEPS[1], false)] {
            assert_eq!(edited(1, step, has_numbers), (1, false));
            assert_eq!(edited(20, step, has_numbers), (20, true));
        }
        assert_eq!(edited(5, 1, true), (5, false));
        // A copy, or another disk with some of the same files.
        assert_eq!(edited(5, 1, false), (5, true));
        // Two cards that were filled in the same order have the same numbers.
        for step in STEPS {
            assert_eq!(edited(5, step, true), (5, true), "{step}");
        }
    }

    #[test]
    fn something_has_to_speak_for_a_disk_from_which_several_files_are_gone() {
        const LATER: i64 = 3_600_000_000_001;
        // Whether they keep their size, time and number.
        let rest = |count, gone, step: i64, (size, time, number): (bool, bool, bool)| {
            rest_of_disk(count, gone, |index, saved, found| {
                if !size {
                    found.size += 1;
                }
                if !time {
                    found.modified_ns += LATER;
                }
                if !number {
                    found.file = Some(1_000 + index as u64);
                }
                for revision in [saved, found] {
                    revision.modified_ns -= revision.modified_ns % step;
                }
            })
        };
        let (nothing, only_size) = ((false, false, false), (true, false, false));
        assert_eq!(rest(1, 1, 1, nothing), (1, false));
        assert_eq!(rest(1, 2, 1, nothing), (1, true));
        // Two that fit without their times are weighed against those that are gone.
        assert_eq!(rest(2, 2, 1, only_size), (2, false));
        assert_eq!(rest(2, 3, 1, only_size), (2, true));
        // The time is enough, and so is the number where it lasts.
        assert_eq!(rest(1, 39, 1, (true, true, false)), (0, false));
        assert_eq!(rest(1, 39, STEPS[0], (true, true, false)), (0, false));
        assert_eq!(rest(1, 39, 1, (false, false, true)), (1, false));
        for step in STEPS {
            assert_eq!(rest(1, 39, step, (false, false, true)), (1, true), "{step}");
        }
    }

    #[test]
    fn a_rounded_time_is_the_same_and_a_later_one_is_not() {
        let time = 1_600_000_001_234_567_890;
        for step in [
            100,
            1_000,
            1_000_000,
            10_000_000,
            1_000_000_000,
            2_000_000_000,
        ] {
            assert!(is_same_time(time, time - time % step), "{step}");
            assert!(is_same_time(time - time % step + step, time), "{step}");
        }
        assert!(!is_same_time(time, time + 1_000_000));
        assert!(!is_same_time(time, time - 1_999_999_999));
        assert!(!is_same_time(
            time,
            time - time % 2_000_000_000 - 2_000_000_000
        ));
        assert!(!is_same_time(i64::MIN, i64::MAX));
    }

    #[test]
    fn a_file_is_as_seen_with_the_same_size_and_time_and_a_number_that_lasts() {
        let read = |modified_ns: i64| Fingerprint {
            volume: 1,
            file: 7,
            size: 1_000,
            modified_ns: modified_ns.into(),
            changed_ns: 0,
        };
        for (modified_ns, needs_number) in [(1_600_000_001_234_567_890, true), (STEPS[0], false)] {
            let read = read(modified_ns);
            let seen = |file, size, modified_ns| {
                let revision = Revision {
                    file,
                    size,
                    modified_ns,
                };
                is_as_seen(&read, &revision)
            };
            assert!(seen(Some(7), 1_000, modified_ns));
            assert!(seen(None, 1_000, modified_ns));
            assert_eq!(seen(Some(8), 1_000, modified_ns), !needs_number);
            assert!(!seen(Some(7), 1_001, modified_ns));
            assert!(!seen(Some(7), 1_000, modified_ns + 1));
        }
    }

    #[test]
    fn a_sample_is_spread_over_everything() {
        let some = |count, wanted| spread(count, wanted).collect::<Vec<_>>();
        assert_eq!(some(0, 4), [0; 0]);
        assert_eq!(some(3, 4), [0, 1, 2]);
        assert_eq!(some(10, 4), [0, 2, 5, 7]);
    }
}

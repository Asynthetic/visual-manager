//! Compares the files a saved workspace knows with what is on disk now.
//!
//! The folder is read first. Known files that did not turn up are then looked at
//! one by one, which also covers files outside the folder. A file is called
//! missing only when the disk that held it is there and says so. If the disk is
//! not connected, or refuses to answer, the file may well still exist.
//!
//! Another disk can be mounted in the place of the one that was saved, with files of
//! the same names. What is found on each disk is therefore judged as a whole, see
//! [`crate::evidence`]. What does not belong to the workspace is held until the user
//! says otherwise.
//!
//! All of this runs on a discovery thread. The findings travel through the same
//! queue as a folder that is opened for the first time.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    discovery,
    evidence::{self, Content},
    identity::{AssetId, FileKey, Locator, Observation, Revision},
};

/// A file that a workspace refers to.
#[derive(Clone, Debug)]
pub struct Known {
    pub id: AssetId,
    pub locator: Locator,
    /// As it was when the workspace was saved.
    pub revision: Option<Revision>,
    /// What that revision contained, for a few files of each disk.
    pub content: Option<Content>,
}

/// What [`compare`] is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Everything that the workspace knows and all that its folder contains, which is
    /// enough to tell one disk from another.
    Whole,
    /// Some files that changed while the workspace is open, or all of them if their disk
    /// was there all the time. That most are different says nothing about the disk.
    Part,
}

/// Why a file could not be found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Absence {
    /// The disk is there and the file is not.
    Missing,
    /// The disk that held the file is not connected.
    Disconnected,
    Denied,
    /// Another error, which says nothing about the file.
    Unknown,
    /// Another file is in its place, probably not the one that was saved.
    Replaced,
}

#[derive(Clone, Debug)]
pub enum Finding {
    Present(AssetId, Observation),
    /// The file was not at this place.
    Absent(AssetId, Locator, Absence),
    /// The file is not at this place any more. Either exactly one new file has
    /// its number, size and modification time, or its name is spelled
    /// differently now.
    Renamed(AssetId, Locator, Observation),
    /// A file is at this place, but probably not the one that was saved. Observed
    /// under the path of the asset, however its name is spelled now.
    Doubtful(AssetId, Observation),
    /// The file fits, but its disk may be another one. It can be used, and what was saved
    /// about it has to stay as it is. Observed as [`Self::Doubtful`] is.
    Likely(AssetId, Observation),
    /// A new file on a disk that is not the one that was saved.
    Stranger(Observation),
}

impl Finding {
    /// The asset that it is about.
    pub fn asset(&self) -> Option<AssetId> {
        match self {
            Self::Present(id, _)
            | Self::Absent(id, ..)
            | Self::Renamed(id, ..)
            | Self::Doubtful(id, _)
            | Self::Likely(id, _) => Some(*id),
            Self::Stranger(_) => None,
        }
    }
}

/// Sorts what a folder contains into known, renamed and new files, and explains
/// the rest. Returns `None` if `is_cancelled` says so. `volumes` receives the
/// mount points of the files that were found. Of a [`Scope::Part`], nothing is in
/// doubt or strange.
pub fn compare(
    known: Vec<Known>,
    observed: Vec<Observation>,
    volumes: &mut Vec<PathBuf>,
    is_cancelled: impl Fn() -> bool,
    scope: Scope,
) -> Option<(Vec<Finding>, Vec<Observation>)> {
    let mut mounts = Mounts::default();
    let mut found: HashMap<Locator, Observation> = observed
        .into_iter()
        .map(|observation| (observation.locator.clone(), observation))
        .collect();
    let mut findings = Vec::with_capacity(known.len());
    let mut missing = Vec::new();
    let mut in_use = HashSet::new();
    let mut unlisted = Vec::new();
    let mut disks: BTreeMap<_, Vec<(Known, Observation)>> = BTreeMap::new();
    let mut place = |asset, observation: Observation| {
        let files = disks.entry(volume(&observation)).or_default();
        files.push((asset, observation));
    };
    for asset in known {
        match found.remove(&asset.locator) {
            Some(observation) => {
                in_use.extend(mounts.of(asset.locator.as_path()));
                place(asset, observation);
            }
            None => unlisted.push(asset),
        }
    }
    let files: HashMap<FileKey, Locator> = found
        .values()
        .filter_map(|observation| Some((observation.file_key?, observation.locator.clone())))
        .collect();
    for asset in unlisted {
        if is_cancelled() {
            return None;
        }
        let path = asset.locator.as_path();
        match look(path) {
            Ok(observation) => {
                in_use.extend(mounts.of(path));
                let listed = observation.file_key.and_then(|key| files.get(&key));
                let respelled = listed
                    .filter(|listed| is_same_name(path, listed.as_path()))
                    .and_then(|listed| found.remove(listed));
                place(asset, respelled.unwrap_or(observation));
            }
            Err(error) => match absence(path, &error, volumes, &mut mounts) {
                Absence::Missing => missing.push(asset),
                other => findings.push(Finding::Absent(asset.id, asset.locator, other)),
            },
        }
    }

    // A rename keeps all three values. Hard links and copies can share them too,
    // so the match has to be the only one on both sides.
    let mut candidates: HashMap<Revision, (Vec<AssetId>, Vec<Locator>)> = HashMap::new();
    let exact = |revision: &Revision| revision.file.is_some();
    for asset in &missing {
        if let Some(revision) = asset.revision.filter(exact) {
            candidates.entry(revision).or_default().0.push(asset.id);
        }
    }
    // Files that have only got another name speak for their disk as those in place do.
    let is_like_known =
        |new: &&Observation| new.revision.is_some_and(|it| candidates.contains_key(&it));
    let familiar: HashSet<_> = found.values().filter(is_like_known).map(volume).collect();
    let mut gone: HashMap<_, usize> = HashMap::new();
    for asset in &missing {
        *gone.entry(mounts.of(asset.locator.as_path())).or_default() += 1;
    }

    let (mut in_place, mut other) = (HashSet::new(), HashSet::new());
    for (volume, files) in disks {
        in_place.insert(volume);
        let mount = mounts.of(files[0].1.locator.as_path());
        let gone = match familiar.contains(&volume) {
            true => 0,
            false => gone.get(&mount).copied().unwrap_or(0),
        };
        let judgement = match scope {
            Scope::Whole => Some(evidence::judge(&files, gone, &is_cancelled)?),
            Scope::Part => None,
        };
        let is_other = judgement.as_ref().is_some_and(|it| it.is_other);
        if is_other {
            other.insert(volume);
        }
        let is_held = |index: usize| judgement.as_ref().is_some_and(|it| it.held[index]);
        let in_doubt = is_other || (0..files.len()).any(is_held);
        for (index, (asset, found)) in files.into_iter().enumerate() {
            findings.push(if in_doubt {
                let finding = match is_held(index) {
                    true => Finding::Doubtful,
                    false => Finding::Likely,
                };
                let locator = asset.locator;
                finding(asset.id, Observation { locator, ..found })
            } else if asset.locator != found.locator {
                Finding::Renamed(asset.id, asset.locator, found)
            } else {
                Finding::Present(asset.id, found)
            });
        }
    }

    for observation in found.values() {
        if other.contains(&volume(observation)) {
            continue;
        }
        if let Some(entry) = observation.revision.and_then(|r| candidates.get_mut(&r)) {
            entry.1.push(observation.locator.clone());
        }
    }
    for asset in missing {
        if is_cancelled() {
            return None;
        }
        let candidate = asset.revision.and_then(|r| candidates.get(&r));
        let renamed = match candidate {
            Some((assets, locators)) if assets.len() == 1 && locators.len() == 1 => {
                let previous_volume = volume_around(asset.locator.as_path());
                let is_same = |new: &Observation| {
                    previous_volume.is_some()
                        && previous_volume == volume(new)
                        && !evidence::is_contradicted(&asset, new, &is_cancelled)
                };
                found.get(&locators[0]).filter(|new| is_same(new)).cloned()
            }
            _ => None,
        };
        findings.push(match renamed {
            Some(observation) => {
                found.remove(&observation.locator);
                in_place.insert(volume(&observation));
                Finding::Renamed(asset.id, asset.locator, observation)
            }
            None => Finding::Absent(asset.id, asset.locator, Absence::Missing),
        });
    }

    let mut new: Vec<_> = found.into_values().collect();
    new.sort_unstable_by(|a, b| a.locator.cmp(&b.locator));
    if scope == Scope::Whole {
        // Several files are gone, and nothing on this disk has to do with any of them.
        let is_gone = |finding: &&Finding| {
            let gone = [Absence::Missing, Absence::Disconnected];
            matches!(finding, Finding::Absent(_, _, absence) if gone.contains(absence))
        };
        if findings.iter().filter(is_gone).count() > 1 {
            let is_like_known =
                |new: &&Observation| new.revision.is_some_and(|it| candidates.contains_key(&it));
            in_place.extend(new.iter().filter(is_like_known).map(volume));
            other.extend(new.iter().map(volume).filter(|it| !in_place.contains(it)));
        }
        let strange = new.extract_if(.., |new| other.contains(&volume(new)));
        findings.extend(strange.map(Finding::Stranger));
    }
    // Mounts of files that were not found now have to be remembered as well.
    in_use.extend(volumes.drain(..));
    volumes.extend(in_use);
    volumes.sort_unstable();
    Some((findings, new))
}

/// The disk of a file, if the system numbers its disks.
fn volume(observation: &Observation) -> Option<u64> {
    observation.file_key.map(|key| key.volume)
}

/// Whether two paths of one file are also one name. A volume may find a name in
/// other case or another Unicode form than the one that its folder lists. Hard
/// links are two names, and both are listed.
fn is_same_name(asked: &Path, listed: &Path) -> bool {
    let actual = |path: &Path| path.canonicalize().ok();
    asked.parent() == listed.parent() && actual(asked).is_some_and(|a| Some(a) == actual(listed))
}

/// The folder that has moved, if a file that was at `from` is now at `to`: where
/// it was and where it is. A file with another name says nothing about others.
pub fn moved_folder(from: &Path, to: &Path) -> Option<(PathBuf, PathBuf)> {
    let (mut old, mut new) = (from, to);
    while let (Some(a), Some(b)) = (old.file_name(), new.file_name()) {
        if a != b {
            break;
        }
        (old, new) = (old.parent()?, new.parent()?);
    }
    (old != from && old != new).then(|| (old.into(), new.into()))
}

/// Of the files that were in the folder `old`, those which are in `new` under
/// the same name and with the size that they had, unless their contents are known to
/// be others. The user still has to agree.
pub fn moved_files(old: &Path, new: &Path, absent: Vec<Known>) -> Vec<(AssetId, Observation)> {
    let find = |known: Known| {
        let rest = known.locator.as_path().strip_prefix(old).ok()?;
        let found = look(&new.join(rest)).ok()?;
        let size = |revision: Option<Revision>| revision.map(|revision| revision.size);
        let expected = size(known.revision);
        let fits = expected.is_none() || expected == size(found.revision);
        let fits = fits && !evidence::is_contradicted(&known, &found, || false);
        fits.then_some((known.id, found))
    };
    absent.into_iter().filter_map(find).collect()
}

/// Looks at one file. Links are not followed, as in a folder that is opened.
pub fn look(path: &Path) -> io::Result<Observation> {
    let metadata = fs::symlink_metadata(path)?;
    match metadata.is_file() {
        true => Ok(discovery::observation(path.into(), Some(&metadata))),
        // Something else has taken its name.
        false => Err(io::ErrorKind::NotFound.into()),
    }
}

/// Whether nobody has written to a file for this long, as far as its disk can tell. A
/// time ahead of the clock says nothing, so it is no reason to wait.
pub(crate) fn is_calm(path: &Path, quiet: Duration) -> bool {
    let changed = fs::symlink_metadata(path).and_then(|metadata| changed(&metadata));
    // The age of a time ahead of the clock is an error.
    changed.is_ok_and(|changed| changed.elapsed().map_or(true, |age| age >= quiet))
}

/// Programs that copy a file set its time of modification, but not this one.
#[cfg(unix)]
fn changed(metadata: &fs::Metadata) -> io::Result<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let seconds = u64::try_from(metadata.ctime()).unwrap_or(0);
    let nanoseconds = u32::try_from(metadata.ctime_nsec()).unwrap_or(0);
    Ok(SystemTime::UNIX_EPOCH + Duration::new(seconds, nanoseconds))
}

#[cfg(not(unix))]
fn changed(metadata: &fs::Metadata) -> io::Result<SystemTime> {
    metadata.modified()
}

fn absence(path: &Path, error: &io::Error, volumes: &[PathBuf], mounts: &mut Mounts) -> Absence {
    match error.kind() {
        io::ErrorKind::PermissionDenied => Absence::Denied,
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
            // The innermost disk that held it, or that by its path should have.
            let recorded = volumes.iter().filter(|volume| path.starts_with(volume));
            let volumes = recorded.cloned().chain(usual_mount(path));
            match volumes.max_by_key(|volume| volume.as_os_str().len()) {
                Some(volume) => mounts.presence(&volume),
                None => Absence::Missing,
            }
        }
        _ => Absence::Unknown,
    }
}

/// Where a system usually mounts the removable disk that holds this path.
fn usual_mount(path: &Path) -> Option<PathBuf> {
    // The parent folder and how many names below it lead to the disk.
    const PLACES: [(&str, usize); 4] = [
        ("/Volumes", 1),
        ("/run/media", 2),
        ("/media", 2),
        ("/mnt", 1),
    ];
    PLACES.into_iter().find_map(|(place, depth)| {
        let rest = path.strip_prefix(place).ok()?;
        let mut names = rest.components();
        let mount: PathBuf = names.by_ref().take(depth).collect();
        // Without a further name, the path is not on a disk below this place.
        names.next()?;
        Some(Path::new(place).join(mount))
    })
}

/// Answers questions about mount points and remembers the answers.
#[derive(Default)]
struct Mounts {
    /// The mount point of each folder that was looked at.
    known: HashMap<PathBuf, Option<PathBuf>>,
    present: HashMap<PathBuf, Absence>,
}

impl Mounts {
    /// The mount point of the disk that holds a file which exists.
    fn of(&mut self, file: &Path) -> Option<PathBuf> {
        let folder = file.parent()?;
        if let Some(known) = self.known.get(folder) {
            return known.clone();
        }
        let mount = folder
            .ancestors()
            .find(|&path| is_mount_point(path).unwrap_or(false))
            .map(Path::to_path_buf);
        self.known.insert(folder.into(), mount.clone());
        mount
    }

    /// What a missing file on this disk means.
    fn presence(&mut self, volume: &Path) -> Absence {
        if let Some(&known) = self.present.get(volume) {
            return known;
        }
        let presence = match is_mount_point(volume) {
            Ok(true) => Absence::Missing,
            // An empty folder that waits for the disk, or not even that.
            Ok(false) => Absence::Disconnected,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Absence::Disconnected,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Absence::Denied,
            Err(_) => Absence::Unknown,
        };
        self.present.insert(volume.into(), presence);
        presence
    }
}

/// Whether a folder is on another disk than the one that contains it.
#[cfg(unix)]
fn is_mount_point(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let device = |path| fs::symlink_metadata(path).map(|metadata| metadata.dev());
    match path.parent() {
        None => Ok(true),
        Some(parent) => Ok(device(path)? != device(parent)?),
    }
}

#[cfg(not(unix))]
fn is_mount_point(path: &Path) -> io::Result<bool> {
    Ok(path.parent().is_none())
}

/// Whether two folders, or those that they lead to as links, are on different disks. False
/// if one of them is gone.
#[cfg(unix)]
pub(crate) fn is_other_disk(one: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let device = |path| fs::metadata(path).ok().map(|metadata| metadata.dev());
    device(one)
        .zip(device(other))
        .is_some_and(|(one, other)| one != other)
}

#[cfg(not(unix))]
pub(crate) fn is_other_disk(_: &Path, _: &Path) -> bool {
    false
}

/// The disk of the innermost folder around a path that is there, numbered as in
/// [`discovery::FileKey`].
#[cfg(unix)]
pub(crate) fn volume_around(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut around = path.ancestors().skip(1);
    around.find_map(|folder| Some(fs::metadata(folder).ok()?.dev()))
}

#[cfg(not(unix))]
pub(crate) fn volume_around(_: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_was_found_again_says_where_its_folder_went() {
        let moved = |from: &str, to: &str| moved_folder(Path::new(from), Path::new(to));
        let folders = |old: &str, new: &str| Some((old.into(), new.into()));
        assert_eq!(moved("/a/x/1.jpg", "/b/x/1.jpg"), folders("/a", "/b"));
        assert_eq!(moved("/a/x/1.jpg", "/a/1.jpg"), folders("/a/x", "/a"));
        assert_eq!(moved("/x/1.jpg", "/deep/x/1.jpg"), folders("/", "/deep"));
        assert_eq!(moved("/a/1.jpg", "/a/2.jpg"), None);
        assert_eq!(moved("/a/1.jpg", "/a/1.jpg"), None);
    }
}

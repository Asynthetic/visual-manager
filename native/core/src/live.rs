//! Notices what happens to the files of a workspace while it is open.
//!
//! What a system reports about its folders is only a hint: it can come late, more than
//! once, for a file that is still being written, or not at all. So nothing that was
//! reported is believed. [`Hints`] collects the names and gives them out once they are
//! quiet, and each is then looked at, in the same way as by a survey.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    discovery::{self, Generation, Limits, Progress, ScanEnd, is_bookkeeping, is_ours},
    identity::{AssetId, Observation},
    survey::{self, Absence, Finding, Known, Scope},
    workspace::Presence,
};

/// Reports changes of folders. Its calls never wait for a change.
pub trait Watcher: Send + Sync {
    /// Reports from now on what happens in a folder, but not in those inside it. Called
    /// right before the folder is read, so that nothing can happen unnoticed between.
    /// Returns its number, unless it cannot be watched.
    fn watch(&self, folder: &Path) -> Option<FolderNumber>;
    /// Reports when the folder that is read as a whole comes, goes or is replaced.
    fn watch_root(&self, root: &Path);
    /// Reports what happens to these files of a folder, and nothing else there. Returns
    /// its number as [`Self::watch`] does.
    fn watch_files(&self, folder: &Path, names: &[&OsStr]) -> Option<FolderNumber>;
    /// The number of the folder that has this path now. None if there is none, or if what
    /// it contains can be exchanged without this system, so that a number proves nothing.
    fn number(&self, folder: &Path) -> Option<FolderNumber>;
    /// Hands over what was reported since the last call.
    fn collect(&self, hints: &mut Hints, now: Instant);
    fn coverage(&self) -> Coverage;
    /// How many folders are watched as a whole, if none had to be left out.
    fn folders(&self) -> Option<usize>;
}

/// Names a folder for as long as it is watched. Whatever takes its place, or that of its
/// disk, has another number, and none is ever used twice by one [`Watcher`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FolderNumber(pub u64);

/// How much of what happens a [`Watcher`] can report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Full,
    /// So many folders could not be watched.
    Partial(usize),
    /// Changes may go unnoticed, for example those that another computer makes on a
    /// network volume.
    Uncertain,
}

/// Something is looked at once nothing was reported about it for this long.
const QUIET: Duration = Duration::from_millis(500);
/// Or after this long, if there is always something.
const LATEST: Duration = Duration::from_secs(2);
/// What is reported again soon after each look has to wait longer and longer.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(16);
/// Names to remember. If there are more, their folders are looked at, and in the end
/// everything.
const MOST_FILES: usize = 4096;
const MOST_FOLDERS: usize = 256;
/// How often a new file may turn out to be written still. It is shown after that, so
/// that a file which is always written appears at all.
pub(crate) const MOST_HOLDS: u8 = 5;

/// A file to look at.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub path: PathBuf,
    /// How often it was left for later, because it was being written.
    pub holds: u8,
    /// When it was first reported.
    pub since: Instant,
}

/// What to look at now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pass {
    pub entries: Vec<Entry>,
    /// With everything inside.
    pub folders: Vec<PathBuf>,
    /// Look at all that the workspace knows and at its whole folder. The others are only
    /// kept for what is known about them.
    pub everything: bool,
    /// When the first of all this was reported.
    pub since: Option<Instant>,
}

/// What was reported and not looked at yet.
#[derive(Debug, Default)]
pub struct Hints {
    files: Queue,
    folders: Queue,
    /// Has at most one entry, whose path is empty.
    everything: Queue,
    /// Nothing is given out before.
    rest: Option<Instant>,
}

impl Hints {
    /// Something has happened to a file, or to its name.
    pub fn file(&mut self, path: PathBuf, now: Instant) {
        let is_left_out = |name| is_bookkeeping(name) || is_ours(name);
        if path.file_name().is_some_and(is_left_out) {
            return;
        }
        if self.files.has_room(&path, MOST_FILES) {
            self.files.hint(path, now);
        } else {
            match path.parent() {
                Some(folder) => self.folder(folder.into(), now),
                None => self.everything(now),
            }
        }
    }

    /// Something has happened to a folder, or more inside it than can be told.
    pub fn folder(&mut self, path: PathBuf, now: Instant) {
        if self.folders.has_room(&path, MOST_FOLDERS) {
            self.folders.hint(path, now);
        } else {
            self.everything(now);
        }
    }

    /// Nobody knows what has happened.
    pub fn everything(&mut self, now: Instant) {
        self.everything.hint(PathBuf::new(), now);
    }

    /// These were looked at too early. The more often that was so, the longer they wait,
    /// unless something is reported about them before.
    pub fn again(&mut self, entries: Vec<Entry>, now: Instant) {
        for entry in entries {
            let pause = FIRST_PAUSE * (1 << (entry.holds.clamp(1, MOST_HOLDS) - 1));
            self.files.wait(entry, now + pause);
        }
    }

    /// Nothing came of a pass, because the workspace has changed meanwhile.
    pub fn put_back(&mut self, pass: Pass, now: Instant) {
        let since = pass.since.unwrap_or(now);
        let entry = |path| Entry {
            path,
            holds: 0,
            since,
        };
        for file in pass.entries {
            self.files.wait(file, now);
        }
        for folder in pass.folders {
            self.folders.wait(entry(folder), now);
        }
        if pass.everything {
            self.everything.wait(entry(PathBuf::new()), now);
        }
    }

    /// Gives out nothing for a while, because the last pass has taken this long: a folder
    /// in which much happens must not keep the disk busy. No longer than a single name may
    /// have to wait, or a disk that was slow once would hide all changes.
    pub fn rest(&mut self, took: Duration, now: Instant) {
        self.rest = Some(now + took.saturating_mul(4).min(LONGEST_PAUSE));
    }

    /// What is due, if anything is.
    pub fn take(&mut self, now: Instant) -> Option<Pass> {
        if self.rest.is_some_and(|until| now < until) {
            return None;
        }
        self.rest = None;
        let everything = self.everything.take(|waiting| waiting.is_due(now), now);
        // All others are looked at with it.
        let is_due = |waiting: &Waiting| !everything.is_empty() || waiting.is_due(now);
        let entries = self.files.take(is_due, now);
        let folders = self.folders.take(is_due, now);
        let all = entries.iter().chain(&folders).chain(&everything);
        let since = all.map(|entry| entry.since).min()?;
        Some(Pass {
            entries,
            folders: folders.into_iter().map(|entry| entry.path).collect(),
            everything: !everything.is_empty(),
            since: Some(since),
        })
    }
}

/// Paths of one kind that wait, and when others were given out.
#[derive(Debug, Default)]
struct Queue {
    waiting: HashMap<PathBuf, Waiting>,
    given: HashMap<PathBuf, Given>,
}

#[derive(Clone, Copy, Debug)]
struct Waiting {
    since: Instant,
    holds: u8,
    /// What was reported since it was last given out.
    hinted: Option<Hinted>,
    /// When it is due without another report.
    at: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct Hinted {
    first: Instant,
    last: Instant,
    not_before: Instant,
}

#[derive(Clone, Copy, Debug)]
struct Given {
    at: Instant,
    /// How long it had to wait for that.
    pause: Duration,
}

impl Waiting {
    fn is_due(&self, now: Instant) -> bool {
        let is_quiet = |hinted: Hinted| {
            let quiet = (hinted.last + QUIET).min(hinted.first + LATEST);
            quiet.max(hinted.not_before) <= now
        };
        self.at.is_some_and(|at| at <= now) || self.hinted.is_some_and(is_quiet)
    }
}

impl Given {
    /// Whether the next report comes soon enough to be a reason for a longer pause.
    fn is_recent(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at) < LATEST.max(2 * self.pause)
    }
}

impl Queue {
    fn has_room(&self, path: &Path, most: usize) -> bool {
        self.waiting.len() < most || self.waiting.contains_key(path)
    }

    fn hint(&mut self, path: PathBuf, now: Instant) {
        let given = self.given.get_mut(&path);
        let waiting = self.waiting.entry(path).or_insert(Waiting {
            since: now,
            holds: 0,
            hinted: None,
            at: None,
        });
        if let Some(hinted) = &mut waiting.hinted {
            hinted.last = now;
            return;
        }
        let not_before = given.map_or(now, |given| {
            given.pause = match given.is_recent(now) {
                true => (2 * given.pause).clamp(FIRST_PAUSE, LONGEST_PAUSE),
                false => Duration::ZERO,
            };
            given.at + given.pause
        });
        waiting.hinted = Some(Hinted {
            first: now,
            last: now,
            not_before,
        });
    }

    fn wait(&mut self, entry: Entry, at: Instant) {
        let Entry { path, holds, since } = entry;
        let waiting = self.waiting.entry(path).or_insert(Waiting {
            since,
            holds,
            hinted: None,
            at: None,
        });
        waiting.since = waiting.since.min(since);
        waiting.holds = waiting.holds.max(holds);
        waiting.at = Some(waiting.at.map_or(at, |before| before.min(at)));
    }

    /// Removes what is due, sorted by path.
    fn take(&mut self, is_due: impl Fn(&Waiting) -> bool, now: Instant) -> Vec<Entry> {
        // The pause of what still waits is needed when it is reported once more.
        let waiting = &self.waiting;
        let is_needed =
            |path: &PathBuf, given: &mut Given| given.is_recent(now) || waiting.contains_key(path);
        self.given.retain(is_needed);
        let mut due: Vec<_> = (self.waiting)
            .extract_if(|_, waiting| is_due(waiting))
            .map(|(path, waiting)| Entry {
                path,
                holds: waiting.holds,
                since: waiting.since,
            })
            .collect();
        due.sort_unstable();
        if self.given.len() + due.len() > MOST_FILES {
            self.given.clear();
        }
        for entry in due.iter().take(MOST_FILES) {
            let given = self.given.entry(entry.path.clone());
            let given = given.or_insert(Given {
                at: now,
                pause: Duration::ZERO,
            });
            given.at = now;
        }
        due
    }
}

/// A new file that was changed less than this long ago is probably still being written.
/// Shorter than [`QUIET`], so that a file is shown at the first look after its last
/// report.
pub const CALM: Duration = Duration::from_millis(400);

/// What names the contents that a [`Question`] is about: the last survey, and how often
/// the user has pointed files elsewhere since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub(crate) generation: Generation,
    pub(crate) choices: u64,
}

/// What a workspace wants to know about a [`Pass`], for another thread.
#[derive(Clone, Debug)]
pub struct Question {
    pub(crate) stamp: Stamp,
    pub(crate) pass: Pass,
    /// The folder that new files are taken from, if there is one.
    pub(crate) root: Option<PathBuf>,
    /// At least all assets that the pass can be about.
    pub(crate) known: Vec<Known>,
    /// Those that were not found the last time.
    pub(crate) away: HashMap<AssetId, Presence>,
    /// Those that were found, but on a disk that may be another one.
    pub(crate) unconfirmed: HashSet<AssetId>,
    /// See [`crate::workspace::Workspace::is_in_doubt`].
    pub(crate) is_in_doubt: bool,
    /// Folders whose files were taken for the right ones, or judged. That a folder is
    /// watched says nothing: that begins before anybody has looked at its files.
    pub(crate) judged: Arc<HashSet<FolderNumber>>,
    pub(crate) volumes: Vec<PathBuf>,
    pub(crate) limits: Limits,
    /// How many more files the workspace takes.
    pub(crate) room: usize,
    /// See [`CALM`].
    pub calm: Duration,
}

/// The answer to a [`Question`], for [`crate::workspace::Workspace::reconcile`].
#[derive(Debug)]
pub struct Seen {
    /// None if too little was looked at to take any of it over, see [`look`].
    pub(crate) stamp: Option<Stamp>,
    pub(crate) scope: Scope,
    /// Taking it over has begun.
    pub(crate) begun: bool,
    pub(crate) findings: Vec<Finding>,
    pub(crate) new: Vec<Observation>,
    pub(crate) volumes: Vec<PathBuf>,
    /// What the whole folder contains, if it was read, until that was taken over.
    pub(crate) read: Option<(Progress, ScanEnd)>,
    pub(crate) is_all_read: bool,
    /// How many folders are read by now, if that is known.
    pub(crate) folders: Option<usize>,
    /// Those that were looked at, see [`crate::workspace::Workspace::trust`].
    pub(crate) judged: Vec<(PathBuf, FolderNumber)>,
    pub(crate) looked_at: HashSet<AssetId>,
    /// What it answers, in case it comes too late.
    pub pass: Pass,
    /// Known files that something was reported about, although it is not known what: they
    /// look as before, or they are gone.
    pub named: Vec<AssetId>,
    /// New files to look at again later.
    pub unfinished: Vec<Entry>,
    /// How many files were looked at one by one or in their folders.
    pub looks: usize,
}

impl Seen {
    /// Whether some of it was taken over.
    pub fn has_begun(&self) -> bool {
        self.begun
    }

    /// Whether everything was taken over.
    pub fn is_done(&self) -> bool {
        self.begun && self.findings.is_empty() && self.new.is_empty()
    }

    /// How often a new file was left for later.
    pub(crate) fn holds(&self, path: &Path) -> u8 {
        let entries = &self.pass.entries;
        let found = entries.binary_search_by(|entry| entry.path.as_path().cmp(path));
        found.map_or(0, |index| entries[index].holds)
    }

    /// Leaves a file for later, once more than this often.
    pub(crate) fn hold(&mut self, path: &Path, holds: u8) {
        self.unfinished.push(Entry {
            path: path.into(),
            holds: holds + 1,
            since: self.pass.since.unwrap_or_else(Instant::now),
        });
    }
}

/// Lets a watcher report on all known files outside of the folder that is read, and
/// returns the folders that they are in, with their numbers.
pub(crate) fn watch_known(
    watcher: &dyn Watcher,
    root: Option<&Path>,
    known: &[Known],
) -> Vec<(PathBuf, FolderNumber)> {
    let mut folders: BTreeMap<&Path, Vec<&OsStr>> = BTreeMap::new();
    for known in known {
        let path = known.locator.as_path();
        if root.is_none_or(|root| !path.starts_with(root))
            && let Some((folder, name)) = path.parent().zip(path.file_name())
        {
            folders.entry(folder).or_default().push(name);
        }
    }
    let watch = |(folder, names): (&Path, Vec<_>)| {
        let number = watcher.watch_files(folder, &names)?;
        Some((folder.into(), number))
    };
    folders.into_iter().filter_map(watch).collect()
}

/// Tells the folders that were judged from those that may be on another disk.
struct Places<'a> {
    watcher: Option<&'a dyn Watcher>,
    root: Option<&'a Path>,
    judged: &'a HashSet<FolderNumber>,
    /// What was found out before the last files were read.
    before: HashMap<PathBuf, Option<bool>>,
    /// What was found out since.
    known: RefCell<HashMap<PathBuf, Option<bool>>>,
}

impl Places<'_> {
    /// Whether the files in a folder are on a disk that was there all the time since they
    /// were judged. None if nobody can tell.
    fn is_judged(&self, folder: &Path) -> Option<bool> {
        if let Some(&known) = self.known.borrow().get(folder) {
            return known;
        }
        // A disk can go again right after its files were read, or another one can have come.
        let is_judged = match self.before.get(folder) {
            Some(Some(false)) => Some(false),
            Some(None) => self.find_out(folder).filter(|is_judged| !is_judged),
            Some(Some(true)) | None => self.find_out(folder),
        };
        self.known.borrow_mut().insert(folder.into(), is_judged);
        is_judged
    }

    /// Another disk can have come since the last answers, which are not enough then.
    fn ask_again(&mut self) {
        self.before.extend(self.known.take());
    }

    fn find_out(&self, folder: &Path) -> Option<bool> {
        let watcher = self.watcher?;
        let number = watcher.number(folder);
        let is_known = |number: Option<_>| number.is_some_and(|it| self.judged.contains(&it));
        if is_known(number) {
            return Some(true);
        }
        let otherwise = number.map(|_| false);
        // Nothing tells what is around one that is elsewhere.
        let Some(root) = self.root.filter(|root| folder.starts_with(root)) else {
            return otherwise;
        };
        // One that was made since, or is gone, is on the disk of the one around it, unless
        // another disk is mounted there or a link leads to one. What takes the place of the
        // root itself can be anything, for example the photos of another card.
        let mut inside = folder;
        while inside != root
            && let Some(around) = inside.parent()
            && !survey::is_other_disk(inside, around)
        {
            if is_known(watcher.number(around)) {
                return Some(true);
            }
            inside = around;
        }
        otherwise
    }

    /// Whether no other disk can have come where files are known or looked for.
    fn are_all_judged(&self, known: &[Known]) -> bool {
        let is_judged = |folder| self.is_judged(folder) == Some(true);
        let is_outside = |folder: &Path| self.root.is_none_or(|root| !folder.starts_with(root));
        let folders: HashSet<_> = known
            .iter()
            .filter_map(|known| known.locator.as_path().parent())
            .collect();
        self.watcher.is_some()
            && self.root.is_none_or(is_judged)
            // If one elsewhere is gone, no file is found there.
            && (folders.into_iter())
                .all(|folder| is_judged(folder) || is_outside(folder) && !folder.exists())
    }
}

/// How many folders lead from the root to a path below it, itself included. None if it
/// is elsewhere, or hidden as something that an operating system keeps for itself.
fn depth(root: &Path, path: &Path) -> Option<usize> {
    let rest = path.strip_prefix(root).ok()?;
    let is_shown = !rest.iter().any(is_bookkeeping);
    is_shown.then(|| rest.iter().count())
}

/// Finds out what has become of the files that a pass names. Blocks for as long as the
/// disk does. Returns `None` if `is_cancelled` says so.
///
/// If another file is in the place of a known one, on a disk that was not judged yet, the
/// few that were looked at are not enough. Nothing of that is taken over then, and
/// [`Seen::pass`] asks for everything.
pub fn look(
    question: Question,
    watcher: Option<&dyn Watcher>,
    is_cancelled: impl Fn() -> bool,
) -> Option<Seen> {
    let Question {
        stamp,
        mut pass,
        root,
        mut known,
        away,
        unconfirmed,
        is_in_doubt,
        judged,
        mut volumes,
        limits,
        room,
        calm,
    } = question;
    let root = root.as_deref();
    let hinted: HashSet<&Path> = pass.folders.iter().map(PathBuf::as_path).collect();
    // One around the root is there for the known files in it, and is not read.
    let is_shown = |path: &&&Path| root.is_some_and(|root| depth(root, path).is_some());
    let readable: HashSet<&Path> = hinted.iter().filter(is_shown).copied().collect();
    let is_read = |path: &Path| path.ancestors().skip(1).any(|it| readable.contains(it));
    // Only the outermost ones have to be read, and not what is too deep.
    let mut folders = Vec::new();
    if let Some(root) = root {
        folders = match pass.everything {
            true => vec![(root, 0)],
            false => (readable.iter())
                .filter(|path| !is_read(path))
                .filter_map(|&path| Some((path, depth(root, path)?)))
                .filter(|&(_, depth)| depth <= limits.max_depth)
                .collect(),
        };
        folders.sort_unstable();
    }
    let entries: HashSet<&Path> = pass.entries.iter().map(|it| it.path.as_path()).collect();
    let is_inside = |path: &Path| path.ancestors().skip(1).any(|it| hinted.contains(it));
    let mut places = Places {
        watcher,
        root,
        judged: &judged,
        before: HashMap::new(),
        known: RefCell::default(),
    };
    for path in known.iter().map(|known| known.locator.as_path()) {
        if (pass.everything || entries.contains(path) || is_inside(path))
            && let Some(folder) = path.parent()
        {
            places.is_judged(folder);
        }
    }
    places.ask_again();

    let mut looked_in = Vec::new();
    if let Some(watcher) = watcher.filter(|_| pass.everything) {
        if let Some(root) = root {
            watcher.watch_root(root);
        }
        looked_in = watch_known(watcher, root, &known);
    }

    let (mut observed, mut read, mut looks) = (Vec::new(), None, 0);
    for (folder, depth) in folders {
        let limits = Limits {
            max_depth: limits.max_depth - depth,
            ..limits
        };
        let mut last = None;
        let collect = |mut batch: discovery::Batch| {
            observed.append(&mut batch.observations);
            looked_in.append(&mut batch.folders);
            last = batch.end.map(|end| (batch.progress, end));
            true
        };
        discovery::traverse(
            stamp.generation,
            folder,
            limits,
            watcher,
            &is_cancelled,
            collect,
        );
        let last = last?;
        looks += last.0.files;
        if Some(folder) == root {
            read = Some(last);
        }
    }

    // Only another disk is a reason to judge what is found. While it is the same one, files
    // that differ were edited, also those whose writers have not closed them, and so
    // nothing was reported about them yet.
    let scope = match pass.everything && (is_in_doubt || !places.are_all_judged(&known)) {
        true => Scope::Whole,
        false => Scope::Part,
    };
    // A name reported by the watcher says nothing about the volume it resolves to.
    let is_same_disk = |places: &Places, path: &Path| {
        let is_judged = path.parent().and_then(|folder| places.is_judged(folder));
        is_judged.unwrap_or(watcher.is_none())
    };
    // Those that were taken for edited, whatever is in them.
    let mut edited = HashSet::new();
    if scope == Scope::Whole {
        // What was reported about a file that was the right one until now is an edit, if it
        // differs. It says nothing about the disk, however many there are, so the others
        // decide, and so do those that are as before. Nothing has to be reported if the disk
        // was there all the time, and only another one has to be judged.
        let is_judged = |path: &Path| {
            path.parent()
                .is_some_and(|it| places.is_judged(it) == Some(true))
        };
        let is_edited = |known: &Known| {
            let path = known.locator.as_path();
            (entries.contains(path) || is_inside(path) || is_judged(path))
                && !away.contains_key(&known.id)
                && !unconfirmed.contains(&known.id)
                && is_same_disk(&places, path)
                // One that is gone may have been renamed, which its revision tells.
                && survey::look(path).is_ok_and(|now| now.revision != known.revision)
        };
        for known in &mut known {
            if is_cancelled() {
                return None;
            }
            if is_edited(known) {
                edited.insert(known.locator.clone());
                (known.revision, known.content) = (None, None);
            }
        }
    }
    if !pass.everything {
        known.retain(|known| {
            let path = known.locator.as_path();
            // Something that went missing earlier may turn out to have been renamed.
            let is_missing = away.get(&known.id) == Some(&Presence::Absent(Absence::Missing));
            is_missing || entries.contains(path) || is_inside(path)
        });
        let paths: HashSet<_> = known.iter().map(|it| it.locator.as_path()).collect();
        let is_new = |path: &Path| {
            let depth = root.and_then(|root| depth(root, path));
            // Its folder is one less, and the first name is that of a file in the root.
            depth.is_some_and(|depth| (1..=limits.max_depth + 1).contains(&depth))
                && !paths.contains(path)
                && !is_read(path)
        };
        for entry in &pass.entries {
            if is_cancelled() {
                return None;
            }
            if is_new(&entry.path) {
                looks += 1;
                observed.extend(survey::look(&entry.path));
            }
        }
    }
    let is_named = |known: &&Known| entries.contains(known.locator.as_path());
    let mut named: Vec<_> = known.iter().filter(is_named).map(|it| it.id).collect();
    let revisions: HashMap<_, _> = known.iter().map(|it| (it.id, it.revision)).collect();
    looks += match pass.everything {
        true => 0,
        false => known.len(),
    };

    // Those that are not counted yet, and were seen in their folder now.
    let listed: HashSet<_> = observed
        .iter()
        .filter(|_| !away.is_empty() && read.is_some())
        .map(|observation| observation.locator.clone())
        .collect();
    let compared = survey::compare(known, observed, &mut volumes, &is_cancelled, scope);
    let (mut findings, mut new) = compared?;
    // Files that no folder has listed were read just now.
    places.ask_again();
    let mut stamp = Some(stamp);
    let changed = |finding: &Finding| match finding {
        Finding::Present(id, now) if revisions.get(id) != Some(&now.revision) => Some(now.clone()),
        Finding::Renamed(_, _, now) => Some(now.clone()),
        _ => None,
    };
    let is_unjudged = |places: &Places, finding: &Finding| {
        let path = match finding {
            Finding::Renamed(_, before, _) => before.as_path(),
            Finding::Present(_, now) => now.locator.as_path(),
            _ => return false,
        };
        changed(finding).is_some() && !is_same_disk(places, path)
    };
    // Whether another disk can be what was seen, although nobody has judged it.
    let is_strange = |places: &Places, findings: &[Finding]| match scope {
        Scope::Part => findings.iter().any(|it| is_unjudged(places, it)),
        // The others were judged by what is in them.
        Scope::Whole => (edited.iter()).any(|it| !is_same_disk(places, it.as_path())),
    };
    // Several are gone from a disk that nobody has judged, and others are there.
    let is_gone = |finding: &&Finding| matches!(finding, Finding::Absent(_, path, _) if !is_same_disk(&places, path.as_path()));
    let mut is_void = is_strange(&places, &findings)
        || scope == Scope::Part
            && !new.is_empty()
            && !pass.everything
            && findings.iter().filter(is_gone).nth(1).is_some();
    if !is_void {
        // One that came and went meanwhile has left nothing but this, so it says nothing
        // about its disk. That it went is reported. Without a revision it replaces nothing.
        let mut was_cancelled = false;
        let is_gone = |finding: &mut Finding| {
            let volume = |it: &Observation| it.file_key.map(|key| key.volume);
            let Some(now) = changed(finding).filter(|now| now.revision.is_some()) else {
                return false;
            };
            was_cancelled |= is_cancelled();
            if was_cancelled {
                return false;
            }
            let path = now.locator.as_path();
            if survey::look(path).is_ok_and(|it| it.file_key == now.file_key) {
                return false;
            }
            // If its disk went with it, that can be there again for the next file.
            is_void |= survey::volume_around(path) != volume(&now);
            true
        };
        let gone: Vec<_> = findings.extract_if(.., is_gone).collect();
        if was_cancelled {
            return None;
        }
        if !gone.is_empty() {
            looked_in.clear();
        }
        if let Some((progress, _)) = &mut read {
            // It was seen in its folder, but stays as absent as it was.
            let is_counted = |finding: &&Finding| {
                let now = changed(finding);
                finding.asset().is_some_and(|id| away.contains_key(&id))
                    && now.is_some_and(|now| listed.contains(&now.locator))
            };
            progress.files -= gone.iter().filter(is_counted).count();
        }
        // Preserve the saved locator and revision, but stop presenting a file whose
        // identity changed during the pass. A subsequent look can resolve it.
        findings.extend(gone.into_iter().filter_map(|finding| match finding {
            Finding::Present(id, now) => Some(Finding::Absent(id, now.locator, Absence::Unknown)),
            Finding::Renamed(id, old, _) => Some(Finding::Absent(id, old, Absence::Unknown)),
            _ => None,
        }));
        places.ask_again();
        is_void |= is_strange(&places, &findings);
    }
    if is_void {
        (stamp, findings, new) = (None, Vec::new(), Vec::new());
    }
    if scope == Scope::Part {
        findings.retain(|finding| match finding {
            Finding::Present(id, now) => {
                away.contains_key(id) || revisions.get(id) != Some(&now.revision)
            }
            Finding::Absent(id, _, absence) => away.get(id) != Some(&Presence::Absent(*absence)),
            _ => true,
        });
        // These are reported as changed when they are taken over.
        let is_there = |finding: &&Finding| !matches!(finding, Finding::Absent(..));
        let changed = findings.iter().filter(is_there).filter_map(Finding::asset);
        let changed: HashSet<_> = changed.collect();
        named.retain(|asset| !changed.contains(asset));
    }
    pass.everything |= stamp.is_none();
    let mut seen = Seen {
        stamp,
        scope,
        begun: false,
        findings,
        new: Vec::new(),
        volumes,
        read,
        is_all_read: false,
        folders: watcher.and_then(Watcher::folders),
        judged: looked_in,
        looked_at: revisions.into_keys().collect(),
        pass,
        named,
        unfinished: Vec::new(),
        looks,
    };
    for new in new {
        let path = new.locator.as_path();
        if is_cancelled() {
            return None;
        }
        let holds = seen.holds(path);
        if holds < MOST_HOLDS && !survey::is_calm(path, calm) {
            seen.hold(path, holds);
        } else {
            seen.new.push(new);
        }
    }
    if let Some((progress, _)) = &mut seen.read {
        // They are counted when they are shown.
        progress.files -= seen.unfinished.len();
    }
    seen.new.truncate(room);
    // From the end, which is where they are taken from.
    seen.findings.reverse();
    seen.new.reverse();
    Some(seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn ms(count: u64) -> Duration {
        Duration::from_millis(count)
    }

    fn paths(pass: &Pass) -> Vec<&str> {
        let paths = pass.entries.iter().map(|entry| entry.path.as_path());
        let folders = pass.folders.iter().map(PathBuf::as_path);
        paths
            .chain(folders)
            .map(|path| path.to_str().unwrap())
            .collect()
    }

    /// Asks as often as the app does, until something is due.
    fn wait(hints: &mut Hints, now: &mut Instant) -> Pass {
        for _ in 0..200 {
            if let Some(pass) = hints.take(*now) {
                return pass;
            }
            *now += ms(250);
        }
        panic!("nothing is ever due");
    }

    #[test]
    fn a_name_waits_until_it_is_quiet() {
        let (mut hints, start) = (Hints::default(), Instant::now());
        for at in [0, 200, 400] {
            hints.file("/a".into(), start + ms(at));
        }
        hints.file("/b".into(), start);
        assert_eq!(paths(&hints.take(start + ms(500)).unwrap()), ["/b"]);
        assert_eq!(hints.take(start + ms(899)), None);
        let pass = hints.take(start + ms(900)).unwrap();
        assert_eq!((paths(&pass), pass.since), (vec!["/a"], Some(start)));
        assert_eq!(hints.take(start + HOUR), None);
    }

    /// The first of many changes must not wait for the last one.
    #[test]
    fn a_name_that_is_never_quiet_is_looked_at_less_and_less() {
        let (mut hints, start) = (Hints::default(), Instant::now());
        let mut looks = Vec::new();
        for at in (0..3_600_000).step_by(100) {
            hints.file("/a".into(), start + ms(at));
            if hints.take(start + ms(at)).is_some() {
                looks.push(at);
            }
        }
        assert_eq!(looks[..6], [2_000, 4_100, 6_200, 10_200, 18_200, 34_200]);
        assert!(looks.len() < 260, "{}", looks.len());
        // After a while without changes, the next one is noticed as fast as any other.
        assert!(hints.take(start + HOUR + ms(16_000)).is_some());
        let later = start + HOUR + ms(60_000);
        hints.file("/a".into(), later);
        assert!(hints.take(later + ms(500)).is_some());
    }

    #[test]
    fn a_name_that_was_looked_at_too_early_waits_longer_each_time() {
        let (mut hints, start) = (Hints::default(), Instant::now());
        hints.file("/a".into(), start);
        let (mut now, mut looks) = (start, Vec::new());
        loop {
            let mut pass = wait(&mut hints, &mut now);
            looks.push((now - start).as_millis());
            assert_eq!(pass.since, Some(start), "it is still the same change");
            if pass.entries[0].holds == MOST_HOLDS {
                break;
            }
            pass.entries[0].holds += 1;
            hints.again(pass.entries, now);
        }
        assert_eq!(looks, [500, 1_500, 3_500, 7_500, 15_500, 31_500]);
    }

    /// The last one is that its writer has closed it.
    #[test]
    fn a_report_ends_the_wait_of_a_name_that_was_looked_at_too_early() {
        let (mut hints, start) = (Hints::default(), Instant::now());
        let entry = Entry {
            path: "/a".into(),
            holds: 5,
            since: start,
        };
        hints.again(vec![entry], start);
        hints.file("/a".into(), start + ms(5_000));
        let mut now = start;
        let pass = wait(&mut hints, &mut now);
        assert_eq!((now, pass.entries[0].holds), (start + ms(5_500), 5));
        assert_eq!(hints.take(start + HOUR), None, "once is enough");
    }

    #[test]
    fn too_many_names_become_their_folder_and_then_everything() {
        let (mut hints, now) = (Hints::default(), Instant::now());
        for index in 0..MOST_FILES + 10 {
            hints.file(format!("/a/{index}").into(), now);
        }
        // This one is known already.
        hints.file("/a/0".into(), now);
        let pass = hints.take(now + QUIET).unwrap();
        assert_eq!((pass.entries.len(), pass.everything), (MOST_FILES, false));
        assert_eq!(pass.folders, [Path::new("/a")]);
        assert!(hints.files.given.len() <= MOST_FILES);

        for index in 0..MOST_FOLDERS + 1 {
            hints.folder(format!("/{index}").into(), now);
        }
        let pass = hints.take(now + QUIET).unwrap();
        assert_eq!((pass.folders.len(), pass.everything), (MOST_FOLDERS, true));
        assert_eq!(hints.take(now + HOUR), None);
    }

    /// How often a file was left for later is known all the same.
    #[test]
    fn everything_swallows_the_rest() {
        let (mut hints, now) = (Hints::default(), Instant::now());
        hints.everything(now);
        let entry = Entry {
            path: "/a".into(),
            holds: 3,
            since: now,
        };
        hints.again(vec![entry.clone()], now);
        hints.folder("/b".into(), now + ms(400));
        let pass = hints.take(now + QUIET).unwrap();
        assert!(pass.everything);
        assert_eq!(paths(&pass), ["/a", "/b"]);
        assert_eq!(pass.entries, [entry]);
        assert_eq!(hints.take(now + HOUR), None);
    }

    #[test]
    fn a_pass_makes_room_for_others() {
        let (mut hints, now) = (Hints::default(), Instant::now());
        hints.rest(ms(750), now);
        hints.file("/a".into(), now);
        hints.everything(now);
        assert_eq!(hints.take(now + ms(2_999)), None);
        assert!(hints.take(now + ms(3_000)).is_some());
    }

    /// A disk that is slow once must not hide changes for minutes.
    #[test]
    fn a_pass_that_took_minutes_is_no_reason_to_rest_for_longer_than_any_name() {
        let (mut hints, now) = (Hints::default(), Instant::now());
        hints.rest(Duration::from_secs(300), now);
        hints.file("/a".into(), now);
        assert_eq!(hints.take(now + LONGEST_PAUSE - ms(1)), None);
        assert!(hints.take(now + LONGEST_PAUSE).is_some());
    }

    #[test]
    fn a_pass_that_came_to_nothing_is_due_again_at_once() {
        let (mut hints, now) = (Hints::default(), Instant::now());
        hints.file("/a".into(), now);
        hints.folder("/b".into(), now);
        hints.everything(now);
        let pass = hints.take(now + QUIET).unwrap();
        hints.put_back(pass.clone(), now + ms(600));
        assert_eq!(hints.take(now + ms(600)), Some(pass));
    }

    #[test]
    fn what_no_folder_shows_is_not_looked_at() {
        let (mut hints, now) = (Hints::default(), Instant::now());
        for name in ["a.vmanager", ".vmanager-0-0.tmp", "._a.jpg", ".DS_Store"] {
            hints.file(Path::new("/a").join(name), now);
        }
        assert_eq!(hints.take(now + HOUR), None);
    }
}

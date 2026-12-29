//! Notices what happens to the files of a workspace while it is open.
//!
//! What a system reports about its folders is only a hint: it can come late, more than
//! once, for a file that is still being written, or not at all. So nothing that was
//! reported is believed. [`Hints`] collects the names and gives them out once they are
//! quiet, and each is then looked at, in the same way as by a survey.

use std::{
    collections::HashMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::discovery::{is_bookkeeping, is_ours};

/// Reports changes of folders. Its calls never wait for a change.
pub trait Watcher: Send + Sync {
    /// Reports from now on what happens in a folder, but not in those inside it. Called
    /// right before the folder is read, so that nothing can happen unnoticed between.
    fn watch(&self, folder: &Path);
    /// Reports when the folder that is read as a whole comes, goes or is replaced.
    fn watch_root(&self, root: &Path);
    /// Reports what happens to these files of a folder, and nothing else there.
    fn watch_files(&self, folder: &Path, names: &[&OsStr]);
    /// Hands over what was reported since the last call.
    fn collect(&self, hints: &mut Hints, now: Instant);
    fn coverage(&self) -> Coverage;
    /// How many folders are watched as a whole, if none had to be left out.
    fn folders(&self) -> Option<usize>;
}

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

    /// Gives out nothing until then, because the last pass was a long one.
    pub fn rest(&mut self, until: Instant) {
        self.rest = Some(until);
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
        hints.rest(now + ms(3_000));
        hints.file("/a".into(), now);
        hints.everything(now);
        assert_eq!(hints.take(now + ms(2_999)), None);
        assert!(hints.take(now + ms(3_000)).is_some());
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

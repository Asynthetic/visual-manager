//! Copies of unsaved work, for the time after a crash.
//!
//! They live in a folder of the app and never touch the file that the user has
//! saved. Each running app keeps one lock file open, and the names of its copies
//! begin with the name of that lock. A copy whose lock is free belongs to an app
//! that ended without saving or discarding it.
//!
//! Such an app may have saved the work all the same: the save was still running, or
//! nobody knew whether it would outlast a power failure. [`unsaved`] finds out.

use std::{
    fs::{self, File, OpenOptions},
    io, iter,
    path::{Path, PathBuf},
    sync::mpsc::channel,
    thread,
    time::{Duration, Instant, SystemTime},
};

use serde_json::{Value, json};

use crate::{
    document::{self, Document, DocumentId, EXTENSION},
    identity::Revision,
    store::{self, Contents, LoadError, Replace, SaveError},
};

/// Copies of earlier sessions with unsaved work that are kept, newest first.
const MOST_ABANDONED: usize = 10;
const OLDEST: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const LOCK: &str = "lock";
/// Stays in the folder. Sessions have other names.
const TURN: &str = "turn.lock";
/// Field of a copy that says where it came from. In a workspace, a field of this name
/// is one like any other.
const FIELD: &str = "recovery";
/// What the workspace itself has in a field of that name, within the one above.
const KEPT: &str = "kept";

/// The file that a workspace was opened from or saved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub path: PathBuf,
    /// The version that the unsaved work is based on.
    pub revision: Option<Revision>,
}

/// The recovery folder as used by one running app.
#[derive(Debug)]
pub struct Recovery {
    folder: PathBuf,
    /// Locked for as long as the app runs.
    _lock: File,
    session: String,
    /// The copy that this session has written.
    current: Option<PathBuf>,
    /// Copies that it has left, with the version of a file that has the same work.
    left: Vec<(PathBuf, Origin)>,
}

/// A copy that an earlier session left behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Abandoned {
    pub path: PathBuf,
    pub written: SystemTime,
}

impl Recovery {
    /// Prepares the folder and removes copies that are old.
    pub fn open(folder: PathBuf) -> io::Result<Self> {
        create_private(&folder)?;
        let _turn = take_turn(&folder)?;
        let session = DocumentId::random().to_string();
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(folder.join(&session).with_extension(LOCK))?;
        lock.try_lock().map_err(io::Error::from)?;
        let recovery = Self {
            folder,
            _lock: lock,
            session,
            current: None,
            left: Vec::new(),
        };
        let now = SystemTime::now();
        for copy in recovery.ended() {
            let age = now.duration_since(copy.written).unwrap_or_default();
            if age > OLDEST {
                let _ = fs::remove_file(copy.path);
            }
        }
        recovery.remove_unused_locks();
        Ok(recovery)
    }

    /// Replaces the copy of this session.
    pub fn write(
        &mut self,
        mut document: Document,
        origin: Option<&Origin>,
    ) -> Result<(), SaveError> {
        let origin = origin.and_then(|origin| {
            let revision = origin
                .revision
                .map(|revision| json!([revision.file, revision.size, revision.modified_ns]));
            Some(json!({
                "path": document::path_to_json(&origin.path)?,
                "revision": revision,
            }))
        });
        let origin = match (document.extra.remove(FIELD), origin) {
            (None, origin) => origin.unwrap_or(Value::Null),
            (Some(kept), origin) => {
                let mut origin = origin.unwrap_or(json!({"path": null, "revision": null}));
                origin[KEPT] = kept;
                origin
            }
        };
        document.extra.insert(FIELD.into(), origin);
        // Never the name of one that this session has left, whatever is in it.
        let path = self.current.clone().unwrap_or_else(|| {
            let name = format!("{}-{}.{EXTENSION}", self.session, DocumentId::random());
            self.folder.join(name)
        });
        // The path of the media stays absolute, since this is not beside it.
        store::save(&document, &path, Replace::Any)?;
        self.current = Some(path);
        Ok(())
    }

    /// Removes the copy of this session, because its contents have been saved
    /// or are not wanted.
    pub fn discard(&mut self) {
        if let Some(path) = self.current.take() {
            let _ = fs::remove_file(path);
        }
    }

    /// Leaves the copy of this session to the next one, whatever this one does. Only if
    /// its work was saved as a version of a file, that can [supersede](Self::supersede)
    /// it.
    pub fn leave(&mut self, saved_as: Option<Origin>) {
        // Nobody could recognize a version that is not known.
        let saved_as = saved_as.filter(|origin| origin.revision.is_some());
        self.left.extend(self.current.take().zip(saved_as));
    }

    /// Removes the copies that were left with the work of this version of a file,
    /// because work that was based on it is safe now.
    pub fn supersede(&mut self, base: &Origin) {
        for (copy, _) in self.left.extract_if(.., |(_, saved_as)| saved_as == base) {
            let _ = fs::remove_file(copy);
        }
    }

    /// Copies of sessions that have ended, newest first.
    pub fn abandoned(&self) -> Vec<Abandoned> {
        match take_turn(&self.folder) {
            Ok(_turn) => self.ended(),
            Err(_) => Vec::new(),
        }
    }

    /// Only for whoever has the [turn](take_turn).
    fn ended(&self) -> Vec<Abandoned> {
        let Ok(entries) = fs::read_dir(&self.folder) else {
            return Vec::new();
        };
        let mut found: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let session = session_of(&path)?;
                let metadata = entry.metadata().ok().filter(fs::Metadata::is_file)?;
                self.has_ended(session).then_some(Abandoned {
                    path,
                    written: metadata.modified().ok()?,
                })
            })
            .collect();
        found.sort_unstable_by(|a, b| (b.written, &b.path).cmp(&(a.written, &a.path)));
        found
    }

    fn has_ended(&self, session: &str) -> bool {
        if session == self.session {
            return false;
        }
        match store::open_to_lock(&self.folder.join(session).with_extension(LOCK)) {
            Ok(lock) => lock.try_lock().is_ok(),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    }

    fn remove_unused_locks(&self) {
        let in_use: Vec<_> = self.ended().into_iter().map(|copy| copy.path).collect();
        let entries = fs::read_dir(&self.folder).into_iter().flatten().flatten();
        for path in entries.map(|entry| entry.path()) {
            let session = path.file_stem().and_then(|stem| stem.to_str());
            if path.extension().is_some_and(|extension| extension == LOCK)
                && let Some(session) = session.filter(|session| is_id(session))
                && !in_use.iter().any(|copy| session_of(copy) == Some(session))
                && self.has_ended(session)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Waits until no other app creates or examines the locks of sessions, and keeps
/// others from it for as long as the result exists. Without this, a lock could be
/// taken for a free one, and removed, just before its session locks it.
fn take_turn(folder: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    let turn = options.create(true).append(true).open(folder.join(TURN))?;
    turn.lock()?;
    Ok(turn)
}

/// Those of the copies, newest first, whose work is not in its file, and forgets the
/// others. Of more than ten that have such work, the oldest are forgotten too. A
/// copy that could not be compared within this time is kept. Blocks for that long at
/// most, even if a disk does not answer.
pub fn unsaved(copies: Vec<Abandoned>, patience: Duration) -> Vec<Abandoned> {
    sift(copies, patience, is_saved)
}

fn sift(
    copies: Vec<Abandoned>,
    patience: Duration,
    is_saved: impl Fn(&Abandoned) -> bool + Send + 'static,
) -> Vec<Abandoned> {
    let deadline = Instant::now() + patience;
    let (sender, answers) = channel();
    let compared = copies.clone();
    let compare = move || {
        for copy in compared {
            // Nobody listens any more once the time is over.
            if sender.send(is_saved(&copy)).is_err() {
                break;
            }
        }
    };
    let thread = thread::Builder::new().name("vm-compare".into());
    if thread.spawn(compare).is_err() {
        return copies;
    }
    let in_time = || {
        let left = deadline.saturating_duration_since(Instant::now());
        answers.recv_timeout(left).ok()
    };
    keep_needed(copies, iter::from_fn(in_time))
}

/// The answers say of one copy after the other whether it is saved, until the time is
/// over.
fn keep_needed(mut copies: Vec<Abandoned>, answers: impl Iterator<Item = bool>) -> Vec<Abandoned> {
    // Nothing after the first one that is missing: it may still come, and would then be
    // taken for the answer about the next copy.
    let mut answers = answers.fuse();
    let mut unsaved = 0;
    copies.retain(|copy| match answers.next() {
        Some(false) if unsaved < MOST_ABANDONED => {
            unsaved += 1;
            true
        }
        Some(_) => {
            forget(copy);
            false
        }
        None => true,
    });
    copies
}

/// Whether the file that a copy belongs to has its work, and will keep it.
fn is_saved(copy: &Abandoned) -> bool {
    // Without asking where the media is now, which may be on a disk that is gone.
    let parse = |contents: &Contents| Ok(document::parse(&contents.bytes)?.resolve(None));
    let compare = || {
        let (work, origin) = read_with(copy, parse).ok()?;
        let file = store::read(&origin?.path).ok()?;
        Some(parse(&file).ok()?.has_work_of(&work) && store::settle(&file.path).is_ok())
    };
    compare().unwrap_or(false)
}

/// Reads a copy and where its workspace had been saved, if anywhere.
pub fn read(copy: &Abandoned) -> Result<(Document, Option<Origin>), LoadError> {
    read_with(copy, store::open)
}

fn read_with(
    copy: &Abandoned,
    open: impl Fn(&Contents) -> Result<Document, LoadError>,
) -> Result<(Document, Option<Origin>), LoadError> {
    let mut document = open(&store::read(&copy.path)?)?;
    let origin = document.extra.remove(FIELD).and_then(|mut origin| {
        let fields = origin.as_object_mut();
        if let Some(kept) = fields.and_then(|fields| fields.remove(KEPT)) {
            document.extra.insert(FIELD.into(), kept);
        }
        let revision = origin["revision"].as_array().and_then(|values| {
            let [file, size, modified_ns] = values.as_slice() else {
                return None;
            };
            Some(Revision {
                file: file.as_u64(),
                size: size.as_u64()?,
                modified_ns: modified_ns.as_i64()?,
            })
        });
        Some(Origin {
            path: document::path_from_json(&origin["path"])?,
            revision,
        })
    });
    Ok((document, origin))
}

/// Removes a copy that the user has recovered and saved, or does not want.
pub fn forget(copy: &Abandoned) {
    let _ = fs::remove_file(&copy.path);
}

/// The session in the name of a copy. Other files are left alone.
fn session_of(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let (session, copy) = name
        .strip_suffix(EXTENSION)?
        .strip_suffix('.')?
        .split_once('-')?;
    (is_id(session) && is_id(copy)).then_some(session)
}

fn is_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Paths of private files are nobody else's business.
fn create_private(folder: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::UsesLocks;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PATIENCE: Duration = Duration::from_secs(20);

    struct Folder(PathBuf, #[allow(dead_code)] UsesLocks);

    impl Folder {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "vm-recovery-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            Self(path, UsesLocks::new())
        }

        fn open(&self) -> Recovery {
            Recovery::open(self.0.clone()).unwrap()
        }

        /// Leaves a copy as if its app had crashed that long ago.
        fn abandon(&self, document: Document, origin: Option<&Origin>, age: Duration) {
            let mut session = self.open();
            session.write(document, origin).unwrap();
            let path = session.current.as_ref().unwrap();
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        }

        /// Without the file that is always there.
        fn count(&self) -> usize {
            let entries = fs::read_dir(&self.0).unwrap().flatten();
            let ours = |name: &str| name != TURN && !name.starts_with("._"); // From macOS on exFAT.
            entries
                .filter(|entry| ours(&entry.file_name().to_string_lossy()))
                .count()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn work_is_offered_only_after_its_session_has_ended() {
        let folder = Folder::new();
        let mut first = folder.open();
        let document = Document::new();
        let origin = Origin {
            path: "/somewhere/a.vmanager".into(),
            revision: Some(Revision {
                file: Some(1),
                size: 2,
                modified_ns: -3,
            }),
        };
        first.write(document.clone(), Some(&origin)).unwrap();
        first.write(document.clone(), Some(&origin)).unwrap();
        assert_eq!(first.abandoned(), [], "its own");
        let second = folder.open();
        assert_eq!(second.abandoned(), [], "still running");

        drop(first); // As if it had crashed: nothing is discarded.
        let found = second.abandoned();
        assert_eq!(found.len(), 1);
        assert_eq!(read(&found[0]).unwrap(), (document, Some(origin)));
        forget(&found[0]);
        assert_eq!(second.abandoned(), []);
        drop(second);
        let third = folder.open();
        assert_eq!(folder.count(), 1, "only the lock of the third session");
        drop(third);
    }

    #[test]
    fn a_session_keeps_one_copy_and_can_discard_it() {
        let folder = Folder::new();
        let mut recovery = folder.open();
        for _ in 0..3 {
            recovery.write(Document::new(), None).unwrap();
            assert_eq!(folder.count(), 2);
        }
        recovery.discard();
        recovery.discard();
        assert_eq!(folder.count(), 1);
    }

    #[test]
    fn old_and_surplus_copies_are_removed_and_other_files_are_not() {
        let folder = Folder::new();
        let mut newest = Vec::new();
        for index in 0..MOST_ABANDONED + 3 {
            let document = Document::new();
            newest.push(document.id);
            // Two seconds apart, with the first one far too old.
            let age = match index {
                0 => OLDEST + Duration::from_secs(60),
                _ => Duration::from_secs(1000 - 2 * index as u64),
            };
            folder.abandon(document, None, age);
        }
        for name in ["notes.txt", "x-y.vmanager", "short.lock"] {
            fs::write(folder.0.join(name), "").unwrap();
        }
        let copies = folder.open().abandoned();
        assert_eq!(copies.len(), MOST_ABANDONED + 2, "none that is recent");
        let left = unsaved(copies, PATIENCE);
        let recovery = folder.open();
        assert_eq!(recovery.abandoned(), left);
        let left: Vec<_> = left.iter().map(|copy| read(copy).unwrap().0.id).collect();
        newest.reverse();
        assert_eq!(left, newest[..MOST_ABANDONED]);
        // Ten copies, their locks, the session's own lock and the other files.
        assert_eq!(folder.count(), 2 * MOST_ABANDONED + 1 + 3);
    }

    fn origin() -> Origin {
        Origin {
            path: "/somewhere/a.vmanager".into(),
            revision: Some(Revision {
                file: None,
                size: 2,
                modified_ns: 3,
            }),
        }
    }

    /// Another program may have a field of that name in the workspace.
    #[test]
    fn a_field_called_recovery_survives_a_copy() {
        for value in [json!({"path": "/x", "kept": 1}), Value::Null, json!(5)] {
            for origin in [None, Some(origin())] {
                let folder = Folder::new();
                let mut document = Document::new();
                document.extra.insert(FIELD.into(), value.clone());
                document.extra.insert("other".into(), json!([1]));
                let mut session = folder.open();
                session.write(document.clone(), origin.as_ref()).unwrap();
                drop(session);
                let copies = folder.open().abandoned();
                assert_eq!(read(&copies[0]).unwrap(), (document, origin), "{value}");
            }
        }
    }

    /// They have no other fields than these, which older versions look for in a new
    /// copy as well.
    #[test]
    fn copies_of_older_versions_are_read() {
        let folder = Folder::new();
        for (field, expected) in [
            (Value::Null, None),
            (
                json!({"path": "/somewhere/a.vmanager", "revision": [null, 2, 3]}),
                Some(origin()),
            ),
        ] {
            let mut session = folder.open();
            session.write(Document::new(), expected.as_ref()).unwrap();
            let path = session.current.clone().unwrap();
            drop(session);
            let mut copy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(copy[FIELD], field, "written as before");
            // As it was named until now.
            let session = session_of(&path).unwrap();
            let id = copy["id"].as_str().unwrap();
            let old = folder.0.join(format!("{session}-{id}.{EXTENSION}"));
            copy["later"] = json!(1);
            fs::remove_file(&path).unwrap();
            fs::write(&old, copy.to_string()).unwrap();
            let copies = folder.open().abandoned();
            assert_eq!(copies.len(), 1);
            let (document, origin) = read(&copies[0]).unwrap();
            assert_eq!(origin, expected);
            assert_eq!(document.extra.len(), 1);
            forget(&copies[0]);
        }

        // Where older versions look, also with a field of the user in between.
        let mut document = Document::new();
        document.extra.insert(FIELD.into(), json!("mine"));
        for origin in [None, Some(origin())] {
            let mut session = folder.open();
            session.write(document.clone(), origin.as_ref()).unwrap();
            let bytes = fs::read(session.current.as_ref().unwrap()).unwrap();
            let copy: Value = serde_json::from_slice(&bytes).unwrap();
            let path = origin.as_ref().map(|_| "/somewhere/a.vmanager");
            assert_eq!(copy[FIELD]["path"], json!(path));
            assert_eq!(copy[FIELD]["revision"].is_null(), origin.is_none());
            session.discard();
        }
    }

    /// The same workspace may be opened again in the same session.
    #[test]
    fn a_copy_that_was_left_is_not_touched_again() {
        let folder = Folder::new();
        let mut session = folder.open();
        let mut document = Document::new();
        session.write(document.clone(), None).unwrap();
        session.leave(None);
        let left = document.clone();
        document.next_key = 7;
        session.write(document.clone(), None).unwrap();
        document.next_key = 8;
        session.write(document.clone(), None).unwrap();
        assert_eq!(
            folder.count(),
            3,
            "the lock, the one that was left and one more"
        );
        session.discard();
        drop(session);
        let copies = folder.open().abandoned();
        assert_eq!(copies.len(), 1);
        assert_eq!(read(&copies[0]).unwrap().0, left);
    }

    #[test]
    fn only_the_same_version_of_a_file_supersedes_a_copy() {
        let folder = Folder::new();
        let mut session = folder.open();
        let unknown = Origin {
            revision: None,
            ..origin()
        };
        let elsewhere = Origin {
            path: "/somewhere/b.vmanager".into(),
            ..origin()
        };
        for saved_as in [None, Some(unknown.clone()), Some(origin())] {
            session.write(Document::new(), None).unwrap();
            session.leave(saved_as);
        }
        // The present one is not one that was left.
        session.write(Document::new(), Some(&origin())).unwrap();
        for base in [&unknown, &elsewhere] {
            session.supersede(base);
            assert_eq!(folder.count(), 1 + 4);
        }
        session.supersede(&origin());
        assert_eq!(folder.count(), 1 + 3);
        session.discard();
        assert_eq!(folder.count(), 1 + 2);
    }

    /// A document with one file of a folder that does not exist, and where it is saved.
    fn work(folder: &Folder, name: &str) -> (Document, Origin) {
        let mut document = Document::new();
        document.root = Some(document::Root {
            path: "/no/such/media".into(),
            scan: false,
        });
        document.assets.push(document::Asset {
            key: document::Key(1),
            locator: crate::identity::Locator::new("/no/such/media/a.jpg".into()),
            revision: None,
            pixels: None,
            flagged: false,
        });
        document.next_key = 2;
        let path = folder.0.join(name);
        let origin = Origin {
            path,
            revision: None,
        };
        (document, origin)
    }

    #[test]
    fn only_work_that_is_not_in_its_file_is_unsaved() {
        type Change = fn(&mut Document, &Path);
        let cases: [(&str, bool, Change); 7] = [
            ("the same", true, |_, _| {}),
            ("seen in another way", true, |document, _| {
                document.assets[0].pixels = Some((3, 4));
                document.view = Some(document::View {
                    center: crate::geometry::Point { x: 1., y: 2. },
                    zoom: 3.,
                });
            }),
            ("edited since", false, |document, _| {
                document.assets[0].flagged = true
            }),
            ("another document", false, |document, _| {
                document.id = DocumentId::random()
            }),
            ("no file", false, |_, path| fs::remove_file(path).unwrap()),
            ("damaged", false, |_, path| {
                let bytes = fs::read(path).unwrap();
                fs::write(path, &bytes[..bytes.len() - 1]).unwrap();
            }),
            ("something else", false, |_, path| {
                fs::write(path, "a photo").unwrap()
            }),
        ];
        for (name, is_saved, change) in cases {
            let (files, folder) = (Folder::new(), Folder::new());
            fs::create_dir(&files.0).unwrap();
            let (mut document, origin) = work(&files, "a.vmanager");
            document.extra.insert(FIELD.into(), json!("mine"));
            store::save(&document, &origin.path, Replace::Nothing).unwrap();
            change(&mut document, &origin.path);
            folder.abandon(document, Some(&origin), Duration::ZERO);
            fs::write(folder.0.join("notes.txt"), "").unwrap();
            let copies = folder.open().abandoned();
            let left = unsaved(copies.clone(), PATIENCE);
            assert_eq!(left.is_empty(), is_saved, "{name}");
            assert_eq!(copies[0].path.exists(), !is_saved, "{name}");
            assert!(folder.0.join("notes.txt").exists());
        }
        // Work that has never had a file.
        let folder = Folder::new();
        folder.abandon(Document::new(), None, Duration::ZERO);
        assert_eq!(unsaved(folder.open().abandoned(), PATIENCE).len(), 1);
    }

    #[test]
    fn ten_copies_that_nobody_needs_do_not_push_out_lost_work() {
        let (files, folder) = (Folder::new(), Folder::new());
        fs::create_dir(&files.0).unwrap();
        let (lost, _) = work(&files, "lost.vmanager");
        folder.abandon(lost.clone(), None, Duration::from_secs(1000));
        for index in 0..MOST_ABANDONED as u64 + 2 {
            let (document, origin) = work(&files, &format!("{index}.vmanager"));
            store::save(&document, &origin.path, Replace::Nothing).unwrap();
            folder.abandon(document, Some(&origin), Duration::from_secs(500 - index));
        }
        let left = unsaved(folder.open().abandoned(), PATIENCE);
        assert_eq!(left.len(), 1);
        assert_eq!(read(&left[0]).unwrap().0, lost);
        assert_eq!(folder.open().abandoned(), left);
    }

    #[test]
    fn a_disk_that_does_not_answer_does_not_hide_copies() {
        let folder = Folder::new();
        for index in 0..MOST_ABANDONED as u64 + 3 {
            folder.abandon(Document::new(), None, Duration::from_secs(index));
        }
        let copies = folder.open().abandoned();
        let (answer, disk) = channel::<()>();
        let (compared, count) = channel();
        let left = sift(copies.clone(), Duration::from_millis(5), move |_| {
            compared.send(()).unwrap();
            disk.recv().is_ok()
        });
        assert_eq!(left, copies);
        assert_eq!(folder.open().abandoned(), copies, "none is removed");
        drop(answer); // The disk answers after all.
        assert_eq!(count.iter().count(), 1, "nothing else is compared then");
    }

    /// It is the answer for the copy whose time was over, and not for the next one.
    #[test]
    fn an_answer_that_comes_too_late_does_not_count_for_another_copy() {
        let folder = Folder::new();
        for index in 0..4 {
            folder.abandon(Document::new(), None, Duration::from_secs(index));
        }
        let copies = folder.open().abandoned();
        let mut answers = [Some(true), None, Some(true), Some(true)].into_iter();
        let left = keep_needed(copies.clone(), iter::from_fn(|| answers.next()?));
        assert_eq!(left, copies[1..]);
        assert_eq!(folder.open().abandoned(), left, "only the first is removed");
    }

    #[test]
    fn a_damaged_copy_is_an_error_and_not_a_crash() {
        let folder = Folder::new();
        let mut recovery = folder.open();
        recovery.write(Document::new(), None).unwrap();
        let path = recovery.current.clone().unwrap();
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        drop(recovery);
        let found = folder.open().abandoned();
        assert!(read(&found[0]).is_err());
    }
}

//! What the operating system reports about folders. Only Linux is asked so far. Elsewhere
//! changes are noticed when the window becomes active or the user asks for a look.

use std::sync::Arc;

use visual_manager_core::live::Watcher;

/// Begins to listen. None if this system cannot be asked.
#[cfg_attr(all(test, not(target_os = "linux")), allow(dead_code))]
pub fn start() -> Option<Arc<dyn Watcher>> {
    #[cfg(target_os = "linux")]
    return Some(Arc::new(linux::Inotify::new()));
    #[cfg(not(target_os = "linux"))]
    None
}

#[cfg(all(test, target_os = "linux"))]
pub use linux::tests::STARTING;

#[cfg(target_os = "linux")]
mod linux {
    //! One queue of the kernel for each workspace, without a thread. The kernel limits its
    //! length, and says so when something was left out.

    use std::{
        collections::{HashMap, HashSet},
        ffi::{CString, OsStr, OsString, c_int},
        fs::File,
        io::{self, ErrorKind, Read},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
        path::{Path, PathBuf},
        sync::{
            Mutex, MutexGuard, PoisonError, TryLockError,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::Instant,
    };

    use visual_manager_core::live::{Coverage, FolderNumber, Hints, Watcher};

    /// Folders to watch, out of those that all programs of the user share. Older systems
    /// allow 8192 in total.
    const MOST_WATCHED: usize = 8192;
    /// Room for at least 200 reports, and for some thousand with names of usual length.
    const BUFFER: usize = 64 << 10;
    /// Buffers to read at a time. What is left comes the next time.
    const MOST_READS: usize = 64;

    /// A name appears or disappears.
    const COMING: u32 = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;
    /// Without `IN_MODIFY`, which would come for each write of a program that writes for
    /// hours. It says no more than that the file is still being written.
    const ALL: u32 = COMING | libc::IN_CLOSE_WRITE | libc::IN_ATTRIB;

    pub struct Inotify {
        /// None if the system has none left.
        queue: Option<File>,
        known: Mutex<Known>,
        most: usize,
        /// See [`Known::left_out`], for the main thread, which never waits for a lock.
        left_out: AtomicUsize,
        /// Some folder is on a disk that others can write to unnoticed.
        is_shared: AtomicBool,
        /// [`is_shared`], except in tests, which cannot mount a disk.
        is_shared_disk: fn(&Path) -> bool,
    }

    #[derive(Default)]
    struct Known {
        /// By the number that the kernel has given to a folder.
        places: HashMap<c_int, Place>,
        /// Folders that could not be watched.
        left_out: HashSet<PathBuf>,
        /// The folder that is read as a whole.
        root: Option<PathBuf>,
    }

    struct Place {
        path: PathBuf,
        /// Everything in it matters.
        is_whole: bool,
        /// Files in it that matter.
        files: HashSet<OsString>,
    }

    impl Place {
        fn hint_files(&self, hints: &mut Hints, now: Instant) {
            for name in &self.files {
                hints.file(self.path.join(name), now);
            }
        }
    }

    impl Inotify {
        pub fn new() -> Self {
            Self::with_limit(MOST_WATCHED)
        }

        fn with_limit(most: usize) -> Self {
            // SAFETY: this has no pointers.
            let queue = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            // SAFETY: it was just opened, and nobody else knows it.
            let queue = (queue >= 0).then(|| unsafe { File::from_raw_fd(queue) });
            Self {
                queue,
                known: Mutex::default(),
                most,
                left_out: AtomicUsize::new(0),
                is_shared: AtomicBool::new(false),
                is_shared_disk: is_shared,
            }
        }

        fn known(&self) -> MutexGuard<'_, Known> {
            self.known.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Watches a folder for more than before.
        fn add(
            &self,
            folder: &Path,
            mask: u32,
            note: impl FnOnce(&mut Place),
        ) -> Option<FolderNumber> {
            let queue = self.queue.as_ref()?;
            let mut added = None;
            // Held until the number is noted, or a report could come for an unknown one.
            let mut known = self.known();
            match watch(queue, folder, mask | libc::IN_MASK_ADD) {
                Ok(number) => {
                    if known.places.len() >= self.most && !known.places.contains_key(&number) {
                        unwatch(queue, number);
                        known.left_out.insert(folder.into());
                    } else {
                        let place = known.places.entry(number).or_insert_with(|| Place {
                            path: PathBuf::new(),
                            is_whole: false,
                            files: HashSet::new(),
                        });
                        // It keeps its number when it moves.
                        place.path = folder.into();
                        note(place);
                        known.left_out.remove(folder);
                        added = Some(folder_number(number));
                    }
                }
                // Then there is nothing in it either.
                Err(error) if is_gone(&error) => drop(known.left_out.remove(folder)),
                Err(_) => drop(known.left_out.insert(folder.into())),
            }
            self.left_out.store(known.left_out.len(), Ordering::Relaxed);
            added
        }

        fn check_disk(&self, folder: &Path) {
            if !self.is_shared.load(Ordering::Relaxed) && (self.is_shared_disk)(folder) {
                self.is_shared.store(true, Ordering::Relaxed);
            }
        }
    }

    impl Watcher for Inotify {
        fn watch(&self, folder: &Path) -> Option<FolderNumber> {
            self.check_disk(folder);
            self.add(folder, ALL | libc::IN_DONT_FOLLOW, |it| it.is_whole = true)
        }

        fn watch_root(&self, root: &Path) {
            self.known().root = Some(root.into());
            if let Some(parent) = root.parent() {
                // Much else can happen there, for example in a home folder.
                self.add(parent, COMING, |_| {});
            }
        }

        fn watch_files(&self, folder: &Path, names: &[&OsStr]) -> Option<FolderNumber> {
            self.check_disk(folder);
            let names = names.iter().map(|&name| name.to_owned());
            // Without its parent, nothing else tells that they went away with the folder.
            let mask = ALL | libc::IN_MOVE_SELF;
            self.add(folder, mask, |it| it.files.extend(names))
        }

        /// The kernel gives a folder one number for as long as it is watched, wherever it is,
        /// and forgets it when the disk goes. It counts upwards, so one that is only asked
        /// for gets a number that no other has.
        fn number(&self, folder: &Path) -> Option<FolderNumber> {
            let queue = self.queue.as_ref()?;
            // What is shown there can be exchanged while the folder stays the same.
            if (self.is_shared_disk)(folder) {
                return None;
            }
            let known = self.known();
            // This is watched for in each of them, so nothing changes.
            let number = watch(queue, folder, libc::IN_DELETE | libc::IN_MASK_ADD).ok()?;
            if !known.places.contains_key(&number) {
                unwatch(queue, number);
            }
            Some(folder_number(number))
        }

        /// Returns at once if a folder is just being added, which can take long on a disk
        /// that does not answer. The kernel keeps the reports until the next time.
        fn collect(&self, hints: &mut Hints, now: Instant) {
            let mut known = match self.known.try_lock() {
                Ok(known) => known,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => return,
            };
            let Some(mut queue) = self.queue.as_ref() else {
                return;
            };
            let mut buffer = vec![0; BUFFER];
            for _ in 0..MOST_READS {
                match queue.read(&mut buffer) {
                    Ok(length) => known.take_in(&buffer[..length], queue, hints, now),
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break, // Nothing is left.
                }
            }
        }

        fn coverage(&self) -> Coverage {
            let left_out = self.left_out.load(Ordering::Relaxed);
            if self.queue.is_none() || self.is_shared.load(Ordering::Relaxed) {
                Coverage::Uncertain
            } else if left_out > 0 {
                Coverage::Partial(left_out)
            } else {
                Coverage::Full
            }
        }

        fn folders(&self) -> Option<usize> {
            let known = self.known();
            let is_complete = self.queue.is_some() && known.left_out.is_empty();
            is_complete.then(|| known.places.values().filter(|it| it.is_whole).count())
        }
    }

    impl Drop for Inotify {
        /// The kernel can take a while to forget many folders.
        fn drop(&mut self) {
            if let Some(queue) = self.queue.take() {
                // Without a thread, the queue is closed here.
                let _ = thread::Builder::new()
                    .name("vm-unwatch".into())
                    .spawn(move || drop(queue));
            }
        }
    }

    impl Known {
        fn take_in(&mut self, bytes: &[u8], queue: &File, hints: &mut Hints, now: Instant) {
            for report in Reports(bytes) {
                self.note(report, queue, hints, now);
            }
        }

        fn note(&mut self, report: Report, queue: &File, hints: &mut Hints, now: Instant) {
            let Report { place, mask, name } = report;
            let is = |event| mask & event != 0;
            if is(libc::IN_Q_OVERFLOW | libc::IN_UNMOUNT) {
                // Another disk can come in its place. That it is ignored from now on, which
                // is reported next, must not look like a change of the folder.
                self.places.remove(&place);
                return hints.everything(now);
            }
            if is(libc::IN_IGNORED) {
                // It was deleted, unless it was removed here.
                if let Some(place) = self.places.remove(&place)
                    && place.is_whole
                {
                    hints.folder(place.path, now);
                }
                return;
            }
            let Some(place) = self.places.get(&place) else {
                return; // From before it was removed.
            };
            if name.is_empty() {
                // About the folder itself.
                if place.is_whole {
                    hints.folder(place.path.clone(), now);
                } else {
                    place.hint_files(hints, now);
                }
                return;
            }
            let path = place.path.join(name);
            let is_folder = is(libc::IN_ISDIR);
            // A folder around the root is one with known files, or this would not be reported.
            // Everything below it is watched again only once it is read.
            if self.root.as_ref().is_some_and(|it| it.starts_with(&path)) {
                hints.everything(now);
            } else if place.is_whole && is_folder {
                hints.folder(path.clone(), now);
            } else if place.is_whole || place.files.contains(name) {
                hints.file(path.clone(), now);
            }
            if is_folder && is(libc::IN_MOVED_FROM | libc::IN_MOVED_TO) {
                self.hint_files(&path, hints, now);
            }
            if is_folder && is(libc::IN_MOVED_FROM) {
                self.forget(&path, queue);
            }
        }

        /// The known files at any depth of a folder that is not read are somewhere else, or
        /// are back.
        fn hint_files(&self, folder: &Path, hints: &mut Hints, now: Instant) {
            let places = self.places.values().filter(|it| !it.is_whole);
            for place in places.filter(|it| it.path.starts_with(folder)) {
                place.hint_files(hints, now);
            }
        }

        /// What was in this folder is somewhere else, and is watched there once it is read.
        fn forget(&mut self, folder: &Path, queue: &File) {
            // Known files are still expected where they were, and may come back there.
            let is_inside =
                |_: &c_int, place: &mut Place| place.is_whole && place.path.starts_with(folder);
            for (number, _) in self.places.extract_if(is_inside) {
                unwatch(queue, number);
            }
        }
    }

    /// What happened in a folder, to the entry with this name or to the folder itself.
    struct Report<'a> {
        place: c_int,
        mask: u32,
        name: &'a OsStr,
    }

    /// Splits what was read from the queue.
    struct Reports<'a>(&'a [u8]);

    impl<'a> Iterator for Reports<'a> {
        type Item = Report<'a>;

        fn next(&mut self) -> Option<Self::Item> {
            // The third number connects the two names of a file that was renamed.
            let (head, rest) = self.0.split_first_chunk::<16>()?;
            let number = |at: usize| [head[at], head[at + 1], head[at + 2], head[at + 3]];
            let length = u32::from_ne_bytes(number(12)) as usize;
            let (name, rest) = rest.split_at_checked(length)?;
            self.0 = rest;
            // Filled up with zeros.
            let end = name.iter().position(|&byte| byte == 0);
            Some(Report {
                place: c_int::from_ne_bytes(number(0)),
                mask: u32::from_ne_bytes(number(4)),
                name: OsStr::from_bytes(&name[..end.unwrap_or(length)]),
            })
        }
    }

    fn watch(queue: &File, folder: &Path, mask: u32) -> io::Result<c_int> {
        let path = CString::new(folder.as_os_str().as_bytes())?;
        let mask = mask | libc::IN_ONLYDIR | libc::IN_EXCL_UNLINK;
        // SAFETY: the path ends with a zero byte, and the queue is open.
        match unsafe { libc::inotify_add_watch(queue.as_raw_fd(), path.as_ptr(), mask) } {
            ..0 => Err(io::Error::last_os_error()),
            number => Ok(number),
        }
    }

    fn folder_number(number: c_int) -> FolderNumber {
        FolderNumber(number.unsigned_abs().into())
    }

    fn unwatch(queue: &File, number: c_int) {
        // SAFETY: this has no pointers. It fails if the kernel has removed it already.
        unsafe { libc::inotify_rm_watch(queue.as_raw_fd(), number) };
    }

    fn is_gone(error: &io::Error) -> bool {
        let kinds = [ErrorKind::NotFound, ErrorKind::NotADirectory];
        kinds.contains(&error.kind()) || error.raw_os_error() == Some(libc::ELOOP)
    }

    /// Whether a folder is on a disk that others can change without this kernel, such as
    /// another computer or the host of a virtual machine.
    fn is_shared(folder: &Path) -> bool {
        let Ok(path) = CString::new(folder.as_os_str().as_bytes()) else {
            return false;
        };
        let mut found = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the path ends with a zero byte, and the result is read only after the
        // call has filled it.
        let found = unsafe {
            if libc::statfs(path.as_ptr(), found.as_mut_ptr()) != 0 {
                return false;
            }
            found.assume_init()
        };
        is_shared_kind(found.f_type as u32)
    }

    /// See `statfs(2)`. What a program provides through FUSE can come from anywhere.
    fn is_shared_kind(kind: u32) -> bool {
        const NFS: u32 = 0x6969;
        const SMB: [u32; 3] = [0x517b, 0xff53_4d42, 0xfe53_4d42];
        const AFS: [u32; 2] = [0x5346_414f, 0x6b41_4653];
        const CODA: u32 = 0x7375_7245;
        const CEPH: u32 = 0x00c3_6400;
        const PLAN_9: u32 = 0x0102_1997;
        const FUSE: u32 = 0x6573_5546;
        const VIRTUALBOX: u32 = 0x786f_4256;
        const GFS_AND_OCFS: [u32; 2] = [0x0116_1970, 0x7461_636f];
        [NFS, CODA, CEPH, PLAN_9, FUSE, VIRTUALBOX].contains(&kind)
            || SMB.contains(&kind)
            || AFS.contains(&kind)
            || GFS_AND_OCFS.contains(&kind)
    }

    #[cfg(test)]
    pub mod tests {
        use super::*;
        use crate::view::tests::Fixture;
        use std::{
            fs,
            io::Write,
            sync::{RwLock, RwLockReadGuard},
            time::Duration,
        };
        use visual_manager_core::live::Pass;

        /// A process that is just being started has all open files too, for a moment. What
        /// is closed meanwhile is reported late. Whoever starts one in a test locks this.
        pub static STARTING: RwLock<()> = RwLock::new(());

        fn nothing_starts() -> RwLockReadGuard<'static, ()> {
            STARTING.read().unwrap_or_else(PoisonError::into_inner)
        }

        /// Everything that has been reported so far. A report is in the queue before the
        /// call that causes it returns, so there is nothing to wait for.
        fn reported(watcher: &Inotify) -> Option<Pass> {
            let (mut hints, now) = (Hints::default(), Instant::now());
            watcher.collect(&mut hints, now);
            hints.take(now + Duration::from_secs(10))
        }

        /// The names of the files and folders that were reported, relative to a folder.
        fn names(watcher: &Inotify, folder: &Fixture) -> (Vec<String>, Vec<String>) {
            let Some(pass) = reported(watcher) else {
                return Default::default();
            };
            assert!(!pass.everything);
            let name = |path: &Path| {
                let path = path.strip_prefix(&folder.0).unwrap();
                path.to_str().unwrap().to_owned()
            };
            let files = pass.entries.iter().map(|entry| name(&entry.path));
            let folders = pass.folders.iter().map(|path| name(path));
            (files.collect(), folders.collect())
        }

        fn files(names: &[&str]) -> (Vec<String>, Vec<String>) {
            let names = names.iter().map(|&name| name.to_owned());
            (names.collect(), Vec::new())
        }

        fn is_everything(watcher: &Inotify) -> bool {
            reported(watcher).is_some_and(|pass| pass.everything)
        }

        #[test]
        fn creating_writing_renaming_replacing_and_deleting_is_reported() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let at = |name: &str| folder.0.join(name);
            fs::write(at("a"), "").unwrap();
            let watcher = Inotify::new();
            watcher.watch(&folder.0);
            assert_eq!(names(&watcher, &folder), files(&[]));
            assert_eq!(watcher.coverage(), Coverage::Full);
            fs::write(at("new"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["new"]));
            fs::write(at("a"), "edited").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["a"]));
            fs::rename(at("new"), at("a")).unwrap();
            assert_eq!(names(&watcher, &folder), files(&["a", "new"]));
            fs::set_permissions(at("a"), fs::metadata(at("a")).unwrap().permissions()).unwrap();
            assert_eq!(names(&watcher, &folder), files(&["a"]));
            fs::remove_file(at("a")).unwrap();
            assert_eq!(names(&watcher, &folder), files(&["a"]));
            assert_eq!(names(&watcher, &folder), files(&[]), "each once");
        }

        #[test]
        fn a_name_that_is_not_text_is_reported_as_it_is() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let watcher = Inotify::new();
            watcher.watch(&folder.0);
            let path = folder.0.join(OsStr::from_bytes(b"f-\xff"));
            fs::write(&path, "").unwrap();
            assert_eq!(reported(&watcher).unwrap().entries[0].path, path);
        }

        #[test]
        fn writing_without_closing_is_silent() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let watcher = Inotify::new();
            watcher.watch(&folder.0);
            let mut file = File::create(folder.0.join("a")).unwrap();
            assert_eq!(names(&watcher, &folder), files(&["a"]));
            for _ in 0..1000 {
                file.write_all(b"more").unwrap();
            }
            assert_eq!(names(&watcher, &folder), files(&[]));
            drop(file);
            assert_eq!(names(&watcher, &folder), files(&["a"]));
        }

        #[test]
        fn a_folder_is_watched_where_it_is_and_not_where_it_was() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let at = |name: &str| folder.0.join(name);
            fs::create_dir_all(at("one/deep")).unwrap();
            let watcher = Inotify::new();
            for name in ["", "one", "one/deep"] {
                watcher.watch(&at(name));
            }
            assert_eq!(watcher.folders(), Some(3));
            fs::rename(at("one"), at("two")).unwrap();
            let both = (vec![], vec!["one".to_owned(), "two".to_owned()]);
            assert_eq!(names(&watcher, &folder), both);
            assert_eq!(watcher.folders(), Some(1));
            fs::write(at("two/deep/a"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&[]), "nobody has read it");
            for name in ["two", "two/deep"] {
                watcher.watch(&at(name));
            }
            fs::write(at("two/deep/a"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["two/deep/a"]));

            // It may be read at its new place before the report about the old one.
            fs::rename(at("two"), at("three")).unwrap();
            watcher.watch(&at("three"));
            watcher.watch(&at("three/deep"));
            names(&watcher, &folder);
            assert_eq!(watcher.folders(), Some(3));
            fs::write(at("three/deep/b"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["three/deep/b"]));

            fs::remove_dir_all(at("three")).unwrap();
            let (gone, folders) = names(&watcher, &folder);
            assert_eq!(gone, ["three/deep/a", "three/deep/b"]);
            assert_eq!(folders, ["three", "three/deep"]);
            assert_eq!(watcher.folders(), Some(1));
        }

        #[test]
        fn a_root_that_goes_and_comes_asks_for_everything_and_its_neighbours_do_not() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let (root, away) = (folder.0.join("root"), folder.0.join("away"));
            fs::create_dir(&root).unwrap();
            let watcher = Inotify::new();
            watcher.watch_root(&root);
            watcher.watch(&root);
            fs::write(folder.0.join("neighbour"), "").unwrap();
            fs::create_dir(folder.0.join("other")).unwrap();
            assert_eq!(reported(&watcher), None);
            fs::rename(&root, &away).unwrap();
            assert!(is_everything(&watcher));
            fs::write(away.join("a"), "").unwrap();
            assert_eq!(reported(&watcher), None);
            fs::rename(&away, &root).unwrap();
            assert!(is_everything(&watcher));
            // It is watched again by whoever reads it.
            watcher.watch(&root);
            fs::remove_dir_all(&root).unwrap();
            assert!(is_everything(&watcher));
            fs::create_dir(&root).unwrap();
            assert!(is_everything(&watcher));
        }

        /// The folder of a known file can be the only one that reports it.
        #[test]
        fn a_folder_around_the_root_that_moves_asks_for_everything() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let (around, away) = (folder.0.join("around"), folder.0.join("away"));
            let root = around.join("root");
            fs::create_dir_all(&root).unwrap();
            let watcher = Inotify::new();
            watcher.watch_root(&root);
            watcher.watch(&root);
            watcher.watch_files(&folder.0, &[OsStr::new("a")]);
            fs::create_dir(folder.0.join("other")).unwrap();
            assert_eq!(reported(&watcher), None);
            fs::rename(&around, &away).unwrap();
            assert!(is_everything(&watcher));
            // Whoever looks now finds nothing that could be watched.
            watcher.watch_root(&root);
            watcher.watch(&root);
            fs::rename(&away, &around).unwrap();
            assert!(is_everything(&watcher));
            watcher.watch_root(&root);
            watcher.watch(&root);
            fs::write(root.join("new"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["around/root/new"]));
        }

        #[test]
        fn a_folder_that_took_the_place_of_another_is_not_the_one_that_is_watched() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let (place, away) = (folder.0.join("place"), folder.0.join("away"));
            fs::create_dir(&place).unwrap();
            let watcher = Inotify::new();
            let before = watcher.number(&place);
            let number = watcher.watch(&place);
            assert!(number.is_some() && number != before);
            assert_eq!(watcher.number(&place), number);
            fs::rename(&place, &away).unwrap();
            assert_eq!(watcher.number(&place), None, "it is gone");
            fs::create_dir(&place).unwrap();
            let other = watcher.number(&place);
            assert!(other.is_some() && other != number);
            assert_ne!(watcher.number(&place), other, "nobody watches it");
            // Asking changes nothing about what is reported.
            fs::write(place.join("a"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&[]));
            fs::remove_dir_all(&place).unwrap();
            fs::rename(&away, &place).unwrap();
            assert_eq!(watcher.number(&place), number);
            fs::write(place.join("a"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["place/a"]));
            // One that is watched for single files is known as well.
            let number = watcher.watch_files(&folder.0, &[OsStr::new("b")]);
            assert!(number.is_some());
            assert_eq!(watcher.number(&folder.0), number);
            fs::write(folder.0.join("b"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["b"]));
        }

        /// The folder stays the same whatever the program or computer behind it shows.
        #[test]
        fn a_folder_that_others_can_exchange_has_no_number_to_know_it_by() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            fs::create_dir(folder.0.join("shared")).unwrap();
            let mut watcher = Inotify::new();
            watcher.is_shared_disk = |folder| folder.ends_with("shared");
            let local = watcher.watch(&folder.0);
            watcher.watch(&folder.0.join("shared"));
            assert_eq!(watcher.coverage(), Coverage::Uncertain);
            assert_eq!(watcher.number(&folder.0.join("shared")), None);
            assert_eq!(watcher.number(&folder.0), local, "others are not affected");
            // What this system does there is reported all the same.
            fs::write(folder.0.join("shared/a"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["shared/a"]));
        }

        #[test]
        fn only_known_files_elsewhere_are_reported() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let watcher = Inotify::new();
            watcher.watch_files(&folder.0, &[OsStr::new("a"), OsStr::new("b")]);
            for name in ["a", "x", "y"] {
                fs::write(folder.0.join(name), "").unwrap();
            }
            fs::rename(folder.0.join("x"), folder.0.join("b")).unwrap();
            assert_eq!(names(&watcher, &folder), files(&["a", "b"]));
            assert_eq!(watcher.folders(), Some(0));
        }

        /// Their folder is not read, so its own move is all that is reported.
        #[test]
        fn known_files_elsewhere_are_reported_when_their_folder_moves() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let (place, away) = (folder.0.join("place"), folder.0.join("away"));
            fs::create_dir(&place).unwrap();
            for name in ["a", "b", "x"] {
                fs::write(place.join(name), "").unwrap();
            }
            let watcher = Inotify::new();
            watcher.watch_files(&place, &[OsStr::new("a"), OsStr::new("b")]);
            fs::rename(&place, &away).unwrap();
            assert_eq!(names(&watcher, &folder), files(&["place/a", "place/b"]));
            fs::rename(&away, &place).unwrap();
            assert_eq!(names(&watcher, &folder), files(&["place/a", "place/b"]));
            fs::write(place.join("a"), "edited").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["place/a"]));

            // The folder around it can be that of the root, or have known files itself.
            fs::create_dir(place.join("deep")).unwrap();
            watcher.watch_files(&place.join("deep"), &[OsStr::new("c")]);
            watcher.watch_root(&folder.0.join("root"));
            let all = files(&["place/a", "place/b", "place/deep/c"]);
            for (from, to) in [(&place, &away), (&away, &place)] {
                fs::rename(from, to).unwrap();
                assert_eq!(names(&watcher, &folder), all);
            }
            fs::write(place.join("deep/c"), "").unwrap();
            assert_eq!(names(&watcher, &folder), files(&["place/deep/c"]));
        }

        /// As bytes, because a queue that all of the machine shares is not to be flooded.
        #[test]
        fn what_was_left_out_or_unmounted_asks_for_everything() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let watcher = Inotify::new();
            watcher.watch(&folder.0);
            let number = *watcher.known().places.keys().next().unwrap();
            let report = |place: c_int, mask: u32, name: &[u8]| {
                let mut bytes = place.to_ne_bytes().to_vec();
                bytes.extend(mask.to_ne_bytes());
                bytes.extend([0; 4]);
                bytes.extend((name.len() as u32).to_ne_bytes());
                bytes.extend(name);
                bytes
            };
            let hints = |bytes: &[u8]| {
                let (mut hints, now) = (Hints::default(), Instant::now());
                let queue = watcher.queue.as_ref().unwrap();
                watcher.known().take_in(bytes, queue, &mut hints, now);
                hints.take(now + Duration::from_secs(10))
            };
            let overflow = report(-1, libc::IN_Q_OVERFLOW, b"");
            assert!(hints(&overflow).unwrap().everything);
            let created = report(number, libc::IN_CREATE, b"a\0\0\0\0\0\0\0");
            let both = [created.clone(), overflow.clone(), created.clone()].concat();
            let pass = hints(&both).unwrap();
            assert_eq!((pass.entries.len(), pass.everything), (1, true));
            // The kernel then gives up each folder, which does not make its files edits.
            let unmounted = report(number, libc::IN_UNMOUNT, b"");
            let ignored = report(number, libc::IN_IGNORED, b"");
            let pass = hints(&[unmounted, ignored].concat()).unwrap();
            assert_eq!((pass.folders, pass.everything), (vec![], true));
            // Never from the kernel, but nothing may come of it.
            for length in 0..created.len() {
                assert_eq!(hints(&created[..length]), None, "{length}");
            }
            assert_eq!(hints(&report(number + 1, libc::IN_CREATE, b"a\0")), None);
        }

        #[test]
        fn folders_that_cannot_be_watched_are_counted_once() {
            let _quiet = nothing_starts();
            let folder = Fixture::new(0);
            let at = |name: &str| folder.0.join(name);
            for name in ["a", "b", "c", "d"] {
                fs::create_dir(at(name)).unwrap();
            }
            let watcher = Inotify::with_limit(2);
            for name in ["a", "b", "c", "d", "c", "a", "gone"] {
                watcher.watch(&at(name));
            }
            assert_eq!(watcher.coverage(), Coverage::Partial(2));
            assert_eq!(watcher.folders(), None);
            assert_eq!(watcher.known().places.len(), 2);
            // There is room again.
            fs::remove_dir(at("a")).unwrap();
            fs::remove_dir(at("d")).unwrap();
            reported(&watcher);
            watcher.watch(&at("c"));
            watcher.watch(&at("d"));
            assert_eq!(watcher.coverage(), Coverage::Full);
        }

        #[test]
        fn a_system_without_a_queue_left_says_that_changes_may_go_unnoticed() {
            let mut watcher = Inotify::new();
            watcher.queue = None;
            let _quiet = nothing_starts();
            let folder = Fixture::new(1);
            watcher.watch(&folder.0);
            assert_eq!(reported(&watcher), None);
            assert_eq!(watcher.coverage(), Coverage::Uncertain);
            assert_eq!(watcher.folders(), None);
        }

        /// Reports about these come from this computer only.
        #[test]
        fn disks_that_others_can_change_are_told_from_local_ones() {
            // SMB as cifs shows it, NFS, FUSE and 9P.
            for kind in [0xfe53_4d42, 0xff53_4d42, 0x6969, 0x6573_5546, 0x0102_1997] {
                assert!(is_shared_kind(kind), "{kind:x}");
            }
            // ext4, Btrfs, XFS, tmpfs, FAT, exFAT, NTFS and overlayfs.
            for kind in [
                0xef53,
                0x9123_683e,
                0x5846_5342,
                0x0102_1994,
                0x4d44,
                0x2011_bab0,
                0x7366_746e,
                0x794c_7630,
            ] {
                assert!(!is_shared_kind(kind), "{kind:x}");
            }
            assert!(!is_shared(Path::new("/proc")), "it answers at all");
        }
    }
}

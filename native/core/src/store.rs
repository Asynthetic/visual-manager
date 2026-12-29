//! Reads and writes workspace files.
//!
//! [`save`] never changes an existing file in place. It writes a temporary file
//! beside it, makes that durable and renames it over the target:
//!
//! ```text
//! create ─▶ write ─▶ sync ─▶ check target ─▶ rename ─▶ sync folder
//! └──────── failure: target untouched ─────┘ └─ target is the new file ─┘
//! ```
//!
//! An error from [`save`] therefore always means that the target is as it was.
//! Once the rename has happened, the save has succeeded. If the folder cannot be
//! synced afterwards, a power failure could still bring the old file back, which
//! [`Saved::doubt`] reports. FAT under Linux writes a new name later than it says, so
//! the file is synced once more there, and then the whole volume.
//!
//! Only files that say that they are workspaces are ever replaced, whatever the user
//! has confirmed, so a mistaken choice cannot destroy a photo. That holds against
//! any program for a name that was free: the new file never replaces one that
//! appears in the last instant. An existing workspace is checked and replaced under
//! its lock, which other running apps respect. Any other program that writes it
//! between these two steps loses its version.
//!
//! A free name goes to the finished file by a rename that fails if the name is
//! taken, or else by a hard link. A few volumes have neither, such as FAT and exFAT
//! under macOS. Only there, a new file is filled under its own name. An app that
//! ends in the middle of that leaves its beginning, which can be replaced like any
//! damaged workspace, or for an instant an empty file, which nothing here removes.
//!
//! The new file gets the permission bits of the old one. Its extended
//! attributes, access lists and other hard links are not carried over.

use std::{
    collections::HashSet,
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    discovery,
    document::{self, Document, DocumentError, MAX_BYTES, VERSION},
    identity::{FileKey, Revision},
};

/// How long another app may take between checking the target and replacing it.
/// It holds the lock of the target for that time, which is usually a moment.
const PATIENCE: Duration = Duration::from_secs(10);
/// How often the target may turn out to be another file just before the rename.
/// Each time, someone else has finished a save.
const ROUNDS: usize = 100;
/// Files copied through FAT or an archive have times in steps of two seconds.
const SAME_TIME_NS: u64 = 2_000_000_000;
/// Paths that are tried to find out where the media is now.
const SAMPLE: usize = 32;
/// What a file that is filled under its own name gets first. Holds the format and
/// version, which tell a beginning from someone else's file.
const HEAD: u64 = 4096;
/// Temporary files with fixed names for each target, so that ones left behind
/// by a crash are found and used again instead of piling up.
const TEMPORARIES: u32 = 8;
/// Locking a file that was just created takes far less time than this.
const NEW: Duration = Duration::from_secs(60);
/// Longer than a save needs from taking a name to filling it.
const RESERVED: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum LoadError {
    Io(io::Error),
    Document(DocumentError),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Document(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LoadError {}

impl From<io::Error> for LoadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<DocumentError> for LoadError {
    fn from(error: DocumentError) -> Self {
        Self::Document(error)
    }
}

/// The contents of a file with what identifies this version of it.
pub struct Contents {
    /// With links resolved, so that saving replaces the file and not a link.
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub revision: Option<Revision>,
}

/// Reads a file that is meant to hold a workspace of any kind.
pub fn read(path: &Path) -> Result<Contents, LoadError> {
    let path = path.canonicalize()?;
    // Opening a pipe would wait for its writer.
    if !fs::metadata(&path)?.is_file() {
        return Err(DocumentError::NotAWorkspace.into());
    }
    let mut file = File::open(&path)?;
    let revision = revision(&file)?;
    let mut bytes = Vec::new();
    (&mut file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(DocumentError::TooLarge.into());
    }
    if self::revision(&file)? != revision {
        return Err(io::Error::other("it is being written").into());
    }
    Ok(Contents {
        path,
        bytes,
        revision,
    })
}

/// Reads a document and finds the folder that its paths start from.
pub fn open(contents: &Contents) -> Result<Document, LoadError> {
    let stored = document::parse(&contents.bytes)?;
    let folder = contents.path.parent().unwrap_or(Path::new("/"));
    let roots = stored.roots(folder);
    // Nothing has moved, or nothing can have. This spares a disk that may not
    // answer.
    if roots.len() < 2 {
        return Ok(stored.resolve(None));
    }
    let sample: Vec<_> = stored.sample(SAMPLE).collect();
    // The saved folder needs no proof. Another one does: without it, the files
    // count as missing, and the user can point to them.
    let last = roots.last().map(|root| Evidence::gather(root, &sample));
    let last = last.filter(Evidence::is_proof).unwrap_or_default();
    let others = &roots[..roots.len() - 1];
    let moved = others.iter().find(|root| {
        let found = Evidence::gather(root, &sample);
        found.is_proof() && found.rank() >= last.rank()
    });
    let moved = moved.cloned();
    drop(sample);
    // The path that was saved may lead to the same folder through a link. It is
    // the one that the user knows.
    let saved = roots.last().and_then(|root| root.canonicalize().ok());
    let root = moved.filter(|root| root.canonicalize().ok() != saved);
    Ok(stored.resolve(root))
}

/// How well the files in a folder fit those that a workspace knows. Names prove
/// nothing, because cameras use them again: another folder may well hold other
/// photos called `DSCF0001.JPG`. Nor does the size of uncompressed files, which is
/// the same for all of them.
#[derive(Default)]
struct Evidence {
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
    fn gather(root: &Path, sample: &[(&Path, Option<Revision>)]) -> Self {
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
    fn is_proof(&self) -> bool {
        let most = |count: usize| 2 * count > self.known;
        most(self.exact) || self.sizes.len() > 1 && most(self.sizes.len())
    }

    fn rank(&self) -> (usize, usize) {
        (self.exact, self.fits)
    }
}

fn revision(file: &File) -> io::Result<Option<Revision>> {
    Ok(discovery::observation(PathBuf::new(), Some(&file.metadata()?)).revision)
}

/// What may be replaced. Files that are not workspaces never are.
#[derive(Clone, Copy, Debug)]
pub enum Replace {
    /// Nothing may exist under this name.
    Nothing,
    /// The version of the file that was opened or saved last. If the file has
    /// been deleted since, it is created again.
    Known(Revision),
    /// Any workspace, because the user has agreed to replace it.
    Any,
}

#[derive(Debug)]
pub enum SaveError {
    /// A file has this name already.
    Exists,
    /// Another program has changed the file since it was opened or saved.
    Changed,
    /// The target exists and is something other than a workspace.
    NotAWorkspace,
    /// The target exists and is empty.
    Empty,
    /// The target was written by a later version of the app.
    TooNew(u64),
    /// It could not be opened again.
    TooLarge,
    Io(&'static str, io::Error),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Exists => f.write_str("a file with this name exists"),
            Self::Changed => f.write_str("another program has changed the file"),
            Self::NotAWorkspace => {
                f.write_str("the existing file is not a Visual Manager workspace")
            }
            Self::Empty => f.write_str(
                "an empty file has this name. A save that was interrupted can leave one, \
                 but it may also be someone else’s. Delete it or choose another name",
            ),
            Self::TooNew(version) => write!(
                f,
                "the existing file was saved by a newer version of Visual Manager \
                 (format {version})"
            ),
            Self::TooLarge => {
                f.write_str("the workspace holds more than Visual Manager could open again")
            }
            Self::Io(step, error) => write!(f, "could not {step}: {error}"),
        }
    }
}

impl std::error::Error for SaveError {}

impl SaveError {
    /// The same contents will never be written, wherever they go.
    pub fn is_about_contents(&self) -> bool {
        match self {
            Self::TooLarge => true,
            Self::Io(_, error) => {
                (error.get_ref()).is_some_and(|reason| reason.is::<DocumentError>())
            }
            _ => false,
        }
    }
}

#[derive(Debug)]
pub struct Saved {
    pub revision: Option<Revision>,
    pub bytes: u64,
    /// The file is in place, but might not outlast a power failure.
    pub doubt: Option<io::Error>,
}

/// Points at which a test can fail the save or interfere with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Create,
    Write,
    Sync,
    Check,
    /// Before each attempt to lock the target.
    Lock,
    /// The target is locked, or there is none.
    Turn,
    Rename,
    /// Failing here as unsupported means that the volume cannot do it.
    Exclusive,
    /// The same for hard links.
    Link,
    /// The name has been taken by an empty file.
    Claim,
    /// That file has its beginning.
    Fill,
    /// Failing here with the magic number of a file system as the code of the error makes
    /// the volume count as one under Linux.
    Volume,
    /// Only on FAT: the file has its name, and the one that had it is still open.
    SyncAgain,
    /// Only on network volumes: the file that is about to be replaced has been let go.
    LetGo,
    SyncFolder,
}

/// Writes a document to an absolute path. Blocks, so never call it on the main
/// thread. Errors leave the target as it was.
pub fn save(document: &Document, path: &Path, replace: Replace) -> Result<Saved, SaveError> {
    save_observed(document, path, replace, |_| Ok(()))
}

fn save_observed(
    document: &Document,
    path: &Path,
    replace: Replace,
    mut reached: impl FnMut(Step) -> io::Result<()>,
) -> Result<Saved, SaveError> {
    let unusable = || SaveError::Io("use this path", io::ErrorKind::InvalidInput.into());
    let (Some(folder), Some(_)) = (path.parent(), path.file_name()) else {
        return Err(unusable());
    };
    if !path.is_absolute() {
        return Err(unusable());
    }
    // Fails early instead of after writing everything.
    let permissions = check_target(path, replace)?;
    let mut temporary = reached(Step::Create)
        .and_then(|()| Temporary::create(folder, path))
        .map_err(|error| SaveError::Io("create a file in this folder", error))?;
    let volume = match reached(Step::Volume) {
        Ok(()) => Volume::of(&temporary.file),
        Err(error) => Volume::named(error.raw_os_error().unwrap_or(0)),
    };
    let write = |temporary: &mut Temporary| {
        reached(Step::Write)?;
        // Before there is anything to read in it.
        if let Some(permissions) = permissions {
            temporary.file.set_permissions(permissions)?;
        }
        let mut output = BufWriter::with_capacity(1 << 20, Bounded(&temporary.file, 0));
        document.write(folder, &mut output)?;
        output.flush()?;
        let bytes = output.get_ref().1;
        drop(output);
        reached(Step::Sync)?;
        let (finished, doubt) = finish(&temporary.file)?;
        temporary.finished = finished;
        Ok((bytes, doubt))
    };
    let (bytes, doubt) = write(&mut temporary).map_err(|error: io::Error| {
        let reason = error.get_ref().and_then(|reason| reason.downcast_ref());
        match reason {
            Some(DocumentError::TooLarge) => SaveError::TooLarge,
            _ => SaveError::Io("write the file", error),
        }
    })?;
    let doubt = publish(&mut temporary, path, replace, volume, &mut reached)?.or(doubt);

    // From the open file, since the path may already lead to another. Only its number,
    // which some volumes change when they rename it. Another size or time is not ours.
    let now = revision(&temporary.file).ok().flatten();
    let revision = temporary.finished.map(|finished| match now {
        // Its client shows a time of its own until the rename, whatever the file was given.
        Some(now) if volume == Volume::Nfs && now.size == finished.size => now,
        _ => Revision {
            file: now.map_or(finished.file, |now| now.file),
            ..finished
        },
    });
    let synced = reached(Step::SyncFolder).and_then(|()| sync_folder(folder, volume));
    // SMB under Linux goes on showing a time of its own for a while, which the next save
    // would take for a change, unless the file is opened again.
    if is_same(&temporary.file, path) {
        drop(temporary);
        let _ = File::open(path);
    }
    Ok(Saved {
        revision,
        bytes,
        doubt: doubt.or(synced.err()),
    })
}

/// Makes a file that has been written outlast a power failure, or says why it might not.
/// Also returns the version that it is.
fn finish(file: &File) -> io::Result<(Option<Revision>, Option<io::Error>)> {
    date(file);
    let doubt = sync(file)?;
    Ok((revision(file)?, doubt))
}

/// Gives a file the present time. An SMB server would otherwise choose one when the file
/// is closed, and nobody would learn which. Servers keep steps of 100 ns.
fn date(file: &File) {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let now = now.ok().and_then(|now| {
        let steps = Duration::new(now.as_secs(), now.subsec_micros() * 1000);
        SystemTime::UNIX_EPOCH.checked_add(steps)
    });
    if let Some(now) = now {
        // It only saves a question later.
        let _ = file.set_modified(now);
    }
}

/// Makes a file outlast a power failure, or says why it might not.
fn sync(file: &File) -> io::Result<Option<io::Error>> {
    // On macOS this also asks the disk to empty its cache, which some network
    // volumes cannot do. Refusing to save there would help nobody.
    match file.sync_all() {
        Err(error) if is_unsupported(&error) => Ok(Some(error)),
        result => result.map(|()| None),
    }
}

/// Gives the finished file its name, if whatever has that name may be replaced.
/// Returns the doubt about a file that had to be written once more.
///
/// Nothing ever replaces a file that appears where there was none, whoever makes
/// it. An existing one is replaced under its lock, so that running apps take turns
/// and each sees what the one before it has saved. Other programs do not know
/// about that lock, and it is let go too early for that on [network volumes](Turn).
fn publish(
    temporary: &mut Temporary,
    path: &Path,
    replace: Replace,
    volume: Volume,
    reached: &mut impl FnMut(Step) -> io::Result<()>,
) -> Result<Option<io::Error>, SaveError> {
    let failed = |error| SaveError::Io("replace the file", error);
    for _ in 0..ROUNDS {
        reached(Step::Check).map_err(|error| SaveError::Io("check the existing file", error))?;
        let mut turn = take_turn(path, volume, reached)
            .map_err(|error| SaveError::Io("lock the existing file", error))?;
        reached(Step::Turn).map_err(failed)?;
        let exists = check_target(path, replace)?.is_some();
        reached(Step::Rename).map_err(failed)?;
        if !temporary.is_in_place() {
            return Err(failed(io::Error::other("its temporary file has gone")));
        }
        let doubt = match &mut turn {
            Some(turn) if exists && turn.holds(path) => {
                if matches!(volume, Volume::Nfs | Volume::Smb) {
                    turn.file = None;
                    reached(Step::LetGo).map_err(failed)?;
                }
                fs::rename(&temporary.path, path).map_err(failed)?;
                None
            }
            None if !exists => match temporary.appear(path, reached) {
                Ok(doubt) => doubt,
                Err(error) if is_taken(&error) => continue,
                Err(error) => return Err(failed(error)),
            },
            // It has appeared, gone or been replaced since.
            _ => continue,
        };
        temporary.renamed = true;
        // Until this is done, the name leads to the replaced file on a disk with FAT, or
        // to an empty one. So that one stays open, and nobody else takes a turn.
        let synced = match volume {
            Volume::Fat => reached(Step::SyncAgain).and_then(|()| temporary.file.sync_all()),
            _ => Ok(()),
        };
        // It is the target now, and others may take their turn.
        let _ = temporary.file.unlock();
        return Ok(doubt.or(synced.err()));
    }
    Err(failed(io::Error::other("other programs keep replacing it")))
}

/// Renames a file. Fails with `AlreadyExists` if the name is taken, whoever has just
/// taken it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let text = |path: &Path| CString::new(path.as_os_str().as_bytes());
    let (from, to) = (text(from)?, text(to)?);
    // SAFETY: Both are strings that end with a zero and outlive the call, which keeps
    // neither of them.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: As above.
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_new(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn is_taken(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists
}

/// The right to replace the file that has the name.
struct Turn {
    /// Holds the lock. None without permission to read it, nor on a volume without
    /// locks, where two apps that save at the same instant can overwrite each other.
    ///
    /// FAT under Linux keeps it open without a lock, too: it gives away the space of a
    /// replaced file that nobody has open, which may be before the disk knows the new one.
    ///
    /// On network volumes it is let go just before the rename. Linux cannot replace a file
    /// in one step there while this computer has it open. The name would be free for a
    /// moment: nobody has it if the app ends then, and a file that appears is overwritten.
    /// So another app that waits for the lock can come in between, as without locks.
    file: Option<File>,
    /// None if it is no turn after all, and the name has to be looked at again.
    key: Option<FileKey>,
}

impl Turn {
    /// Whether the name still belongs to that file.
    fn holds(&self, path: &Path) -> bool {
        self.key.is_some() && self.key == key(fs::symlink_metadata(path))
    }
}

/// Waits for the lock of an existing target, which is free again when the result is
/// dropped. None if no file has the name.
fn take_turn(
    path: &Path,
    volume: Volume,
    reached: &mut impl FnMut(Step) -> io::Result<()>,
) -> io::Result<Option<Turn>> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        metadata => metadata?,
    };
    // Opening a pipe would wait for its writer.
    if !metadata.is_file() {
        return Ok(None);
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(Some(Turn {
                file: None,
                key: key(Ok(metadata)),
            }));
        }
        Err(error) => return Err(error),
    };
    let key = key(file.metadata());
    let start = Instant::now();
    loop {
        let locked = reached(Step::Lock)
            .map_err(TryLockError::Error)
            .and_then(|()| file.try_lock());
        match locked {
            Ok(()) => {}
            Err(TryLockError::Error(error)) if has_no_locks(&error) => {
                return Ok(Some(Turn {
                    file: (volume == Volume::Fat).then_some(file),
                    key,
                }));
            }
            Err(TryLockError::Error(error)) if !is_in_use(&error) => return Err(error),
            // It has been replaced, so its lock is worth nothing, and SMB may go on
            // denying it. This is nobody's turn, even if the file is back by the time
            // that the caller looks, since someone else has the lock.
            Err(_) if !is_same(&file, path) => {
                return Ok(Some(Turn {
                    file: None,
                    key: None,
                }));
            }
            Err(_) if start.elapsed() > PATIENCE => {
                let reason = "another program is using it";
                return Err(io::Error::new(io::ErrorKind::WouldBlock, reason));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
        }
        return Ok(Some(Turn {
            file: Some(file),
            key,
        }));
    }
}

fn key(metadata: io::Result<fs::Metadata>) -> Option<FileKey> {
    discovery::observation(PathBuf::new(), metadata.ok().as_ref()).file_key
}

/// Whether a path still leads to a file that was opened there.
fn is_same(file: &File, path: &Path) -> bool {
    let opened = key(file.metadata());
    opened.is_some() && opened == key(fs::symlink_metadata(path))
}

/// The volume cannot do it at all, as opposed to a failure.
fn is_unsupported(error: &io::Error) -> bool {
    // Apple has two codes for this, and `std` knows only one of them.
    #[cfg(unix)]
    if (error.raw_os_error()).is_some_and(|code| code == libc::ENOTSUP || code == libc::EOPNOTSUPP)
    {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    )
}

/// The same for giving a file a new name in an unusual way. FAT refuses links as if
/// they were not allowed, and so do some sandboxes with calls that they do not know.
fn has_no_such_way(error: &io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EPERM) {
        return true;
    }
    is_unsupported(error)
}

/// The same for locks. NFS wants files that are open for writing, or has no server
/// for them.
fn has_no_locks(error: &io::Error) -> bool {
    #[cfg(unix)]
    if (error.raw_os_error()).is_some_and(|code| code == libc::ENOLCK || code == libc::EBADF) {
        return true;
    }
    is_unsupported(error)
}

/// SMB under Linux says that a lock is not allowed while someone else has it. The file
/// itself has been opened by then, so it cannot mean that.
fn is_in_use(error: &io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EACCES) {
        return true;
    }
    error.kind() == io::ErrorKind::WouldBlock
}

/// Makes a file and its name outlast a power failure, as far as the volume can.
pub(crate) fn settle(path: &Path) -> io::Result<()> {
    let file = File::open(path)?;
    sync(&file)?;
    match sync_folder(path.parent().unwrap_or(Path::new("/")), Volume::of(&file)) {
        Err(error) if is_unsupported(&error) => Ok(()),
        result => result,
    }
}

/// Makes the names in a folder outlast a power failure.
#[cfg(unix)]
fn sync_folder(folder: &Path, volume: Volume) -> io::Result<()> {
    let folder = File::open(folder)?;
    match volume {
        // It says so for a folder that has grown, and forgets its new names all the same.
        Volume::Fat => sync_volume(&folder),
        _ => folder.sync_all(),
    }
}

/// Folders cannot be opened as files everywhere.
#[cfg(not(unix))]
fn sync_folder(_: &Path, _: Volume) -> io::Result<()> {
    Ok(())
}

/// The volumes that need something else than the others, all of them under Linux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Volume {
    /// Needs more than one sync. exFAT does not.
    Fat,
    Nfs,
    Smb,
    Other,
}

impl Volume {
    #[cfg(target_os = "linux")]
    fn of(file: &File) -> Self {
        use std::{mem::MaybeUninit, os::fd::AsRawFd};
        let mut volume = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: The file is open, and there is room for the answer. That is read only
        // after a success, which has filled it.
        let magic = unsafe {
            match libc::fstatfs(file.as_raw_fd(), volume.as_mut_ptr()) {
                0 => volume.assume_init().f_type,
                _ => return Self::Other,
            }
        };
        // All of these numbers have 32 bits.
        Self::named(magic as i32)
    }

    #[cfg(not(target_os = "linux"))]
    fn of(_: &File) -> Self {
        Self::Other
    }

    /// By the magic number that Linux has for the file system.
    fn named(magic: i32) -> Self {
        match magic as u32 {
            0x4D44 => Self::Fat,
            0x6969 => Self::Nfs,
            // `cifs`, for SMB 1 and for the later versions.
            0xFF53_4D42 | 0xFE53_4D42 => Self::Smb,
            _ => Self::Other,
        }
    }
}

/// Writes everything that the volume of a file still has to write, whoever it is from.
#[cfg(target_os = "linux")]
fn sync_volume(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: The file is open for as long as the call takes, which touches no memory.
    match unsafe { libc::syncfs(file.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn sync_volume(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Decides whether the target may be replaced, and returns its permissions.
fn check_target(path: &Path, replace: Replace) -> Result<Option<fs::Permissions>, SaveError> {
    let failed = |error| SaveError::Io("check the existing file", error);
    let start = Instant::now();
    let metadata = loop {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(failed(error)),
        };
        // Another save may have just taken the name and be about to fill the file.
        let is_waiting = matches!(replace, Replace::Any)
            && metadata.is_file()
            && metadata.len() == 0
            && is_new(&metadata)
            && start.elapsed() < RESERVED;
        if !is_waiting {
            break metadata;
        }
        thread::sleep(Duration::from_millis(2));
    };
    if !metadata.is_file() {
        return Err(SaveError::NotAWorkspace);
    }
    let current = discovery::observation(PathBuf::new(), Some(&metadata)).revision;
    match replace {
        Replace::Nothing => return Err(SaveError::Exists),
        Replace::Known(revision) if current != Some(revision) => return Err(SaveError::Changed),
        Replace::Known(_) => return Ok(Some(metadata.permissions())),
        Replace::Any if metadata.len() == 0 => return Err(SaveError::Empty),
        Replace::Any => {}
    }
    let version = File::open(path).and_then(document::stated_version);
    match version.map_err(failed)? {
        Some(version) if version > VERSION => Err(SaveError::TooNew(version)),
        Some(_) => Ok(Some(metadata.permissions())),
        None => Err(SaveError::NotAWorkspace),
    }
}

/// Refuses to write more than can be read again, and counts.
struct Bounded<'a>(&'a File, u64);

impl Write for Bounded<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.1 + bytes.len() as u64 > MAX_BYTES {
            let error = DocumentError::TooLarge;
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, error));
        }
        let count = self.0.write(bytes)?;
        self.1 += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// A file beside the target that disappears unless it was renamed. It stays
/// locked while it is written, which tells it from one left by a crash. Whatever
/// else may have got its name is left alone.
struct Temporary {
    path: PathBuf,
    file: File,
    /// The version that was written completely.
    finished: Option<Revision>,
    renamed: bool,
}

impl Temporary {
    fn create(folder: &Path, target: &Path) -> io::Result<Self> {
        let mut hasher = DefaultHasher::new();
        target.file_name().hash(&mut hasher);
        let name = hasher.finish();
        for index in 0..TEMPORARIES {
            let path = folder.join(format!(".vmanager-{name:016x}-{index}.tmp"));
            remove_leftover(&path);
            // Never follows a link or opens an existing file.
            let mut options = OpenOptions::new();
            match options.write(true).create_new(true).open(&path) {
                Ok(file) => {
                    // Someone who looks for leftovers may hold the lock for a
                    // moment. They remove only files with contents, which this
                    // one gets once it is locked. Without support for locks,
                    // leftovers are not cleaned up.
                    let _ = file.lock();
                    file.set_len(1)?;
                    return Ok(Self {
                        path,
                        file,
                        finished: None,
                        renamed: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "too many unfinished saves",
        ))
    }

    fn is_in_place(&self) -> bool {
        is_same(&self.file, &self.path)
    }

    /// Moves the finished file to a free name. Fails with `AlreadyExists` if someone
    /// has taken it. Returns the doubt about a file that was written once more.
    fn appear(
        &mut self,
        path: &Path,
        reached: &mut impl FnMut(Step) -> io::Result<()>,
    ) -> io::Result<Option<io::Error>> {
        match reached(Step::Exclusive).and_then(|()| rename_new(&self.path, path)) {
            Err(error) if has_no_such_way(&error) => {}
            result => return result.map(|()| None),
        }
        match reached(Step::Link).and_then(|()| fs::hard_link(&self.path, path)) {
            Err(error) if has_no_such_way(&error) => {}
            result => {
                result?;
                let _ = fs::remove_file(&self.path);
                return Ok(None);
            }
        }
        self.claim(path, reached)
    }

    /// The last resort: takes the name with a new file and copies the contents to it.
    /// Never replaces anything either, but others can see it unfinished, and take its
    /// name away. That fails like a name that was taken before.
    fn claim(
        &mut self,
        path: &Path,
        reached: &mut impl FnMut(Step) -> io::Result<()>,
    ) -> io::Result<Option<io::Error>> {
        let mut source = File::open(&self.path)?;
        let mut head = Vec::new();
        (&mut source).take(HEAD).read_to_end(&mut head)?;
        let mut options = OpenOptions::new();
        let mut target = options.write(true).create_new(true).open(path)?;
        // Without waiting, because whoever has the lock already may be waiting for
        // the contents.
        let _ = target.try_lock();
        let mut fill = || {
            reached(Step::Claim)?;
            // At once, so that a beginning is known for what it is.
            target.write_all(&head)?;
            reached(Step::Fill)?;
            io::copy(&mut source, &mut target)?;
            finish(&target)
        };
        match fill() {
            // It has been deleted or replaced meanwhile. What has the name now decides.
            Ok(_) if !is_same(&target, path) => Err(io::ErrorKind::AlreadyExists.into()),
            Ok((finished, doubt)) => {
                if self.is_in_place() {
                    let _ = fs::remove_file(&self.path);
                }
                self.finished = finished;
                self.file = target;
                Ok(doubt)
            }
            Err(error) => {
                if is_same(&target, path) {
                    let _ = fs::remove_file(path);
                }
                Err(error)
            }
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.renamed && self.is_in_place() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Opens a file of the app to see whether its lock is free. NFS version 4 says that a file
/// which is open for reading only cannot be locked, and it would seem to be in use for ever.
pub(crate) fn open_to_lock(path: &Path) -> io::Result<File> {
    match File::options().read(true).write(true).open(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => File::open(path),
        result => result,
    }
}

/// Removes a temporary file whose writer is gone. Only whoever holds its lock
/// may remove it, so a file that another save has just created is safe.
fn remove_leftover(path: &Path) {
    let is_file = |path: &Path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    if !is_file(path) {
        return;
    }
    let Ok(file) = open_to_lock(path) else {
        return;
    };
    // An empty one may have been created just now, and not be locked yet.
    let may_be_starting = || {
        let metadata = file.metadata();
        metadata.map_or(true, |metadata| metadata.len() == 0 && is_new(&metadata))
    };
    if file.try_lock().is_ok() && !may_be_starting() && is_same(&file, path) {
        let _ = fs::remove_file(path);
    }
}

fn is_new(metadata: &fs::Metadata) -> bool {
    let age = metadata.modified().ok().and_then(|at| at.elapsed().ok());
    age.is_none_or(|age| age < NEW)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        document::{Asset, FORMAT, Key, Object, Root},
        geometry::{Rect, Turn},
        identity::Locator,
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    const STEPS: [Step; 6] = [
        Step::Create,
        Step::Write,
        Step::Sync,
        Step::Check,
        Step::Rename,
        Step::SyncFolder,
    ];

    /// Tests that rely on locks being free as soon as they are let go. A process that is
    /// started shares all of them for an instant, so it has to wait for these tests.
    static USING_LOCKS: Mutex<usize> = Mutex::new(0);

    pub(crate) struct UsesLocks;

    impl UsesLocks {
        pub(crate) fn new() -> Self {
            *USING_LOCKS.lock().unwrap() += 1;
            Self
        }
    }

    impl Drop for UsesLocks {
        fn drop(&mut self) {
            *USING_LOCKS.lock().unwrap() -= 1;
        }
    }

    struct Folder(PathBuf, #[allow(dead_code)] UsesLocks);

    impl Folder {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "vm-store-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap(), UsesLocks::new())
        }

        fn names(&self) -> Vec<String> {
            let entries = fs::read_dir(&self.0).unwrap();
            let name = |entry: io::Result<fs::DirEntry>| entry.unwrap().file_name();
            let mut names: Vec<_> = entries
                .map(|entry| name(entry).into_string().unwrap())
                .filter(|name| !name.starts_with("._")) // From macOS on exFAT.
                .collect();
            names.sort_unstable();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn document(objects: u64, root: &Path) -> Document {
        let mut document = Document::new();
        document.root = Some(Root {
            path: root.into(),
            scan: true,
        });
        document.next_key = 2 * objects + 1;
        for index in 0..objects {
            document.assets.push(Asset {
                key: Key(2 * index + 1),
                locator: Locator::new(root.join(format!("{index}.jpg"))),
                revision: None,
                pixels: None,
                flagged: false,
            });
            document.objects.push(Object {
                key: Key(2 * index + 2),
                asset: Key(2 * index + 1),
                bounds: Rect::new(index as f64, 0.1, 1.0, 1.0),
                settled: true,
                turn: Turn::None,
            });
        }
        document
    }

    fn load(path: &Path) -> Document {
        open(&read(path).unwrap()).unwrap()
    }

    fn fail() -> io::Error {
        io::Error::from(io::ErrorKind::StorageFull)
    }

    /// A volume with neither exclusive renames nor hard links.
    fn only_plain_files(at: Step) -> io::Result<()> {
        match at {
            Step::Exclusive | Step::Link => Err(io::ErrorKind::Unsupported.into()),
            _ => Ok(()),
        }
    }

    /// The temporary file of the save in progress.
    fn unfinished(folder: &Folder) -> PathBuf {
        let names = folder.names();
        let mut ours = names.iter().filter(|name| name.starts_with(".vmanager-"));
        folder.0.join(ours.next().expect("a temporary file"))
    }

    #[test]
    fn a_failure_before_the_rename_leaves_the_old_file_and_nothing_else() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let (old, new) = (document(3, &folder.0), document(5, &folder.0));
        for exists in [false, true] {
            if exists {
                save(&old, &path, Replace::Nothing).unwrap();
            }
            let (before, names) = (fs::read(&path).ok(), folder.names());
            for failing in STEPS {
                let result = save_observed(&new, &path, Replace::Any, |step| {
                    if step == failing { Err(fail()) } else { Ok(()) }
                });
                if failing == Step::SyncFolder {
                    // The new file is in place, which must not look like a failure.
                    let doubt = result.unwrap().doubt.unwrap();
                    assert_eq!(doubt.kind(), io::ErrorKind::StorageFull);
                    assert_eq!(load(&path), new);
                    assert_eq!(folder.names(), ["a.vmanager"]);
                    fs::remove_file(&path).unwrap();
                    continue;
                }
                assert!(matches!(result, Err(SaveError::Io(..))), "{failing:?}");
                assert_eq!(fs::read(&path).ok(), before, "{failing:?}");
                assert_eq!(folder.names(), names, "{failing:?}");
            }
        }
    }

    /// See the test of the same name in [`crate::cache`] for how to run it.
    #[test]
    #[ignore = "needs TMPDIR on a disk of 4 MiB"]
    fn a_full_disk_leaves_the_old_file() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let old = document(5_000, &folder.0);
        save(&old, &path, Replace::Nothing).unwrap();
        let error = save(&document(40_000, &folder.0), &path, Replace::Any).unwrap_err();
        let SaveError::Io(_, error) = error else {
            panic!("{error}")
        };
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(load(&path), old);
        assert_eq!(folder.names(), ["a.vmanager"]);
    }

    #[test]
    fn a_document_that_could_not_be_read_again_is_not_written() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let mut damaged = document(2, &folder.0);
        damaged.objects[1].bounds = Rect::new(f64::NAN, 0., 1., 1.);
        let error = save(&damaged, &path, Replace::Nothing).unwrap_err();
        assert!(error.to_string().contains("object 4"), "{error}");
        assert!(folder.names().is_empty());

        let mut output = Bounded(&File::create(folder.0.join("x")).unwrap(), MAX_BYTES - 3);
        assert!(output.write(b"123").is_ok());
        assert_eq!(
            output.write(b"4").unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
    }

    #[test]
    fn only_workspaces_are_ever_replaced() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let new = document(1, &folder.0);
        let refuse = |replace| save(&new, &path, replace).unwrap_err();
        for media in [&b"\xff\xd8\xff\xe0 a photo"[..], b"{\"items\": []}"] {
            fs::write(&path, media).unwrap();
            assert!(matches!(refuse(Replace::Any), SaveError::NotAWorkspace));
            assert_eq!(fs::read(&path).unwrap(), media);
        }
        // Whoever made an empty one, it is said to be there and stays.
        fs::write(&path, "").unwrap();
        assert!(matches!(refuse(Replace::Any), SaveError::Empty));
        assert_eq!(fs::read(&path).unwrap(), b"");
        let later = format!("{{ \"format\" : \"{FORMAT}\",\n \"version\" : 12 , \"x\": 1}}");
        fs::write(&path, &later).unwrap();
        assert!(matches!(refuse(Replace::Any), SaveError::TooNew(12)));
        assert_eq!(fs::read_to_string(&path).unwrap(), later);

        // A workspace that was cut short can be replaced.
        save(&new, &folder.0.join("b.vmanager"), Replace::Nothing).unwrap();
        let whole = fs::read(folder.0.join("b.vmanager")).unwrap();
        fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        assert!(matches!(refuse(Replace::Nothing), SaveError::Exists));
        save(&new, &path, Replace::Any).unwrap();
        assert_eq!(load(&path), new);

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(refuse(Replace::Any), SaveError::NotAWorkspace));
        assert_eq!(folder.names(), ["a.vmanager", "b.vmanager"]);
    }

    #[test]
    fn a_file_changed_by_someone_else_is_noticed_at_any_time_before_the_rename() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let (old, new) = (document(1, &folder.0), document(2, &folder.0));
        let mut known = save(&old, &path, Replace::Nothing).unwrap().revision;
        known = save(&old, &path, Replace::Known(known.unwrap()))
            .unwrap()
            .revision;
        assert_eq!(read(&path).unwrap().revision, known);
        let known = Replace::Known(known.unwrap());

        let other = document(4, &folder.0);
        for step in [Step::Create, Step::Sync, Step::Check] {
            save(&old, &path, Replace::Any).unwrap();
            let known = Replace::Known(read(&path).unwrap().revision.unwrap());
            let result = save_observed(&new, &path, known, |at| {
                if at == step {
                    save(&other, &path, Replace::Any).unwrap();
                }
                Ok(())
            });
            assert!(matches!(result, Err(SaveError::Changed)), "{step:?}");
            assert_eq!(load(&path), other);
        }
        assert!(matches!(save(&new, &path, known), Err(SaveError::Changed)));

        // It may also have been deleted, which leaves nothing to protect.
        fs::remove_file(&path).unwrap();
        save(&new, &path, known).unwrap();
        assert_eq!(load(&path), new);
    }

    /// After the rename, SMB shows another time for a while. A test cannot mount it, but
    /// can change the time. It stands for another program as well, whose change must not
    /// be taken for ours.
    #[test]
    fn the_time_of_a_saved_file_is_the_one_that_it_was_given() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let other = std::time::SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 0);
        for (replace, has_renames) in [
            (Replace::Nothing, true),
            (Replace::Any, true),
            (Replace::Nothing, false),
        ] {
            if matches!(replace, Replace::Nothing) {
                let _ = fs::remove_file(&path);
            }
            let mut given = None;
            let saved = save_observed(&document(1, &folder.0), &path, replace, |at| {
                if at == Step::SyncFolder {
                    given = read(&path).unwrap().revision;
                    File::options()
                        .write(true)
                        .open(&path)?
                        .set_modified(other)?;
                }
                match has_renames {
                    true => Ok(()),
                    false => only_plain_files(at),
                }
            })
            .unwrap();
            assert!(saved.revision.is_some());
            assert_eq!(saved.revision, given);
            // Servers keep a time in steps of 100 ns.
            assert_eq!(saved.revision.unwrap().modified_ns % 1000, 0);
        }
    }

    #[test]
    fn simultaneous_saves_leave_one_complete_file() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let documents: Vec<_> = (1..=6)
            .map(|count| document(count * 50, &folder.0))
            .collect();
        for _ in 0..20 {
            std::thread::scope(|scope| {
                for document in &documents {
                    scope.spawn(|| save(document, &path, Replace::Any).unwrap());
                }
            });
            assert!(documents.contains(&load(&path)));
            assert_eq!(folder.names(), ["a.vmanager"]);
        }
    }

    #[test]
    fn leftovers_of_a_crash_are_replaced_but_never_one_in_use() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let new = document(1, &folder.0);
        for round in 0..3 {
            let mut crashed = Temporary::create(&folder.0, &path).unwrap();
            crashed.file.write_all(b"half").unwrap();
            crashed.renamed = true; // Leaves the file, as if the app had died.
            drop(crashed);
            assert_eq!(folder.names().len(), 1 + usize::from(round > 0));
            save(&new, &path, Replace::Any).unwrap();
            assert_eq!(folder.names(), ["a.vmanager"], "round {round}");
        }

        let mut busy = Temporary::create(&folder.0, &path).unwrap();
        busy.file.write_all(b"in use").unwrap();
        save(&new, &path, Replace::Any).unwrap();
        assert_eq!(fs::read(&busy.path).unwrap(), b"in use");
    }

    #[cfg(unix)]
    #[test]
    fn links_permissions_and_closed_folders_are_respected() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let folder = Folder::new();
        let (path, link) = (folder.0.join("a.vmanager"), folder.0.join("link.vmanager"));
        let new = document(1, &folder.0);
        save(&new, &path, Replace::Nothing).unwrap();
        let mode = |mode| fs::Permissions::from_mode(mode);
        fs::set_permissions(&path, mode(0o640)).unwrap();
        save(&new, &path, Replace::Any).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // A link is not replaced by a file. Opening one leads to its target.
        symlink(&path, &link).unwrap();
        let error = save(&new, &link, Replace::Any).unwrap_err();
        assert!(matches!(error, SaveError::NotAWorkspace));
        assert_eq!(read(&link).unwrap().path, path);

        // A temporary name that is a link is not followed either.
        let bait = Temporary::create(&folder.0, &path).unwrap().path.clone();
        let victim = folder.0.join("victim");
        fs::write(&victim, "untouched").unwrap();
        symlink(&victim, &bait).unwrap();
        save(&new, &path, Replace::Any).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");

        let before = fs::read(&path).unwrap();
        fs::set_permissions(&folder.0, mode(0o500)).unwrap();
        let result = save(&new, &path, Replace::Any);
        fs::set_permissions(&folder.0, mode(0o700)).unwrap();
        if let Err(error) = result {
            // Otherwise the test runs as root.
            assert!(matches!(error, SaveError::Io(..)), "{error}");
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn a_file_that_appears_just_before_the_rename_is_kept() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let (new, other) = (document(1, &folder.0), document(4, &folder.0));
        let known = save(&new, &path, Replace::Nothing).unwrap().revision;
        // The user asked for a new file, or for one that has been deleted since.
        for (replace, others) in [
            (Replace::Nothing, &b"a photo"[..]),
            (Replace::Known(known.unwrap()), b"a photo"),
            (Replace::Any, b"a photo"),
        ] {
            fs::remove_file(&path).unwrap();
            let result = save_observed(&new, &path, replace, |at| match at {
                Step::Rename => fs::write(&path, others),
                _ => Ok(()),
            });
            let refused = match replace {
                Replace::Nothing => matches!(result, Err(SaveError::Exists)),
                Replace::Known(_) => matches!(result, Err(SaveError::Changed)),
                Replace::Any => matches!(result, Err(SaveError::NotAWorkspace)),
            };
            assert_eq!(fs::read(&path).unwrap(), others, "{replace:?}");
            assert!(refused, "{replace:?}: {result:?}");
            assert_eq!(folder.names(), ["a.vmanager"]);
        }

        // The same without a way to give a finished file a new name.
        for others in [None, Some(&b"a photo"[..])] {
            fs::remove_file(&path).unwrap();
            let result = save_observed(&new, &path, Replace::Nothing, |at| {
                if let (Step::Link, Some(others)) = (at, others) {
                    fs::write(&path, others)?;
                }
                only_plain_files(at)
            });
            match others {
                None => assert_eq!(load(&path), new),
                Some(others) => {
                    assert!(matches!(result, Err(SaveError::Exists)));
                    assert_eq!(fs::read(&path).unwrap(), others);
                }
            }
            assert_eq!(folder.names(), ["a.vmanager"]);
        }

        // Another workspace may be replaced if the user has agreed to that.
        fs::remove_file(&path).unwrap();
        let mut once = Some(&other);
        save_observed(&new, &path, Replace::Any, |at| {
            if at == Step::Rename
                && let Some(other) = once.take()
            {
                save(other, &path, Replace::Nothing).unwrap();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(load(&path), new);
        assert_eq!(folder.names(), ["a.vmanager"]);
    }

    /// As on exFAT under macOS, where a new file is filled under its own name.
    #[test]
    fn simultaneous_first_saves_without_hard_links_all_succeed() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let documents: Vec<_> = (1..=6).map(|count| document(count, &folder.0)).collect();
        for round in 0..100 {
            let _ = fs::remove_file(&path);
            let start = std::sync::Barrier::new(documents.len());
            let save = |document| {
                start.wait();
                save_observed(document, &path, Replace::Any, only_plain_files)
            };
            std::thread::scope(|scope| {
                for document in &documents {
                    let save = &save;
                    scope.spawn(move || save(document).unwrap());
                }
            });
            assert!(documents.contains(&load(&path)), "round {round}");
            assert_eq!(folder.names(), ["a.vmanager"]);
        }
    }

    #[test]
    fn of_simultaneous_saves_that_know_one_version_only_one_succeeds() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let documents: Vec<_> = (1..=8).map(|count| document(count, &folder.0)).collect();
        for round in 0..100 {
            let _ = fs::remove_file(&path);
            let known = save(&documents[0], &path, Replace::Nothing).unwrap();
            // Both when it is there and when all of them create it again.
            if round % 2 == 1 {
                fs::remove_file(&path).unwrap();
            }
            let known = Replace::Known(known.revision.unwrap());
            let start = std::sync::Barrier::new(documents.len());
            let save = |document| {
                start.wait();
                save(document, &path, known)
            };
            let results: Vec<_> = std::thread::scope(|scope| {
                let save = &save;
                let running: Vec<_> = documents
                    .iter()
                    .map(|document| scope.spawn(move || save(document)))
                    .collect();
                running.into_iter().map(|run| run.join().unwrap()).collect()
            });
            let saved: Vec<_> = (0..results.len()).filter(|&i| results[i].is_ok()).collect();
            assert_eq!(saved.len(), 1, "round {round}: {results:?}");
            assert_eq!(load(&path), documents[saved[0]], "round {round}");
            assert_eq!(folder.names(), ["a.vmanager"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_is_replaced_during_a_save_gets_nothing() {
        let folder = Folder::new();
        let (project, elsewhere) = (folder.0.join("project"), folder.0.join("elsewhere"));
        for replacement_is_link in [false, true] {
            fs::create_dir(&project).unwrap();
            fs::create_dir(&elsewhere).unwrap();
            let path = project.join("a.vmanager");
            let new = document(1, &project);
            let moved = folder.0.join("moved");
            let result = save_observed(&new, &path, Replace::Nothing, |at| {
                if at == Step::Rename {
                    fs::rename(&project, &moved)?;
                    match replacement_is_link {
                        true => std::os::unix::fs::symlink(&elsewhere, &project)?,
                        false => fs::create_dir(&project)?,
                    }
                }
                Ok(())
            });
            assert!(matches!(result, Err(SaveError::Io(..))), "{result:?}");
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
            assert_eq!(fs::read_dir(&project).unwrap().count(), 0);
            assert!(!moved.join("a.vmanager").exists());
            let _ = fs::remove_file(&project);
            let _ = fs::remove_dir(&project);
            fs::remove_dir_all(&moved).unwrap();
            fs::remove_dir(&elsewhere).unwrap();
        }
    }

    /// Another running app may have just examined it, and be about to replace it.
    #[test]
    fn a_target_that_appears_before_its_turn_is_replaced_only_under_its_lock() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let (new, other) = (document(1, &folder.0), document(4, &folder.0));
        let mut once = Some(&other);
        let mut is_locked = None;
        save_observed(&new, &path, Replace::Any, |at| {
            match at {
                Step::Turn => {
                    if let Some(other) = once.take() {
                        save(other, &path, Replace::Nothing).unwrap();
                    }
                }
                Step::Rename => is_locked = Some(File::open(&path)?.try_lock().is_err()),
                _ => {}
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(is_locked, Some(true));
        assert_eq!(load(&path), new);
        assert_eq!(folder.names(), ["a.vmanager"]);
    }

    #[test]
    fn a_lock_that_fails_is_an_error_and_one_that_is_unsupported_is_not() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let (old, new) = (document(1, &folder.0), document(2, &folder.0));
        save(&old, &path, Replace::Nothing).unwrap();
        let save = |kind: io::ErrorKind| {
            save_observed(&new, &path, Replace::Any, |at| match at {
                Step::Lock => Err(kind.into()),
                _ => Ok(()),
            })
        };
        let result = save(io::ErrorKind::StorageFull);
        assert!(matches!(result, Err(SaveError::Io(..))), "{result:?}");
        assert_eq!(load(&path), old);
        save(io::ErrorKind::Unsupported).unwrap();
        assert_eq!(load(&path), new);
        assert_eq!(folder.names(), ["a.vmanager"]);
    }

    /// SMB under Linux says that it is not allowed while someone else has the lock.
    #[cfg(unix)]
    #[test]
    fn a_lock_that_is_denied_belongs_to_someone_else_and_is_waited_for() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let new = document(2, &folder.0);
        save(&document(1, &folder.0), &path, Replace::Nothing).unwrap();
        let mut left = 5;
        save_observed(&new, &path, Replace::Any, |at| match at {
            Step::Lock if left > 0 => {
                left -= 1;
                Err(io::Error::from_raw_os_error(libc::EACCES))
            }
            _ => Ok(()),
        })
        .unwrap();
        assert_eq!((left, load(&path)), (0, new));
    }

    /// SMB denies every lock of a file that has been replaced, however long one waits.
    #[cfg(unix)]
    #[test]
    fn nobody_waits_for_a_file_that_has_lost_its_name() {
        let folder = Folder::new();
        let (path, beside) = (folder.0.join("a.vmanager"), folder.0.join("b.vmanager"));
        let new = document(1, &folder.0);
        for replaced in [true, false] {
            save(&document(3, &folder.0), &path, Replace::Any).unwrap();
            save(&document(4, &folder.0), &beside, Replace::Any).unwrap();
            let (mut rounds, mut tries) = (0, 0);
            save_observed(&new, &path, Replace::Any, |at| {
                rounds += usize::from(at == Step::Check);
                if at == Step::Lock && rounds == 1 {
                    tries += 1;
                    match (tries, replaced) {
                        (1, true) => fs::rename(&beside, &path)?,
                        (1, false) => fs::remove_file(&path)?,
                        _ => {}
                    }
                    return Err(io::Error::from_raw_os_error(libc::EACCES));
                }
                Ok(())
            })
            .unwrap();
            assert_eq!((rounds, tries, load(&path)), (2, 1, new.clone()));
        }
    }

    /// Whoever has the lock may have checked the file already, and be about to replace it.
    #[test]
    fn a_file_that_was_away_for_an_instant_still_needs_its_lock() {
        let folder = Folder::new();
        let (path, away) = (folder.0.join("a.vmanager"), folder.0.join("b.vmanager"));
        let new = document(2, &folder.0);
        save(&document(1, &folder.0), &path, Replace::Nothing).unwrap();
        let mut tries = 0;
        save_observed(&new, &path, Replace::Any, |at| {
            match at {
                Step::Lock => {
                    tries += 1;
                    if tries == 3 {
                        fs::rename(&path, &away)?;
                    }
                    if tries <= 5 {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                }
                Step::Turn if away.exists() => fs::rename(&away, &path)?,
                _ => {}
            }
            Ok(())
        })
        .unwrap();
        assert_eq!((tries, load(&path)), (6, new));
        assert_eq!(folder.names(), ["a.vmanager"]);
    }

    #[test]
    fn a_target_replaced_while_waiting_is_looked_at_again() {
        let folder = Folder::new();
        let (path, beside) = (folder.0.join("a.vmanager"), folder.0.join("b.vmanager"));
        let (new, other) = (document(1, &folder.0), document(4, &folder.0));
        for asked in [true, false] {
            let _ = fs::remove_file(&path);
            let known = save(&new, &path, Replace::Nothing).unwrap().revision;
            save(&other, &beside, Replace::Any).unwrap();
            let replace = match asked {
                true => Replace::Any,
                false => Replace::Known(known.unwrap()),
            };
            let held = File::open(&path).unwrap();
            held.lock().unwrap();
            let mut held = Some(held);
            let result = save_observed(&new, &path, replace, |at| {
                // It has opened the first file by now, and is about to try its lock.
                if at == Step::Lock
                    && let Some(held) = held.take()
                {
                    fs::rename(&beside, &path)?;
                    drop(held);
                }
                Ok(())
            });
            match asked {
                true => assert_eq!(load(&path), new),
                false => {
                    assert!(matches!(result, Err(SaveError::Changed)), "{result:?}");
                    assert_eq!(load(&path), other);
                }
            }
            assert_eq!(folder.names(), ["a.vmanager"]);
        }
    }

    #[test]
    fn a_temporary_file_of_someone_else_is_neither_published_nor_removed() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let (old, new) = (document(1, &folder.0), document(2, &folder.0));
        for exists in [false, true] {
            if exists {
                save(&old, &path, Replace::Nothing).unwrap();
            }
            let before = fs::read(&path).ok();
            let result = save_observed(&new, &path, Replace::Any, |at| {
                if at == Step::Rename {
                    let temporary = unfinished(&folder);
                    fs::remove_file(&temporary)?;
                    fs::write(&temporary, "of someone else")?;
                }
                Ok(())
            });
            assert!(matches!(result, Err(SaveError::Io(..))), "{result:?}");
            assert_eq!(fs::read(&path).ok(), before);
            let temporary = unfinished(&folder);
            assert_eq!(fs::read(&temporary).unwrap(), b"of someone else");
            fs::remove_file(temporary).unwrap();
        }
    }

    #[test]
    fn only_a_missing_feature_leads_to_the_next_way() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let new = document(1, &folder.0);
        let save = |failing: Step, error: fn() -> io::Error| {
            save_observed(&new, &path, Replace::Nothing, |at| match at {
                at if at == failing => Err(error()),
                Step::Exclusive => Err(io::ErrorKind::Unsupported.into()),
                _ => Ok(()),
            })
        };
        for failing in [Step::Exclusive, Step::Link] {
            let result = save(failing, fail);
            assert!(matches!(result, Err(SaveError::Io(..))), "{failing:?}");
            assert!(folder.names().is_empty(), "{failing:?}");
            // FAT refuses links like this, and some sandboxes unknown calls.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let denied = save(failing, || io::Error::from_raw_os_error(libc::EACCES));
                assert!(matches!(denied, Err(SaveError::Io(..))), "{failing:?}");
                assert!(folder.names().is_empty(), "{failing:?}");
                for error in [
                    || io::Error::from_raw_os_error(libc::EPERM),
                    || io::Error::from_raw_os_error(libc::ENOTSUP),
                ] {
                    save(failing, error).unwrap();
                    assert_eq!(folder.names(), ["a.vmanager"], "{failing:?}");
                    assert_eq!(load(&path), new);
                    fs::remove_file(&path).unwrap();
                }
            }
        }
    }

    #[test]
    fn a_first_save_that_fails_while_filling_leaves_nothing() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        for failing in [Step::Claim, Step::Fill] {
            let result = save_observed(&document(50, &folder.0), &path, Replace::Any, |at| {
                assert_eq!(path.exists(), at == Step::Claim || at == Step::Fill);
                match at == failing {
                    true => Err(fail()),
                    false => only_plain_files(at),
                }
            });
            assert!(matches!(result, Err(SaveError::Io(..))), "{failing:?}");
            assert!(folder.names().is_empty(), "{failing:?}");
        }
    }

    #[test]
    fn a_file_that_takes_the_name_during_a_claim_is_kept() {
        let folder = Folder::new();
        let (path, beside) = (folder.0.join("a.vmanager"), folder.0.join("photo"));
        for step in [Step::Claim, Step::Fill] {
            let result = save_observed(&document(50, &folder.0), &path, Replace::Any, |at| {
                if at == step {
                    fs::write(&beside, "a photo")?;
                    fs::rename(&beside, &path)?;
                    return Err(fail());
                }
                only_plain_files(at)
            });
            assert!(matches!(result, Err(SaveError::Io(..))), "{step:?}");
            assert_eq!(fs::read(&path).unwrap(), b"a photo", "{step:?}");
            assert_eq!(folder.names(), ["a.vmanager"], "{step:?}");
            fs::remove_file(&path).unwrap();
        }
    }

    /// It takes as long as copying does, and nobody else knows of it.
    #[test]
    fn a_name_that_is_lost_during_a_claim_is_not_a_success() {
        let folder = Folder::new();
        let (path, beside) = (folder.0.join("a.vmanager"), folder.0.join("photo"));
        let new = document(50, &folder.0);
        for replace in [Replace::Nothing, Replace::Any] {
            for deleted in [true, false] {
                let mut claims = 0;
                let result = save_observed(&new, &path, replace, |at| {
                    if at == Step::Fill {
                        claims += 1;
                        if claims == 1 {
                            fs::remove_file(&path)?;
                            if !deleted {
                                fs::write(&beside, "a photo")?;
                                fs::rename(&beside, &path)?;
                            }
                        }
                    }
                    only_plain_files(at)
                });
                match (deleted, replace) {
                    (true, _) => {
                        let saved = result.unwrap();
                        assert_eq!(saved.revision, read(&path).unwrap().revision);
                        assert_eq!((load(&path), claims), (new.clone(), 2));
                    }
                    (false, Replace::Nothing) => assert!(matches!(result, Err(SaveError::Exists))),
                    (false, _) => assert!(matches!(result, Err(SaveError::NotAWorkspace))),
                }
                if !deleted {
                    assert_eq!(fs::read(&path).unwrap(), b"a photo");
                }
                assert_eq!(folder.names(), ["a.vmanager"]);
                fs::remove_file(&path).unwrap();
            }
        }
    }

    /// Without locks either, the last one wins, as always. That is the first one here,
    /// which ends later and may replace any workspace.
    #[test]
    fn a_save_during_a_claim_leaves_one_whole_file() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let (first, second) = (document(50, &folder.0), document(60, &folder.0));
        save_observed(&first, &path, Replace::Any, |at| {
            if at == Step::Fill {
                save_observed(&second, &path, Replace::Any, |at| match at {
                    Step::Lock => Err(io::ErrorKind::Unsupported.into()),
                    _ => Ok(()),
                })
                .unwrap();
            }
            only_plain_files(at)
        })
        .unwrap();
        assert_eq!(load(&path), first);
        assert_eq!(folder.names(), ["a.vmanager"]);
    }

    /// NFS would first give a file that is open another name, and so leave none for an
    /// instant. Only FAT needs it open without a lock.
    #[cfg(target_os = "linux")]
    #[test]
    fn without_locks_the_old_file_is_not_open_when_it_is_replaced() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        save(&document(1, &folder.0), &path, Replace::Nothing).unwrap();
        let is_open = || {
            let files = fs::read_dir("/proc/self/fd").unwrap().flatten();
            let mut paths = files.filter_map(|file| fs::read_link(file.path()).ok());
            paths.any(|open| open == path)
        };
        let is_really_fat = Volume::of(&File::open(&path).unwrap()) == Volume::Fat;
        for code in [libc::EBADF, libc::ENOLCK, libc::EOPNOTSUPP] {
            for counts_as_fat in [false, true] {
                let mut was_open = None;
                save_observed(&document(2, &folder.0), &path, Replace::Any, |at| {
                    match at {
                        Step::Volume if counts_as_fat => return Err(counts_as(FAT)),
                        Step::Lock => return Err(io::Error::from_raw_os_error(code)),
                        Step::Rename => was_open = Some(is_open()),
                        _ => {}
                    }
                    Ok(())
                })
                .unwrap();
                assert_eq!(was_open, Some(counts_as_fat || is_really_fat), "{code}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    const FAT: u32 = 0x4D44;
    #[cfg(target_os = "linux")]
    const NFS: u32 = 0x6969;
    #[cfg(target_os = "linux")]
    const SMB: [u32; 2] = [0xFF53_4D42, 0xFE53_4D42];

    /// NFS version 4 refuses to lock a file that is open for reading only.
    #[test]
    fn files_are_opened_for_writing_to_lock_them_if_that_is_allowed() {
        let folder = Folder::new();
        let path = folder.0.join("lock");
        fs::write(&path, "unchanged").unwrap();
        let write = || open_to_lock(&path).unwrap().write(b"U");
        assert_eq!(write().unwrap(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "Unchanged");

        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        // Some volumes have no permissions, and root needs none.
        if File::options().write(true).open(&path).is_err() {
            assert!(write().is_err());
        }
    }

    /// For [`Step::Volume`].
    #[cfg(target_os = "linux")]
    fn counts_as(magic: u32) -> io::Error {
        io::Error::from_raw_os_error(magic as i32)
    }

    /// Linux cannot replace a file in one step on network volumes while it is open here.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_network_volumes_the_old_file_is_let_go_after_the_last_check() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        save(&document(1, &folder.0), &path, Replace::Nothing).unwrap();
        for magic in [NFS, SMB[0], SMB[1]] {
            let mut steps = Vec::new();
            save_observed(&document(2, &folder.0), &path, Replace::Any, |at| {
                match at {
                    Step::Volume => return Err(counts_as(magic)),
                    Step::Rename | Step::LetGo => {
                        // Until then, other running apps wait.
                        let is_free = File::open(&path)?.try_lock().is_ok();
                        steps.push((at, is_free));
                    }
                    _ => {}
                }
                Ok(())
            })
            .unwrap();
            let expected = [(Step::Rename, false), (Step::LetGo, true)];
            assert_eq!(steps, expected, "{magic:x}");
            assert_eq!(folder.names(), ["a.vmanager"]);
        }
    }

    /// The client of NFS 4.2 changes the time of a file when it is renamed, and that of
    /// SMB shows a wrong one for a while afterwards.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_time_that_changes_with_the_rename_counts_only_on_nfs() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let later = SystemTime::now() + Duration::from_secs(60);
        for (magic, counts) in [(NFS, true), (SMB[1], false), (0, false)] {
            let saved = save_observed(&document(1, &folder.0), &path, Replace::Any, |at| {
                match at {
                    Step::Volume => return Err(counts_as(magic)),
                    // The last moment before the rename.
                    Step::Rename => {
                        let mut files = fs::read_dir(&folder.0)?.flatten();
                        let temporary =
                            files.find(|it| it.path().extension() == Some("tmp".as_ref()));
                        let temporary = temporary.unwrap().path();
                        let file = File::options().write(true).open(temporary)?;
                        file.set_modified(later)?;
                    }
                    _ => {}
                }
                Ok(())
            })
            .unwrap();
            let known = Replace::Known(saved.revision.unwrap());
            assert_eq!(check_target(&path, known).is_ok(), counts, "{magic:x}");
        }

        // What someone else does after that is never taken for ours.
        let saved = save_observed(&document(1, &folder.0), &path, Replace::Any, |at| {
            match at {
                Step::Volume => return Err(counts_as(NFS)),
                Step::SyncFolder => {
                    let mut file = File::options().append(true).open(&path)?;
                    file.write_all(b" ")?;
                }
                _ => {}
            }
            Ok(())
        })
        .unwrap();
        let known = Replace::Known(saved.revision.unwrap());
        assert!(check_target(&path, known).is_err());
    }

    /// Until the new file is safe under its name, FAT under Linux needs the old one.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_fat_the_new_file_is_synced_again_before_the_old_one_is_let_go() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        // The old file, which has no name any more.
        let replaced = format!("{} (deleted)", path.display());
        let is_open = || {
            let files = fs::read_dir("/proc/self/fd").unwrap().flatten();
            let mut paths = files.filter_map(|file| fs::read_link(file.path()).ok());
            paths.any(|path| path.as_os_str() == &*replaced)
        };
        for (exists, has_locks, fails) in [
            (false, true, false),
            (true, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            let _ = fs::remove_file(&path);
            if exists {
                save(&document(1, &folder.0), &path, Replace::Nothing).unwrap();
            }
            let new = document(2, &folder.0);
            let mut after = Vec::new();
            let saved = save_observed(&new, &path, Replace::Any, |at| {
                match at {
                    Step::Volume => return Err(counts_as(FAT)),
                    Step::Lock if !has_locks => return Err(io::ErrorKind::Unsupported.into()),
                    Step::SyncAgain | Step::SyncFolder => {
                        let is_next = File::open(&path)?.try_lock().is_ok();
                        after.push((at, is_open(), is_next));
                        assert_eq!(load(&path), new);
                    }
                    _ => {}
                }
                match fails && at == Step::SyncAgain {
                    true => Err(fail()),
                    false => Ok(()),
                }
            })
            .unwrap();
            // The whole volume may take long, so that others need not wait for it.
            let expected = [
                (Step::SyncAgain, exists, false),
                (Step::SyncFolder, false, true),
            ];
            assert_eq!(after, expected, "{exists} {has_locks}");
            assert_eq!(saved.doubt.is_some(), fails);
            assert_eq!(folder.names(), ["a.vmanager"]);
        }

        // Others do not pay for it.
        save_observed(&document(1, &folder.0), &path, Replace::Any, |at| {
            assert!(at != Step::SyncAgain || Volume::of(&File::open(&path)?) == Volume::Fat);
            Ok(())
        })
        .unwrap();
    }

    /// The test runs itself again as the process that is killed, which stops at the
    /// two moments that only volumes without the better ways have.
    #[test]
    fn a_killed_first_save_can_be_repeated() {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
        };
        const ROLE: &str = "VM_STORE_VICTIM";
        const NAME: &str = "store::tests::a_killed_first_save_can_be_repeated";
        const REACHED: &str = "the moment has come";
        if let Some(role) = std::env::var_os(ROLE) {
            let role = role.into_string().unwrap();
            let (step, folder) = role.split_once(' ').unwrap();
            let folder = Path::new(folder);
            let _ = save_observed(
                &document(50, folder),
                &folder.join("a.vmanager"),
                Replace::Any,
                |at| {
                    if format!("{at:?}") == step {
                        writeln!(io::stdout(), "\n{REACHED}")?;
                        thread::sleep(Duration::from_secs(60)); // It is killed before.
                    }
                    only_plain_files(at)
                },
            );
            panic!("not killed");
        }
        for step in [Step::Claim, Step::Fill] {
            let folder = Folder::new();
            let path = folder.0.join("a.vmanager");
            let mut child = loop {
                let others = USING_LOCKS.lock().unwrap();
                // This test has one folder itself.
                if *others == 1 {
                    break Command::new(std::env::current_exe().unwrap())
                        .env(ROLE, format!("{step:?} {}", folder.0.display()))
                        .args(["--exact", NAME, "--nocapture"])
                        .stdout(Stdio::piped())
                        .spawn()
                        .unwrap();
                }
                drop(others);
                thread::sleep(Duration::from_millis(1));
            };
            let lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let reached = lines.map_while(Result::ok).any(|line| line == REACHED);
            child.kill().unwrap(); // SIGKILL
            child.wait().unwrap();
            assert!(reached, "{step:?}");

            let left = fs::read(&path).unwrap();
            let again = document(3, &folder.0);
            let result = save(&again, &path, Replace::Any);
            if step == Step::Claim {
                // Nobody can tell whose it is.
                assert!(left.is_empty());
                assert!(matches!(result, Err(SaveError::Empty)), "{result:?}");
                assert_eq!(fs::read(&path).unwrap(), b"");
                fs::remove_file(&path).unwrap();
                save(&again, &path, Replace::Nothing).unwrap();
            } else {
                assert_eq!(left.len() as u64, HEAD);
                assert!(document::parse(&left).is_err(), "only a beginning");
                result.unwrap();
            }
            assert_eq!(load(&path), again);
            assert_eq!(folder.names(), ["a.vmanager"]);
        }
    }

    /// Whatever the volume can do. Meant to be run with TMPDIR on others as well.
    #[test]
    fn first_saves_on_this_volume_never_replace_anything() {
        let folder = Folder::new();
        let path = folder.0.join("a.vmanager");
        let new = document(50, &folder.0);
        save(&new, &path, Replace::Nothing).unwrap();
        assert_eq!(load(&path), new);
        let result = save(&document(1, &folder.0), &path, Replace::Nothing);
        assert!(matches!(result, Err(SaveError::Exists)), "{result:?}");
        assert_eq!(load(&path), new);

        fs::remove_file(&path).unwrap();
        let result = save_observed(&new, &path, Replace::Any, |at| match at {
            Step::Rename => fs::write(&path, "a photo"),
            _ => Ok(()),
        });
        assert!(
            matches!(result, Err(SaveError::NotAWorkspace)),
            "{result:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"a photo");

        let documents: Vec<_> = (1..=6).map(|count| document(count, &folder.0)).collect();
        for round in 0..20 {
            fs::remove_file(&path).unwrap();
            let start = std::sync::Barrier::new(documents.len());
            let save = |document| {
                start.wait();
                save(document, &path, Replace::Nothing).is_ok()
            };
            let saved: Vec<_> = std::thread::scope(|scope| {
                let save = &save;
                let running: Vec<_> = documents
                    .iter()
                    .map(|document| scope.spawn(move || save(document)))
                    .collect();
                running.into_iter().map(|run| run.join().unwrap()).collect()
            });
            let first = saved.iter().position(|&saved| saved).expect("one");
            assert_eq!(saved.iter().filter(|&&saved| saved).count(), 1);
            assert_eq!(load(&path), documents[first], "round {round}");
            assert_eq!(folder.names(), ["a.vmanager"]);
        }
    }

    #[test]
    fn unusable_paths_are_refused() {
        let new = document(0, Path::new("/x"));
        for path in ["a.vmanager", "/", "", "/no/such/folder/a.vmanager"] {
            let result = save(&new, Path::new(path), Replace::Any);
            assert!(matches!(result, Err(SaveError::Io(..))), "{path}");
        }
        assert!(matches!(read(Path::new("/")), Err(LoadError::Document(_))));
        assert!(matches!(read(Path::new("/no/file")), Err(LoadError::Io(_))));
    }

    #[test]
    fn the_media_is_found_where_most_of_it_is() {
        let folder = Folder::new();
        let at = |name: &str| folder.0.join(name);
        let photos = |name: &str| {
            fs::create_dir_all(at(name)).unwrap();
            for index in 0..3 {
                let file = File::create(at(name).join(format!("{index}.jpg"))).unwrap();
                file.set_len(index + 1).unwrap();
                file.set_modified(std::time::SystemTime::UNIX_EPOCH)
                    .unwrap();
            }
        };
        let known = |media: &str| {
            let mut document = document(3, &at(media));
            for asset in &mut document.assets {
                let found = crate::survey::look(asset.locator.as_path()).unwrap();
                asset.revision = found.revision;
            }
            document
        };
        photos("project/media");
        let saved = known("project/media");
        save(&saved, &at("project/a.vmanager"), Replace::Nothing).unwrap();
        let root = |path: PathBuf| load(&path).root.unwrap().path;

        // Only the document moved, to a place that has a folder of that name.
        fs::create_dir_all(at("desk/media")).unwrap();
        fs::copy(at("project/a.vmanager"), at("desk/a.vmanager")).unwrap();
        assert_eq!(root(at("desk/a.vmanager")), at("project/media"));
        // Both were copied.
        photos("desk/media");
        assert_eq!(root(at("desk/a.vmanager")), at("desk/media"));
        assert_eq!(root(at("project/a.vmanager")), at("project/media"));
        // A link leads to the same place, so the familiar path is kept.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(at("project"), at("link")).unwrap();
            assert_eq!(root(at("link/a.vmanager")), at("project/media"));
            let linked = known("link/media");
            save(&linked, &at("project/b.vmanager"), Replace::Nothing).unwrap();
            assert_eq!(root(at("project/b.vmanager")), at("link/media"));
        }
        // Both were moved.
        fs::rename(at("project"), at("renamed")).unwrap();
        assert_eq!(root(at("renamed/a.vmanager")), at("renamed/media"));
        // Nothing is left, so the path stays what it was.
        fs::remove_dir_all(at("renamed/media")).unwrap();
        assert_eq!(root(at("renamed/a.vmanager")), at("project/media"));
    }
}

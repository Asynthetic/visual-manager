//! Opening, saving and leaving workspaces.
//!
//! Files are read and written on background threads. At most one question or
//! file panel is on screen, and at most one save runs at a time. Whatever would
//! replace the workspace goes through [`WorkspaceView::leave`], which first deals
//! with unsaved work.

use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc,
        mpsc::{Receiver, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use gpui::{Context, PathPromptOptions, PromptLevel, Task, Window};
use visual_manager_core::{
    document::{Document, DocumentError, EXTENSION},
    geometry::Point,
    history::State,
    identity::{AssetId, Locator, Observation, RelocateError},
    legacy,
    recovery::{self, Abandoned, Origin, Recovery},
    store::{self, LoadError, Replace, SaveError, Saved},
    survey::{self, Known},
    workspace::{Doubts, Presence, Workspace},
};

use crate::{
    pictures,
    platform::TOO_SOON,
    view::{WorkspaceView, plural},
};

/// Unsaved work is copied this long after the first change that has no copy.
pub const BACKUP_DELAY: Duration = Duration::from_secs(5);
/// How long a start may take to compare copies with their files before it offers what
/// has not been compared. One of the disks may not answer.
const COMPARING: Duration = Duration::from_secs(2);

/// Something to do later in the same window, such as what follows once unsaved
/// work is out of the way.
type Then = Box<dyn FnOnce(&mut WorkspaceView, &mut Window, &mut Context<WorkspaceView>)>;

/// The file behind the workspace and what is going on with it.
#[derive(Default)]
pub struct Files {
    file: Option<Origin>,
    /// The version that was opened, until a later one is safe in the same file. This
    /// session may have left a copy of it before.
    base: Option<Origin>,
    kept: Kept,
    /// Counts the workspaces of this window, so that a result that arrives late
    /// is not taken for one of the present workspace.
    workspace: u64,
    /// The save in progress and the contents that it writes.
    saving: Option<(State, Task<()>)>,
    /// What to do after the save in progress, in this order.
    next: VecDeque<Next>,
    /// The panel or question on screen.
    asking: Option<Task<()>>,
    /// What waits until the panel or question on screen is gone.
    waiting: VecDeque<Then>,
    opening: Option<Task<()>>,
    /// What has been read and waits to be shown, for a later choice to empty it.
    /// Whatever will show it owns it.
    read: Weak<RefCell<Option<Read>>>,
    /// Counts what was chosen to replace the workspace or to close the window. Only
    /// the last choice happens.
    choice: u64,
    /// The contents that the user does not want to save, and the choice that they
    /// give way to. If it comes to nothing, they count as edited like before.
    unwanted: Option<(u64, State)>,
    keeper: Option<Keeper>,
    /// Copies from sessions that crashed, newest first.
    abandoned: Vec<Abandoned>,
    /// The copy that the workspace was recovered from.
    recovered: Option<Abandoned>,
    /// Why the last copy could not be written.
    unprotected: Option<String>,
    backup: Option<Task<()>>,
    /// Title and edited marker of the window.
    shown: (String, bool),
}

/// Where the contents are, besides on screen.
#[derive(Default)]
struct Kept {
    /// The contents that need no saving. Without them, the workspace came from a
    /// crash and counts as edited until it is saved.
    saved: Option<State>,
    /// What the last save wrote, for as long as a power failure could undo it.
    doubtful: Option<Arc<Document>>,
    /// The contents of the last copy, or of the one being written, if it refers to the
    /// file as it is now.
    copied: Option<State>,
    /// There may be a copy, whatever is in it.
    has_copy: bool,
}

impl Kept {
    fn is_edited(&self, now: State) -> bool {
        self.saved != Some(now)
    }

    /// The file has the contents and will keep them.
    fn is_safe(&self, now: State) -> bool {
        !self.is_edited(now) && self.doubtful.is_none()
    }

    fn needs_copy(&self, now: State) -> bool {
        !self.is_safe(now) && self.copied != Some(now)
    }
}

enum Next {
    Save(Target, Option<Departure>),
    Leave(Departure),
}

impl Next {
    fn leaves(&self) -> bool {
        matches!(self, Self::Leave(_))
    }
}

/// Replaces the workspace or closes the window, unless something else has been
/// chosen since.
struct Departure {
    choice: u64,
    then: Then,
}

/// Where a save goes.
enum Target {
    /// The file that the workspace was opened from.
    Same,
    Other(PathBuf, Replace),
}

/// What a path turned out to be.
enum Opened {
    Folder(PathBuf),
    Workspace(Box<Ready>),
}

struct Read {
    opened: Opened,
    /// The file of the workspace on screen before anything was read.
    before: Option<Origin>,
}

/// A workspace that has been read completely and only has to be shown.
pub struct Ready {
    pub workspace: Workspace,
    /// For the survey.
    pub known: Vec<Known>,
    /// Files that may have a preview.
    pub images: HashSet<AssetId>,
    pub name: String,
    view: Look,
    file: Option<Origin>,
    /// What could not be translated from the old app.
    remarks: Vec<String>,
    recovered: Option<Abandoned>,
}

#[derive(Clone, Copy)]
enum Look {
    Center(Point, f64),
    Corner(Point, f64),
    Start,
}

/// Missing files that are in another folder now.
struct Moved {
    from: PathBuf,
    to: PathBuf,
    files: Vec<(AssetId, Observation)>,
    /// The folder of the workspace, if it is not where it was.
    root: Option<PathBuf>,
}

/// Writes copies of unsaved work, in the order in which they are ordered.
struct Keeper {
    orders: Option<Sender<Order>>,
    thread: Option<JoinHandle<()>>,
}

enum Order {
    Write(Box<NewCopy>),
    Discard,
    /// With the version of the file that has the same work, if there is one.
    Leave(Option<Origin>),
    /// Work that was based on this version is safe.
    Supersede(Origin),
}

struct NewCopy {
    document: Arc<Document>,
    origin: Option<Origin>,
    /// The copy that the workspace was recovered from. This one replaces it.
    recovered: Option<Abandoned>,
    /// The version whose copies this one replaces as well.
    base: Option<Origin>,
    /// For the result.
    answer: Sender<Result<(), SaveError>>,
}

impl Keeper {
    fn new(mut recovery: Recovery) -> Option<Self> {
        let (sender, orders) = channel();
        let work = move || {
            for order in orders {
                match order {
                    Order::Write(copy) => {
                        let document = Arc::unwrap_or_clone(copy.document);
                        let written = recovery.write(document, copy.origin.as_ref());
                        if written.is_ok() {
                            if let Some(recovered) = &copy.recovered {
                                recovery::forget(recovered);
                            }
                            if let Some(base) = &copy.base {
                                recovery.supersede(base);
                            }
                        }
                        // Nobody listens when the app is about to quit.
                        let _ = copy.answer.send(written);
                    }
                    Order::Discard => recovery.discard(),
                    Order::Leave(saved_as) => recovery.leave(saved_as),
                    Order::Supersede(base) => recovery.supersede(&base),
                }
            }
        };
        let thread = thread::Builder::new().name("vm-recovery".into());
        Some(Self {
            orders: Some(sender),
            thread: Some(thread.spawn(work).ok()?),
        })
    }

    fn order(&self, order: Order) {
        if let Some(orders) = &self.orders {
            // Fails only if the thread has panicked.
            let _ = orders.send(order);
        }
    }
}

impl Drop for Keeper {
    /// Finishes what was ordered. Otherwise the process could end before.
    fn drop(&mut self) {
        self.orders = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reads whatever is at a path. Blocks, so never call it on the main thread.
fn load(path: &Path, empty: Workspace) -> Result<Opened, LoadError> {
    if fs::metadata(path)?.is_dir() {
        return Ok(Opened::Folder(path.into()));
    }
    let contents = store::read(path)?;
    let name = name_of(path);
    let ready = match store::open(&contents) {
        Err(LoadError::Document(DocumentError::NotAWorkspace)) => {
            let folder = contents.path.parent().unwrap_or(Path::new("/"));
            let import = legacy::import(&contents.bytes, folder)?;
            Ready {
                view: import
                    .corner
                    .map_or(Look::Start, |(corner, zoom)| Look::Corner(corner, zoom)),
                remarks: import.report.describe(),
                ..Ready::new(import.document, name, empty)
            }
        }
        document => Ready {
            file: Some(Origin {
                path: contents.path,
                revision: contents.revision,
            }),
            ..Ready::new(document?, name, empty)
        },
    };
    Ok(Opened::Workspace(Box::new(ready)))
}

fn recover(copy: Abandoned, empty: Workspace) -> Result<Opened, LoadError> {
    let (document, file) = recovery::read(&copy)?;
    let name = file
        .as_ref()
        .map_or("Untitled".into(), |file| name_of(&file.path));
    Ok(Opened::Workspace(Box::new(Ready {
        file,
        recovered: Some(copy),
        ..Ready::new(document, name, empty)
    })))
}

impl Ready {
    fn new(document: Document, name: String, mut workspace: Workspace) -> Self {
        let view = document.view;
        workspace.restore(document);
        let images = workspace.catalog().iter();
        let images = images.filter(|(_, asset)| has_pictures(&asset.locator));
        Self {
            known: workspace.known(),
            images: images.map(|(id, _)| id).collect(),
            workspace,
            name,
            view: view.map_or(Look::Start, |view| Look::Center(view.center, view.zoom)),
            file: None,
            remarks: Vec::new(),
            recovered: None,
        }
    }
}

pub fn has_pictures(locator: &Locator) -> bool {
    pictures::supported(locator.as_path())
}

/// The name of a workspace without its extension.
fn name_of(path: &Path) -> String {
    let name = path.file_stem().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

/// Whether a path that comes from the command line names a file to open.
pub fn names_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == EXTENSION || extension == "json")
}

impl WorkspaceView {
    pub fn is_edited(&self) -> bool {
        self.files.kept.is_edited(self.workspace.state())
    }

    pub fn is_saving(&self) -> bool {
        self.files.saving.is_some()
    }

    /// A panel or question is on screen.
    pub fn is_asking(&self) -> bool {
        self.files.asking.is_some()
    }

    /// Something is being read that will replace the workspace.
    pub fn is_opening(&self) -> bool {
        self.files.opening.is_some()
    }

    /// Takes note that another workspace is in the window now.
    pub fn arrived(&mut self, file: Option<Origin>) {
        self.let_go();
        self.files.workspace += 1;
        self.files.base = file.clone();
        self.files.file = file;
        self.files.kept = Kept {
            saved: Some(self.workspace.state()),
            ..Kept::default()
        };
        self.files.next.clear();
        self.files.waiting.clear();
        self.files.saving = None;
        self.files.opening = None;
        self.files.recovered = None;
        self.files.unwanted = None;
    }

    /// The user has chosen to go on without saving what is on screen.
    fn is_unwanted(&self) -> bool {
        self.files.unwanted == Some((self.files.choice, self.workspace.state()))
    }

    /// Keeps the title of the window up to date, and a copy of unsaved work.
    pub fn attend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let edited = self.is_edited();
        let name = match self.name.as_str() {
            "" => "Visual Manager",
            name => name,
        };
        if self.files.shown != (name.into(), edited) {
            self.files.shown = (name.into(), edited);
            window.set_window_title(name);
            window.set_window_edited(edited);
            window.set_document_path(self.files.file.as_ref().map(|file| &*file.path));
        }
        self.discard_unneeded();
        let needs_copy = self.files.kept.needs_copy(self.workspace.state());
        if needs_copy && self.files.backup.is_none() && self.files.keeper.is_some() {
            self.files.backup = Some(cx.spawn(async move |view, cx| {
                cx.background_executor().timer(BACKUP_DELAY).await;
                let _ = view.update(cx, |view, cx| {
                    view.files.backup = None;
                    // Not in the middle of a gesture. The next frame asks again.
                    if view.canvas.is_idle() {
                        view.back_up(cx);
                    }
                    cx.notify();
                });
            }));
        }
    }

    /// If everything has been undone again. A copy would offer work that nobody misses.
    fn discard_unneeded(&mut self) {
        let kept = &self.files.kept;
        if kept.has_copy && kept.is_safe(self.workspace.state()) && !self.is_saving() {
            self.discard_copies();
        }
    }

    fn back_up(&mut self, cx: &mut Context<Self>) {
        let state = self.workspace.state();
        // What is being saved is not safe yet.
        let unsafe_yet = !self.files.kept.is_safe(state) || self.is_saving();
        if unsafe_yet && self.files.keeper.is_some() {
            let document = self
                .workspace
                .snapshot(self.workspace.looks_at(&self.canvas));
            self.copy(Arc::new(document), state, cx);
        }
    }

    /// Replaces the copy by one of a document with these contents.
    fn copy(&mut self, document: Arc<Document>, state: State, cx: &mut Context<Self>) {
        let Some(answer) = self.order_copy(document, state) else {
            return;
        };
        let workspace = self.files.workspace;
        let answer = cx.background_executor().spawn(async move { answer.recv() });
        cx.spawn(async move |view, cx| {
            let Ok(written) = answer.await else { return };
            let _ = view.update(cx, |view, cx| {
                if view.files.workspace != workspace {
                    return;
                }
                match written {
                    Ok(()) => {
                        view.files.unprotected = None;
                        view.files.recovered = None;
                    }
                    Err(error) => {
                        view.files.unprotected = Some(error.to_string());
                        // The next frame starts another attempt, unless only other
                        // contents could be written.
                        if !error.is_about_contents() && view.files.kept.copied == Some(state) {
                            view.files.kept.copied = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The result arrives when the copy has been written, or could not be.
    fn order_copy(
        &mut self,
        document: Arc<Document>,
        state: State,
    ) -> Option<Receiver<Result<(), SaveError>>> {
        let keeper = self.files.keeper.as_ref()?;
        // Once saved, though in doubt, this work stays in a copy until it is safe. Before,
        // the user may still refuse it and go back to the version that was opened.
        let is_saved = self.files.kept.doubtful.is_some();
        let (sender, answer) = channel();
        keeper.order(Order::Write(Box::new(NewCopy {
            document,
            origin: self.files.file.clone(),
            recovered: self.files.recovered.clone(),
            base: self.files.base.clone().filter(|_| is_saved),
            answer: sender,
        })));
        self.files.kept.copied = Some(state);
        self.files.kept.has_copy = true;
        Some(answer)
    }

    /// Why the contents would not survive a crash or power failure at the moment, if so.
    pub fn unprotected(&self) -> Option<&str> {
        let reason = self.files.unprotected.as_deref();
        reason.filter(|_| !self.files.kept.is_safe(self.workspace.state()))
    }

    /// The workspace leaves the screen now, and the user has agreed to that. Nobody
    /// learns how a save in progress ends, or whether a doubtful one lasts, so the
    /// next start compares the copy with the file.
    ///
    /// What is on screen may be the next workspace already.
    pub fn let_go(&mut self) {
        if self.files.keeper.is_none() {
            return self.discard_copies();
        }
        let mut saved_as = None;
        if !self.is_saving() {
            let Some(doubtful) = self.files.kept.doubtful.clone() else {
                return self.discard_copies();
            };
            // Without the changes that the user did not want to save.
            if let Some(saved) = self.files.kept.saved
                && self.files.kept.copied != Some(saved)
            {
                self.order_copy(doubtful, saved);
            }
            self.files.kept.doubtful = None;
            saved_as = self.files.file.clone();
        }
        if let Some(keeper) = &self.files.keeper {
            keeper.order(Order::Leave(saved_as));
        }
        self.files.kept.has_copy = false;
    }

    /// Unsaved work has been saved or is not wanted.
    fn discard_copies(&mut self) {
        if let Some(keeper) = &self.files.keeper {
            keeper.order(Order::Discard);
        }
        if let Some(copy) = self.files.recovered.take() {
            recovery::forget(&copy);
        }
        self.files.kept.copied = None;
        self.files.kept.has_copy = false;
    }

    /// Keeps a copy of unsaved work if the app has to quit without asking, which
    /// happens when macOS logs out.
    pub fn quit(&mut self, cx: &mut Context<Self>) {
        self.release();
        self.discard_unneeded();
        if !self.is_unwanted() || self.is_saving() {
            // Another one beside it if it has been left already.
            if self.files.kept.copied != Some(self.workspace.state()) {
                self.back_up(cx);
            }
        } else if self.files.kept.doubtful.is_some() {
            self.let_go();
        }
        self.files.keeper = None;
    }

    /// Copies unsaved work to `folder` from now on, and offers what an earlier
    /// session has left there unless `quietly`.
    pub fn recover_from(
        &mut self,
        folder: PathBuf,
        quietly: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let work = cx.background_executor().spawn(async move {
            let recovery = Recovery::open(folder)?;
            let abandoned = recovery.abandoned();
            io::Result::Ok((recovery, abandoned))
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = work.await;
            let abandoned = view.update(cx, |view, cx| {
                cx.notify();
                match result {
                    Ok((recovery, abandoned)) => {
                        // At once, whatever becomes of the older copies.
                        view.files.keeper = Keeper::new(recovery);
                        Some(abandoned)
                    }
                    Err(error) => {
                        view.notice =
                            Some(format!("Unsaved work will not survive a crash: {error}"));
                        None
                    }
                }
            });
            let Ok(Some(abandoned)) = abandoned else {
                return;
            };
            let compare = async move { recovery::unsaved(abandoned, COMPARING) };
            let abandoned = cx.background_executor().spawn(compare).await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.files.abandoned = abandoned;
                if !quietly {
                    let offer = |view: &mut Self, window: &mut Window, cx: &mut Context<_>| {
                        view.offer_recovery(window, cx);
                    };
                    view.when_free(Box::new(offer), window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn can_recover(&self) -> bool {
        !self.files.abandoned.is_empty()
    }

    /// Asks what to do with the newest copy from a session that crashed.
    pub fn offer_recovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.files.asking.is_some() {
            return;
        }
        let Some(copy) = self.files.abandoned.first().cloned() else {
            return;
        };
        let detail = format!(
            "Visual Manager ended {} without saving it. The files it shows are not affected.",
            ago(copy.written)
        );
        self.ask(
            "Recover the workspace you were working on?",
            &detail,
            &["Recover", "Not Now", "Delete"],
            window,
            cx,
            move |view, answer, window, cx| match answer {
                0 => {
                    let empty = view.workspace.successor();
                    view.open_with(move || recover(copy, empty), window, cx);
                }
                2 => {
                    view.files.abandoned.retain(|other| *other != copy);
                    recovery::forget(&copy);
                    view.offer_recovery(window, cx);
                }
                _ => {}
            },
        );
    }

    /// Does something as soon as no panel or question is on screen.
    fn when_free(&mut self, then: Then, window: &mut Window, cx: &mut Context<Self>) {
        match self.files.asking {
            Some(_) => self.files.waiting.push_back(then),
            None => then(self, window, cx),
        }
    }

    /// The panel or question on screen is gone, and what it was for is done.
    fn answered(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while self.files.asking.is_none()
            && let Some(then) = self.files.waiting.pop_front()
        {
            then(self, window, cx);
        }
        cx.notify();
    }

    /// Shows a question and does something with the number of the answer. Waits
    /// for one that is on screen already.
    fn ask(
        &mut self,
        question: &str,
        detail: &str,
        answers: &[&str],
        window: &mut Window,
        cx: &mut Context<Self>,
        answered: impl FnOnce(&mut Self, usize, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.files.asking.is_some() {
            let (question, detail) = (question.to_owned(), detail.to_owned());
            let answers: Vec<_> = answers.iter().map(|&answer| answer.to_owned()).collect();
            self.files
                .waiting
                .push_back(Box::new(move |view, window, cx| {
                    let answers: Vec<_> = answers.iter().map(String::as_str).collect();
                    view.ask(&question, &detail, &answers, window, cx, answered);
                }));
            return;
        }
        let answer = window.prompt(PromptLevel::Warning, question, Some(detail), answers, cx);
        self.files.asking = Some(cx.spawn_in(window, async move |view, cx| {
            let answer = answer.await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.files.asking = None;
                if let Ok(answer) = answer {
                    answered(view, answer, window, cx);
                }
                view.answered(window, cx);
            });
        }));
    }

    pub fn explain(&mut self, what: &str, why: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.ask(what, why, &["OK"], window, cx, |_, _, _, _| {});
    }

    /// Takes note that the user has chosen something that replaces the workspace or
    /// closes the window. What was chosen before does not happen any more.
    fn choose_anew(&mut self) -> u64 {
        self.files.choice += 1;
        self.files.opening = None;
        if let Some(read) = self.files.read.upgrade() {
            read.take();
        }
        self.files.choice
    }

    /// Goes on with `then` when nothing would be lost by it. It has to replace the
    /// workspace or to close the window.
    pub fn leave(&mut self, then: Then, window: &mut Window, cx: &mut Context<Self>) {
        if self.files.asking.is_some() {
            return;
        }
        let choice = self.choose_anew();
        self.depart(Departure { choice, then }, window, cx);
    }

    fn depart_when_free(
        &mut self,
        departure: Departure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let depart = |view: &mut Self, window: &mut Window, cx: &mut Context<_>| {
            view.depart(departure, window, cx);
        };
        self.when_free(Box::new(depart), window, cx);
    }

    fn depart(&mut self, departure: Departure, window: &mut Window, cx: &mut Context<Self>) {
        if departure.choice != self.files.choice {
            return;
        }
        self.release();
        // Whether anything is unsaved, and in which file, depends on this save. It
        // was asked for, so it is not cut off either.
        if self.is_saving() {
            if !self.files.next.iter().any(Next::leaves) {
                self.files.next.push_back(Next::Leave(departure));
                return;
            }
            // It waits for the answer instead of the earlier one.
            self.files.next.retain(|next| !next.leaves());
            let question = format!("“{}” is still being saved", self.name);
            let state = self.workspace.state();
            let is_whole = self.files.saving.as_ref().is_some_and(|it| it.0 == state);
            let later = match (is_whole, &self.files.keeper) {
                (true, _) => "",
                (false, Some(_)) => {
                    " If you do not wait, what you have changed since it began is only in a \
                     copy, which is offered at the next start."
                }
                (false, None) => " If you do not wait, what you have changed since is lost.",
            };
            let detail = format!(
                "The disk may be slow or not answer. The file keeps its previous \
                 contents if it cannot be saved completely.{later}"
            );
            return self.ask(
                &question,
                &detail,
                &["Keep Waiting", "Don’t Wait"],
                window,
                cx,
                move |view, answer, window, cx| {
                    if !view.is_saving() {
                        // After what there is to say about the save.
                        let depart = |view: &mut Self, window: &mut Window, cx: &mut Context<_>| {
                            view.depart(departure, window, cx);
                        };
                        view.files.waiting.push_back(Box::new(depart));
                    } else if answer != 1 {
                        view.files.next.push_back(Next::Leave(departure));
                    } else if departure.choice == view.files.choice {
                        view.back_up(cx);
                        (departure.then)(view, window, cx);
                    }
                },
            );
        }
        if !self.is_edited() || self.is_unwanted() {
            return (departure.then)(self, window, cx);
        }
        let question = format!("Save the changes to “{}”?", self.name);
        self.ask(
            &question,
            "Otherwise they are lost. The files shown are not affected either way.",
            &["Save", "Don’t Save", "Cancel"],
            window,
            cx,
            move |view, answer, window, cx| match answer {
                0 => view.save_and(Some(departure), window, cx),
                1 => {
                    // It is also the answer for what was chosen meanwhile.
                    view.files.unwanted = Some((view.files.choice, view.workspace.state()));
                    view.depart(departure, window, cx);
                }
                _ => {}
            },
        );
    }

    pub fn new_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let empty = |view: &mut Self, _: &mut Window, cx: &mut Context<Self>| view.empty(cx);
        self.leave(Box::new(empty), window, cx);
    }

    /// Lets the user choose a folder, a workspace or a canvas of the old app. Where
    /// a panel cannot offer both, it shows files or folders.
    pub fn choose(&mut self, files: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mixed = cx.can_select_mixed_files_and_dirs();
        let options = PathPromptOptions {
            files: files || mixed,
            directories: !files || mixed,
            multiple: false,
            prompt: Some("Open".into()),
        };
        self.pick(options, window, cx, |view, path, window, cx| {
            view.open_path(path, window, cx);
        });
    }

    fn pick(
        &mut self,
        options: PathPromptOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
        picked: impl FnOnce(&mut Self, PathBuf, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.files.asking.is_some() {
            return;
        }
        let (choice, asked) = (cx.prompt_for_paths(options), Instant::now());
        self.files.asking = Some(cx.spawn_in(window, async move |view, cx| {
            let choice = choice.await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.files.asking = None;
                match choice {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            picked(view, path, window, cx);
                        }
                    }
                    Ok(Err(error)) => {
                        view.notice = Some(format!("Could not show the file panel: {error}"));
                    }
                    // Cancelled, or the panel went away.
                    Ok(Ok(None)) | Err(_) => view.explain_no_panel(asked),
                }
                view.answered(window, cx);
            });
        }));
    }

    /// Without this, a command would seem to do nothing at all.
    fn explain_no_panel(&mut self, asked: Instant) {
        if asked.elapsed() < TOO_SOON {
            self.notice = Some(
                "No file panel appeared. The desktop portal may not know the display. \
                 Folders and workspaces can also be opened from the command line."
                    .into(),
            );
        }
    }

    /// Opens a folder, a workspace or a canvas of the old app. The present
    /// workspace stays until the new one has been read.
    pub fn open_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let empty = self.workspace.successor();
        self.open_with(move || load(&path, empty), window, cx);
    }

    fn open_with(
        &mut self,
        load: impl FnOnce() -> Result<Opened, LoadError> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Choosing something else drops this task and its result, also while the
        // result waits for an answer or a save.
        let choice = self.choose_anew();
        let before = self.files.file.clone();
        let work = cx.background_executor().spawn(async move { load() });
        self.files.opening = Some(cx.spawn_in(window, async move |view, cx| {
            let opened = work.await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.files.opening = None;
                match opened {
                    Ok(opened) => {
                        let read = Rc::new(RefCell::new(Some(Read { opened, before })));
                        view.files.read = Rc::downgrade(&read);
                        let show =
                            move |view: &mut Self, window: &mut Window, cx: &mut Context<_>| {
                                if let Some(read) = read.take() {
                                    view.show_read(read, window, cx);
                                }
                            };
                        let then = Box::new(show);
                        view.depart_when_free(Departure { choice, then }, window, cx);
                    }
                    Err(error) => {
                        view.files.unwanted = None; // Nothing takes its place.
                        let why = format!("{error}.");
                        view.explain("The file could not be opened", &why, window, cx);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn show_read(&mut self, read: Read, window: &mut Window, cx: &mut Context<Self>) {
        // If it has been saved since, what was read is outdated.
        if let Opened::Workspace(ready) = &read.opened
            && let (None, Some(file)) = (&ready.recovered, &ready.file)
            && let Some(now) = &self.files.file
            && now.path == file.path
            && self.files.file != read.before
        {
            // The answer about unsaved work holds for the second attempt as well.
            let is_unwanted = self.is_unwanted();
            self.open_path(file.path.clone(), window, cx);
            let now = (self.files.choice, self.workspace.state());
            self.files.unwanted = is_unwanted.then_some(now);
            return;
        }
        self.show(read.opened, window, cx);
    }

    fn show(&mut self, opened: Opened, window: &mut Window, cx: &mut Context<Self>) {
        let ready = match opened {
            Opened::Folder(path) => return self.open(path, cx),
            Opened::Workspace(ready) => *ready,
        };
        let (view, file) = (ready.view, ready.file.clone());
        let (recovered, remarks) = (ready.recovered.clone(), ready.remarks.clone());
        self.restore(ready, cx);
        match view {
            Look::Center(center, zoom) => self.canvas.look_at(center, zoom),
            Look::Corner(corner, zoom) => self.canvas.look_from(corner, zoom),
            Look::Start => {}
        }
        self.arrived(file);
        if let Some(copy) = &recovered {
            self.files.abandoned.retain(|other| other != copy);
            self.files.recovered = recovered;
            self.files.kept.saved = None;
            self.files.kept.has_copy = true;
        }
        if !remarks.is_empty() {
            let why = format!("{} The original file stays as it is.", remarks.join(" "));
            self.explain("Some things look different here", &why, window, cx);
        }
    }

    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_and(None, window, cx);
    }

    pub fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_as_and(None, window, cx);
    }

    fn save_and(&mut self, then: Option<Departure>, window: &mut Window, cx: &mut Context<Self>) {
        match self.files.file {
            Some(_) => self.write(Target::Same, then, window, cx),
            None => self.save_as_and(then, window, cx),
        }
    }

    fn save_as_and(
        &mut self,
        then: Option<Departure>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.files.asking.is_some() || !self.can_save() {
            return;
        }
        self.release();
        // Beside the previous file, or where documents usually are, but not in the
        // folder that is being looked at.
        let beside = self.files.file.as_ref().and_then(|file| file.path.parent());
        let folder = beside.map(Path::to_path_buf).or_else(|| {
            let home = std::env::home_dir()?;
            Some(home.join("Documents"))
        });
        let suggested = format!("{}.{EXTENSION}", self.name.replace(['/', ':'], "-"));
        let folder = folder.unwrap_or_else(|| "/".into());
        let choice = cx.prompt_for_new_path(&folder, Some(&suggested));
        let asked = Instant::now();
        self.files.asking = Some(cx.spawn_in(window, async move |view, cx| {
            let choice = choice.await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.files.asking = None;
                match choice {
                    Ok(Ok(Some(path))) => view.write(chosen(path), then, window, cx),
                    Ok(Err(error)) => {
                        view.notice = Some(format!("Could not show the file panel: {error}"));
                    }
                    Ok(Ok(None)) | Err(_) => view.explain_no_panel(asked),
                }
                view.answered(window, cx);
            });
        }));
    }

    /// There is something to save.
    pub fn can_save(&self) -> bool {
        self.workspace.root().is_some() || !self.workspace.catalog().is_empty()
    }

    fn write(
        &mut self,
        target: Target,
        then: Option<Departure>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.release();
        if self.is_saving() {
            // It has to include what has changed since the one in progress began,
            // and to come before the window closes.
            let next = &mut self.files.next;
            let place = next.iter().position(Next::leaves).unwrap_or(next.len());
            next.insert(place, Next::Save(target, then));
            return;
        }
        let (path, replace) = match (target, &self.files.file) {
            (Target::Other(path, replace), _) => (path, replace),
            (Target::Same, Some(file)) => {
                let known = file.revision.map_or(Replace::Any, Replace::Known);
                (file.path.clone(), known)
            }
            (Target::Same, None) => return,
        };
        let state = self.workspace.state();
        let document = self
            .workspace
            .snapshot(self.workspace.looks_at(&self.canvas));
        let workspace = self.files.workspace;
        let to = path.clone();
        let work = cx.background_executor().spawn(async move {
            let saved = store::save(&document, &to, replace)?;
            // Usually nobody needs it any more, and freeing it takes a moment.
            let doubtful = saved.doubt.is_some().then(|| Arc::new(document));
            // As `store::read` names it, so that the two can be compared.
            Ok((to.canonicalize().unwrap_or(to), saved, doubtful))
        });
        let task = cx.spawn_in(window, async move |view, cx| {
            let result = work.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.files.workspace == workspace {
                    view.files.saving = None;
                    match result {
                        Ok((path, saved, doubtful)) => {
                            view.wrote(path, state, saved, doubtful, then, window, cx);
                        }
                        Err(error) => view.failed(path, error, then, window, cx),
                    }
                    cx.notify();
                }
            });
        });
        self.files.saving = Some((state, task));
        cx.notify();
    }

    /// The document is needed only if the save is in doubt.
    #[allow(clippy::too_many_arguments)]
    fn wrote(
        &mut self,
        path: PathBuf,
        state: State,
        saved: Saved,
        doubtful: Option<Arc<Document>>,
        then: Option<Departure>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.name = name_of(&path);
        // Another file says nothing about the one that was opened.
        self.files.base = self.files.base.take().filter(|base| base.path == path);
        if doubtful.is_none()
            && let (Some(base), Some(keeper)) = (self.files.base.take(), &self.files.keeper)
        {
            keeper.order(Order::Supersede(base));
        }
        self.files.file = Some(Origin {
            path,
            revision: saved.revision,
        });
        // Later changes still have to be saved. If there is a copy, it stays for now,
        // but the next one has to refer to the file as it is now.
        self.files.kept = Kept {
            saved: Some(state),
            doubtful: doubtful.clone(),
            copied: None,
            has_copy: self.files.kept.has_copy,
        };
        // Forces an update of the path that the window stands for.
        self.files.shown = Default::default();
        if !self.is_edited() {
            match doubtful {
                // It stays until the next start has found the work in the file.
                Some(document) => self.copy(document, state, cx),
                None => self.discard_copies(),
            }
        }
        self.notice = saved
            .doubt
            .map(|error| format!("Saved, but a power failure could still undo it: {error}"));
        if let Some(then) = then {
            self.files.next.push_back(Next::Leave(then));
        }
        self.go_on(window, cx);
    }

    /// Does what had to wait for a save.
    fn go_on(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while self.files.saving.is_none()
            && let Some(next) = self.files.next.pop_front()
        {
            match next {
                Next::Save(target, then) => self.write(target, then, window, cx),
                Next::Leave(departure) => self.depart_when_free(departure, window, cx),
            }
        }
    }

    /// The previous file is as it was, and so are the unsaved changes.
    fn failed(
        &mut self,
        path: PathBuf,
        error: SaveError,
        then: Option<Departure>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Another file may still work. Everything else would fail again, or lose
        // the changes.
        self.files.unwanted = None;
        let elsewhere = |next: &Next| matches!(next, Next::Save(Target::Other(..), _));
        self.files.next.retain(elsewhere);
        self.go_on(window, cx);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let (question, detail) = match &error {
            SaveError::Changed => (
                format!("“{name}” has been changed by another program"),
                "Replacing it discards those changes.".into(),
            ),
            SaveError::Exists => (
                format!("“{name}” exists already"),
                "Replacing it discards its contents.".into(),
            ),
            SaveError::TooLarge => (
                format!("“{name}” could not be saved"),
                "The workspace holds more than Visual Manager could open again. Undo the \
                 last step or remove some objects from the canvas, then save again. The \
                 file is as it was, and your changes are still here."
                    .into(),
            ),
            _ => (
                format!("“{name}” could not be saved"),
                format!("{error}. Your changes are still here."),
            ),
        };
        let can_replace = matches!(error, SaveError::Changed | SaveError::Exists);
        let answers: &[&str] = match can_replace {
            true => &["Save As…", "Cancel", "Replace"],
            // It would be too much for any other file as well.
            false if matches!(error, SaveError::TooLarge) => {
                return self.explain(&question, &detail, window, cx);
            }
            false => &["Save As…", "Cancel"],
        };
        let answered = move |view: &mut Self,
                             answer: usize,
                             window: &mut Window,
                             cx: &mut Context<Self>| match answer {
            0 => view.save_as_and(then, window, cx),
            2 => view.write(Target::Other(path, Replace::Any), then, window, cx),
            _ => {}
        };
        self.ask(&question, &detail, answers, window, cx, answered);
    }

    /// The only selected object's file, if it could not be found.
    pub fn lost(&self) -> Option<AssetId> {
        let &[object] = self.canvas.selection().ids() else {
            return None;
        };
        let asset = self.asset(object)?;
        let absent = matches!(self.workspace.presence(asset), Some(Presence::Absent(_)));
        absent.then_some(asset)
    }

    /// Lets the user say where a missing file is now.
    pub fn locate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(asset) = self.lost() else { return };
        let options = PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use This File".into()),
        };
        self.pick(options, window, cx, move |view, path, window, cx| {
            let Some(before) = view.workspace.catalog().get(asset) else {
                return; // Another workspace was opened meanwhile.
            };
            let (before, absent) = (before.locator.clone(), view.workspace.absent());
            let workspace = view.files.workspace;
            let root = view.workspace.root().map(|root| root.path.clone());
            let work = cx.background_executor().spawn(async move {
                let found = survey::look(&path)?;
                let moved = survey::moved_folder(before.as_path(), &path);
                let others = moved.map(|(from, to)| {
                    let absent = absent.into_iter().filter(|known| known.id != asset);
                    let files = survey::moved_files(&from, &to, absent.collect());
                    // Often only a part of it has moved.
                    let is_gone = |root: &PathBuf| {
                        let look = fs::symlink_metadata(root);
                        look.is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                    };
                    Moved {
                        root: root.filter(is_gone),
                        from,
                        to,
                        files,
                    }
                });
                io::Result::Ok((found, others))
            });
            cx.spawn_in(window, async move |view, cx| {
                let result = work.await;
                let _ = view.update_in(cx, |view, window, cx| {
                    if view.files.workspace != workspace {
                        return;
                    }
                    match result {
                        Ok((found, others)) => view.relink(asset, found, others, window, cx),
                        Err(error) => {
                            let why = format!("{error}.");
                            view.explain("The file could not be read", &why, window, cx);
                        }
                    }
                });
            })
            .detach();
        });
    }

    fn relink(
        &mut self,
        asset: AssetId,
        found: Observation,
        others: Option<Moved>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.workspace.relink(asset, found) {
            Ok(()) => {
                self.recheck([asset]);
                self.follow_known(&[asset], cx);
                self.sample_contents(cx);
            }
            Err(RelocateError::LocatorInUse(_)) => {
                let why = "Two different files cannot become one.";
                return self.explain("That file is on the canvas already", why, window, cx);
            }
            Err(RelocateError::UnknownAsset) => return,
        }
        cx.notify();
        let others = others.filter(|moved| !moved.files.is_empty());
        let Some(Moved {
            from,
            to,
            files,
            root,
        }) = others
        else {
            return;
        };
        let question = match files.len() {
            1 => "Another missing file is in the same place".into(),
            count => format!("{count} other missing files are in the same place"),
        };
        let detail = format!(
            "They were in {} and have the same names and sizes in {}.",
            from.display(),
            to.display()
        );
        let workspace = self.files.workspace;
        self.ask(
            &question,
            &detail,
            &["Use Them Too", "Only This One"],
            window,
            cx,
            move |view, answer, _, cx| {
                if answer != 0 || view.files.workspace != workspace {
                    return;
                }
                let mut relinked = Vec::new();
                for (asset, found) in files {
                    // Fails if the file has come to the canvas in another way.
                    if view.workspace.relink(asset, found).is_ok() {
                        relinked.push(asset);
                    }
                }
                view.follow_known(&relinked, cx);
                view.recheck(relinked);
                view.sample_contents(cx);
                if let Some(rest) = root.as_deref().and_then(|r| r.strip_prefix(&from).ok()) {
                    let root = if rest.as_os_str().is_empty() {
                        to
                    } else {
                        to.join(rest)
                    };
                    view.workspace.move_root(root);
                }
                cx.notify();
            },
        );
    }

    /// Asks about files that were held back because another disk seems to be there.
    /// Nothing happens to them without an answer.
    pub fn question_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // What the last survey has found says nothing about a later one.
        let asked = (self.files.workspace, self.workspace.generation());
        let is_current =
            move |view: &Self| (view.files.workspace, view.workspace.generation()) == asked;
        let ask = move |view: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            let Some(doubts) = view.workspace.doubts().filter(|_| is_current(view)) else {
                return;
            };
            let (question, detail, yes) = describe(&doubts);
            // A reflex must not bind the workspace to the wrong files.
            let answers = ["Not Now", yes];
            view.ask(
                &question,
                &detail,
                &answers,
                window,
                cx,
                move |view, answer, _, cx| {
                    if answer == 1 && is_current(view) {
                        view.use_files(cx);
                    }
                },
            );
        };
        self.when_free(Box::new(ask), window, cx);
    }
}

/// The question about files that were held back, its details and the answer that takes
/// them.
fn describe(doubts: &Doubts) -> (String, String, &'static str) {
    let place = doubts.place.display();
    if doubts.fitting > 0 {
        let others = if doubts.is_split {
            " and in other places"
        } else {
            ""
        };
        let (question, fact) = match doubts.fitting {
            1 => (
                "1 saved file is on a disk that may not be the right one".into(),
                format!("It is in {place}, with another time than before"),
            ),
            count => (
                format!("{count} saved files are on a disk that may not be the right one"),
                format!("They are in {place}{others}, with other times than before"),
            ),
        };
        let detail = format!(
            "{fact}, and more files are missing there than are left. Another disk may be \
             connected there. Until you agree, what is saved about the files stays as it was."
        );
        return (question, detail, "Use These Files");
    }
    if doubts.files == 0 {
        let (question, fact) = if doubts.is_all_new {
            let question = format!("None of the saved files are in {place}");
            let fact = format!("It has {}.", plural(doubts.new, "other file"));
            (question, fact)
        } else {
            let (new, verb) = match doubts.new {
                1 => ("1 new file is".into(), "It is"),
                count => (format!("{count} new files are"), "They are"),
            };
            let others = if doubts.is_split {
                " and in other places"
            } else {
                ""
            };
            // A few of the saved ones can be there, too.
            let question = format!("{new} on a disk that may not be the right one");
            (question, format!("{verb} in {place}{others}."))
        };
        let detail = format!(
            "{fact} Another disk may be connected there. If you do not add them, the \
             canvas stays as it was saved."
        );
        return (question, detail, "Add Them");
    }
    let question = match doubts.files {
        1 => "1 file is not the one that was saved".into(),
        count => format!("{count} files are not the ones that were saved"),
    };
    let verb = if doubts.is_split {
        "and other places have"
    } else {
        "has"
    };
    let mut detail = format!(
        "{place} {verb} files with the same names but other contents, sizes or times. Another \
         disk may be connected there, or another program has changed them. If you do not use \
         them, the canvas keeps their places, and what is saved about the files stays as it \
         was."
    );
    match doubts.new {
        0 => {}
        1 => detail.push_str(" 1 new file was left out as well."),
        count => detail.push_str(&format!(" {count} new files were left out as well.")),
    }
    (question, detail, "Use These Files")
}

/// Adds the extension if it is missing. The panel has asked before replacing
/// the name that was entered, but not another one.
fn chosen(path: PathBuf) -> Target {
    if path
        .extension()
        .is_some_and(|extension| extension == EXTENSION)
    {
        return Target::Other(path, Replace::Any);
    }
    let mut name = path.into_os_string();
    name.push(".");
    name.push(EXTENSION);
    Target::Other(name.into(), Replace::Nothing)
}

fn ago(time: SystemTime) -> String {
    let minutes = time.elapsed().unwrap_or_default().as_secs() / 60;
    let plural = |count: u64, unit: &str| match count {
        1 => format!("1 {unit} ago"),
        _ => format!("{count} {unit}s ago"),
    };
    match minutes {
        0 => "just now".into(),
        1..60 => plural(minutes, "minute"),
        60..1440 => plural(minutes / 60, "hour"),
        _ => plural(minutes / 1440, "day"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{Quit, key_bindings, quit},
        view::tests::{Fixture, center, drag, finish, open_view, settle, tiles},
    };
    use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext};
    use serde_json::json;
    use visual_manager_core::geometry::Rect;

    type View = Entity<WorkspaceView>;

    /// A window with the commands of the app that shows a folder or workspace.
    fn open(path: PathBuf, cx: &mut TestAppContext) -> (View, &mut VisualTestContext) {
        cx.update(|cx| cx.bind_keys(key_bindings()));
        let (view, cx) = open_view(Some(path), cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        finish(&view, cx);
        settle(&view, cx);
        (view, cx)
    }

    /// Everything that has to survive being saved.
    fn arrangement(view: &View, cx: &mut VisualTestContext) -> Vec<(PathBuf, Rect)> {
        view.read_with(cx, |view, _| {
            let objects = view.workspace.scene().paint_order();
            let path = |id| view.locator(id).unwrap().as_path().to_path_buf();
            objects.map(|o| (path(o.id), o.bounds)).collect()
        })
    }

    fn move_object(view: &View, index: usize, by: (f32, f32), cx: &mut VisualTestContext) {
        let from = center(view, index, cx);
        drag(cx, MouseButton::Left, from, by);
        let to = from + gpui::point(gpui::px(by.0), gpui::px(by.1));
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    }

    fn edited(view: &View, cx: &mut VisualTestContext) -> bool {
        view.read_with(cx, |view, _| view.is_edited())
    }

    fn save_to(path: &Path, cx: &mut VisualTestContext) {
        cx.simulate_keystrokes("secondary-s");
        let path = path.to_path_buf();
        cx.simulate_new_path_selection(|_| Some(path));
        cx.run_until_parked();
    }

    fn question(cx: &VisualTestContext) -> String {
        cx.pending_prompt().expect("a question").0
    }

    fn answer(answer: &str, cx: &mut VisualTestContext) {
        cx.simulate_prompt_answer(answer);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_saved_workspace_opens_exactly_as_it_was(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(5), Fixture::new(0));
        media.image("a.png");
        let file = elsewhere.0.join("My work.vmanager");
        let (before, look) = {
            let (view, cx) = open(media.0.clone(), cx);
            assert!(!edited(&view, cx), "finding files is not an edit");
            move_object(&view, 1, (230., 90.), cx);
            assert!(edited(&view, cx));
            cx.simulate_keystrokes("secondary-=");
            save_to(&file, cx);
            assert!(!edited(&view, cx));
            assert_eq!(cx.window_title().as_deref(), Some("My work"));
            (
                arrangement(&view, cx),
                view.read_with(cx, |view, _| view.canvas.looks_at()),
            )
        };
        assert_eq!(before.last().unwrap().0, media.0.join("00001"), "raised");

        // Found in another order than before, and with a new file.
        fs::write(media.0.join("00000-new"), "").unwrap();
        let (view, cx) = open(file, cx);
        assert!(!edited(&view, cx));
        let after = arrangement(&view, cx);
        assert_eq!(after.len(), before.len() + 1);
        let kept: Vec<_> = after
            .iter()
            .filter(|(path, _)| !path.ends_with("00000-new"))
            .cloned()
            .collect();
        assert_eq!(kept, before);
        assert_eq!(view.read_with(cx, |view, _| view.canvas.looks_at()), look);
        let status = view.read_with(cx, |view, _| view.workspace.absences());
        assert!(status.is_empty());
    }

    #[gpui::test]
    fn a_file_that_comes_back_is_shown_when_looking_again(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(0), Fixture::new(0));
        media.image("a.png");
        let file = elsewhere.0.join("a.vmanager");
        {
            let (_, cx) = open(media.0.clone(), cx);
            save_to(&file, cx);
        }
        let (at, away) = (media.0.join("a.png"), elsewhere.0.join("a.png"));
        fs::rename(&at, &away).unwrap();
        let (view, cx) = open(file, cx);
        let remark = |view: &View, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.remark(view.workspace.scene().objects()[0].id)
            })
        };
        assert_eq!(remark(&view, cx), Some("missing"));

        fs::rename(away, at).unwrap();
        cx.simulate_keystrokes("secondary-r");
        finish(&view, cx);
        settle(&view, cx);
        assert_eq!(remark(&view, cx), None);
    }

    #[gpui::test]
    fn changes_during_a_save_still_have_to_be_saved(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        move_object(&view, 0, (300., 0.), cx);
        save_to(&file, cx);
        let first = fs::read(&file).unwrap();

        // Both saves and the change come before the first one has finished.
        view.update_in(cx, |view, window, cx| {
            view.save(window, cx);
            assert!(view.is_saving());
            view.canvas.select_all(view.workspace.scene());
            view.workspace.duplicate(&mut view.canvas);
        });
        cx.run_until_parked();
        assert!(edited(&view, cx), "the copies are not in the file");

        view.update_in(cx, |view, window, cx| {
            view.save(window, cx);
            view.workspace.duplicate(&mut view.canvas);
            view.save(window, cx);
        });
        cx.run_until_parked();
        assert!(!edited(&view, cx), "the second save has everything");
        assert!(fs::read(&file).unwrap().len() > first.len());
        let count = tiles(&view, cx);
        assert_eq!(count, 9, "three files with two copies each");
        let (view, cx) = open(file, cx);
        assert_eq!(tiles(&view, cx), count);
    }

    #[gpui::test]
    fn undo_restores_the_saved_state_and_gestures_are_single_steps(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(4), Fixture::new(0));
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&elsewhere.0.join("a.vmanager"), cx);
        let start = arrangement(&view, cx);
        move_object(&view, 0, (300., 200.), cx);
        let moved = arrangement(&view, cx);
        assert_ne!(moved, start);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(arrangement(&view, cx), start);
        assert!(!edited(&view, cx), "back to what was saved");
        cx.simulate_keystrokes("secondary-shift-z");
        assert_eq!(arrangement(&view, cx), moved);
        cx.simulate_keystrokes("secondary-z");

        // Escape leaves nothing to undo.
        let from = center(&view, 0, cx);
        drag(cx, MouseButton::Left, from, (100., 0.));
        cx.simulate_keystrokes("escape");
        cx.simulate_mouse_up(from, MouseButton::Left, Modifiers::default());
        assert!(!edited(&view, cx));

        cx.simulate_keystrokes("secondary-a secondary-d");
        assert_eq!(tiles(&view, cx), 8);
        cx.simulate_keystrokes("backspace");
        assert_eq!(tiles(&view, cx), 4);
        cx.simulate_keystrokes("secondary-z secondary-z");
        assert_eq!(arrangement(&view, cx), start);
        assert!(!edited(&view, cx));
        let files = fs::read_dir(&media.0).unwrap().count();
        assert_eq!(files, 4, "removing an object leaves its file");
    }

    #[gpui::test]
    fn closing_asks_about_unsaved_work(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        move_object(&view, 0, (300., 0.), cx);
        let weak = view.downgrade();

        cx.simulate_keystrokes("secondary-w");
        assert!(question(cx).starts_with("Save the changes"));
        answer("Cancel", cx);
        assert!(edited(&view, cx), "still open");

        // Cancelling the panel cancels closing as well.
        cx.simulate_keystrokes("secondary-w");
        answer("Save", cx);
        cx.simulate_new_path_selection(|_| None);
        cx.run_until_parked();
        assert!(edited(&view, cx));

        cx.simulate_keystrokes("secondary-w");
        answer("Save", cx);
        let to = file.clone();
        cx.simulate_new_path_selection(|_| Some(to));
        cx.run_until_parked();
        assert!(file.exists());
        drop(view);
        cx.run_until_parked();
        assert!(weak.upgrade().is_none(), "closed after saving");
    }

    /// While the window is minimized, macOS sends the command to the app.
    #[gpui::test]
    fn quitting_asks_about_unsaved_work_even_without_an_active_window(cx: &mut TestAppContext) {
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        cx.cx.update(|cx| {
            cx.on_action(|_: &Quit, cx| quit(cx));
        });
        move_object(&view, 0, (300., 0.), cx);
        cx.deactivate_window();
        for _ in 0..2 {
            cx.cx.update(|cx| cx.dispatch_action(&Quit));
            cx.run_until_parked();
            assert!(question(cx).starts_with("Save the changes"));
        }
        answer("Cancel", cx);
        assert!(edited(&view, cx), "still open");
    }

    #[gpui::test]
    fn another_workspace_comes_only_after_the_question(cx: &mut TestAppContext) {
        let (media, other) = (Fixture::new(3), Fixture::new(7));
        let (view, cx) = open(media.0.clone(), cx);
        move_object(&view, 0, (300., 0.), cx);
        let folder = other.0.clone();
        cx.simulate_keystrokes("secondary-o");
        cx.simulate_path_prompt_response(|_| Some(vec![folder]));
        cx.run_until_parked();
        assert_eq!(tiles(&view, cx), 3, "not yet");
        answer("Don’t Save", cx);
        finish(&view, cx);
        assert_eq!(tiles(&view, cx), 7);
        assert!(!edited(&view, cx));

        cx.simulate_keystrokes("secondary-n");
        assert!(!cx.has_pending_prompt(), "nothing to lose");
        assert_eq!(tiles(&view, cx), 0);
    }

    #[gpui::test]
    fn a_file_that_cannot_be_opened_changes_nothing(cx: &mut TestAppContext) {
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        for (name, contents) in [
            (
                "a.vmanager",
                "{\"format\":\"visual-manager-workspace\",\"version\":99}",
            ),
            (
                "b.vmanager",
                "{\"format\":\"visual-manager-workspace\",\"vers",
            ),
            ("c.jpg", "a photo"),
        ] {
            let other = Fixture::new(0);
            let path = other.0.join(name);
            fs::write(&path, contents).unwrap();
            view.update_in(cx, |view, window, cx| {
                view.open_path(path.clone(), window, cx);
            });
            cx.run_until_parked();
            assert_eq!(question(cx), "The file could not be opened", "{name}");
            answer("OK", cx);
            assert_eq!(tiles(&view, cx), 3);
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        }
    }

    #[gpui::test]
    fn saving_never_overwrites_what_another_program_wrote(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        let mut theirs = fs::read(&file).unwrap();
        theirs.push(b'\n');
        fs::write(&file, &theirs).unwrap();

        move_object(&view, 0, (300., 0.), cx);
        cx.simulate_keystrokes("secondary-s");
        cx.run_until_parked();
        assert!(question(cx).contains("changed by another program"));
        answer("Cancel", cx);
        assert_eq!(fs::read(&file).unwrap(), theirs);
        assert!(edited(&view, cx));

        cx.simulate_keystrokes("secondary-s");
        cx.run_until_parked();
        answer("Replace", cx);
        assert_ne!(fs::read(&file).unwrap(), theirs);
        assert!(!edited(&view, cx));

        // A name without the extension may stand for a file that exists.
        move_object(&view, 1, (0., 300.), cx);
        let ours = fs::read(&file).unwrap();
        cx.simulate_keystrokes("secondary-shift-s");
        let bare = elsewhere.0.join("a");
        cx.simulate_new_path_selection(|_| Some(bare));
        cx.run_until_parked();
        assert!(question(cx).contains("exists already"));
        answer("Cancel", cx);
        assert_eq!(fs::read(&file).unwrap(), ours);

        // Media is never replaced, even if the user agrees to it in the panel.
        let photo = elsewhere.0.join("photo.vmanager");
        fs::write(&photo, "pixels").unwrap();
        cx.simulate_keystrokes("secondary-shift-s");
        let chosen = photo.clone();
        cx.simulate_new_path_selection(|_| Some(chosen));
        cx.run_until_parked();
        assert!(question(cx).contains("could not be saved"));
        answer("Cancel", cx);
        assert_eq!(fs::read(&photo).unwrap(), b"pixels");
        assert!(edited(&view, cx));
    }

    #[gpui::test]
    fn work_survives_a_crash_until_it_is_saved(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let folder = elsewhere.0.join("Recovery");
        let copies = || {
            let entries = fs::read_dir(&folder).unwrap().flatten();
            let copies = entries.filter(|e| e.path().extension() == Some(EXTENSION.as_ref()));
            copies.count()
        };
        let recover = |view: &View, cx: &mut VisualTestContext| {
            view.update_in(cx, |view, window, cx| {
                view.recover_from(folder.clone(), false, window, cx);
            });
            cx.run_until_parked();
        };
        let before = {
            let (view, cx) = open(media.0.clone(), cx);
            recover(&view, cx);
            assert!(!cx.has_pending_prompt(), "nothing to recover");
            cx.executor().advance_clock(BACKUP_DELAY * 3);
            cx.run_until_parked();
            move_object(&view, 0, (300., 200.), cx);
            let before = arrangement(&view, cx);
            cx.executor().advance_clock(BACKUP_DELAY);
            cx.run_until_parked();
            // The app ends without a chance to do anything. What was ordered may
            // still be written.
            view.update(cx, |view, _| view.files.keeper = None);
            before
        };
        assert_eq!(copies(), 1);

        let (view, cx) = open_view(None, cx);
        recover(&view, cx);
        assert!(question(cx).starts_with("Recover"));
        answer("Recover", cx);
        finish(&view, cx);
        assert_eq!(arrangement(&view, cx), before);
        assert!(edited(&view, cx), "it has never been saved");
        assert_eq!(copies(), 1, "kept until it is saved");
        let file = elsewhere.0.join("a.vmanager");
        view.update_in(cx, |view, window, cx| view.save(window, cx));
        let to = file.clone();
        cx.simulate_new_path_selection(|_| Some(to));
        cx.run_until_parked();
        assert!(!edited(&view, cx));
        view.update(cx, |view, _| view.files.keeper = None);
        assert_eq!(copies(), 0);
        assert!(file.exists());
    }

    /// Copies of an object with a lot of data from a later version make more than can
    /// be opened again. The file, the unsaved work and its last copy all stay.
    #[gpui::test]
    fn a_workspace_that_could_not_be_opened_again_replaces_nothing(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(1), Fixture::new(0));
        let folder = elsewhere.0.join("Recovery");
        let (file, other) = (
            elsewhere.0.join("a.vmanager"),
            elsewhere.0.join("b.vmanager"),
        );
        {
            let (view, cx) = open(media.0.clone(), cx);
            save_to(&file, cx);
            let _ = view;
        }
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        value["objects"][0]["later"] = vec![json!([]); 1_100_000].into();
        fs::write(&file, value.to_string()).unwrap();
        let bytes = fs::read(&file).unwrap();

        let (view, cx) = open(file.clone(), cx);
        view.update_in(cx, |view, window, cx| {
            view.recover_from(folder.clone(), true, window, cx);
        });
        cx.run_until_parked();
        // The keeper writes in a thread of its own, and its answer is waited for.
        let back_up = |view: &View, cx: &mut VisualTestContext| {
            cx.executor().allow_parking();
            view.update(cx, |view, cx| view.back_up(cx));
            cx.run_until_parked();
        };
        let copy = || {
            let entries = fs::read_dir(&folder).unwrap().flatten().map(|e| e.path());
            let mut copies = entries.filter(|path| path.extension() == Some(EXTENSION.as_ref()));
            let copy = copies.next().expect("a copy");
            assert_eq!(copies.next(), None);
            fs::read(copy).unwrap()
        };
        move_object(&view, 0, (300., 200.), cx);
        back_up(&view, cx);
        assert!(view.read_with(cx, |view, _| view.unprotected().is_none()));
        let kept = copy();

        view.update(cx, |view, cx| {
            view.canvas.select_all(view.workspace.scene());
            assert!(view.workspace.duplicate(&mut view.canvas));
            cx.notify();
        });
        back_up(&view, cx);
        view.read_with(cx, |view, _| {
            assert!(view.unprotected().is_some());
            let tried = view.files.kept.copied == Some(view.workspace.state());
            assert!(tried, "the same contents would be refused again and again");
        });
        assert!(copy() == kept, "the last one that could be written");

        // Save, Save As and closing all end in the same explanation.
        let refused = |view: &View, cx: &mut VisualTestContext| {
            let (question, detail) = cx.pending_prompt().expect("an explanation");
            assert!(question.contains("could not be saved"), "{question}");
            assert!(detail.contains("Undo the last step"), "{detail}");
            answer("OK", cx);
            assert!(!cx.has_pending_prompt());
            assert!(edited(view, cx));
            assert!(fs::read(&file).unwrap() == bytes);
            assert!(copy() == kept);
        };
        view.update_in(cx, |view, window, cx| view.save(window, cx));
        cx.run_until_parked();
        refused(&view, cx);
        view.update_in(cx, |view, window, cx| view.save_as(window, cx));
        let to = other.clone();
        cx.simulate_new_path_selection(|_| Some(to));
        cx.run_until_parked();
        refused(&view, cx);
        assert!(!other.exists());
        view.update_in(cx, |view, window, cx| {
            let never = |_: &mut WorkspaceView, _: &mut Window, _: &mut Context<_>| {
                panic!("closed with unsaved work")
            };
            view.leave(Box::new(never), window, cx);
        });
        cx.run_until_parked();
        answer("Save", cx);
        refused(&view, cx);

        // What it says helps.
        view.update_in(cx, |view, window, cx| {
            assert!(view.workspace.undo(&mut view.canvas));
            view.save(window, cx);
        });
        cx.run_until_parked();
        assert!(!edited(&view, cx));
        assert!(!cx.has_pending_prompt());
        store::open(&store::read(&file).unwrap()).expect("it opens again");
        view.update(cx, |view, _| view.files.keeper = None);
        assert_eq!(Recovery::open(folder.clone()).unwrap().abandoned(), []);
    }

    #[gpui::test]
    fn quitting_without_a_question_keeps_a_copy(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let folder = elsewhere.0.join("Recovery");
        let (view, cx) = open(media.0.clone(), cx);
        view.update_in(cx, |view, window, cx| {
            view.recover_from(folder.clone(), false, window, cx);
        });
        cx.run_until_parked();
        move_object(&view, 0, (300., 200.), cx);
        let before = arrangement(&view, cx);
        cx.cx.update(|cx| cx.shutdown()); // As when macOS logs out.
        let left = Recovery::open(folder).unwrap().abandoned();
        let (document, origin) = recovery::read(&left[0]).unwrap();
        assert_eq!(document.objects.len(), before.len());
        assert_eq!(document.objects.last().unwrap().bounds, before[2].1);
        assert!(origin.is_none());
    }

    #[gpui::test]
    fn missing_files_keep_their_place_and_can_be_located(cx: &mut TestAppContext) {
        let elsewhere = Fixture::new(0);
        let old = elsewhere.0.join("old");
        fs::create_dir(&old).unwrap();
        for index in 0..4 {
            fs::write(old.join(format!("{index}.txt")), "x".repeat(index)).unwrap();
        }
        let file = elsewhere.0.join("a.vmanager");
        let before = {
            let (view, cx) = open(old.clone(), cx);
            move_object(&view, 2, (300., 200.), cx);
            save_to(&file, cx);
            arrangement(&view, cx)
        };
        // Two files go to another folder, where one has changed since.
        let new = elsewhere.0.join("new");
        fs::create_dir(&new).unwrap();
        for name in ["1.txt", "2.txt", "3.txt"] {
            fs::rename(old.join(name), new.join(name)).unwrap();
        }
        fs::write(new.join("3.txt"), "something else").unwrap();

        let (view, cx) = open(file, cx);
        assert_eq!(arrangement(&view, cx), before, "nothing is dropped");
        view.update(cx, |view, cx| {
            let missing = visual_manager_core::survey::Absence::Missing;
            assert_eq!(view.workspace.absences()[&missing], 3);
            let objects = view.workspace.scene().objects();
            let first = objects
                .iter()
                .find(|o| view.locator(o.id).unwrap().as_path().ends_with("1.txt"));
            let first = first.unwrap().id;
            assert_eq!(view.remark(first), Some("missing"));
            view.canvas.select([first].into_iter().collect());
            assert!(view.lost().is_some());
            cx.notify();
        });
        view.update_in(cx, |view, window, cx| view.locate(window, cx));
        let found = new.join("1.txt");
        cx.simulate_path_prompt_response(|_| Some(vec![found]));
        cx.run_until_parked();
        assert_eq!(question(cx), "Another missing file is in the same place");
        answer("Use Them Too", cx);
        let after = arrangement(&view, cx);
        let bounds = |list: &[(PathBuf, Rect)]| list.iter().map(|x| x.1).collect::<Vec<_>>();
        assert_eq!(bounds(&after), bounds(&before));
        let in_new = after.iter().filter(|(path, _)| path.starts_with(&new));
        assert_eq!(
            in_new.count(),
            2,
            "the changed file is not taken for the old"
        );
        assert!(edited(&view, cx));
    }

    #[gpui::test]
    fn a_canvas_of_the_old_app_is_only_read(cx: &mut TestAppContext) {
        let (project, elsewhere) = (Fixture::new(0), Fixture::new(0));
        project.image("a.png");
        let item = |id: &str, kind: &str, path: &str, x: f64| {
            json!({"id": id, "type": kind, "filePath": path, "x": x, "y": 40.0,
                   "width": 160.0, "height": 90.0})
        };
        let mut items = vec![
            item("1", "image", "a.png", 20.),
            item("2", "video", "b.mp4", 90.),
        ];
        items[0]["crop"] = json!({"top": 10, "right": 0, "bottom": 0, "left": 0});
        let canvas = json!({"items": items, "viewport": {"x": 30, "y": 10, "zoom": 2}});
        let original = serde_json::to_vec_pretty(&canvas).unwrap();
        let old = project.0.join("canvas.json");
        fs::write(&old, &original).unwrap();

        let (view, cx) = open(old.clone(), cx);
        let detail = cx.pending_prompt().unwrap().1;
        assert!(detail.contains("1 cropped item"), "{detail}");
        assert!(detail.contains("1 video"), "{detail}");
        answer("OK", cx);
        settle(&view, cx);
        view.read_with(cx, |view, _| {
            let bounds: Vec<_> = view
                .workspace
                .scene()
                .paint_order()
                .map(|o| o.bounds)
                .collect();
            assert_eq!(bounds[0], Rect::new(20., 30., 160., 100.));
            assert_eq!(bounds[1], Rect::new(90., 40., 160., 90.));
            let screen = view.canvas.camera().project(bounds[0]);
            assert_eq!(screen, Rect::new(100., 80., 320., 200.));
        });
        assert_eq!(tiles(&view, cx), 2, "the rest of the folder stays out");

        let saved = elsewhere.0.join("new.vmanager");
        save_to(&saved, cx);
        assert!(saved.exists());
        assert_eq!(fs::read(&old).unwrap(), original);
    }

    // Found by an independent review. Each failed before its fix.

    /// Save As while the previous save is still being written.
    #[gpui::test]
    fn save_as_goes_to_the_chosen_file_even_during_a_save(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let (a, b) = (
            elsewhere.0.join("a.vmanager"),
            elsewhere.0.join("b.vmanager"),
        );
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&a, cx);
        move_object(&view, 0, (300., 0.), cx);
        cx.simulate_keystrokes("secondary-shift-s"); // The panel is on screen and not modal.
        let to = b.clone();
        view.update_in(cx, |view, window, cx| {
            view.save(window, cx); // Command S, on a slow disk.
            view.canvas.select_all(view.workspace.scene());
            view.workspace.duplicate(&mut view.canvas); // Only meant for b.
            // What the panel's task does with the answer.
            view.files.asking = None;
            view.write(chosen(to), None, window, cx);
        });
        cx.run_until_parked();
        let count = |path: &Path| {
            let document = store::open(&store::read(path).unwrap()).unwrap();
            document.objects.len()
        };
        assert!(
            b.exists(),
            "b was never written; a has {} objects",
            count(&a)
        );
        assert_eq!(count(&a), 3);
    }

    /// The same through the real panel, over many schedules.
    #[gpui::test(iterations = 40)]
    fn save_as_through_the_panel_during_a_save(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(2), Fixture::new(0));
        let (a, b) = (
            elsewhere.0.join("a.vmanager"),
            elsewhere.0.join("b.vmanager"),
        );
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&a, cx);
        move_object(&view, 0, (300., 0.), cx);
        cx.simulate_keystrokes("secondary-shift-s");
        view.update_in(cx, |view, window, cx| view.save(window, cx));
        let to = b.clone();
        cx.simulate_new_path_selection(|_| Some(to));
        cx.run_until_parked();
        assert!(b.exists(), "the chosen file was never written");
    }

    /// Only a subfolder has moved; the folder of the workspace is still there.
    #[gpui::test]
    fn locating_a_moved_subfolder_keeps_the_folder_of_the_workspace(cx: &mut TestAppContext) {
        let place = Fixture::new(0);
        let media = place.0.join("media");
        let archive = place.0.join("archive");
        for (name, text) in [
            ("keep.txt", "keep"),
            ("sub/1.txt", "1"),
            ("sub/2.txt", "22"),
        ] {
            let path = media.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::create_dir(&archive).unwrap();
        fs::write(archive.join("unrelated.txt"), "not in the workspace").unwrap();
        let file = place.0.join("a.vmanager");
        {
            let (_view, cx) = open(media.clone(), cx);
            save_to(&file, cx);
        }
        fs::rename(media.join("sub"), archive.join("sub")).unwrap();
        let (view, cx) = open(file.clone(), cx);
        view.update(cx, |view, cx| {
            let objects = view.workspace.scene().objects();
            let first = objects
                .iter()
                .find(|o| view.locator(o.id).unwrap().as_path().ends_with("1.txt"));
            let first = first.unwrap().id;
            view.canvas.select([first].into_iter().collect());
            cx.notify();
        });
        view.update_in(cx, |view, window, cx| view.locate(window, cx));
        let found = archive.join("sub/1.txt");
        cx.simulate_path_prompt_response(|_| Some(vec![found]));
        cx.run_until_parked();
        answer("Use Them Too", cx);
        let root = view.read_with(cx, |view, _| view.workspace.root().unwrap().path.clone());
        cx.simulate_keystrokes("secondary-s");
        cx.run_until_parked();
        let (view, cx) = open(file, cx);
        let shown: Vec<_> = arrangement(&view, cx)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert!(
            !shown.contains(&archive.join("unrelated.txt")),
            "root {root:?}, shows {shown:?}"
        );
        assert_eq!(root, media);
    }

    /// Replaces the files of a folder with others of the same names, taken later. The
    /// first has something else in it as well.
    fn swap_disk(media: &Path) {
        for entry in fs::read_dir(media).unwrap() {
            let path = entry.unwrap().path();
            let later = fs::metadata(&path).unwrap().modified().unwrap();
            let later = later + Duration::from_secs(3600);
            fs::write(&path, "another card in the same reader").unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(later).unwrap();
        }
    }

    /// A workspace with four files, whose folder then holds others.
    fn on_another_disk(place: &Fixture, cx: &mut TestAppContext) -> (PathBuf, PathBuf) {
        let (media, file) = (place.0.join("media"), place.0.join("a.vmanager"));
        fs::create_dir(&media).unwrap();
        for index in 0..4 {
            fs::write(media.join(format!("{index}.txt")), "x".repeat(index + 1)).unwrap();
        }
        let (_view, cx) = open(media.clone(), cx);
        save_to(&file, cx);
        swap_disk(&media);
        (media, file)
    }

    fn assets(file: &Path) -> serde_json::Value {
        let text = fs::read(file).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&text).unwrap();
        saved["assets"].clone()
    }

    #[gpui::test]
    fn a_saved_workspace_knows_what_its_files_contain(cx: &mut TestAppContext) {
        let place = Fixture::new(0);
        let (_, file) = on_another_disk(&place, cx);
        let assets = assets(&file);
        let assets = assets.as_array().unwrap();
        assert_eq!(assets.len(), 4);
        assert!(
            assets
                .iter()
                .all(|asset| asset["content"]["sum"].is_string())
        );
    }

    #[gpui::test]
    fn another_disk_is_asked_about_and_not_now_changes_nothing(cx: &mut TestAppContext) {
        let place = Fixture::new(0);
        let (media, file) = on_another_disk(&place, cx);
        fs::write(media.join("new.txt"), "x").unwrap();
        let before = assets(&file);
        let (view, cx) = open(file.clone(), cx);
        let (text, detail) = cx.pending_prompt().expect("a question");
        assert_eq!(text, "4 files are not the ones that were saved");
        assert!(detail.contains(&*media.to_string_lossy()), "{detail}");
        assert!(detail.contains("1 new file was left out"), "{detail}");
        answer("Not Now", cx);

        assert!(!edited(&view, cx));
        assert_eq!(tiles(&view, cx), 4);
        view.read_with(cx, |view, _| {
            let object = view.workspace.scene().objects()[0].id;
            assert_eq!(view.remark(object), Some("another file"));
            let status = view.status();
            assert!(status.ends_with(" · 4 replaced by other files · 1 new file left out"));
        });
        // Other work can be saved meanwhile.
        move_object(&view, 1, (300., 200.), cx);
        cx.simulate_keystrokes("secondary-s");
        cx.run_until_parked();
        assert!(!edited(&view, cx));
        assert_eq!(assets(&file), before);

        // Asked once for each look.
        assert!(!cx.has_pending_prompt());
        cx.simulate_keystrokes("secondary-r");
        settle(&view, cx);
        assert_eq!(question(cx), "4 files are not the ones that were saved");
    }

    #[gpui::test]
    fn using_the_files_of_another_disk_is_an_edit(cx: &mut TestAppContext) {
        let place = Fixture::new(0);
        let (_, file) = on_another_disk(&place, cx);
        let before = assets(&file);
        let (view, cx) = open(file.clone(), cx);
        answer("Use These Files", cx);
        assert!(edited(&view, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.workspace.doubts(), None);
            assert!(!view.status().contains("replaced"));
        });
        cx.simulate_keystrokes("secondary-s");
        cx.run_until_parked();
        let after = assets(&file);
        assert_ne!(after, before);
        assert!(
            after[0]["content"].is_object(),
            "of the files that were agreed to"
        );
        let (view, cx) = open(file, cx);
        assert!(!cx.has_pending_prompt());
        assert!(view.read_with(cx, |view, _| view.workspace.absences().is_empty()));
    }

    #[gpui::test]
    fn a_disk_without_any_of_the_files_adds_nothing_unasked(cx: &mut TestAppContext) {
        let place = Fixture::new(0);
        let (media, file) = on_another_disk(&place, cx);
        for index in 0..4 {
            let to = media.join(format!("other-{index}.txt"));
            fs::rename(media.join(format!("{index}.txt")), to).unwrap();
        }
        let (view, cx) = open(file, cx);
        let (text, detail) = cx.pending_prompt().expect("a question");
        assert_eq!(
            text,
            format!("None of the saved files are in {}", media.display())
        );
        assert!(detail.starts_with("It has 4 other files. "), "{detail}");
        assert_eq!(tiles(&view, cx), 4);
        answer("Add Them", cx);
        assert_eq!(tiles(&view, cx), 8);
        assert!(edited(&view, cx));
    }

    #[test]
    fn the_question_about_other_files_says_no_more_than_is_known() {
        let doubts = |files, new, is_split, is_all_new| Doubts {
            files,
            new,
            fitting: 0,
            place: "/card".into(),
            is_split,
            is_all_new,
        };
        let says = |doubts, question: &str, detail: &str| {
            let (asked, details, _) = describe(&doubts);
            assert_eq!(asked, question);
            assert!(details.starts_with(detail), "{details}");
        };
        let held = "21 files are not the ones that were saved";
        says(doubts(21, 0, false, false), held, "/card has files with");
        let everywhere = "/card and other places have files with";
        says(doubts(21, 0, true, false), held, everywhere);
        let none = "None of the saved files are in /card";
        says(doubts(0, 5, false, true), none, "It has 5 other files. ");
        let some = "5 new files are on a disk that may not be the right one";
        says(doubts(0, 5, false, false), some, "They are in /card. ");
        let everywhere = "They are in /card and in other places. ";
        says(doubts(0, 5, true, false), some, everywhere);
        let one = "1 new file is on a disk that may not be the right one";
        says(doubts(0, 1, false, false), one, "It is in /card. ");
        let fitting = |fitting, is_split| Doubts {
            fitting,
            ..doubts(0, 0, is_split, false)
        };
        let some = "4 saved files are on a disk that may not be the right one";
        says(
            fitting(4, false),
            some,
            "They are in /card, with other times",
        );
        let everywhere = "They are in /card and in other places, with other times";
        says(fitting(4, true), some, everywhere);
        let one = "1 saved file is on a disk that may not be the right one";
        says(fitting(1, false), one, "It is in /card, with another time");
    }

    /// A copy of a few of the files that has lost their times. Nothing is held or new.
    #[gpui::test]
    fn files_that_fit_on_a_disk_in_doubt_are_asked_about_until_the_user_agrees(
        cx: &mut TestAppContext,
    ) {
        let place = Fixture::new(0);
        let (media, file) = (place.0.join("media"), place.0.join("a.vmanager"));
        fs::create_dir(&media).unwrap();
        let write = |index: usize| {
            let path = media.join(format!("{index}.txt"));
            fs::write(&path, "x".repeat(index + 1)).unwrap();
            path
        };
        for index in 0..5 {
            write(index);
        }
        {
            let (_view, cx) = open(media.clone(), cx);
            save_to(&file, cx);
        }
        let before = assets(&file);
        fs::rename(&media, place.0.join("away")).unwrap();
        fs::create_dir(&media).unwrap();
        for index in 0..2 {
            let copy = fs::File::options().write(true).open(write(index)).unwrap();
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
            copy.set_modified(time).unwrap();
        }

        let asked = "2 saved files are on a disk that may not be the right one";
        {
            let (view, cx) = open(file.clone(), cx);
            assert_eq!(question(cx), asked);
            answer("Not Now", cx);
            assert!(!edited(&view, cx) && !cx.has_pending_prompt());
            let status = view.read_with(cx, |view, _| view.status());
            let remark = "2 on a disk that is not confirmed";
            assert!(status.contains(remark), "{status}");
        }
        let (view, cx) = open(file.clone(), cx);
        assert_eq!(question(cx), asked);
        answer("Use These Files", cx);
        assert!(edited(&view, cx) && !cx.has_pending_prompt());
        cx.simulate_keystrokes("secondary-s");
        cx.run_until_parked();
        let after = assets(&file);
        assert_ne!(after[0], before[0]);
        assert_eq!(after[4], before[4]);
        let (_view, cx) = open(file, cx);
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn the_question_about_another_disk_waits_for_one_on_screen(cx: &mut TestAppContext) {
        let place = Fixture::new(0);
        let (_, file) = on_another_disk(&place, cx);
        let (view, cx) = open(file, cx);
        answer("Not Now", cx);
        view.update_in(cx, |view, window, cx| {
            view.explain("Something else", "It came first.", window, cx);
        });
        cx.run_until_parked();
        for _ in 0..2 {
            view.update(cx, |view, cx| view.survey(view.workspace.known(), cx));
            settle(&view, cx);
        }
        assert_eq!(question(cx), "Something else");
        answer("OK", cx);
        // The first of the two looks is out of date.
        assert_eq!(question(cx), "4 files are not the ones that were saved");
        answer("Not Now", cx);
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn an_answer_about_an_earlier_look_does_nothing(cx: &mut TestAppContext) {
        let place = Fixture::new(0);
        let (_, file) = on_another_disk(&place, cx);
        let (view, cx) = open(file, cx);
        assert_eq!(question(cx), "4 files are not the ones that were saved");
        view.update(cx, |view, cx| view.survey(view.workspace.known(), cx));
        settle(&view, cx);
        answer("Use These Files", cx);
        assert!(!edited(&view, cx));
        assert_eq!(question(cx), "4 files are not the ones that were saved");
        answer("Use These Files", cx);
        assert!(edited(&view, cx));
    }

    /// Opening the file that is being edited, and saving when asked.
    #[gpui::test]
    fn opening_the_same_file_shows_what_was_just_saved(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        move_object(&view, 0, (300., 0.), cx);
        let moved = arrangement(&view, cx);
        let again = file.clone();
        view.update_in(cx, |view, window, cx| view.open_path(again, window, cx));
        cx.run_until_parked();
        answer("Save", cx);
        finish(&view, cx);
        let shown = arrangement(&view, cx);
        // The consequence: the next save claims that another program interfered.
        move_object(&view, 1, (0., 300.), cx);
        cx.simulate_keystrokes("secondary-s");
        cx.run_until_parked();
        let asked = cx.pending_prompt();
        assert_eq!(shown, moved, "stale contents; the next save asks {asked:?}");
    }

    /// Undo back to the last saved state while a newer state is being written.
    #[gpui::test]
    fn undoing_during_a_save_is_an_unsaved_change(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        let start = arrangement(&view, cx);
        move_object(&view, 0, (300., 0.), cx);
        let left = view.update_in(cx, |view, window, cx| {
            view.save(window, cx);
            view.workspace.undo(&mut view.canvas);
            let left = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = left.clone();
            // What closing the window does, without closing it.
            view.leave(Box::new(move |_, _, _| flag.set(true)), window, cx);
            left.get()
        });
        cx.run_until_parked();
        let saved = store::open(&store::read(&file).unwrap()).unwrap();
        let shown = start.iter().map(|x| x.1).collect::<Vec<_>>();
        let on_disk = saved.objects.iter().map(|o| o.bounds).collect::<Vec<_>>();
        assert!(
            !left || shown == on_disk,
            "closed without a question; the file has the undone move"
        );
    }

    /// A save fails while the question about closing is on screen.
    #[gpui::test]
    fn a_failed_save_does_not_take_over_a_question_on_screen(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        fs::write(&file, "changed by another program").unwrap();
        move_object(&view, 0, (300., 0.), cx);
        let left = Rc::new(std::cell::Cell::new(false));
        let flag = left.clone();
        view.update_in(cx, |view, window, cx| {
            view.leave(Box::new(move |_, _, _| flag.set(true)), window, cx);
            view.save(window, cx); // Command S does not ask what is on screen.
        });
        cx.run_until_parked();
        assert!(question(cx).starts_with("Save the changes"));
        let asking = |view: &View, cx: &mut VisualTestContext| {
            view.read_with(cx, |v, _| v.files.asking.is_some())
        };
        assert!(asking(&view, cx));
        answer("Don’t Save", cx);
        assert!(left.get(), "the answer had no effect");
        assert!(
            question(cx).contains("changed by another program"),
            "it only waited"
        );
    }

    /// The folder comes from the command line as it was typed.
    #[gpui::test]
    fn a_relative_folder_can_be_saved_and_opened(cx: &mut TestAppContext) {
        let elsewhere = Fixture::new(0);
        let file = elsewhere.0.join("a.vmanager");
        {
            let (view, cx) = open("src".into(), cx);
            move_object(&view, 0, (300., 0.), cx);
            save_to(&file, cx);
            assert!(!edited(&view, cx), "the app says that it is saved");
        }
        let (view, cx) = open(file, cx);
        assert!(tiles(&view, cx) > 0, "{:?}", cx.pending_prompt());
    }

    /// Command S, another change, close, "Don't Save": the first save was asked for.
    #[gpui::test(iterations = 40)]
    fn dont_save_does_not_cancel_an_earlier_save(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        let before = fs::read(&file).unwrap();
        move_object(&view, 0, (300., 0.), cx);
        view.update_in(cx, |view, window, cx| {
            view.save(window, cx);
            view.canvas.select_all(view.workspace.scene());
            view.workspace.duplicate(&mut view.canvas);
            view.leave(Box::new(|view, _, cx| view.empty(cx)), window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Don’t Save");
        cx.run_until_parked();
        assert_ne!(
            fs::read(&file).unwrap(),
            before,
            "what Command S was pressed for is lost"
        );
    }

    /// A second Command S must not cancel closing.
    #[gpui::test]
    fn saving_twice_does_not_cancel_closing(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        move_object(&view, 0, (300., 0.), cx);
        let left = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = left.clone();
        view.update_in(cx, |view, window, cx| {
            view.save(window, cx);
            view.leave(Box::new(move |_, _, _| flag.set(true)), window, cx);
            view.save(window, cx);
        });
        cx.run_until_parked();
        assert!(
            left.get() || cx.has_pending_prompt(),
            "neither closed nor asked"
        );
    }

    /// Opened work that arrives while a panel is open is not dropped silently.
    #[gpui::test]
    fn a_recovered_copy_that_could_not_be_shown_is_offered_again(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let folder = elsewhere.0.join("Recovery");
        let mut earlier = Recovery::open(folder.clone()).unwrap();
        earlier.write(Document::new(), None).unwrap();
        drop(earlier);
        let (view, cx) = open(media.0.clone(), cx);
        move_object(&view, 0, (300., 0.), cx);
        view.update_in(cx, |view, window, cx| {
            view.recover_from(folder.clone(), false, window, cx)
        });
        cx.run_until_parked();
        answer("Recover", cx);
        answer("Cancel", cx); // Of "Save the changes?"
        let offered = view.read_with(cx, |view, _| view.can_recover());
        assert!(
            offered,
            "the menu item is gone although the copy is still there"
        );
    }

    /// Whoever only starts the app from the Finder is never asked.
    #[gpui::test]
    fn work_that_was_not_offered_is_a_click_away(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let folder = elsewhere.0.join("Recovery");
        let mut earlier = Recovery::open(folder.clone()).unwrap();
        earlier.write(Document::new(), None).unwrap();
        drop(earlier);
        let (view, cx) = open(media.0.clone(), cx);
        view.update_in(cx, |view, window, cx| {
            view.recover_from(folder.clone(), true, window, cx)
        });
        cx.run_until_parked();
        assert!(
            !cx.has_pending_prompt(),
            "it was started for something else"
        );
        let button = cx.debug_bounds("RECOVER").expect("a button");
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        answer("Delete", cx);
        assert!(cx.debug_bounds("RECOVER").is_none());
    }

    /// Work that crashes have left, and workspaces beside it. They are told apart by
    /// how far they are zoomed in.
    struct Crashed {
        folder: Fixture,
        copies: PathBuf,
    }

    impl Crashed {
        /// The last one is the newest.
        fn new(zooms: &[f64]) -> Self {
            let folder = Fixture::new(0);
            let copies = folder.0.join("Recovery");
            for &zoom in zooms {
                let mut earlier = Recovery::open(copies.clone()).unwrap();
                earlier.write(zoomed(zoom), None).unwrap();
            }
            Self { folder, copies }
        }

        fn paths(&self) -> Vec<PathBuf> {
            let entries = fs::read_dir(&self.copies).unwrap().flatten();
            let paths = entries.map(|entry| entry.path());
            let copies = paths.filter(|path| path.extension() == Some(EXTENSION.as_ref()));
            copies.collect()
        }

        fn workspace(&self, zoom: f64) -> PathBuf {
            let path = self.folder.0.join(format!("{zoom}.vmanager"));
            store::save(&zoomed(zoom), &path, Replace::Nothing).unwrap();
            path
        }

        /// Copies unsaved work to the folder from now on.
        fn keep(&self, view: &View, cx: &mut VisualTestContext) {
            let copies = self.copies.clone();
            view.update_in(cx, |view, window, cx| {
                view.recover_from(copies, false, window, cx)
            });
            cx.run_until_parked();
        }

        fn offer(&self, view: &View, cx: &mut VisualTestContext) {
            self.keep(view, cx);
            assert!(question(cx).starts_with("Recover"));
        }
    }

    fn zoomed(zoom: f64) -> Document {
        let center = Point { x: 0., y: 0. };
        Document {
            view: Some(visual_manager_core::document::View { center, zoom }),
            ..Document::new()
        }
    }

    fn zoom(view: &View, cx: &mut VisualTestContext) -> f64 {
        finish(view, cx);
        view.read_with(cx, |view, _| view.canvas.camera().zoom())
    }

    fn start_opening(view: &View, path: &Path, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            view.open_path(path.into(), window, cx)
        });
    }

    /// A workspace may have been read by the time that the question is answered, or
    /// not. The answer is the later wish.
    #[gpui::test(iterations = 10)]
    fn recovering_wins_over_a_workspace_that_was_being_opened(cx: &mut TestAppContext) {
        for is_read in [true, false] {
            let crashed = Crashed::new(&[2.]);
            let (view, cx) = open_view(None, cx);
            crashed.offer(&view, cx);
            start_opening(&view, &crashed.workspace(3.), cx);
            if is_read {
                cx.run_until_parked();
            }
            answer("Recover", cx);
            assert_eq!(zoom(&view, cx), 2., "read before: {is_read}");
            assert!(edited(&view, cx), "it has never been saved");
            assert!(!cx.has_pending_prompt());
            view.read_with(cx, |view, _| {
                assert!(view.files.file.is_none() && view.files.recovered.is_some());
                assert!(!view.can_recover() && !view.is_opening());
            });
            assert_eq!(crashed.paths().len(), 1, "kept until it is saved");
        }
    }

    #[gpui::test(iterations = 10)]
    fn what_was_being_opened_is_shown_if_nothing_is_recovered(cx: &mut TestAppContext) {
        for (chosen, left) in [("Not Now", 1), ("Delete", 0)] {
            for is_read in [true, false] {
                let crashed = Crashed::new(&[2.]);
                let (view, cx) = open_view(None, cx);
                crashed.offer(&view, cx);
                start_opening(&view, &crashed.workspace(3.), cx);
                if is_read {
                    cx.run_until_parked();
                }
                answer(chosen, cx);
                assert_eq!(zoom(&view, cx), 3., "{chosen}, read before: {is_read}");
                assert!(!edited(&view, cx) && !cx.has_pending_prompt());
                assert_eq!(crashed.paths().len(), left);
                view.read_with(cx, |view, _| assert_eq!(view.can_recover(), left > 0));
            }
        }
    }

    /// Two copies, a workspace that has been read, and unsaved changes. Each is asked
    /// about once, and only what was refused is gone.
    #[gpui::test(iterations = 10)]
    fn recovering_asks_about_everything_once(cx: &mut TestAppContext) {
        let crashed = Crashed::new(&[4., 2.]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        move_object(&view, 0, (300., 0.), cx);
        crashed.offer(&view, cx);
        start_opening(&view, &crashed.workspace(3.), cx);
        cx.run_until_parked();
        answer("Delete", cx);
        assert!(question(cx).starts_with("Recover"), "the other copy");
        answer("Recover", cx);
        assert!(question(cx).starts_with("Save the changes"));
        assert_eq!(tiles(&view, cx), 3, "nothing has been replaced yet");
        answer("Cancel", cx);
        assert!(!cx.has_pending_prompt() && edited(&view, cx));
        assert_eq!(tiles(&view, cx), 3);
        view.read_with(cx, |view, _| {
            assert!(view.files.read.upgrade().is_none(), "it still takes memory");
        });
        assert_eq!(crashed.paths().len(), 1);

        view.update_in(cx, |view, window, cx| view.offer_recovery(window, cx));
        answer("Recover", cx);
        answer("Don’t Save", cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(zoom(&view, cx), 4.);
        assert!(edited(&view, cx));
    }

    #[gpui::test]
    fn a_copy_that_cannot_be_read_is_said_to_be_and_stays(cx: &mut TestAppContext) {
        let crashed = Crashed::new(&[2.]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        crashed.offer(&view, cx);
        start_opening(&view, &crashed.workspace(3.), cx);
        cx.run_until_parked();
        fs::write(&crashed.paths()[0], "damaged").unwrap();
        answer("Recover", cx);
        assert_eq!(question(cx), "The file could not be opened");
        answer("OK", cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(tiles(&view, cx), 3, "what was there is still there");
        assert!(view.read_with(cx, |view, _| view.can_recover() && !view.is_opening()));
        assert_eq!(crashed.paths().len(), 1);
    }

    /// The menu can be used while a question is on screen.
    #[gpui::test]
    fn recovery_is_not_offered_twice_at_once(cx: &mut TestAppContext) {
        let crashed = Crashed::new(&[2.]);
        let (view, cx) = open_view(None, cx);
        // Looking for copies takes a moment, and something may be on screen by then.
        view.update_in(cx, |view, window, cx| {
            view.explain("Something else", "", window, cx);
            view.recover_from(crashed.copies.clone(), false, window, cx);
        });
        cx.run_until_parked();
        answer("OK", cx);
        assert!(question(cx).starts_with("Recover"));
        view.update_in(cx, |view, window, cx| view.offer_recovery(window, cx));
        answer("Delete", cx);
        assert!(!cx.has_pending_prompt(), "about a copy that is gone");
    }

    /// The same with the file panel instead of the question, and with a save that the
    /// first workspace has to wait for.
    #[gpui::test(iterations = 10)]
    fn the_last_workspace_that_was_chosen_is_shown(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let (first, second) = (folder.workspace(3.), folder.workspace(4.));
        let (view, cx) = open_view(None, cx);
        view.update_in(cx, |view, window, cx| {
            view.choose(true, window, cx);
            view.open_path(first.clone(), window, cx);
        });
        cx.run_until_parked();
        assert_eq!(zoom(&view, cx), 1., "it waits for the panel");
        cx.simulate_path_prompt_response(|_| Some(vec![second.clone()]));
        cx.run_until_parked();
        assert_eq!(zoom(&view, cx), 4.);

        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&folder.folder.0.join("a.vmanager"), cx);
        view.update_in(cx, |view, window, cx| {
            // A save that takes until the second one has been chosen.
            let state = view.workspace.state();
            view.files.saving = Some((state, cx.spawn(async |_, _| std::future::pending().await)));
            view.open_path(first.clone(), window, cx);
        });
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.open_path(second.clone(), window, cx);
            // The first one is next in line, and the second one has not been read.
            view.files.saving = None;
            view.go_on(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(zoom(&view, cx), 4.);
        assert!(!cx.has_pending_prompt());
    }

    /// The disk is full once; the work must be copied as soon as it is possible.
    #[gpui::test]
    fn a_failed_copy_is_tried_again(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let folder = elsewhere.0.join("Recovery");
        let (view, cx) = open(media.0.clone(), cx);
        view.update_in(cx, |view, window, cx| {
            view.recover_from(folder.clone(), false, window, cx)
        });
        cx.run_until_parked();
        use std::os::unix::fs::PermissionsExt;
        let mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o500);
        move_object(&view, 0, (300., 0.), cx);
        cx.executor().advance_clock(BACKUP_DELAY);
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(300)); // The thread fails.
        mode(0o700);
        for _ in 0..20 {
            cx.executor().advance_clock(BACKUP_DELAY);
            cx.run_until_parked();
        }
        std::thread::sleep(Duration::from_millis(500));
        let copies = fs::read_dir(&folder)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension() == Some(EXTENSION.as_ref()))
            .count();
        assert_eq!(
            copies, 1,
            "100 seconds later there is still no copy, and no notice"
        );
    }

    /// Whoever chooses a second workspace during a slow save and goes on waiting for
    /// it still gets that one.
    #[gpui::test]
    fn waiting_for_a_save_keeps_what_was_chosen_last(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let workspaces = [3., 4.].map(|zoom| folder.workspace(zoom));
        let media = Fixture::new(3);
        for patience in ["Keep Waiting", "Don’t Wait"] {
            let (view, cx) = open(media.0.clone(), cx);
            save_to(&folder.folder.0.join(format!("{patience}.vmanager")), cx);
            view.update_in(cx, |view, _, cx| {
                let state = view.workspace.state();
                let hangs = cx.spawn(async |_, _| std::future::pending().await);
                view.files.saving = Some((state, hangs));
            });
            for path in &workspaces {
                start_opening(&view, path, cx);
                cx.run_until_parked();
            }
            assert!(question(cx).ends_with("is still being saved"));
            answer(patience, cx);
            if patience == "Keep Waiting" {
                assert_eq!(tiles(&view, cx), 3);
                view.update_in(cx, |view, window, cx| {
                    view.files.saving = None;
                    view.go_on(window, cx);
                });
                cx.run_until_parked();
            }
            assert_eq!(zoom(&view, cx), 4., "{patience}");
            assert!(!cx.has_pending_prompt());
        }
    }

    /// A disk that never answers must not keep the window open for good.
    #[gpui::test]
    fn closing_need_not_wait_for_a_save(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&elsewhere.0.join("a.vmanager"), cx);
        let left = std::rc::Rc::new(std::cell::Cell::new(0));
        view.update_in(cx, |view, window, cx| {
            // A save that hangs.
            let state = view.workspace.state();
            view.files.saving = Some((state, cx.spawn(async |_, _| std::future::pending().await)));
            for _ in 0..2 {
                let left = left.clone();
                view.leave(
                    Box::new(move |_, _, _| left.set(left.get() + 1)),
                    window,
                    cx,
                );
            }
        });
        cx.run_until_parked();
        assert_eq!(left.get(), 0);
        answer("Don’t Wait", cx);
        assert_eq!(left.get(), 1);
    }

    /// A save that does not end by itself.
    fn hang(view: &View, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, _, cx| {
            let state = view.workspace.state();
            view.files.saving = Some((state, cx.spawn(async |_, _| std::future::pending().await)));
        });
    }
    fn io_failure() -> SaveError {
        SaveError::Io("write the file", io::Error::other("the disk is gone"))
    }

    /// Save (to go on to A), edit meanwhile, choose B, which cannot be read, "Don't Save".
    #[gpui::test]
    fn not_saving_for_something_that_cannot_be_opened_loses_nothing(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let a = folder.workspace(3.);
        let bad = folder.folder.0.join("bad.vmanager");
        fs::write(&bad, "damaged").unwrap();
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&folder.folder.0.join("w.vmanager"), cx);
        move_object(&view, 0, (300., 0.), cx);
        start_opening(&view, &a, cx);
        cx.run_until_parked();
        assert!(question(cx).starts_with("Save the changes"));
        cx.simulate_prompt_answer("Save");
        // The save is in progress. Another edit, and another choice.
        for _ in 0..10_000 {
            if view.read_with(cx, |v, _| v.is_saving()) {
                break;
            }
            assert!(cx.executor().tick());
        }
        assert!(
            view.read_with(cx, |v, _| v.is_saving() && !v.is_asking()),
            "reachable by the menu"
        );
        view.update_in(cx, |view, window, cx| {
            view.canvas.select_all(view.workspace.scene());
            view.workspace.duplicate(&mut view.canvas);
            view.open_path(bad.clone(), window, cx);
        });
        cx.run_until_parked();
        let mut asked = Vec::new();
        while let Some((q, _)) = cx.pending_prompt() {
            answer(
                if q.starts_with("Save") {
                    "Don’t Save"
                } else {
                    "OK"
                },
                cx,
            );
            asked.push(q);
        }
        assert_eq!(
            tiles(&view, cx),
            6,
            "the unsaved copies are still on screen; {asked:?}"
        );
        assert!(
            edited(&view, cx),
            "unsaved work counts as saved after {asked:?}"
        );
    }

    /// Question about closing, Command S, "Don't Save", and then that save fails.
    #[gpui::test]
    fn not_saving_while_a_save_fails_loses_nothing(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        let file = folder.folder.0.join("w.vmanager");
        save_to(&file, cx);
        move_object(&view, 0, (300., 0.), cx);
        view.update_in(cx, |view, window, cx| {
            view.leave(Box::new(|view, _, cx| view.empty(cx)), window, cx);
        });
        hang(&view, cx); // Command S.
        answer("Don’t Save", cx);
        view.update_in(cx, |view, window, cx| {
            view.files.saving = None;
            view.failed(file.clone(), io_failure(), None, window, cx);
        });
        cx.run_until_parked();
        let said = cx.pending_prompt().unwrap();
        answer("Cancel", cx);
        assert_eq!(tiles(&view, cx), 3, "still on screen");
        assert!(
            edited(&view, cx),
            "counts as saved although it says {said:?}"
        );
    }

    /// Closing twice during a save; it fails while "Keep Waiting / Don't Wait" is shown.
    #[gpui::test]
    fn a_save_that_failed_behind_a_question_is_told_first(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        let file = folder.folder.0.join("w.vmanager");
        save_to(&file, cx);
        move_object(&view, 0, (300., 0.), cx);
        hang(&view, cx);
        for _ in 0..2 {
            view.update_in(cx, |view, window, cx| {
                view.leave(Box::new(|view, _, cx| view.empty(cx)), window, cx);
            });
        }
        assert!(question(cx).ends_with("is still being saved"));
        view.update_in(cx, |view, window, cx| {
            view.files.saving = None;
            view.failed(file.clone(), io_failure(), None, window, cx);
        });
        cx.run_until_parked();
        answer("Don’t Wait", cx);
        assert!(
            tiles(&view, cx) == 3 || cx.has_pending_prompt(),
            "the work is gone, and nobody said that saving had failed"
        );
    }

    /// The same, but the save works and there was an edit after it began.
    #[gpui::test]
    fn what_was_changed_during_a_save_is_asked_about(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let (a, b) = (folder.workspace(3.), folder.workspace(4.));
        let file = folder.folder.0.join("w.vmanager");
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        move_object(&view, 0, (300., 0.), cx);
        let before = view.read_with(cx, |v, _| v.workspace.state());
        hang(&view, cx);
        start_opening(&view, &a, cx);
        cx.run_until_parked();
        view.update(cx, |view, _| {
            view.canvas.select_all(view.workspace.scene());
            view.workspace.duplicate(&mut view.canvas);
        });
        start_opening(&view, &b, cx);
        cx.run_until_parked();
        assert!(question(cx).ends_with("is still being saved"));
        view.update_in(cx, |view, window, cx| {
            view.files.saving = None;
            let saved = Saved {
                revision: None,
                bytes: 1,
                doubt: None,
            };
            view.wrote(file.clone(), before, saved, None, None, window, cx);
        });
        cx.run_until_parked();
        assert!(
            edited(&view, cx),
            "the copies are not saved, and nothing is being saved"
        );
        answer("Don’t Wait", cx);
        assert!(
            tiles(&view, cx) == 6 || cx.has_pending_prompt(),
            "dropped without a question"
        );
    }

    /// A file is being read; the user chooses New instead, and "Save".
    #[gpui::test]
    fn a_new_workspace_wins_over_one_that_is_still_being_read(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let a = folder.workspace(3.);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&folder.folder.0.join("w.vmanager"), cx);
        move_object(&view, 0, (300., 0.), cx);
        view.update_in(cx, |view, window, cx| {
            view.open_path(a.clone(), window, cx);
            view.new_workspace(window, cx);
        });
        cx.run_until_parked();
        answer("Save", cx);
        assert_eq!(
            zoom(&view, cx),
            1.,
            "A is shown although New was chosen after it"
        );
    }

    /// Open A during a save, then New (or close), and go on waiting.
    #[gpui::test]
    fn waiting_for_a_save_keeps_the_last_choice_of_any_kind(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let a = folder.workspace(3.);
        let media = Fixture::new(3);
        let mut wrong = Vec::new();
        for new_first in [false, true] {
            let (view, cx) = open(media.0.clone(), cx);
            save_to(&folder.folder.0.join(format!("w{new_first}.vmanager")), cx);
            hang(&view, cx);
            let new = |view: &View, cx: &mut VisualTestContext| {
                view.update_in(cx, |v, w, cx| v.new_workspace(w, cx))
            };
            if new_first {
                new(&view, cx);
            }
            start_opening(&view, &a, cx);
            cx.run_until_parked();
            if !new_first {
                new(&view, cx);
            }
            answer("Keep Waiting", cx);
            view.update_in(cx, |view, window, cx| {
                view.files.saving = None;
                view.go_on(window, cx);
            });
            cx.run_until_parked();
            let got = zoom(&view, cx);
            if got != if new_first { 3. } else { 1. } {
                wrong.push((new_first, got));
            }
        }
        assert!(
            wrong.is_empty(),
            "(New chosen first, zoom shown): {wrong:?}"
        );
    }

    /// Command S, and at once the same file is opened again.
    #[gpui::test(iterations = 50)]
    fn a_file_that_is_saved_and_opened_at_once_shows_what_was_saved(cx: &mut TestAppContext) {
        let (media, elsewhere) = (Fixture::new(3), Fixture::new(0));
        let file = elsewhere.0.join("a.vmanager");
        let (view, cx) = open(media.0.clone(), cx);
        save_to(&file, cx);
        move_object(&view, 0, (300., 0.), cx);
        let moved = arrangement(&view, cx);
        view.update_in(cx, |view, window, cx| {
            view.save(window, cx);
            view.open_path(file.clone(), window, cx);
        });
        cx.run_until_parked();
        finish(&view, cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(
            arrangement(&view, cx),
            moved,
            "shows what the file held before the save"
        );
    }

    /// Command S on a slow disk, Command O for the same file, an edit, "Don't Save".
    /// What was read is outdated, so it is read again, but nobody is asked again.
    #[gpui::test]
    fn not_saving_is_answered_once_and_keeps_the_copy_until_then(cx: &mut TestAppContext) {
        for crashes in [false, true] {
            let folder = Crashed::new(&[]);
            let media = Fixture::new(3);
            let (view, cx) = open(media.0.clone(), cx);
            folder.keep(&view, cx);
            let file = folder.folder.0.join("w.vmanager");
            save_to(&file, cx);
            let file = file.canonicalize().unwrap();
            let state = view.read_with(cx, |view, _| view.workspace.state());
            hang(&view, cx);
            start_opening(&view, &file, cx);
            cx.run_until_parked();
            move_object(&view, 0, (300., 0.), cx);
            cx.executor().advance_clock(BACKUP_DELAY);
            cx.run_until_parked();
            for _ in 0..200 {
                if folder.paths().len() == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(folder.paths().len(), 1);
            view.update_in(cx, |view, window, cx| {
                view.files.saving = None;
                let saved = Saved {
                    revision: None,
                    bytes: 1,
                    doubt: None,
                };
                view.wrote(file.clone(), state, saved, None, None, window, cx);
            });
            cx.run_until_parked();
            assert!(question(cx).starts_with("Save the changes"));
            cx.simulate_prompt_answer("Don’t Save");
            if crashes {
                assert!(edited(&view, cx));
                view.update(cx, |view, _| view.files.keeper = None);
                assert_eq!(folder.paths().len(), 1, "nothing has replaced the work");
                continue;
            }
            cx.run_until_parked();
            assert!(!cx.has_pending_prompt(), "asked twice");
            assert!(!edited(&view, cx));
            view.update(cx, |view, _| view.files.keeper = None);
            assert_eq!(folder.paths().len(), 0);
        }
    }

    /// The choice came to nothing, and then macOS logs out.
    #[gpui::test]
    fn work_that_stayed_after_all_is_copied_before_quitting(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        folder.keep(&view, cx);
        let file = folder.folder.0.join("w.vmanager");
        save_to(&file, cx);
        move_object(&view, 0, (300., 0.), cx);
        view.update_in(cx, |view, window, cx| view.new_workspace(window, cx));
        hang(&view, cx);
        answer("Don’t Save", cx);
        view.update_in(cx, |view, window, cx| {
            view.files.saving = None;
            view.failed(file.clone(), io_failure(), None, window, cx);
        });
        cx.run_until_parked();
        answer("Cancel", cx);
        view.update(cx, |view, cx| view.quit(cx));
        assert_eq!(folder.paths().len(), 1);
    }

    /// Whatever happens next in the same session.
    #[gpui::test]
    fn not_waiting_leaves_a_copy_for_the_next_start(cx: &mut TestAppContext) {
        for closes in [false, true] {
            let folder = Crashed::new(&[]);
            let media = Fixture::new(3);
            let (view, cx) = open(media.0.clone(), cx);
            folder.keep(&view, cx);
            save_to(&folder.folder.0.join("w.vmanager"), cx);
            hang(&view, cx);
            // The last edit is made too late for any copy but the one of leaving.
            move_object(&view, 0, (300., 0.), cx);
            for _ in 0..2 {
                match closes {
                    true => cx.simulate_keystrokes("secondary-w"),
                    false => view.update_in(cx, |view, window, cx| view.new_workspace(window, cx)),
                }
            }
            answer("Don’t Wait", cx);
            if !closes {
                assert_eq!(tiles(&view, cx), 0);
                view.update_in(cx, |view, window, cx| view.new_workspace(window, cx));
                cx.run_until_parked();
            }
            view.update(cx, |view, _| view.files.keeper = None);
            assert_eq!(folder.paths().len(), 1, "closes: {closes}");
        }
    }

    #[gpui::test]
    fn not_waiting_says_what_is_lost(cx: &mut TestAppContext) {
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        for moves in [false, true] {
            hang(&view, cx);
            if moves {
                move_object(&view, 0, (300., 0.), cx);
            }
            for _ in 0..2 {
                view.update_in(cx, |view, window, cx| view.new_workspace(window, cx));
            }
            let (_, detail) = cx.pending_prompt().unwrap();
            assert_eq!(detail.contains("what you have changed since"), moves);
            answer("Keep Waiting", cx);
            view.update(cx, |view, _| view.files.next.clear());
        }
    }

    /// The same as the first, with work that was recovered after a crash.
    #[gpui::test]
    fn not_saving_keeps_the_copy_until_something_else_is_shown(cx: &mut TestAppContext) {
        let crashed = Crashed::new(&[2.]);
        let a = crashed.workspace(3.);
        let bad = crashed.folder.0.join("bad.vmanager");
        fs::write(&bad, "damaged").unwrap();
        let (view, cx) = open_view(None, cx);
        crashed.offer(&view, cx);
        answer("Recover", cx);
        assert_eq!(zoom(&view, cx), 2.);
        assert!(edited(&view, cx));
        // A was chosen during a save, which has just succeeded for an earlier state.
        start_opening(&view, &a, cx);
        cx.run_until_parked();
        assert!(question(cx).starts_with("Save the changes"));
        start_opening(&view, &bad, cx);
        cx.run_until_parked();
        answer("Don’t Save", cx);
        assert_eq!(question(cx), "The file could not be opened");
        answer("OK", cx);
        assert_eq!(zoom(&view, cx), 2., "still on screen");
        let closed = Rc::new(std::cell::Cell::new(false));
        let flag = closed.clone();
        view.update_in(cx, |view, window, cx| {
            view.leave(Box::new(move |_, _, _| flag.set(true)), window, cx)
        });
        assert_eq!(
            (closed.get(), crashed.paths().len()),
            (false, 1),
            "closed without a question, copies left"
        );
    }

    /// Saves what is on screen, to a disk that cannot say whether it will last.
    fn save_in_doubt(view: &View, file: &Path, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            let state = view.workspace.state();
            let document = snapshot(view);
            let saved = Saved {
                doubt: Some(io::Error::other("the folder could not be synced")),
                ..store::save(&document, file, Replace::Any).unwrap()
            };
            let doubtful = Some(Arc::new(document));
            // As a save does, which matters where the temporary folder is behind a link.
            let file = file.canonicalize().unwrap();
            view.wrote(file, state, saved, doubtful, None, window, cx);
        });
        cx.run_until_parked();
    }

    fn snapshot(view: &WorkspaceView) -> Document {
        view.workspace
            .snapshot(view.workspace.looks_at(&view.canvas))
    }

    fn wait_for_copies(cx: &mut VisualTestContext) {
        cx.executor().advance_clock(BACKUP_DELAY);
        cx.run_until_parked();
    }

    /// As a crash, but what was ordered is still written.
    fn crash(view: &View, cx: &mut VisualTestContext) {
        view.update(cx, |view, _| view.files.keeper = None);
    }

    impl Crashed {
        /// Whether the next start offers anything. It is not accepted.
        fn is_offered(&self, cx: &mut TestAppContext) -> bool {
            let (view, cx) = open_view(None, cx);
            self.keep(&view, cx);
            let is_offered = cx.has_pending_prompt();
            if is_offered {
                assert!(question(cx).starts_with("Recover"));
                answer("Not Now", cx);
            }
            crash(&view, cx);
            is_offered
        }

        /// The only copy.
        fn copy(&self) -> Document {
            let paths = self.paths();
            assert_eq!(paths.len(), 1, "{paths:?}");
            let written = SystemTime::now();
            let path = paths[0].clone();
            recovery::read(&Abandoned { path, written }).unwrap().0
        }
    }

    /// A power failure may still bring the old file back, whatever happens in the app.
    #[gpui::test]
    fn a_doubtful_save_keeps_a_copy_through_undo_and_closing(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let media = Fixture::new(3);
        let file = folder.folder.0.join("w.vmanager");
        let (old, saved) = {
            let (view, cx) = open(media.0.clone(), cx);
            folder.keep(&view, cx);
            save_to(&file, cx);
            let old = fs::read(&file).unwrap();
            move_object(&view, 0, (300., 0.), cx);
            save_in_doubt(&view, &file, cx);
            let saved = view.read_with(cx, |view, _| snapshot(view));
            move_object(&view, 1, (0., 300.), cx);
            wait_for_copies(cx);
            view.update(cx, |view, cx| {
                assert!(view.workspace.undo(&mut view.canvas));
                cx.notify();
            });
            assert!(!edited(&view, cx));
            wait_for_copies(cx);
            view.update(cx, |view, _| view.let_go());
            crash(&view, cx);
            (old, saved)
        };
        assert_eq!(folder.copy().objects, saved.objects);
        let new = fs::read(&file).unwrap();
        fs::write(&file, old).unwrap();
        assert!(folder.is_offered(cx), "the old file is back");
        assert_eq!(folder.paths().len(), 1);
        fs::write(&file, new).unwrap();
        assert!(!folder.is_offered(cx), "the file has all of it");
        assert_eq!(folder.paths().len(), 0);
    }

    /// Also if there was none before, and if the app has to quit right after.
    #[gpui::test]
    fn a_doubtful_save_is_copied_at_once(cx: &mut TestAppContext) {
        for quits in [false, true] {
            let folder = Crashed::new(&[]);
            let media = Fixture::new(3);
            let (view, cx) = open(media.0.clone(), cx);
            folder.keep(&view, cx);
            move_object(&view, 0, (300., 0.), cx);
            save_in_doubt(&view, &folder.folder.0.join("w.vmanager"), cx);
            assert!(!edited(&view, cx));
            match quits {
                true => view.update(cx, |view, cx| view.quit(cx)),
                false => crash(&view, cx),
            }
            let saved = view.read_with(cx, |view, _| snapshot(view));
            assert_eq!(folder.copy().objects, saved.objects);
        }
    }

    /// A folder that cannot be opened cannot be synced, but takes files.
    #[gpui::test]
    fn the_copy_of_a_doubtful_save_stays_until_the_disk_confirms_it(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let folder = Crashed::new(&[]);
        let (media, closed) = (Fixture::new(3), Fixture::new(0));
        let mode = |mode| {
            let permissions = fs::Permissions::from_mode(mode);
            fs::set_permissions(&closed.0, permissions).unwrap();
        };
        mode(0o300);
        let doubt = {
            let (view, cx) = open(media.0.clone(), cx);
            folder.keep(&view, cx);
            save_to(&closed.0.join("w.vmanager"), cx);
            assert!(!edited(&view, cx));
            cx.simulate_keystrokes("secondary-w");
            assert!(!cx.has_pending_prompt(), "it has been saved");
            crash(&view, cx);
            view.read_with(cx, |view, _| view.notice.clone())
        };
        let copies = folder.paths().len();
        let is_offered = folder.is_offered(cx);
        mode(0o700);
        assert!(doubt.is_some_and(|text| text.starts_with("Saved, but")));
        assert_eq!((copies, is_offered), (1, true));
        assert!(!folder.is_offered(cx), "it can be synced now");
        assert_eq!(folder.paths().len(), 0);
    }

    #[gpui::test]
    fn refused_changes_after_a_doubtful_save_are_not_offered(cx: &mut TestAppContext) {
        for (closes, is_copied) in [(false, true), (true, true), (true, false)] {
            let folder = Crashed::new(&[]);
            let media = Fixture::new(3);
            let (view, cx) = open(media.0.clone(), cx);
            folder.keep(&view, cx);
            save_in_doubt(&view, &folder.folder.0.join("w.vmanager"), cx);
            let saved = view.read_with(cx, |view, _| snapshot(view));
            move_object(&view, 0, (300., 0.), cx);
            if is_copied {
                wait_for_copies(cx);
                assert_ne!(folder.copy().objects, saved.objects);
            }
            match closes {
                true => cx.simulate_keystrokes("secondary-w"),
                false => view.update_in(cx, |view, window, cx| view.new_workspace(window, cx)),
            }
            answer("Don’t Save", cx);
            view.update(cx, |view, cx| view.quit(cx));
            assert_eq!(folder.copy().objects, saved.objects, "closes: {closes}");
        }
    }

    /// The refusal holds even if the app quits before anything has taken the place of
    /// the workspace.
    #[gpui::test]
    fn quitting_after_a_refusal_keeps_only_what_was_saved_in_doubt(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        folder.keep(&view, cx);
        save_in_doubt(&view, &folder.folder.0.join("w.vmanager"), cx);
        let saved = view.read_with(cx, |view, _| snapshot(view));
        move_object(&view, 0, (300., 0.), cx);
        wait_for_copies(cx);
        view.update(cx, |view, cx| {
            view.files.unwanted = Some((view.files.choice, view.workspace.state()));
            view.quit(cx);
        });
        assert_eq!(folder.copy().objects, saved.objects);
    }

    #[gpui::test]
    fn a_certain_save_after_a_doubtful_one_removes_the_copy(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        folder.keep(&view, cx);
        save_in_doubt(&view, &folder.folder.0.join("w.vmanager"), cx);
        assert_eq!(folder.paths().len(), 1);
        view.update_in(cx, |view, window, cx| view.save(window, cx));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt() && !edited(&view, cx));
        crash(&view, cx);
        assert_eq!(folder.paths().len(), 0);
    }

    /// The copy is of an earlier state than the one that was saved and the one after it.
    /// It may also be the one that the work was recovered from.
    #[gpui::test]
    fn a_copy_from_before_a_save_goes_when_a_later_change_is_undone(cx: &mut TestAppContext) {
        for (recovers, quits) in [(false, false), (false, true), (true, false), (true, true)] {
            let folder = Crashed::new(&[]);
            let media = Fixture::new(3);
            let (mut view, mut cx) = open(media.0.clone(), cx);
            folder.keep(&view, cx);
            move_object(&view, 0, (300., 0.), cx);
            wait_for_copies(cx);
            if recovers {
                crash(&view, cx);
                (view, cx) = open_view(None, cx);
                folder.offer(&view, cx);
                answer("Recover", cx);
                finish(&view, cx);
            }
            assert_eq!(folder.paths().len(), 1);
            view.update_in(cx, |view, window, cx| {
                // Changed while it is being saved, and undone before the next frame.
                let (state, file) = (view.workspace.state(), folder.folder.0.join("w.vmanager"));
                let saved = store::save(&snapshot(view), &file, Replace::Any).unwrap();
                view.canvas.select_all(view.workspace.scene());
                assert!(view.workspace.duplicate(&mut view.canvas));
                view.wrote(file, state, saved, None, None, window, cx);
                assert!(view.is_edited());
                assert!(view.workspace.undo(&mut view.canvas));
                assert!(!view.is_edited());
                match quits {
                    true => view.quit(cx),
                    false => cx.notify(),
                }
            });
            cx.run_until_parked();
            crash(&view, cx);
            assert_eq!(folder.paths().len(), 0, "{recovers} {quits}");
        }
    }

    /// The copy that was left for a doubtful save, when the same file is opened and
    /// changed again in that session.
    #[gpui::test]
    fn a_copy_that_was_left_goes_when_its_work_is_safe_in_a_later_version(cx: &mut TestAppContext) {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Then {
            Save,
            /// To a disk that can never say more.
            SaveInDoubt,
            SaveElsewhere,
            DontSave,
            /// Without the work of the copy, by another program.
            Replace,
        }
        for (then, copies, is_offered) in [
            (Then::Save, 0, false),
            (Then::SaveInDoubt, 1, false),
            (Then::SaveElsewhere, 1, false),
            (Then::DontSave, 1, false),
            (Then::Replace, 2, true),
        ] {
            let folder = Crashed::new(&[]);
            let media = Fixture::new(3);
            let file = folder.folder.0.join("w.vmanager");
            let other = folder.folder.0.join("other.vmanager");
            {
                let (view, cx) = open(media.0.clone(), cx);
                folder.keep(&view, cx);
                save_in_doubt(&view, &file, cx);
                let leave = |view: &View, cx: &mut VisualTestContext| {
                    view.update_in(cx, |view, window, cx| view.new_workspace(window, cx));
                    cx.run_until_parked();
                };
                leave(&view, cx);
                if then == Then::Replace {
                    store::save(&zoomed(2.), &file, Replace::Any).unwrap();
                }
                start_opening(&view, &file, cx);
                cx.run_until_parked();
                if then != Then::Replace {
                    finish(&view, cx);
                    settle(&view, cx);
                    move_object(&view, 0, (300., 0.), cx);
                }
                match then {
                    Then::DontSave | Then::Save => {}
                    Then::SaveElsewhere => save_in_doubt(&view, &other, cx),
                    Then::SaveInDoubt | Then::Replace => save_in_doubt(&view, &file, cx),
                }
                if matches!(then, Then::Save | Then::SaveElsewhere) {
                    view.update_in(cx, |view, window, cx| view.save(window, cx));
                    cx.run_until_parked();
                }
                leave(&view, cx);
                if then == Then::DontSave {
                    answer("Don’t Save", cx);
                }
                crash(&view, cx);
            }
            let left = folder.paths().len();
            assert_eq!(
                (left, folder.is_offered(cx)),
                (copies, is_offered),
                "{then:?}"
            );
        }
    }

    /// Nobody in that session learns how the save ends, but its file tells the next.
    #[gpui::test]
    fn a_save_that_succeeds_after_not_waiting_is_not_offered(cx: &mut TestAppContext) {
        for (succeeds, changes) in [(true, false), (true, true), (false, false)] {
            let folder = Crashed::new(&[]);
            let media = Fixture::new(3);
            let file = folder.folder.0.join("w.vmanager");
            let late = {
                let (view, cx) = open(media.0.clone(), cx);
                folder.keep(&view, cx);
                save_to(&file, cx);
                move_object(&view, 0, (300., 0.), cx);
                hang(&view, cx);
                let late = view.read_with(cx, |view, _| snapshot(view));
                if changes {
                    move_object(&view, 1, (0., 300.), cx);
                }
                for _ in 0..2 {
                    view.update_in(cx, |view, window, cx| view.new_workspace(window, cx));
                }
                answer("Don’t Wait", cx);
                crash(&view, cx);
                late
            };
            assert_eq!(folder.paths().len(), 1);
            if succeeds {
                store::save(&late, &file, Replace::Any).unwrap();
            }
            let is_needed = changes || !succeeds;
            assert_eq!(folder.is_offered(cx), is_needed, "{succeeds} {changes}");
            assert_eq!(folder.paths().len(), usize::from(is_needed));
        }
    }

    #[gpui::test]
    fn not_waiting_and_quitting_leaves_one_copy(cx: &mut TestAppContext) {
        let folder = Crashed::new(&[]);
        let media = Fixture::new(3);
        let (view, cx) = open(media.0.clone(), cx);
        folder.keep(&view, cx);
        save_to(&folder.folder.0.join("w.vmanager"), cx);
        hang(&view, cx);
        move_object(&view, 0, (300., 0.), cx);
        for _ in 0..2 {
            cx.simulate_keystrokes("secondary-w");
        }
        answer("Don’t Wait", cx);
        view.update(cx, |view, cx| view.quit(cx));
        assert_eq!(folder.paths().len(), 1);
    }
}

//! Keeps the canvas up to date with the files while the window stays active.
//!
//! A [`Watcher`] collects what the system reports, and a task asks it for that a few times
//! per second, which needs no thread that would have to wake the window. What is due is
//! looked at on another thread. Without a watcher, or if it misses something, looking for
//! the files again does the same and more.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gpui::Context;
use visual_manager_core::{
    discovery::ScanEnd,
    identity::AssetId,
    live::{Coverage, Hints, Question, Seen, Watcher, look},
    survey::Absence,
    workspace::Ingestion,
};

use crate::{
    trace::LiveTrace,
    view::{DISCOVERY_LIMITS, INGEST_INTERVAL, Reading, WorkspaceView, plural},
};

/// Interval between questions to the system about what has happened.
const LISTEN_INTERVAL: Duration = Duration::from_millis(250);
/// Files that are taken over in one frame.
const MOST_AT_ONCE: usize = 1024;
/// Looks that may be on their way at once, over all folders that were open. More could
/// use up the threads that saving needs, if a disk does not answer.
const MOST_PASSES: usize = 2;

type Start = fn() -> Option<Arc<dyn Watcher>>;

/// Follows the files of the workspace on screen.
pub struct Live {
    /// Begins to listen.
    pub start: Start,
    /// Knows the folders that were read. Whenever all of them are, there is a new one, so
    /// it knows none that are gone, and a system that had no room may have some again.
    watcher: Option<Arc<dyn Watcher>>,
    /// Looks at what it reports.
    following: Option<Reading>,
    /// Something may have happened that nothing is reported about.
    look_again: bool,
    /// Every look that has not returned has one of these.
    passes: Arc<()>,
    trace: Option<LiveTrace>,
}

impl Default for Live {
    fn default() -> Self {
        // Tests say themselves what is reported, and when.
        #[cfg(test)]
        let start: Start = || None;
        #[cfg(not(test))]
        let start: Start = crate::events::start;
        Self {
            start,
            watcher: None,
            following: None,
            look_again: false,
            passes: Arc::default(),
            trace: None,
        }
    }
}

impl Live {
    /// Looks that have not returned still count.
    pub fn stop(&mut self) {
        self.watcher = None;
        self.following = None;
        self.look_again = false;
        self.trace = None;
    }

    /// Whether changes are noticed while the window is open.
    pub fn is_watching(&self) -> bool {
        self.watcher.is_some()
    }

    /// What the user has to know about changes that cannot be noticed.
    pub fn remark(&self) -> Option<String> {
        match self.watcher.as_ref()?.coverage() {
            Coverage::Full => None,
            Coverage::Partial(count) => {
                let folders = plural(count, "folder");
                Some(format!("changes in {folders} are not noticed"))
            }
            Coverage::Uncertain => Some("changes may not be noticed".into()),
        }
    }
}

impl WorkspaceView {
    /// Notices from now on what happens to the files, for as long as the watcher does.
    pub fn follow_files(&mut self, watcher: Option<Arc<dyn Watcher>>, cx: &mut Context<Self>) {
        self.live.watcher = watcher.clone();
        self.live.following = None;
        let Some(watcher) = watcher else { return };
        self.live.trace = LiveTrace::from_env();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (executor, stop) = (cx.background_executor().clone(), cancelled.clone());
        let task = cx.spawn(async move |view, cx| {
            let mut hints = Hints::default();
            loop {
                executor.timer(LISTEN_INTERVAL).await;
                let (now, reporter) = (executor.now(), watcher.clone());
                let collecting = async move {
                    reporter.collect(&mut hints, now);
                    hints
                };
                hints = executor.spawn(collecting).await;
                let question = view.update(cx, |view, _| {
                    let begun = Instant::now();
                    let question = view.question_about(&mut hints, now);
                    if let Some(trace) = &mut view.live.trace {
                        trace.asked(begun, question.is_some());
                    }
                    question.map(|question| (question, view.live.passes.clone()))
                });
                let Ok(question) = question else { break };
                let Some((question, pass)) = question else {
                    continue;
                };
                let (watcher, stop) = (watcher.clone(), stop.clone());
                let looking = async move {
                    let _pass = pass;
                    look(question, Some(&*watcher), || stop.load(Ordering::Relaxed))
                };
                let Some(mut seen) = executor.spawn(looking).await else {
                    break;
                };
                if seen.pass.everything {
                    let after = executor.now();
                    hints.rest(after - now, after);
                }
                let mut reconcile = |view: &mut Self, cx: &mut Context<Self>| {
                    let begun = Instant::now();
                    let is_more = view.reconcile(&mut seen, cx);
                    if let Some(trace) = &mut view.live.trace {
                        trace.reconciled(begun, &seen, is_more);
                    }
                    is_more
                };
                while let Ok(true) = view.update(cx, &mut reconcile) {
                    executor.timer(INGEST_INTERVAL).await;
                }
                match seen.is_done() {
                    true => hints.again(seen.unfinished, executor.now()),
                    false => hints.put_back(seen.pass, executor.now()),
                }
            }
        });
        self.live.following = Some(Reading {
            cancelled,
            _task: task,
        });
    }

    /// What has to be looked at now, if anything has.
    fn question_about(&mut self, hints: &mut Hints, now: Instant) -> Option<Question> {
        if std::mem::take(&mut self.live.look_again) {
            hints.everything(now);
        }
        let is_reading = matches!(self.workspace.ingestion(), Ingestion::Running(_));
        // The view has one itself.
        let is_stuck = Arc::strong_count(&self.live.passes) > MOST_PASSES;
        if self.is_deciding() || is_reading || is_stuck {
            return None;
        }
        self.workspace.question(hints.take(now)?, DISCOVERY_LIMITS)
    }

    /// The user is asked to agree to what the last survey has found, or will be as soon as
    /// the window is drawn. Nothing may change about it until there is an answer.
    fn is_deciding(&self) -> bool {
        (self.unsure || self.is_asking()) && self.workspace.is_in_doubt()
    }

    /// Takes over a part of what was seen, and returns whether there is more. None of it
    /// is an edit, and a gesture goes on.
    fn reconcile(&mut self, seen: &mut Seen, cx: &mut Context<Self>) -> bool {
        // It may have been on its way before. What has begun is not left half done, and
        // does not outlast a survey.
        if !seen.has_begun() && self.is_deciding() {
            return false;
        }
        let applied = self.workspace.reconcile(seen, MOST_AT_ONCE);
        let is_news = applied.is_some();
        if !is_news && !seen.is_done() {
            return false; // It is about something else.
        }
        let mut applied = applied.unwrap_or_default();
        applied.changed.append(&mut seen.named);
        if is_news || !applied.changed.is_empty() {
            if let Some(trace) = &mut self.live.trace {
                trace.counted(&applied);
            }
            self.take_over(applied);
            cx.notify();
        }
        if !seen.is_done() {
            return true;
        }
        if is_news {
            if seen.pass.everything || !seen.pass.folders.is_empty() {
                self.inspector.recheck();
            }
            // What was known about the contents of a file is gone with them.
            if self.sampling.is_none() {
                self.sample_contents(cx);
            }
        }
        false
    }

    /// Looks at everything if files may have come back without a report. Connecting a disk
    /// is none.
    pub fn look_for_lost_files(&mut self) {
        let is_lost = |absence| matches!(absence, Absence::Missing | Absence::Disconnected);
        let is_away = matches!(
            self.workspace.ingestion(),
            Ingestion::Ended(_, ScanEnd::RootUnavailable(_))
        );
        self.live.look_again |= is_away || self.workspace.absences().into_keys().any(is_lost);
    }

    /// Follows files that the user has pointed out from now on, wherever they are. Says
    /// nothing about others in the same place, so a look at everything has to.
    pub fn follow_known(&mut self, assets: &[AssetId], cx: &mut Context<Self>) {
        let Some(watcher) = self.live.watcher.clone() else {
            return;
        };
        self.live.look_again = true;
        let locator = |&asset| Some(self.workspace.catalog().get(asset)?.locator.clone());
        let files: Vec<_> = assets.iter().filter_map(locator).collect();
        let watching = async move {
            for file in files {
                let path = file.as_path();
                if let Some((folder, name)) = path.parent().zip(path.file_name()) {
                    _ = watcher.watch_files(folder, &[name]);
                }
            }
        };
        cx.background_executor().spawn(watching).detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::key_bindings,
        view::tests::{Fixture, center, drag, finish, open_view, settle, tiles},
    };
    use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext};
    use std::{
        cell::RefCell,
        ffi::OsStr,
        fs,
        path::{Path, PathBuf},
        sync::Mutex,
    };
    use visual_manager_core::{
        geometry::Rect, identity::Locator, live::FolderNumber, workspace::Presence,
    };

    type View = Entity<WorkspaceView>;

    /// Reports what a test says.
    #[derive(Default)]
    struct Reporter {
        files: Mutex<Vec<PathBuf>>,
        is_lost: AtomicBool,
        coverage: Mutex<Option<Coverage>>,
        watched: Mutex<Vec<PathBuf>>,
        tracks_identity: bool,
    }

    impl Watcher for Reporter {
        fn watch(&self, folder: &Path) -> Option<FolderNumber> {
            self.watched.lock().unwrap().push(folder.into());
            self.number(folder)
        }

        fn watch_root(&self, _: &Path) {}

        fn watch_files(&self, folder: &Path, names: &[&OsStr]) -> Option<FolderNumber> {
            let paths = names.iter().map(|name| folder.join(name));
            self.watched.lock().unwrap().extend(paths);
            None
        }

        fn number(&self, folder: &Path) -> Option<FolderNumber> {
            use std::os::unix::fs::MetadataExt;
            if !self.tracks_identity {
                return None;
            }
            Some(FolderNumber(fs::metadata(folder).ok()?.ino()))
        }

        fn collect(&self, hints: &mut Hints, now: Instant) {
            for file in self.files.lock().unwrap().drain(..) {
                hints.file(file, now);
            }
            if self.is_lost.swap(false, Ordering::Relaxed) {
                hints.everything(now);
            }
        }

        fn coverage(&self) -> Coverage {
            self.coverage.lock().unwrap().unwrap_or(Coverage::Full)
        }

        fn folders(&self) -> Option<usize> {
            None
        }
    }

    thread_local! {
        /// The one that was begun last. A test has a thread of its own.
        static LAST: RefCell<Option<Arc<Reporter>>> = const { RefCell::new(None) };
    }

    fn last() -> Arc<Reporter> {
        LAST.with_borrow(|last| last.clone().expect("a folder is open"))
    }

    fn report(path: &Path) {
        last().files.lock().unwrap().push(path.into());
    }

    fn start() -> Option<Arc<dyn Watcher>> {
        start_reporter(false)
    }

    fn start_tracking_identity() -> Option<Arc<dyn Watcher>> {
        start_reporter(true)
    }

    fn start_reporter(tracks_identity: bool) -> Option<Arc<dyn Watcher>> {
        let reporter = Arc::new(Reporter {
            tracks_identity,
            ..Reporter::default()
        });
        LAST.with_borrow_mut(|last| *last = Some(reporter.clone()));
        Some(reporter)
    }

    /// A window that listens to the reporter, or to the system.
    fn window(start: Start, cx: &mut TestAppContext) -> (View, &mut VisualTestContext) {
        cx.update(|cx| cx.bind_keys(key_bindings()));
        let (view, cx) = open_view(None, cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        view.update(cx, |view, _| view.live.start = start);
        (view, cx)
    }

    fn show(view: &View, folder: &Path, cx: &mut VisualTestContext) {
        view.update(cx, |view, cx| view.open(folder.into(), cx));
        finish(view, cx);
        settle(view, cx);
    }

    fn opened<'a>(
        folder: &Fixture,
        cx: &'a mut TestAppContext,
    ) -> (View, &'a mut VisualTestContext) {
        opened_with(start, folder, cx)
    }

    fn opened_with<'a>(
        start: Start,
        folder: &Fixture,
        cx: &'a mut TestAppContext,
    ) -> (View, &'a mut VisualTestContext) {
        let (view, cx) = window(start, cx);
        show(&view, &folder.0, cx);
        (view, cx)
    }

    /// Lets time pass without waiting for it.
    fn pass(seconds: u64, cx: &mut VisualTestContext) {
        for _ in 0..4 * seconds {
            cx.executor().advance_clock(LISTEN_INTERVAL);
            cx.run_until_parked();
        }
    }

    /// Longer than a new file is ever held back.
    const LONG: u64 = 40;

    fn presence(view: &View, path: &Path, cx: &mut VisualTestContext) -> Option<Presence> {
        view.read_with(cx, |view, _| {
            let id = view.workspace.catalog().id(&Locator::new(path.into()))?;
            view.workspace.presence(id)
        })
    }

    fn status(view: &View, cx: &mut VisualTestContext) -> String {
        view.read_with(cx, |view, _| view.status())
    }

    const MISSING: Option<Presence> = Some(Presence::Absent(Absence::Missing));

    /// Everything that is known of the others is as good as before.
    #[gpui::test]
    fn a_change_while_a_folder_loads_leaves_no_square_tiles(cx: &mut TestAppContext) {
        let folder = Fixture::new(0);
        for index in 0..30 {
            folder.image(&format!("{index:02}.png"));
        }
        let (view, cx) = window(start, cx);
        view.update(cx, |view, cx| {
            view.open(folder.0.clone(), cx);
            while matches!(view.workspace.ingestion(), Ingestion::Running(_)) {
                std::thread::sleep(Duration::from_millis(1));
                view.ingest(cx);
            }
            // As the first frame does, and a look while its jobs run.
            let objects = view.workspace.scene().objects().iter();
            let demands: Vec<_> = objects
                .map(|object| visual_manager_core::previews::Demand {
                    asset: object.payload.shown(),
                    pixels: 100.0,
                    distance: 0.0,
                    selected: false,
                    visible: true,
                })
                .collect();
            view.previews.want(demands);
            view.load_previews(cx);
            let last = view.workspace.catalog().iter().last().unwrap().0;
            view.recheck([last]);
        });
        settle(&view, cx);
        let square = view.read_with(cx, |view, _| {
            let objects = view.workspace.scene().objects().iter();
            let is_square = |bounds: Rect| bounds.width == bounds.height;
            objects.filter(|object| is_square(object.bounds)).count()
        });
        assert_eq!(square, 0);
    }

    #[gpui::test]
    fn changes_arrive_while_the_window_stays_active(cx: &mut TestAppContext) {
        let folder = Fixture::new(0);
        for name in ["a.png", "b.png", "c.png"] {
            folder.image(name);
        }
        let at = |name: &str| folder.0.join(name);
        let (view, cx) = opened_with(start_tracking_identity, &folder, cx);
        let picture = |index: usize, cx: &mut VisualTestContext| {
            view.update(cx, |view, _| {
                let object = view.workspace.scene().objects()[index].id;
                view.picture(object, 100.0).map(|image| image.id)
            })
        };
        let before = [0, 1, 2].map(|index| picture(index, cx));
        assert!(before.iter().all(Option::is_some));

        // The user is in the middle of something.
        let from = center(&view, 0, cx);
        drag(cx, MouseButton::Left, from, (30.0, 40.0));
        let state = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                let objects = &view.workspace.scene().objects()[..3];
                let bounds = objects.iter().map(|object| object.bounds);
                (
                    bounds.collect::<Vec<Rect>>(),
                    view.canvas.selection().clone(),
                    *view.canvas.camera(),
                    view.canvas.is_idle(),
                    view.is_edited(),
                )
            })
        };
        let busy = state(cx);
        assert!(!busy.3, "or this shows nothing");
        folder.image("d.png");
        let mut bytes = fs::read(at("b.png")).unwrap();
        bytes.extend([0; 16]);
        fs::write(at("b.png"), bytes).unwrap();
        fs::remove_file(at("c.png")).unwrap();
        for name in ["d.png", "b.png", "c.png"] {
            report(&at(name));
        }
        pass(LONG, cx);
        settle(&view, cx);
        assert_eq!(state(cx), busy);
        assert_eq!(tiles(&view, cx), 4);
        let after = [0, 1, 2, 3].map(|index| picture(index, cx));
        assert_eq!(after[0], before[0]);
        assert!(after[1].is_some() && after[1] != before[1]);
        assert_eq!(after[2], None);
        assert!(after[3].is_some());
        assert_eq!(presence(&view, &at("c.png"), cx), MISSING);
        assert!(status(&view, cx).ends_with("3 files in 1 folder · 1 missing"));

        cx.simulate_mouse_up(from, MouseButton::Left, Modifiers::default());
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(tiles(&view, cx), 4, "none of this can be undone");
    }

    #[gpui::test]
    fn one_report_costs_one_look_at_one_file(cx: &mut TestAppContext) {
        let folder = Fixture::new(0);
        for name in ["a.png", "b.png", "c.png"] {
            folder.image(name);
        }
        let (view, cx) = opened(&folder, cx);
        let stats = |cx: &mut VisualTestContext| {
            let stats = view.read_with(cx, |view, _| view.previews.stats());
            (stats.probes, stats.decodes)
        };
        let before = stats(cx);
        for _ in 0..10 {
            report(&folder.0.join("b.png"));
        }
        pass(5, cx);
        settle(&view, cx);
        assert_eq!(stats(cx), (before.0 + 1, before.1));
        pass(60, cx);
        assert_eq!(stats(cx), (before.0 + 1, before.1));
    }

    /// The file is another one each time, but nobody wants to see all of them.
    #[gpui::test]
    fn a_picture_that_changes_all_the_time_is_hardly_ever_decoded(cx: &mut TestAppContext) {
        let folder = Fixture::new(0);
        folder.image("a.png");
        let path = folder.0.join("a.png");
        let mut bytes = fs::read(&path).unwrap();
        let (view, cx) = opened_with(start_tracking_identity, &folder, cx);
        let decodes = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.previews.stats().decodes)
        };
        let before = decodes(cx);
        for _ in 0..600 {
            bytes.push(0);
            fs::write(&path, &bytes).unwrap();
            report(&path);
            pass(1, cx);
        }
        let during = decodes(cx) - before;
        assert!((30..60).contains(&during), "{during}");
        // The last one is shown.
        pass(LONG, cx);
        settle(&view, cx);
        view.read_with(cx, |view, _| {
            let shown = view.workspace.scene().objects()[0].payload.shown();
            let source = view.previews.source(shown).unwrap();
            assert_eq!(source.fingerprint.size, bytes.len() as u64);
        });
    }

    #[gpui::test]
    fn changes_wait_until_the_folder_has_been_read(cx: &mut TestAppContext) {
        let folder = Fixture::new(3);
        let (view, cx) = opened(&folder, cx);
        let gone = folder.0.join("00000");
        view.update(cx, |view, cx| view.survey(view.workspace.known(), cx));
        fs::remove_file(&gone).unwrap();
        report(&gone);
        // Nothing takes what discovery has found while only this happens.
        view.update(cx, |view, _| {
            let (mut hints, now) = (Hints::default(), Instant::now());
            hints.file(gone.clone(), now);
            let later = now + Duration::from_secs(10);
            assert!(view.question_about(&mut hints, later).is_none());
            assert!(hints.take(later).is_some(), "and it is not forgotten");
        });
        finish(&view, cx);
        pass(2, cx);
        assert_eq!(presence(&view, &gone, cx), MISSING);
    }

    #[gpui::test]
    fn the_folder_before_reports_nothing_and_leaves_nothing_behind(cx: &mut TestAppContext) {
        let (first, second) = (Fixture::new(2), Fixture::new(3));
        let (view, cx) = opened(&first, cx);
        let before = Arc::downgrade(&last());
        report(&first.0.join("00000"));
        show(&view, &second.0, cx);
        assert!(before.upgrade().is_none());
        fs::remove_file(second.0.join("00001")).unwrap();
        report(&second.0.join("00001"));
        pass(2, cx);
        assert_eq!(presence(&view, &second.0.join("00001"), cx), MISSING);
        view.update(cx, |view, cx| view.empty(cx));
        assert!(status(&view, cx).is_empty());
        LAST.take();
        view.read_with(cx, |view, _| assert!(view.live.following.is_none()));
    }

    /// Whatever hangs belongs to a disk, and closing its folder does not help.
    #[gpui::test]
    fn no_more_looks_begin_while_two_have_not_returned(cx: &mut TestAppContext) {
        let folder = Fixture::new(2);
        let (view, cx) = opened(&folder, cx);
        let stuck = view.read_with(cx, |view, _| [(); 2].map(|()| view.live.passes.clone()));
        show(&view, &folder.0, cx);
        let gone = folder.0.join("00000");
        fs::remove_file(&gone).unwrap();
        report(&gone);
        pass(5, cx);
        assert_eq!(presence(&view, &gone, cx), Some(Presence::Found));
        let [one, _other] = stuck;
        drop(one);
        pass(1, cx);
        assert_eq!(presence(&view, &gone, cx), MISSING);
    }

    #[gpui::test]
    fn what_the_system_cannot_notice_is_said(cx: &mut TestAppContext) {
        let folder = Fixture::new(2);
        let (view, cx) = opened(&folder, cx);
        assert!(status(&view, cx).ends_with("2 files in 1 folder"));
        let covers = |coverage| *last().coverage.lock().unwrap() = Some(coverage);
        covers(Coverage::Partial(3));
        let remark = " · changes in 3 folders are not noticed (Ctrl+R looks again)";
        assert!(status(&view, cx).ends_with(remark));
        covers(Coverage::Uncertain);
        let remark = " · changes may not be noticed (Ctrl+R looks again)";
        assert!(status(&view, cx).ends_with(remark));
    }

    /// Connecting a disk is not reported, whatever was mounted there before.
    #[gpui::test]
    fn lost_files_are_looked_for_when_the_window_returns(cx: &mut TestAppContext) {
        let folder = Fixture::new(3);
        let (path, away) = (folder.0.join("00001"), folder.0.join("elsewhere"));
        let (view, cx) = opened(&folder, cx);
        let looks = |view: &View, cx: &mut VisualTestContext| {
            cx.deactivate_window();
            cx.update(|window, _| window.activate_window());
            cx.run_until_parked();
            view.read_with(cx, |view, _| view.live.look_again)
        };
        assert!(!looks(&view, cx), "nothing is missing");
        fs::create_dir(&away).unwrap();
        fs::rename(&path, away.join("00001")).unwrap();
        report(&path);
        pass(2, cx);
        assert_eq!(presence(&view, &path, cx), MISSING);
        fs::rename(away.join("00001"), &path).unwrap();
        assert!(looks(&view, cx));
        pass(2, cx);
        assert_eq!(presence(&view, &path, cx), Some(Presence::Found));
    }

    /// The usual order of events: the user edits in another program and comes back.
    #[gpui::test]
    fn edited_photos_stay_edits_when_lost_files_are_looked_for(cx: &mut TestAppContext) {
        let folder = Fixture::new(0);
        let edited = ["a.png", "b.png", "c.png"];
        for name in edited.into_iter().chain(["d.png", "old.png"]) {
            folder.image(name);
        }
        let at = |name: &str| folder.0.join(name);
        let (view, cx) = opened_with(start_tracking_identity, &folder, cx);
        fs::remove_file(at("old.png")).unwrap();
        report(&at("old.png"));
        pass(3, cx);
        assert_eq!(presence(&view, &at("old.png"), cx), MISSING);
        cx.deactivate_window();
        for name in edited {
            let mut bytes = fs::read(at(name)).unwrap();
            bytes.extend([0; 16]);
            fs::write(at(name), bytes).unwrap();
            report(&at(name));
        }
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.live.look_again));
        pass(LONG, cx);
        settle(&view, cx);
        assert!(status(&view, cx).ends_with("4 files in 1 folder · 1 missing"));
        let pictures = view.update(cx, |view, _| {
            let objects = view.workspace.scene().objects().iter();
            let ids: Vec<_> = objects.map(|object| object.id).collect();
            let mut ids = ids.into_iter();
            [(); 5].map(|()| view.picture(ids.next().unwrap(), 100.0).is_some())
        });
        assert_eq!(pictures.iter().filter(|&&is_shown| is_shown).count(), 4);
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn reports_that_were_lost_lead_to_a_look_at_everything(cx: &mut TestAppContext) {
        let folder = Fixture::new(3);
        let (view, cx) = opened(&folder, cx);
        fs::remove_file(folder.0.join("00000")).unwrap();
        fs::write(folder.0.join("new"), "").unwrap();
        last().is_lost.store(true, Ordering::Relaxed);
        pass(LONG, cx);
        assert_eq!(presence(&view, &folder.0.join("00000"), cx), MISSING);
        assert_eq!(tiles(&view, cx), 4);
        assert!(status(&view, cx).ends_with("3 files in 1 folder · 1 missing"));
    }

    #[gpui::test]
    fn a_comparison_goes_on_when_one_side_goes_away(cx: &mut TestAppContext) {
        let folder = Fixture::new(0);
        for name in ["a.png", "b.png", "c.png"] {
            folder.image(name);
        }
        let (view, cx) = opened(&folder, cx);
        cx.simulate_keystrokes("secondary-a c");
        settle(&view, cx);
        let shown = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| Some(view.comparing.as_ref()?.state.shown()))
        };
        let before = shown(cx).expect("two photos side by side");
        let path = view.read_with(cx, |view, _| {
            view.locator(before[0]).unwrap().as_path().to_owned()
        });
        fs::remove_file(&path).unwrap();
        report(&path);
        pass(2, cx);
        settle(&view, cx);
        assert_eq!(shown(cx), Some(before));
        view.update(cx, |view, _| {
            assert_eq!(view.remark(before[0]), Some("missing"));
            assert!(view.picture(before[0], 100.0).is_none());
            assert!(view.picture(before[1], 100.0).is_some());
        });
    }

    #[gpui::test]
    fn a_change_during_a_save_leaves_the_workspace_saved(cx: &mut TestAppContext) {
        let folder = Fixture::new(3);
        let (view, cx) = opened(&folder, cx);
        let from = center(&view, 0, cx);
        drag(cx, MouseButton::Left, from, (30.0, 40.0));
        cx.simulate_mouse_up(from, MouseButton::Left, Modifiers::default());
        let file = folder.0.join("a.vmanager");
        cx.simulate_keystrokes("secondary-s");
        let chosen = file.clone();
        cx.simulate_new_path_selection(|_| Some(chosen));
        assert!(view.read_with(cx, |view, _| view.is_edited()));
        fs::write(folder.0.join("new"), "").unwrap();
        fs::remove_file(folder.0.join("00001")).unwrap();
        for path in [&folder.0.join("new"), &folder.0.join("00001"), &file] {
            report(path);
        }
        pass(LONG, cx);
        assert!(file.exists());
        assert!(view.read_with(cx, |view, _| !view.is_edited()));
        assert_eq!(tiles(&view, cx), 4, "and none for the workspace itself");
    }

    /// They can be outside of every folder that is read.
    #[gpui::test]
    fn files_that_the_user_points_out_are_followed_where_they_are(cx: &mut TestAppContext) {
        let (folder, other) = (Fixture::new(3), Fixture::new(0));
        let (view, cx) = opened(&folder, cx);
        let (old, new) = (folder.0.join("00000"), other.0.join("00000"));
        fs::rename(&old, &new).unwrap();
        report(&old);
        pass(2, cx);
        assert_eq!(presence(&view, &old, cx), MISSING);
        view.update_in(cx, |view, window, cx| {
            let objects = view.workspace.scene().objects().iter();
            let mut ids = objects.map(|object| object.id);
            let is_lost = |&id: &_| view.remark(id) == Some("missing");
            let lost = ids.find(is_lost).unwrap();
            view.canvas.select([lost].into_iter().collect());
            view.locate(window, cx);
        });
        let chosen = new.clone();
        cx.simulate_path_prompt_response(|_| Some(vec![chosen]));
        cx.run_until_parked();
        assert_eq!(presence(&view, &new, cx), Some(Presence::Found));
        assert!(last().watched.lock().unwrap().contains(&new));
        fs::remove_file(&new).unwrap();
        report(&new);
        pass(2, cx);
        assert_eq!(presence(&view, &new, cx), MISSING);
    }

    /// Four files are saved, and the folder then holds others with their names.
    fn on_another_disk(
        cx: &mut TestAppContext,
    ) -> (Fixture, PathBuf, View, &mut VisualTestContext) {
        let place = Fixture::new(0);
        let (media, file) = (place.0.join("media"), place.0.join("a.vmanager"));
        fs::create_dir(&media).unwrap();
        for index in 0..4 {
            fs::write(media.join(format!("{index}.txt")), "x".repeat(index + 1)).unwrap();
        }
        let (view, cx) = window(start, cx);
        show(&view, &media, cx);
        cx.simulate_keystrokes("secondary-s");
        let chosen = file.clone();
        cx.simulate_new_path_selection(|_| Some(chosen));
        cx.run_until_parked();
        fs::remove_dir_all(&media).unwrap();
        fs::create_dir(&media).unwrap();
        for index in 0..4 {
            let path = media.join(format!("{index}.txt"));
            fs::write(&path, "another card in the same reader").unwrap();
            let later = std::time::SystemTime::now() + Duration::from_secs(3600);
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(later).unwrap();
        }
        view.update_in(cx, |view, window, cx| view.open_path(file, window, cx));
        cx.run_until_parked();
        settle(&view, cx);
        (place, media, view, cx)
    }

    #[gpui::test]
    fn a_report_about_another_disk_never_asks_and_never_answers(cx: &mut TestAppContext) {
        let (_place, media, view, cx) = on_another_disk(cx);
        assert!(cx.has_pending_prompt());
        let doubts = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.workspace.doubts().map(|it| (it.files, it.new))
            })
        };
        assert_eq!(doubts(cx), Some((4, 0)));
        // The question is about four files, so it stays about them.
        fs::write(media.join("new.txt"), "x").unwrap();
        report(&media.join("new.txt"));
        report(&media.join("0.txt"));
        pass(LONG, cx);
        assert_eq!(doubts(cx), Some((4, 0)));
        cx.simulate_prompt_answer("Not Now");
        cx.run_until_parked();
        pass(LONG, cx);
        assert_eq!(doubts(cx), Some((4, 1)));
        assert!(!cx.has_pending_prompt());
        assert!(!view.read_with(cx, |view, _| view.is_edited()));
        report(&media.join("1.txt"));
        pass(LONG, cx);
        assert_eq!(doubts(cx), Some((4, 1)));
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn the_files_that_the_user_agrees_to_are_those_of_the_question(cx: &mut TestAppContext) {
        let (_place, media, view, cx) = on_another_disk(cx);
        fs::write(media.join("new.txt"), "x").unwrap();
        report(&media.join("new.txt"));
        pass(2, cx);
        cx.simulate_prompt_answer("Use These Files");
        cx.run_until_parked();
        assert_eq!(tiles(&view, cx), 4);
        assert!(view.read_with(cx, |view, _| view.workspace.absences().is_empty()));
        pass(LONG, cx);
        assert_eq!(tiles(&view, cx), 5, "nothing is in doubt any more");
    }

    /// It may be on its way already when the survey ends.
    #[gpui::test]
    fn a_look_from_before_the_question_changes_nothing_about_it(cx: &mut TestAppContext) {
        let (_place, media, view, cx) = on_another_disk(cx);
        cx.simulate_prompt_answer("Not Now");
        cx.run_until_parked();
        fs::write(media.join("new.txt"), "x").unwrap();
        let (mut hints, now) = (Hints::default(), Instant::now());
        hints.file(media.join("new.txt"), now);
        let later = now + Duration::from_secs(1);
        let ask = |hints: &mut Hints, cx: &mut VisualTestContext| {
            let question = view.update(cx, |view, _| view.question_about(hints, later));
            question.map(|mut question| {
                question.calm = Duration::ZERO;
                question
            })
        };
        // After the survey, and before the window is drawn again.
        view.update(cx, |view, _| view.unsure = true);
        assert!(ask(&mut hints, cx).is_none());
        view.update(cx, |view, _| view.unsure = false);
        let mut seen = look(ask(&mut hints, cx).unwrap(), None, || false).unwrap();
        view.update_in(cx, |view, window, cx| view.question_files(window, cx));
        assert!(cx.has_pending_prompt());
        assert!(!view.update(cx, |view, cx| view.reconcile(&mut seen, cx)));
        assert!(!seen.is_done(), "so it is asked about again");
        let doubts = view.read_with(cx, |view, _| view.workspace.doubts().unwrap());
        assert_eq!((doubts.files, doubts.new), (4, 0));
        cx.simulate_prompt_answer("Use These Files");
        cx.run_until_parked();
        assert_eq!(tiles(&view, cx), 4);
        assert!(!view.update(cx, |view, cx| view.reconcile(&mut seen, cx)));
        assert_eq!(tiles(&view, cx), 4);
    }

    #[cfg(target_os = "linux")]
    mod with_the_system {
        use super::*;
        use crate::events::STARTING;
        use std::{
            io::Write,
            process::{Command, Stdio},
            sync::{PoisonError, RwLockReadGuard},
        };

        fn wait(
            what: &str,
            cx: &mut VisualTestContext,
            is_so: impl Fn(&mut VisualTestContext) -> bool,
        ) {
            for _ in 0..4 * LONG {
                if is_so(cx) {
                    return;
                }
                cx.executor().advance_clock(LISTEN_INTERVAL);
                cx.run_until_parked();
            }
            panic!("never: {what}");
        }

        #[gpui::test]
        fn files_and_folders_come_change_move_and_go(cx: &mut TestAppContext) {
            let place = Fixture::new(0);
            let root = place.0.join("root");
            fs::create_dir_all(root.join("one/deep")).unwrap();
            fs::write(root.join("one/deep/a"), "a").unwrap();
            fs::write(root.join("b"), "b").unwrap();
            let (view, cx) = window(crate::events::start, cx);
            show(&view, &root, cx);
            assert!(status(&view, cx).ends_with("2 files in 3 folders"));
            let is_there = |name: &str| {
                let (view, path) = (view.clone(), root.join(name));
                move |cx: &mut VisualTestContext| {
                    presence(&view, &path, cx) == Some(Presence::Found)
                }
            };

            fs::create_dir_all(root.join("two/deep")).unwrap();
            fs::write(root.join("two/deep/c"), "c").unwrap();
            wait("a new folder", cx, is_there("two/deep/c"));
            assert!(status(&view, cx).ends_with("3 files in 5 folders"));
            fs::write(root.join("two/deep/d"), "d").unwrap();
            wait("a file in it", cx, is_there("two/deep/d"));

            fs::rename(root.join("one"), root.join("three")).unwrap();
            wait("a folder that moved", cx, is_there("three/deep/a"));
            assert_eq!(tiles(&view, cx), 4);
            assert!(status(&view, cx).ends_with("4 files in 5 folders"));
            fs::rename(root.join("three/deep/a"), root.join("e")).unwrap();
            wait("a file that moved", cx, is_there("e"));
            assert_eq!(tiles(&view, cx), 4);

            fs::remove_dir_all(root.join("two")).unwrap();
            wait("missing files", cx, |cx| {
                status(&view, cx).ends_with("2 files in 3 folders · 2 missing")
            });

            let away = place.0.join("away");
            fs::rename(&root, &away).unwrap();
            wait("a root that is gone", cx, |cx| {
                status(&view, cx).contains("root is unavailable")
            });
            fs::rename(&away, &root).unwrap();
            fs::write(root.join("f"), "f").unwrap();
            wait("a root that is back", cx, is_there("f"));
            wait("a file in it", cx, is_there("b"));
            assert_eq!(tiles(&view, cx), 5);
            assert!(!view.read_with(cx, |view, _| view.is_edited()));
            view.update(cx, |view, cx| view.empty(cx));
            assert!(status(&view, cx).is_empty());
        }

        /// A folder with these photos, whose changes the system reports.
        fn photos<'a>(
            names: &[&str],
            cx: &'a mut TestAppContext,
        ) -> (Fixture, View, &'a mut VisualTestContext) {
            let folder = Fixture::new(0);
            for name in names {
                folder.image(name);
            }
            let (view, cx) = window(crate::events::start, cx);
            show(&view, &folder.0, cx);
            (folder, view, cx)
        }

        /// What is closed while another process starts is reported late.
        fn nothing_starts() -> RwLockReadGuard<'static, ()> {
            STARTING.read().unwrap_or_else(PoisonError::into_inner)
        }

        fn delete(folder: &Fixture, names: &[&str], view: &View, cx: &mut VisualTestContext) {
            for name in names {
                fs::remove_file(folder.0.join(name)).unwrap();
            }
            pass(5, cx);
            for name in names {
                assert_eq!(presence(view, &folder.0.join(name), cx), MISSING);
            }
        }

        fn leave_and_return(view: &View, cx: &mut VisualTestContext) {
            cx.deactivate_window();
            cx.update(|window, _| window.activate_window());
            cx.run_until_parked();
            assert!(view.read_with(cx, |view, _| view.live.look_again));
        }

        /// Nothing is reported about a file before its writer closes it.
        #[gpui::test]
        fn photos_that_are_being_written_when_the_window_returns_are_edits(
            cx: &mut TestAppContext,
        ) {
            let _quiet = nothing_starts();
            let written = ["a.png", "b.png", "c.png"];
            let names = ["a.png", "b.png", "c.png", "d.png", "old.png"];
            let (folder, view, cx) = photos(&names, cx);
            delete(&folder, &["old.png"], &view, cx);
            let half_written = written.map(|name| {
                let path = folder.0.join(name);
                let mut bytes = fs::read(&path).unwrap();
                bytes.extend([0; 16]);
                let rest = bytes.split_off(20);
                let mut file = fs::File::create(path).unwrap();
                file.write_all(&bytes).unwrap();
                (file, rest)
            });
            leave_and_return(&view, cx);
            pass(5, cx);
            let is_right = |cx: &mut VisualTestContext| {
                let status = status(&view, cx);
                assert!(
                    status.ends_with("4 files in 1 folder · 1 missing"),
                    "{status}"
                );
            };
            is_right(cx);
            for (mut file, rest) in half_written {
                file.write_all(&rest).unwrap();
            }
            pass(LONG, cx);
            settle(&view, cx);
            is_right(cx);
            let shown = view.update(cx, |view, _| {
                let objects = view.workspace.scene().objects().iter();
                let ids: Vec<_> = objects.map(|object| object.id).collect();
                let has_picture = |&id: &_| view.picture(id, 100.0).is_some();
                ids.into_iter().filter(has_picture).count()
            });
            assert_eq!(shown, 4);
        }

        #[gpui::test]
        fn photos_that_were_deleted_and_written_anew_are_the_same(cx: &mut TestAppContext) {
            let _quiet = nothing_starts();
            let names = ["a.png", "b.png", "c.png", "d.png"];
            let (folder, view, cx) = photos(&names, cx);
            let bytes = fs::read(folder.0.join("a.png")).unwrap();
            delete(&folder, &names, &view, cx);
            for name in names {
                fs::write(folder.0.join(name), [&bytes[..], &[0; 16]].concat()).unwrap();
            }
            leave_and_return(&view, cx);
            pass(LONG, cx);
            let status = status(&view, cx);
            assert!(status.ends_with("4 files in 1 folder"), "{status}");
        }

        /// Programs do that which export photos or build something, but so does a user who
        /// copies the next card to the same folder. The status bar says how to go on.
        #[gpui::test]
        fn photos_in_a_folder_that_was_deleted_and_written_anew_wait_for_the_user(
            cx: &mut TestAppContext,
        ) {
            let _quiet = nothing_starts();
            let (names, place) = (["a.png", "b.png", "c.png", "d.png"], Fixture::new(0));
            place.image("template.png");
            let bytes = fs::read(place.0.join("template.png")).unwrap();
            let out = place.0.join("out");
            let write = |more: usize| {
                fs::create_dir(&out).unwrap();
                for name in names {
                    fs::write(out.join(name), [&bytes[..], &vec![0; more]].concat()).unwrap();
                }
            };
            write(0);
            let (view, cx) = window(crate::events::start, cx);
            show(&view, &out, cx);
            fs::remove_dir_all(&out).unwrap();
            write(16);
            pass(LONG, cx);
            let held = "4 files in 1 folder · 4 replaced by other files · Ctrl+R asks about them";
            let said = status(&view, cx);
            assert!(said.ends_with(held), "{said}");
            assert!(!cx.has_pending_prompt());
            cx.simulate_keystrokes("ctrl-r");
            settle(&view, cx);
            cx.simulate_prompt_answer("Use These Files");
            pass(LONG, cx);
            let said = status(&view, cx);
            assert!(said.ends_with("4 files in 1 folder"), "{said}");
        }

        #[gpui::test]
        fn new_photos_arrive_in_a_folder_that_was_emptied(cx: &mut TestAppContext) {
            let _quiet = nothing_starts();
            let names = ["a.png", "b.png", "c.png"];
            let (folder, view, cx) = photos(&names, cx);
            delete(&folder, &names, &view, cx);
            folder.image("new.png");
            leave_and_return(&view, cx);
            pass(LONG, cx);
            assert_eq!(tiles(&view, cx), 4);
            folder.image("next.png");
            pass(LONG, cx);
            assert_eq!(tiles(&view, cx), 5);
            let status = status(&view, cx);
            assert!(
                status.ends_with("2 files in 1 folder · 3 missing"),
                "{status}"
            );
        }

        /// They were taken from there by the user, so their folder holds the right ones.
        #[gpui::test]
        fn photos_that_were_located_and_then_edited_are_edits(cx: &mut TestAppContext) {
            let _quiet = nothing_starts();
            let names = ["a.png", "b.png", "c.png", "d.png"];
            let (folder, view, cx) = photos(&names, cx);
            let other = Fixture::new(0);
            for name in names {
                fs::rename(folder.0.join(name), other.0.join(name)).unwrap();
            }
            pass(5, cx);
            assert_eq!(presence(&view, &folder.0.join("a.png"), cx), MISSING);
            view.update_in(cx, |view, window, cx| {
                let first = view.workspace.scene().objects()[0].id;
                view.canvas.select([first].into_iter().collect());
                view.locate(window, cx);
            });
            let chosen = view.read_with(cx, |view, _| {
                let first = view.workspace.scene().objects()[0].id;
                let path = view.locator(first).unwrap().as_path();
                other.0.join(path.file_name().unwrap())
            });
            cx.simulate_path_prompt_response(|_| Some(vec![chosen]));
            cx.run_until_parked();
            cx.simulate_prompt_answer("Use Them Too");
            cx.run_until_parked();
            pass(5, cx);
            for name in names {
                let mut bytes = fs::read(other.0.join(name)).unwrap();
                bytes.extend([0; 16]);
                fs::write(other.0.join(name), bytes).unwrap();
            }
            pass(LONG, cx);
            for name in names {
                let found = Some(Presence::Found);
                assert_eq!(presence(&view, &other.0.join(name), cx), found);
            }
            assert!(!view.read_with(cx, |view, _| view.workspace.is_in_doubt()));
        }

        /// Runs another test in a process of its own, and returns what it has printed.
        fn run_alone(name: &str, variable: &str) -> (String, String) {
            let test = format!("live::tests::with_the_system::{name}");
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args([&*test, "--exact", "--test-threads=1", "--nocapture"]);
            command.env(variable, "1");
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            let starting = STARTING.write().unwrap_or_else(PoisonError::into_inner);
            let child = command.spawn().unwrap();
            drop(starting);
            let output = child.wait_with_output().unwrap();
            let [out, err] = [output.stdout, output.stderr]
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            assert!(output.status.success(), "{out}{err}");
            assert!(out.contains("1 passed"), "{out}");
            (out, err)
        }

        #[cfg(feature = "workloads")]
        #[test]
        fn the_measurement_counts_looks_and_names_no_files() {
            let name = "files_and_folders_come_change_move_and_go";
            let (_, printed) = run_alone(name, "VISUAL_MANAGER_TRACE");
            let lines: Vec<_> = printed.lines().collect();
            let count = |start: &str| lines.iter().filter(|it| it.starts_with(start)).count();
            assert!(count("trace live files=") >= 5, "{printed}");
            assert!(count("trace live_total ") == 1, "{printed}");
            assert!(!printed.contains(['/', '\\']), "{printed}");
        }

        const ROLE: &str = "VM_LIVE_COUNTS";

        fn count(what: &str) -> usize {
            fs::read_dir(format!("/proc/self/{what}")).unwrap().count()
        }

        /// In a process of its own, where nothing else opens files or begins threads.
        #[gpui::test]
        fn changing_the_folder_leaves_no_threads_and_descriptors(cx: &mut TestAppContext) {
            if std::env::var_os(ROLE).is_none() {
                let name = "changing_the_folder_leaves_no_threads_and_descriptors";
                let (counts, _) = run_alone(name, ROLE);
                assert!(counts.contains("descriptors and threads"), "{counts}");
                return;
            }
            let folders = [Fixture::new(3), Fixture::new(4)];
            for folder in &folders {
                fs::create_dir_all(folder.0.join("a/b/c")).unwrap();
                folder.image("a.png");
            }
            let (view, cx) = window(crate::events::start, cx);
            let change = |round: usize, cx: &mut VisualTestContext| {
                let folder = &folders[round % 2].0;
                show(&view, folder, cx);
                // Something is always on its way.
                fs::write(folder.join("a/new"), round.to_string()).unwrap();
                pass(1, cx);
            };
            // What is begun once and stays.
            for round in 0..4 {
                change(round, cx);
            }
            let before = (count("fd"), count("task"));
            for round in 0..50 {
                change(round, cx);
            }
            // Closing goes on for a moment.
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let now = (count("fd"), count("task"));
                if now.0 <= before.0 && now.1 <= before.1 {
                    println!("descriptors and threads: {before:?} before, {now:?} after");
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{before:?} before, {now:?} after"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

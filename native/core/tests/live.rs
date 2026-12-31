//! What becomes of a workspace while its files change. Everything that a system would
//! report is made up here, so nothing depends on when it does.

use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use visual_manager_core::{
    canvas::Canvas,
    discovery::{Discovery, Limits, Poll, ScanEnd},
    document::Root,
    geometry::Rect,
    identity::{AssetId, Locator},
    live::{self, Coverage, FolderNumber, Hints, Pass, Question, Seen, Watcher},
    scene::Selection,
    survey::{self, Absence},
    workspace::{Applied, Filter, Ingestion, Presence, Workspace},
};

const LIMITS: Limits = Limits {
    max_entries: 1_000,
    max_depth: 4,
};

struct Folder(PathBuf);

impl Folder {
    fn new(names: &[&str]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "vm-live-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let folder = Self(path.canonicalize().unwrap());
        for name in names {
            folder.write(name, name);
        }
        folder
    }

    fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root().join(name)
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.at(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn rename(&self, from: &str, to: &str) {
        fs::rename(self.at(from), self.at(to)).unwrap();
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn finish(discovery: &mut Discovery, workspace: &mut Workspace) -> Applied {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut all = Applied::default();
    while matches!(workspace.ingestion(), Ingestion::Running(_)) {
        assert!(Instant::now() < deadline, "stalled");
        match discovery.poll() {
            Poll::Batch(batch) => {
                let applied = workspace.apply(batch).unwrap();
                all.added.extend(applied.added);
                all.changed.extend(applied.changed);
            }
            _ => thread::sleep(Duration::from_millis(1)),
        }
    }
    all
}

fn open(root: &Path) -> Workspace {
    let (mut discovery, mut workspace) = (Discovery::default(), Workspace::default());
    let generation = discovery.start(root.into(), LIMITS).unwrap();
    workspace.begin(generation, root.into());
    finish(&mut discovery, &mut workspace);
    workspace
}

/// Looks at everything, as the user can ask for.
fn survey(workspace: &mut Workspace) -> Applied {
    let mut discovery = Discovery::default();
    let root = workspace.root().filter(|root| root.scan);
    let root = root.map(|root| root.path.clone());
    let volumes = workspace.volumes().to_vec();
    // As in the app, where one discovery does it all, it is not the first.
    let first = discovery.survey(None, LIMITS, Vec::new(), Vec::new());
    first.unwrap();
    let generation = discovery.survey(root, LIMITS, workspace.known(), volumes);
    workspace.resume(generation.unwrap());
    finish(&mut discovery, workspace)
}

fn asset(workspace: &Workspace, path: &Path) -> AssetId {
    let id = workspace.catalog().id(&Locator::new(path.into()));
    id.unwrap_or_else(|| panic!("{} is not known", path.display()))
}

/// Everything that is reported at once, when it is due.
fn reported(files: &[PathBuf], folders: &[PathBuf]) -> Pass {
    let (mut hints, now) = (Hints::default(), Instant::now());
    for file in files {
        hints.file(file.clone(), now);
    }
    for folder in folders {
        hints.folder(folder.clone(), now);
    }
    due(&mut hints)
}

fn due(hints: &mut Hints) -> Pass {
    let later = Instant::now() + Duration::from_secs(3600);
    hints.take(later).expect("something was reported")
}

/// Asks about a pass, for files that count as finished at once.
fn ask(workspace: &Workspace, pass: Pass) -> Option<Question> {
    let mut question = workspace.question(pass, LIMITS)?;
    question.calm = Duration::ZERO;
    Some(question)
}

fn look(question: Question) -> Seen {
    live::look(question, None, || false).expect("nobody cancels")
}

/// Takes over what was seen, a little at a time.
fn reconcile(workspace: &mut Workspace, seen: &mut Seen) -> Applied {
    let mut all = Applied::default();
    while let Some(applied) = workspace.reconcile(seen, 2) {
        all.added.extend(applied.added);
        all.changed.extend(applied.changed);
    }
    assert!(seen.is_done());
    all
}

/// Looks at what was reported, as the app does.
fn follow(workspace: &mut Workspace, pass: Pass) -> Applied {
    let Some(question) = ask(workspace, pass) else {
        return Applied::default();
    };
    reconcile(workspace, &mut look(question))
}

fn files(folder: &Folder, names: &[&str]) -> Pass {
    let paths: Vec<_> = names.iter().map(|name| folder.at(name)).collect();
    reported(&paths, &[])
}

fn folders(folder: &Folder, names: &[&str]) -> Pass {
    let paths: Vec<_> = names.iter().map(|name| folder.at(name)).collect();
    reported(&[], &paths)
}

fn everything() -> Pass {
    let mut hints = Hints::default();
    hints.everything(Instant::now());
    due(&mut hints)
}

/// The names of all files that are known, and whether they are there.
fn known(workspace: &Workspace, folder: &Folder) -> Vec<(String, bool)> {
    let assets = workspace.catalog().iter().map(|(id, asset)| {
        let path = asset.locator.as_path();
        let name = path.strip_prefix(folder.root()).unwrap_or(path);
        let is_there = workspace.presence(id) == Some(Presence::Found);
        (name.to_str().unwrap().into(), is_there)
    });
    assets.collect()
}

/// How many files and folders the status bar speaks of.
fn counts(workspace: &Workspace) -> (usize, usize) {
    match workspace.ingestion() {
        Ingestion::Ended(progress, _) => (progress.files, progress.directories),
        other => panic!("{other:?}"),
    }
}

fn is_found(names: &[&str]) -> Vec<(String, bool)> {
    names.iter().map(|name| (name.to_string(), true)).collect()
}

/// Editors that write into the same file keep its number.
#[test]
fn a_file_that_was_written_again_in_place_or_came_back_is_reported() {
    let folder = Folder::new(&["a", "b", "c"]);
    let watcher = Arc::new(Fake::default());
    let mut workspace = open_with(&watcher, &folder.root());
    let [a, b] = ["a", "b"].map(|name| asset(&workspace, &folder.at(name)));
    folder.write("a", "longer than before");
    folder.rename("b", "../elsewhere");
    let question = ask(&workspace, everything()).unwrap();
    let mut seen = live::look(question, Some(&*watcher), || false).unwrap();
    assert_eq!(reconcile(&mut workspace, &mut seen).changed, [a]);
    folder.rename("../elsewhere", "b");
    assert_eq!(survey(&mut workspace).changed, [b]);
    // Twice reported would be twice looked at.
    folder.rename("a", "z");
    assert_eq!(survey(&mut workspace).changed, [a]);
}

#[test]
fn new_files_take_the_next_places_and_nothing_else_moves() {
    let folder = Folder::new(&["a", "b", "sub/c"]);
    let mut workspace = open(&folder.root());
    let mut canvas = Canvas::default();
    let first = workspace.scene().objects()[0].id;
    canvas.select(Selection::from_iter([first]));
    workspace.turn(&mut canvas, visual_manager_core::geometry::Turn::Right);
    let looks = |workspace: &Workspace| {
        let bounds = |count| -> Vec<Rect> {
            let objects = workspace.scene().objects()[..count].iter();
            objects.map(|object| object.bounds).collect()
        };
        (bounds(3), workspace.state(), workspace.can_undo())
    };
    let before = looks(&workspace);
    for name in ["d", "sub/e", "f"] {
        folder.write(name, name);
    }
    let applied = follow(&mut workspace, files(&folder, &["f", "sub/e", "d"]));
    assert_eq!((applied.added.len(), applied.changed), (3, vec![]));
    assert_eq!(looks(&workspace), before);
    assert_eq!(
        known(&workspace, &folder),
        is_found(&["a", "b", "sub/c", "d", "f", "sub/e"])
    );
    assert_eq!(counts(&workspace), (6, 2));
    let bounds: Vec<_> = (workspace.scene().objects().iter())
        .map(|object| object.bounds)
        .collect();
    for (index, one) in bounds.iter().enumerate() {
        let overlaps = |other: &Rect| one.intersects(*other);
        assert!(!bounds[..index].iter().any(overlaps));
    }
    assert!(workspace.undo(&mut canvas));
}

#[test]
fn replacing_a_file_atomically_keeps_its_object_and_shows_no_temporary_one() {
    let folder = Folder::new(&["a.jpg", "b.jpg"]);
    let mut workspace = open(&folder.root());
    let a = asset(&workspace, &folder.at("a.jpg"));
    let object = workspace.objects_of(a).next();
    folder.write("a.jpg~tmp", "another picture");
    folder.rename("a.jpg~tmp", "a.jpg");
    let applied = follow(&mut workspace, files(&folder, &["a.jpg~tmp", "a.jpg"]));
    assert_eq!((applied.added, applied.changed), (vec![], vec![a]));
    assert_eq!(workspace.objects_of(a).next(), object);
    assert_eq!(known(&workspace, &folder), is_found(&["a.jpg", "b.jpg"]));
}

/// The report may be about something that the previews have to know all the same.
#[test]
fn a_file_that_looks_as_before_is_named_and_nothing_else() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    let question = ask(&workspace, files(&folder, &["a", "nothing"])).unwrap();
    let mut seen = look(question);
    assert_eq!(seen.named, [asset(&workspace, &folder.at("a"))]);
    assert_eq!(workspace.reconcile(&mut seen, 10), None, "no news");
    assert!(seen.is_done());
}

/// Or its preview would be asked about twice.
#[test]
fn a_file_that_has_changed_is_told_once() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    folder.write("a", "longer than before");
    fs::remove_file(folder.at("b")).unwrap();
    let question = ask(&workspace, files(&folder, &["a", "b"])).unwrap();
    let mut seen = look(question);
    let [a, b] = ["a", "b"].map(|name| asset(&workspace, &folder.at(name)));
    assert_eq!(seen.named, [b], "nothing is there to be changed");
    assert_eq!(workspace.reconcile(&mut seen, 10).unwrap().changed, [a]);
}

#[test]
fn a_missing_file_keeps_its_place_and_comes_back() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    let a = asset(&workspace, &folder.at("a"));
    let object = workspace.objects_of(a).next();
    folder.rename("a", "../away");
    follow(&mut workspace, files(&folder, &["a"]));
    let missing = Presence::Absent(Absence::Missing);
    assert_eq!(workspace.presence(a), Some(missing));
    assert_eq!(counts(&workspace), (1, 1));
    folder.rename("../away", "a");
    let applied = follow(&mut workspace, files(&folder, &["a"]));
    assert_eq!((applied.added, applied.changed), (vec![], vec![a]));
    assert_eq!(workspace.presence(a), Some(Presence::Found));
    assert_eq!(workspace.objects_of(a).next(), object);
    assert_eq!(counts(&workspace), (2, 1));
}

#[test]
fn a_renamed_file_stays_the_same_whenever_its_names_are_looked_at() {
    // Both at once, the old one first, and the new one first.
    for order in [&[&["a", "z"][..]][..], &[&["a"], &["z"]], &[&["z"]]] {
        let folder = Folder::new(&["a", "b"]);
        let mut workspace = open(&folder.root());
        let (a, state) = (asset(&workspace, &folder.at("a")), workspace.state());
        folder.rename("a", "z");
        let mut hints = Hints::default();
        for names in order {
            let question = ask(&workspace, files(&folder, names)).unwrap();
            let mut seen = look(question);
            reconcile(&mut workspace, &mut seen);
            hints.again(seen.unfinished, Instant::now());
        }
        if order.len() == 1 && order[0].len() == 1 {
            // Only the new name was reported yet, and the old one is not forgotten.
            assert_eq!(workspace.catalog().len(), 2);
            follow(&mut workspace, due(&mut hints));
        }
        assert_eq!(known(&workspace, &folder), is_found(&["z", "b"]));
        assert_eq!(asset(&workspace, &folder.at("z")), a);
        assert_eq!((workspace.state(), counts(&workspace)), (state, (2, 1)));
    }
}

#[cfg(unix)]
#[test]
fn another_name_of_a_file_that_stays_is_a_new_file() {
    let folder = Folder::new(&["a"]);
    let mut workspace = open(&folder.root());
    fs::hard_link(folder.at("a"), folder.at("z")).unwrap();
    let mut seen = look(ask(&workspace, files(&folder, &["z"])).unwrap());
    reconcile(&mut workspace, &mut seen);
    let mut hints = Hints::default();
    hints.again(seen.unfinished, Instant::now());
    follow(&mut workspace, due(&mut hints));
    assert_eq!(known(&workspace, &folder), is_found(&["a", "z"]));
    assert_eq!(hints.take(Instant::now()), None);
}

/// Systems use the number of a deleted file again at once.
#[test]
fn a_new_file_with_the_number_of_a_deleted_one_is_no_rename() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    let a = asset(&workspace, &folder.at("a"));
    // The same file, but written again under its new name.
    folder.rename("a", "z");
    folder.write("z", "something else");
    follow(&mut workspace, files(&folder, &["a", "z"]));
    let missing = Presence::Absent(Absence::Missing);
    assert_eq!(workspace.presence(a), Some(missing));
    assert_ne!(asset(&workspace, &folder.at("z")), a);
}

#[test]
fn an_object_that_was_removed_does_not_return_with_its_file() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    let mut canvas = Canvas::default();
    let first = workspace.scene().objects()[0].id;
    canvas.select(Selection::from_iter([first]));
    assert!(workspace.remove(&mut canvas));
    folder.write("a", "edited");
    follow(&mut workspace, files(&folder, &["a"]));
    folder.rename("a", "z");
    follow(&mut workspace, files(&folder, &["a", "z"]));
    follow(&mut workspace, everything());
    assert_eq!(workspace.scene().objects().len(), 1);
    assert_eq!(known(&workspace, &folder), is_found(&["z", "b"]));
}

#[test]
fn a_folder_that_moves_takes_its_files_along() {
    let folder = Folder::new(&["a", "one/b", "one/two/c"]);
    let mut workspace = open(&folder.root());
    folder.rename("one", "other");
    let applied = follow(&mut workspace, folders(&folder, &["one", "other"]));
    assert_eq!((applied.added.len(), applied.changed.len()), (0, 2));
    let expected = is_found(&["a", "other/b", "other/two/c"]);
    assert_eq!(known(&workspace, &folder), expected);
    // Out of the folder that is open, and back under another name.
    folder.rename("other", "../other");
    follow(&mut workspace, folders(&folder, &["other"]));
    assert_eq!(counts(&workspace).0, 1);
    folder.rename("../other", "back");
    let applied = follow(&mut workspace, folders(&folder, &["back"]));
    assert_eq!((applied.added.len(), applied.changed.len()), (0, 2));
    let expected = is_found(&["a", "back/b", "back/two/c"]);
    assert_eq!(known(&workspace, &folder), expected);
    assert_eq!(counts(&workspace).0, 3);
}

/// A folder is read from where it is, however it was reported.
#[test]
fn only_what_is_within_reach_is_added() {
    let folder = Folder::new(&["a"]);
    let mut workspace = open(&folder.root());
    for name in [
        "1/2/3/4/in",
        "1/2/3/4/5/out",
        "._hidden/x",
        "1/._hidden/x",
        "1/._x",
        "1/a.vmanager",
    ] {
        folder.write(name, name);
    }
    fs::write(folder.0.join("outside"), "").unwrap();
    let mut hints = Hints::default();
    let now = Instant::now();
    for name in ["1/2/3/4/in", "1/2/3/4/5/out", "._hidden/x"] {
        hints.file(folder.root().join(name), now);
    }
    hints.file(folder.0.join("outside"), now);
    let applied = follow(&mut workspace, due(&mut hints));
    assert_eq!(applied.added.len(), 1);
    assert_eq!(known(&workspace, &folder), is_found(&["a", "1/2/3/4/in"]));

    folder.write("1/2/3/4/new", "");
    folder.write("1/2/3/4/5/new", "");
    for names in [
        &["1"][..],
        &["1", "1/2/3"],
        &["1/2/3/4"],
        &["1/2/3/4/5"],
        &["._hidden", "1/._hidden"],
    ] {
        let mut workspace = open(&folder.root());
        folder.write("1/2/3/4/newer", "");
        let applied = follow(&mut workspace, folders(&folder, names));
        let expected = usize::from(!names[0].contains("hidden") && names != ["1/2/3/4/5"]);
        assert_eq!(applied.added.len(), expected, "{names:?}");
        fs::remove_file(folder.at("1/2/3/4/newer")).unwrap();
    }
}

#[test]
fn unknown_files_elsewhere_are_nobodys_business() {
    let folder = Folder::new(&["a"]);
    let workspace = open(&folder.root());
    let pass = reported(&[folder.0.join("outside")], &[]);
    assert!(ask(&workspace, pass).is_none());
}

/// The old app kept lists of files, not folders.
#[test]
fn a_workspace_that_does_not_scan_gains_no_files() {
    let folder = Folder::new(&["a", "b"]);
    let mut document = open(&folder.root()).snapshot(Canvas::default().looks_at());
    let root = Root {
        path: folder.root(),
        scan: false,
    };
    document.root = Some(root);
    let mut workspace = Workspace::default();
    workspace.restore(document);
    survey(&mut workspace);
    let a = asset(&workspace, &folder.at("a"));
    folder.write("a", "edited");
    folder.write("new", "");
    let applied = follow(&mut workspace, files(&folder, &["a", "new"]));
    assert_eq!((applied.added, applied.changed), (vec![], vec![a]));
    follow(&mut workspace, reported(&[], &[folder.root()]));
    follow(&mut workspace, everything());
    assert_eq!(known(&workspace, &folder), is_found(&["a", "b"]));
}

/// Without a report that it is finished, nobody can know.
#[test]
fn a_file_that_is_being_written_is_held_back_but_not_for_good() {
    let folder = Folder::new(&["a"]);
    let mut workspace = open(&folder.root());
    folder.write("new", "");
    for pass in [
        files(&folder, &["new"]),
        reported(&[], &[folder.root()]),
        everything(),
    ] {
        let (mut hints, mut pass) = (Hints::default(), pass);
        for held in 0..5 {
            let mut question = ask(&workspace, pass.clone()).unwrap();
            question.calm = Duration::from_secs(3600);
            let mut seen = look(question);
            assert_eq!(reconcile(&mut workspace, &mut seen).added, []);
            assert_eq!(seen.unfinished.len(), 1);
            assert_eq!(seen.unfinished[0].holds, held + 1);
            assert_eq!(counts(&workspace), (1, 1));
            hints.again(seen.unfinished, Instant::now());
            pass = due(&mut hints);
        }
        let mut question = ask(&workspace, pass).unwrap();
        question.calm = Duration::from_secs(3600);
        assert_eq!(look(question).unfinished, []);
    }
    let applied = follow(&mut workspace, files(&folder, &["new"]));
    assert_eq!((applied.added.len(), counts(&workspace)), (1, (2, 1)));
}

#[test]
fn a_root_that_goes_away_and_returns() {
    let folder = Folder::new(&["a", "sub/b"]);
    let mut workspace = open(&folder.root());
    let before = known(&workspace, &folder);
    fs::rename(folder.root(), folder.0.join("away")).unwrap();
    follow(&mut workspace, everything());
    let end = |workspace: &Workspace| match workspace.ingestion() {
        Ingestion::Ended(_, end) => end.clone(),
        other => panic!("{other:?}"),
    };
    assert!(matches!(end(&workspace), ScanEnd::RootUnavailable(_)));
    assert_eq!(workspace.absences()[&Absence::Missing], 2);
    fs::rename(folder.0.join("away"), folder.root()).unwrap();
    folder.write("c", "");
    follow(&mut workspace, everything());
    assert_eq!(end(&workspace), ScanEnd::Exhausted);
    let now = known(&workspace, &folder);
    assert_eq!((&now[..2], now.len()), (&before[..], 3));
    assert_eq!(counts(&workspace), (3, 2));
}

#[test]
fn what_was_seen_before_the_workspace_changed_is_not_taken_over() {
    let folder = Folder::new(&["a", "b"]);
    fs::write(folder.0.join("elsewhere"), "").unwrap();
    let ways: [fn(&mut Workspace, &Folder); 3] = [
        |workspace, _| drop(survey(workspace)),
        |workspace, folder| {
            let a = asset(workspace, &folder.at("a"));
            let found = survey::look(&folder.0.join("elsewhere")).unwrap();
            workspace.relink(a, found).unwrap();
        },
        |workspace, folder| workspace.move_root(folder.0.clone()),
    ];
    for (index, change) in ways.into_iter().enumerate() {
        folder.write("new", "");
        let mut workspace = open(&folder.root());
        fs::remove_file(folder.at("new")).unwrap();
        let pass = files(&folder, &["new"]);
        let mut seen = look(ask(&workspace, pass.clone()).unwrap());
        change(&mut workspace, &folder);
        let before = workspace.absences();
        assert_eq!(workspace.reconcile(&mut seen, 10), None, "{index}");
        assert_eq!(workspace.absences(), before);
        assert!(!seen.is_done());
        assert_eq!(seen.pass, pass, "to be asked again");
    }
}

#[test]
fn a_live_change_is_not_counted_as_replaced_since_saving() {
    let folder = Folder::new(&["a", "b", "c"]);
    let mut workspace = open(&folder.root());
    folder.write("a~", "longer than it was");
    folder.rename("a~", "a");
    survey(&mut workspace);
    assert_eq!(workspace.doubts().unwrap().files, 1);
    workspace.accept();
    let exchanged = workspace.exchanged();
    folder.write("b~", "longer than it was");
    folder.rename("b~", "b");
    let applied = follow(&mut workspace, files(&folder, &["b"]));
    assert_eq!(applied.changed.len(), 1);
    assert_eq!(workspace.exchanged(), exchanged);
}

#[test]
fn arrivals_stay_hidden_while_only_flagged_ones_are_shown() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    let mut canvas = Canvas::default();
    let first = workspace.scene().objects()[0].id;
    canvas.select(Selection::from_iter([first]));
    workspace.toggle_flag(&mut canvas);
    workspace.show(&mut canvas, Filter::Flagged);
    folder.write("c", "");
    follow(&mut workspace, files(&folder, &["c"]));
    assert_eq!(workspace.scene().objects().len(), 3);
    assert_eq!(workspace.scene().shown().count(), 1);
    workspace.show(&mut canvas, Filter::All);
    assert_eq!(workspace.scene().shown().count(), 3);
}

#[test]
fn room_for_new_files_is_limited() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    for name in ["c", "d", "e"] {
        folder.write(name, "");
    }
    let limits = Limits {
        max_entries: 4,
        ..LIMITS
    };
    let pass = files(&folder, &["c", "d", "e"]);
    let mut question = workspace.question(pass, limits).unwrap();
    question.calm = Duration::ZERO;
    reconcile(&mut workspace, &mut look(question));
    assert_eq!(known(&workspace, &folder), is_found(&["a", "b", "c", "d"]));
}

/// Several files are edited, and then something else asks for a look at everything. A
/// disk is judged by its other files, whatever share of them that is.
#[test]
fn reported_files_are_edits_even_if_everything_is_looked_at() {
    let names = ["a", "b", "c", "sub/d", "sub/e", "gone"];
    for by_folder in [false, true] {
        let folder = Folder::new(&names);
        let mut workspace = open(&folder.root());
        fs::remove_file(folder.at("gone")).unwrap();
        follow(&mut workspace, files(&folder, &["gone"]));
        let edited: &[_] = match by_folder {
            true => &["sub/d", "sub/e"],
            false => &["a", "b", "c", "sub/d"],
        };
        for name in edited {
            folder.write(name, "longer than before");
        }
        let mut pass = match by_folder {
            true => folders(&folder, &["sub"]),
            false => files(&folder, edited),
        };
        pass.everything = true;
        let mut changed = follow(&mut workspace, pass).changed;
        changed.sort_unstable();
        let edited = edited.iter().map(|name| folder.at(name));
        let mut edited: Vec<_> = edited.map(|path| asset(&workspace, &path)).collect();
        edited.sort_unstable();
        assert_eq!(changed, edited);
        assert_eq!(workspace.doubts(), None);
        assert_eq!(counts(&workspace), (5, 2));
        for &asset in &edited {
            assert_eq!(workspace.revision(asset).unwrap().size, 18);
        }
    }
}

/// A change reported in one folder cannot corroborate a different file's revision.
#[test]
fn a_reported_folder_cannot_confirm_unreported_ambiguous_changes() {
    // Equal times, a difference within the timestamp tolerance, and one outside it.
    let original = UNIX_EPOCH + Duration::new(1_600_000_000, 11_234_000);
    for offset_us in [0, 500, 2_000] {
        let folder = Folder::new(&["big/a", "big/bb", "big/ccc", "big/dddd", "e", "f"]);
        let edited = ["big/a", "e", "f"];
        let set_time = |name, time| {
            let path = folder.at(name);
            let file = fs::File::open(path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(time))
                .unwrap();
            assert_eq!(file.metadata().unwrap().modified().unwrap(), time);
        };
        for name in edited {
            set_time(name, original);
        }
        let mut workspace = open(&folder.root());
        let reported = asset(&workspace, &folder.at("big/a"));
        let unreported = ["e", "f"].map(|name| folder.at(name));
        let ids = unreported.each_ref().map(|path| asset(&workspace, path));
        let saved = |workspace: &Workspace| {
            let snapshot = workspace.snapshot(Canvas::default().looks_at());
            unreported.each_ref().map(|path| {
                snapshot
                    .assets
                    .iter()
                    .find(|asset| asset.locator.as_path() == path)
                    .unwrap()
                    .clone()
            })
        };
        let before = saved(&workspace);
        for name in edited {
            folder.write(name, "longer than before");
            set_time(name, original + Duration::from_micros(offset_us));
        }
        let mut pass = folders(&folder, &["big"]);
        pass.everything = true;
        assert_eq!(
            follow(&mut workspace, pass).changed,
            [reported],
            "{offset_us} µs"
        );
        assert_eq!(workspace.doubts().unwrap().files, 2);
        for (id, prior) in ids.into_iter().zip(&before) {
            assert_eq!(
                workspace.presence(id),
                Some(Presence::Absent(Absence::Replaced))
            );
            assert_eq!(workspace.revision(id), prior.revision);
        }
        assert_eq!(saved(&workspace), before);
    }
}

/// A report about one file says nothing about the others, and does not bind it either.
#[test]
fn a_reported_file_on_another_disk_waits_with_the_others() {
    let folder = Folder::new(&["a", "b", "c", "d"]);
    let mut workspace = open(&folder.root());
    let a = asset(&workspace, &folder.at("a"));
    let saved = |workspace: &Workspace| {
        let known = workspace.known().into_iter().find(|known| known.id == a);
        known.unwrap().revision
    };
    let before = saved(&workspace);
    for name in ["a", "b", "c", "d"] {
        folder.write(name, "another card in the same reader");
    }
    let mut pass = files(&folder, &["a"]);
    pass.everything = true;
    follow(&mut workspace, pass);
    assert_eq!(workspace.doubts().map(|it| it.files), Some(3));
    assert!(workspace.is_unconfirmed(a));
    assert_eq!(saved(&workspace), before);
    // Nor does another one, now that the disk is in doubt.
    let applied = follow(&mut workspace, files(&folder, &["a", "b"]));
    assert_eq!(applied.added, []);
    assert_eq!(workspace.doubts().map(|it| it.files), Some(4));
    assert_eq!(saved(&workspace), before);
}

/// More names than can be remembered become their folder, and that of a known file can be
/// around the one that is shown.
#[test]
fn a_folder_around_the_root_hides_nothing_inside_it() {
    let folder = Folder::new(&["a", "b", "sub/c"]);
    let mut workspace = open(&folder.root());
    let elsewhere = folder.0.join("elsewhere");
    fs::write(&elsewhere, "").unwrap();
    let a = asset(&workspace, &folder.at("a"));
    let found = survey::look(&elsewhere).unwrap();
    workspace.relink(a, found).unwrap();
    fs::remove_file(folder.at("a")).unwrap();

    fs::write(&elsewhere, "edited").unwrap();
    for name in ["d", "e", "sub/f"] {
        folder.write(name, name);
    }
    let outer = folder.0.clone();
    let pass = reported(&[folder.at("d")], &[outer.clone(), folder.at("sub")]);
    let applied = follow(&mut workspace, pass);
    assert_eq!((applied.added.len(), applied.changed), (2, vec![a]));
    let applied = follow(&mut workspace, reported(&[], &[outer, folder.root()]));
    assert_eq!(applied.added.len(), 1);
    assert_eq!(counts(&workspace), (5, 2));
}

/// Looks as often as something is left for later, and returns how often that was.
#[cfg(unix)]
fn follow_all(workspace: &mut Workspace, pass: Pass) -> usize {
    let (mut hints, mut pass) = (Hints::default(), Some(pass));
    let later = Instant::now() + Duration::from_secs(3600);
    for count in 0..10 {
        let Some(next) = pass else { return count };
        let mut seen = look(ask(workspace, next).unwrap());
        reconcile(workspace, &mut seen);
        hints.again(seen.unfinished, Instant::now());
        pass = hints.take(later);
    }
    panic!("this never ends");
}

/// A system reports the name that was used and none of the others.
#[cfg(unix)]
#[test]
fn a_file_that_was_written_under_one_name_has_changed_under_all_of_them() {
    let folder = Folder::new(&["a", "sub/b", "other"]);
    fs::hard_link(folder.at("a"), folder.at("c")).unwrap();
    let mut workspace = open(&folder.root());
    let is_right = |workspace: &Workspace| {
        for (id, asset) in workspace.catalog().iter() {
            let path = asset.locator.as_path();
            let found = survey::look(path).unwrap();
            assert_eq!(workspace.revision(id), found.revision, "{}", path.display());
        }
    };
    folder.write("a", "longer than before");
    assert_eq!(follow_all(&mut workspace, files(&folder, &["a"])), 1);
    is_right(&workspace);
    // Even if that name is gone, or that of another file.
    folder.write("a", "edited and removed");
    fs::remove_file(folder.at("a")).unwrap();
    follow_all(&mut workspace, files(&folder, &["a"]));
    assert_eq!(known(&workspace, &folder)[0], ("a".into(), false));
    fs::hard_link(folder.at("c"), folder.at("a")).unwrap();
    follow_all(&mut workspace, files(&folder, &["a"]));
    is_right(&workspace);
    // Under a name that is new, too.
    fs::hard_link(folder.at("a"), folder.at("z")).unwrap();
    folder.write("z", "something else");
    follow_all(&mut workspace, files(&folder, &["z"]));
    is_right(&workspace);
    // And if only its folder was reported.
    fs::hard_link(folder.at("sub/b"), folder.at("y")).unwrap();
    follow_all(&mut workspace, files(&folder, &["y"]));
    folder.write("sub/b", "once more");
    follow_all(&mut workspace, folders(&folder, &["sub"]));
    is_right(&workspace);
    assert_eq!(workspace.catalog().len(), 6);
    // Nothing else is ever looked at twice.
    folder.write("other", "longer than before");
    assert_eq!(follow_all(&mut workspace, files(&folder, &["other"])), 1);
}

/// It is written between the looks at two of its names, each time.
#[cfg(unix)]
#[test]
fn names_of_a_file_that_never_agree_are_left_alone_after_a_while() {
    let folder = Folder::new(&["a"]);
    fs::hard_link(folder.at("a"), folder.at("b")).unwrap();
    let mut workspace = open(&folder.root());
    let later = Instant::now() + Duration::from_secs(3600);
    let (mut hints, size) = (Hints::default(), Cell::new(1));
    let (mut pass, mut looks) = (Some(files(&folder, &["a"])), 0);
    while let Some(next) = pass {
        looks += 1;
        assert!(looks < 20, "this never ends");
        let question = ask(&workspace, next).unwrap();
        let write = || {
            size.set(size.get() + 1);
            folder.write("a", &"x".repeat(size.get()));
            false
        };
        let mut seen = live::look(question, None, write).unwrap();
        reconcile(&mut workspace, &mut seen);
        hints.again(seen.unfinished, Instant::now());
        pass = hints.take(later);
    }
    assert_eq!(looks, 6);
    // Its writer closes it.
    follow_all(&mut workspace, files(&folder, &["b"]));
    let sizes = ["a", "b"].map(|name| {
        let revision = workspace.revision(asset(&workspace, &folder.at(name)));
        revision.unwrap().size
    });
    assert_eq!(sizes, [size.get() as u64; 2]);
}

#[test]
fn nothing_is_seen_once_nobody_waits_for_it() {
    let folder = Folder::new(&["a", "sub/b"]);
    let workspace = open(&folder.root());
    for pass in [
        files(&folder, &["new"]),
        folders(&folder, &["sub"]),
        everything(),
    ] {
        let question = ask(&workspace, pass).unwrap();
        assert!(live::look(question, None, || true).is_none());
    }
}

/// Remembers what it was asked to watch.
#[derive(Default)]
struct Fake {
    folders: Mutex<BTreeSet<PathBuf>>,
    root: Mutex<Option<PathBuf>>,
    files: Mutex<BTreeSet<PathBuf>>,
    /// Uses the last moment before a folder is read to change it.
    is_late: AtomicBool,
    numbers: Mutex<HashMap<PathBuf, FolderNumber>>,
    last_number: AtomicU64,
    /// Nobody can tell what happens to folders.
    is_shared: AtomicBool,
}

impl Fake {
    fn late() -> Self {
        let watcher = Self::default();
        watcher.is_late.store(true, Ordering::Relaxed);
        watcher
    }

    /// Another folder takes this place.
    fn exchange(&self, folder: &Path) {
        self.numbers.lock().unwrap().remove(folder);
    }

    fn next(&self) -> FolderNumber {
        FolderNumber(self.last_number.fetch_add(1, Ordering::Relaxed))
    }

    fn note(&self, folder: &Path) -> Option<FolderNumber> {
        let mut numbers = self.numbers.lock().unwrap();
        let number = numbers.entry(folder.into());
        folder
            .exists()
            .then(|| *number.or_insert_with(|| self.next()))
    }
}

impl Watcher for Fake {
    fn watch(&self, folder: &Path) -> Option<FolderNumber> {
        self.folders.lock().unwrap().insert(folder.into());
        if self.is_late.load(Ordering::Relaxed) {
            let _ = fs::write(folder.join("late"), "");
        }
        self.note(folder)
    }

    fn watch_root(&self, root: &Path) {
        *self.root.lock().unwrap() = Some(root.into());
    }

    fn watch_files(&self, folder: &Path, names: &[&OsStr]) -> Option<FolderNumber> {
        let paths = names.iter().map(|name| folder.join(name));
        self.files.lock().unwrap().extend(paths);
        self.note(folder)
    }

    fn number(&self, folder: &Path) -> Option<FolderNumber> {
        if self.is_shared.load(Ordering::Relaxed) || !folder.exists() {
            return None;
        }
        let known = self.numbers.lock().unwrap().get(folder).copied();
        Some(known.unwrap_or_else(|| self.next()))
    }

    fn collect(&self, _: &mut Hints, _: Instant) {}

    fn coverage(&self) -> Coverage {
        Coverage::Full
    }

    fn folders(&self) -> Option<usize> {
        Some(self.folders.lock().unwrap().len())
    }
}

/// As [`open`], but knows the folders again.
fn open_with(watcher: &Arc<Fake>, root: &Path) -> Workspace {
    let (mut discovery, mut workspace) = (Discovery::default(), Workspace::default());
    discovery.watch_with(Some(watcher.clone()));
    let generation = discovery.start(root.into(), LIMITS).unwrap();
    workspace.begin(generation, root.into());
    finish(&mut discovery, &mut workspace);
    workspace
}

/// Looks until nothing is left to look at, as the app does, and returns how often that was.
fn follow_with(watcher: &Fake, workspace: &mut Workspace, pass: Pass) -> usize {
    let (mut hints, now) = (Hints::default(), Instant::now());
    hints.put_back(pass, now);
    for count in 0..10 {
        let Some(pass) = hints.take(now + Duration::from_secs(3600)) else {
            return count;
        };
        let question = ask(workspace, pass).unwrap();
        let mut seen = live::look(question, Some(watcher), || false).unwrap();
        while workspace.reconcile(&mut seen, 2).is_some() {}
        match seen.is_done() {
            true => hints.again(seen.unfinished, now),
            false => hints.put_back(seen.pass, now),
        }
    }
    panic!("this never ends");
}

const CARD: [&str; 4] = ["1", "2", "3", "4"];

/// Another card with files of the same names is where this folder was.
fn exchange_card(watcher: &Fake, card: &Path) {
    let _ = fs::remove_dir_all(card);
    fs::create_dir(card).unwrap();
    for (index, name) in CARD.iter().enumerate() {
        fs::write(card.join(name), "another".repeat(index + 10)).unwrap();
    }
    watcher.exchange(card);
}

/// What is saved about the files of a card.
fn sizes(workspace: &Workspace, card: &Path) -> Vec<u64> {
    let known = workspace.known().into_iter();
    known
        .filter(|known| known.locator.as_path().starts_with(card))
        .map(|known| known.revision.unwrap().size)
        .collect()
}

/// Its folder is watched before anybody has looked at the files: because one of them was
/// pointed out, or by a look that came to nothing.
#[test]
fn another_card_is_judged_although_its_folder_is_watched_already() {
    for is_discarded in [false, true] {
        let folder = Folder::new(&CARD);
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &folder.root());
        let elsewhere = folder.0.join("elsewhere");
        fs::write(&elsewhere, "").unwrap();
        for name in CARD {
            fs::remove_file(folder.at(name)).unwrap();
        }
        follow_with(&watcher, &mut workspace, files(&folder, &CARD));
        exchange_card(&watcher, &folder.root());
        let first = asset(&workspace, &folder.at("1"));
        let mut pass = everything();
        if is_discarded {
            let question = ask(&workspace, pass).unwrap();
            let mut seen = live::look(question, Some(&*watcher), || false).unwrap();
            let found = survey::look(&elsewhere).unwrap();
            workspace.relink(first, found).unwrap();
            assert_eq!(workspace.reconcile(&mut seen, 10), None);
            pass = seen.pass;
        } else {
            let found = survey::look(&folder.at("1")).unwrap();
            workspace.relink(first, found).unwrap();
            assert!(
                watcher
                    .watch_files(&folder.root(), &[OsStr::new("1")])
                    .is_some()
            );
        }
        assert_eq!(follow_with(&watcher, &mut workspace, pass), 1);
        assert_eq!(workspace.doubts().map(|it| it.files), Some(3));
        let saved = sizes(&workspace, &folder.root());
        assert_eq!(saved[saved.len() - 3..], [1, 1, 1]);
    }
}

/// Known files on a card outside of the folder that is shown.
fn with_card() -> (Folder, PathBuf, Arc<Fake>, Workspace) {
    let folder = Folder::new(&CARD);
    let card = folder.0.join("card");
    let watcher = Arc::new(Fake::default());
    let mut workspace = open_with(&watcher, &folder.root());
    fs::create_dir(&card).unwrap();
    for (index, name) in CARD.iter().enumerate() {
        let id = asset(&workspace, &folder.at(name));
        fs::write(card.join(name), "x".repeat(index + 1)).unwrap();
        fs::remove_file(folder.at(name)).unwrap();
        let found = survey::look(&card.join(name)).unwrap();
        workspace.relink(id, found).unwrap();
    }
    assert_eq!(follow_with(&watcher, &mut workspace, everything()), 1);
    assert!(!workspace.is_in_doubt());
    (folder, card, watcher, workspace)
}

/// Some files are not enough to tell one disk from another, so nothing is taken for the
/// right one by a look at them.
#[test]
fn another_card_is_judged_whatever_leads_to_it() {
    for was_noticed in [true, false] {
        for case in 0..4 {
            let (folder, card, watcher, mut workspace) = with_card();
            let paths = CARD.map(|name| card.join(name));
            if was_noticed {
                fs::remove_dir_all(&card).unwrap();
                follow_with(&watcher, &mut workspace, reported(&paths, &[]));
                assert_eq!(workspace.absences()[&Absence::Missing], 4);
            }
            exchange_card(&watcher, &card);
            folder.write("note", "");
            let note = folder.at("note");
            let mut pass = match case {
                0 if !was_noticed => continue,
                // It has nothing to do with the card.
                0 => reported(&[note], &[]),
                1 | 2 => reported(&[note], std::slice::from_ref(&card)),
                // The folder around them was moved.
                _ => reported(&[&paths[..], &[note]].concat(), &[]),
            };
            pass.everything = case == 2;
            let looks = follow_with(&watcher, &mut workspace, pass);
            let expected = 1 + usize::from(case != 2);
            let case = (was_noticed, case);
            assert_eq!(workspace.doubts().map(|it| it.files), Some(4), "{case:?}");
            assert_eq!(sizes(&workspace, &card), [1, 2, 3, 4], "{case:?}");
            assert_eq!((looks, counts(&workspace).0), (expected, 1), "{case:?}");
        }
    }
}

/// It is the right one, whatever its file system says about the times and numbers.
#[test]
fn a_card_that_returns_is_taken_for_the_same() {
    let (folder, card, watcher, mut workspace) = with_card();
    let away = folder.0.join("away");
    fs::rename(&card, &away).unwrap();
    let paths = CARD.map(|name| card.join(name));
    follow_with(&watcher, &mut workspace, reported(&paths, &[]));
    // With other numbers, as FAT gives them at every mount.
    fs::create_dir(&card).unwrap();
    for name in CARD {
        let time = fs::metadata(away.join(name)).unwrap().modified().unwrap();
        fs::copy(away.join(name), card.join(name)).unwrap();
        let file = fs::File::options().write(true).open(card.join(name));
        file.unwrap().set_modified(time).unwrap();
    }
    watcher.exchange(&card);
    folder.write("note", "");
    let looks = follow_with(&watcher, &mut workspace, files(&folder, &["note"]));
    assert_eq!((looks, workspace.is_in_doubt()), (2, false));
    assert!(workspace.absences().is_empty());
    // It is known from now on, so edits are edits.
    for name in CARD {
        fs::write(card.join(name), "edited").unwrap();
    }
    let looks = follow_with(&watcher, &mut workspace, reported(&paths, &[]));
    assert_eq!((looks, workspace.is_in_doubt()), (1, false));
    assert_eq!(sizes(&workspace, &card), [6; 4]);
}

/// Individual hints do not establish the identity of an exchangeable disk.
#[test]
fn report_hints_cannot_rebind_files_on_an_exchangeable_disk() {
    let folder = Folder::new(&["1", "2", "3", "4", "gone"]);
    let watcher = Arc::new(Fake::default());
    watcher.is_shared.store(true, Ordering::Relaxed);
    let mut workspace = open_with(&watcher, &folder.root());
    let saved = sizes(&workspace, &folder.root());
    let originals: Vec<_> = CARD
        .iter()
        .map(|name| fs::File::open(folder.at(name)).unwrap())
        .collect();
    for name in CARD {
        fs::remove_file(folder.at(name)).unwrap();
    }
    fs::remove_file(folder.at("gone")).unwrap();
    follow_with(&watcher, &mut workspace, files(&folder, &CARD));
    for name in CARD {
        folder.write(name, "what another computer has put there");
    }
    let looks = follow_with(&watcher, &mut workspace, files(&folder, &CARD));
    assert_eq!(looks, 2, "a partial pass asks for a full volume check");
    assert_eq!(workspace.doubts().unwrap().files, CARD.len());
    assert_eq!(sizes(&workspace, &folder.root()), saved);
    drop(originals);
}

/// It looks like another name of that file until both are looked at.
#[test]
fn a_new_file_can_get_the_number_of_one_that_is_gone() {
    let folder = Folder::new(&["1", "gone"]);
    let watcher = Arc::new(Fake::default());
    let mut workspace = open_with(&watcher, &folder.root());
    fs::remove_file(folder.at("1")).unwrap();
    follow_with(&watcher, &mut workspace, files(&folder, &["1"]));
    folder.rename("gone", "1");
    folder.write("1", "written anew");
    let looks = follow_with(&watcher, &mut workspace, files(&folder, &["1"]));
    assert_eq!((looks, workspace.is_in_doubt()), (2, false));
    assert_eq!(sizes(&workspace, &folder.root()), [12, 4]);
}

/// Connecting it is reported as a folder that is new, and nothing in it is.
#[test]
fn a_disk_that_others_can_exchange_is_judged_when_it_is_connected() {
    let (_folder, card, watcher, mut workspace) = with_card();
    watcher.is_shared.store(true, Ordering::Relaxed);
    fs::remove_dir_all(&card).unwrap();
    let pass = || reported(&[], std::slice::from_ref(&card));
    follow_with(&watcher, &mut workspace, pass());
    exchange_card(&watcher, &card);
    follow_with(&watcher, &mut workspace, pass());
    assert_eq!(workspace.doubts().map(|it| it.files), Some(4));
    assert_eq!(sizes(&workspace, &card), [1, 2, 3, 4]);
}

/// Nothing that is known is there, but several files are gone.
#[test]
fn another_disk_without_known_files_is_noticed() {
    let (folder, card, watcher, mut workspace) = with_card();
    fs::remove_dir_all(&card).unwrap();
    watcher.exchange(&folder.root());
    folder.write("new", "");
    follow_with(&watcher, &mut workspace, everything());
    let doubts = workspace.doubts().map(|it| (it.files, it.new));
    assert_eq!(doubts, Some((0, 1)));
}

/// Each survey has a watcher of its own, which may give a number that the one before has
/// given to another folder.
#[test]
fn a_survey_makes_the_folders_known_that_it_has_read_and_no_others() {
    let folder = Folder::new(&["1", "2", "3", "4", "sub/a"]);
    let mut workspace = open_with(&Arc::new(Fake::default()), &folder.root());
    let edit = |contents: &str| {
        for name in CARD {
            folder.write(name, contents);
        }
    };
    fs::remove_dir_all(folder.at("sub")).unwrap();
    let watcher = Arc::new(Fake::default());
    let mut discovery = Discovery::default();
    discovery.watch_with(Some(watcher.clone()));
    for _ in 0..2 {
        // As in the app, where one discovery does it all, it is not the first.
        let (known, volumes) = (workspace.known(), workspace.volumes().to_vec());
        let survey = discovery.survey(Some(folder.root()), LIMITS, known, volumes);
        workspace.resume(survey.unwrap());
    }
    finish(&mut discovery, &mut workspace);
    edit("edited");
    follow_with(&watcher, &mut workspace, everything());
    assert_eq!(sizes(&workspace, &folder.root())[..4], [6; 4]);
    assert!(!workspace.is_in_doubt());

    edit("another card in the same reader");
    watcher.exchange(&folder.root());
    follow_with(&watcher, &mut workspace, everything());
    assert_eq!(workspace.doubts().map(|it| it.files), Some(4));
}

/// A folder was moved to another disk, with a link in its place.
#[cfg(target_os = "linux")]
#[test]
fn a_disk_behind_a_link_is_judged() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let folder = Folder::new(&["photos/1", "photos/2", "photos/3", "photos/4", "gone"]);
    let disk = PathBuf::from(format!("/dev/shm/vm-live-link-{}", std::process::id()));
    let device = |path: &Path| fs::metadata(path).unwrap().dev();
    assert_ne!(device(Path::new("/dev/shm")), device(&folder.0));
    let watcher = Arc::new(Fake::default());
    let mut workspace = open_with(&watcher, &folder.root());
    fs::remove_dir_all(folder.at("photos")).unwrap();
    symlink(&disk, folder.at("photos")).unwrap();
    exchange_card(&watcher, &disk);
    watcher.exchange(&folder.at("photos"));
    follow_with(&watcher, &mut workspace, everything());
    let doubts = workspace.doubts().map(|it| it.files);
    let saved = sizes(&workspace, &folder.at("photos"));
    fs::remove_dir_all(&disk).unwrap();
    assert_eq!((doubts, saved), (Some(4), vec![8; 4]));
}

/// Files that are being written, or were deleted and written anew, are not reported yet
/// when something else asks for a look at everything.
#[test]
fn files_that_differ_are_edits_while_their_folders_were_there_all_the_time() {
    let names = ["a", "b", "c", "sub/d", "sub/deep/e", "gone/f", "gone/g"];
    let folder = Folder::new(&names);
    let elsewhere = folder.0.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("h"), "").unwrap();
    // Whether it is taken for the same disk if only these folders were there before.
    let root = folder.root();
    let cases = [
        (vec![root.clone(), elsewhere.clone()], true),
        (
            vec![root.clone(), folder.at("sub"), elsewhere.clone()],
            true,
        ),
        // The one outside may be on another disk, which says nothing about these.
        (vec![root.clone()], true),
        (vec![elsewhere.clone(), folder.at("sub")], false),
        (vec![], false),
        // The one outside is gone, so nothing can be found there.
        (vec![root.clone()], true),
    ];
    let last = cases.len() - 1;
    for (index, (lasting, is_same)) in cases.into_iter().enumerate() {
        let _ = fs::remove_dir_all(folder.root());
        for name in names {
            folder.write(name, name);
        }
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &folder.root());
        let a = asset(&workspace, &folder.at("a"));
        let found = survey::look(&elsewhere.join("h")).unwrap();
        workspace.relink(a, found).unwrap();
        fs::remove_file(folder.at("a")).unwrap();
        follow_with(&watcher, &mut workspace, everything());
        folder.write("a", "a");
        fs::remove_dir_all(folder.at("gone")).unwrap();
        if index == last {
            fs::remove_dir_all(&elsewhere).unwrap();
        }
        for name in ["b", "c", "sub/d", "sub/deep/e", "new"] {
            folder.write(name, "another one than before");
        }
        let all = [&root, &folder.at("sub"), &folder.at("sub/deep"), &elsewhere];
        for place in all.into_iter().filter(|&it| !lasting.contains(it)) {
            watcher.exchange(place);
        }
        watcher.is_late.store(true, Ordering::Relaxed);
        let question = ask(&workspace, everything()).unwrap();
        let mut seen = live::look(question, Some(&*watcher), || false).unwrap();
        let applied = reconcile(&mut workspace, &mut seen);
        assert_eq!(workspace.is_in_doubt(), !is_same, "{index}");
        if is_same {
            let mut changed =
                ["b", "c", "sub/d", "sub/deep/e"].map(|name| asset(&workspace, &folder.at(name)));
            changed.sort_unstable();
            let mut told = applied.changed;
            told.sort_unstable();
            assert_eq!(told, changed);
            let missing = 2 + usize::from(index == last);
            assert_eq!(workspace.absences()[&Absence::Missing], missing);
            // With the three that the watcher has written.
            assert_eq!((applied.added.len(), counts(&workspace)), (5, (9, 3)));
        }
    }
}

/// It can hold the photos of another card, whether the right one was there before or not.
#[test]
fn another_folder_in_the_place_of_the_root_is_judged() {
    for was_there in [true, false] {
        let folder = Folder::new(&CARD);
        let mut workspace = open_with(&Arc::new(Fake::default()), &folder.root());
        let saved = sizes(&workspace, &folder.root());
        let watcher = Arc::new(Fake::default());
        if !was_there {
            fs::remove_dir_all(folder.root()).unwrap();
        }
        let mut discovery = Discovery::default();
        discovery.watch_with(Some(watcher.clone()));
        let (known, volumes) = (workspace.known(), workspace.volumes().to_vec());
        let survey = discovery.survey(Some(folder.root()), LIMITS, known, volumes);
        workspace.resume(survey.unwrap());
        finish(&mut discovery, &mut workspace);
        exchange_card(&watcher, &folder.root());
        follow_with(&watcher, &mut workspace, everything());
        assert_eq!(workspace.doubts().map(|it| it.files), Some(4));
        assert_eq!(sizes(&workspace, &folder.root()), saved);
        // Once the user agrees, it is the right one.
        workspace.accept();
        for name in CARD {
            folder.write(name, "edited");
        }
        follow_with(&watcher, &mut workspace, files(&folder, &CARD));
        assert_eq!(workspace.doubts(), None, "{was_there}");
        assert_eq!(sizes(&workspace, &folder.root()), [6; 4]);
    }
}

/// Nothing contradicts a card that is empty, or was emptied, and nothing speaks for it.
#[test]
fn a_card_without_known_files_is_not_taken_for_the_right_one() {
    for is_emptied in [false, true] {
        let folder = Folder::new(&["1", "2", "3", "4", "sub/a"]);
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &folder.root());
        let saved = sizes(&workspace, &folder.root());
        exchange_card(&watcher, &folder.root());
        if is_emptied {
            follow_with(&watcher, &mut workspace, everything());
            assert_eq!(workspace.doubts().map(|it| it.files), Some(4));
        }
        for name in CARD {
            fs::remove_file(folder.at(name)).unwrap();
        }
        follow_with(&watcher, &mut workspace, everything());
        assert_eq!(workspace.doubts(), None);
        for name in CARD {
            folder.write(name, "another photo with this name");
        }
        follow_with(&watcher, &mut workspace, files(&folder, &CARD));
        assert_eq!(workspace.doubts().map(|it| it.files), Some(4));
        assert_eq!(sizes(&workspace, &folder.root()), saved);
    }
}

/// Files that no folder has listed are read last, one by one, so there is no moment at
/// which nothing can happen.
#[test]
fn another_card_that_comes_while_missing_files_are_looked_for_is_judged() {
    let mut moments = 1..;
    loop {
        let moment = moments.next().unwrap();
        let folder = Folder::new(&["1", "2", "3", "4", "other"]);
        let card = folder.root();
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &card);
        let saved = sizes(&workspace, &card);
        for name in CARD {
            fs::remove_file(folder.at(name)).unwrap();
        }
        follow_with(&watcher, &mut workspace, everything());
        let question = ask(&workspace, everything()).unwrap();
        let calls = Cell::new(0);
        let insert = || {
            calls.set(calls.get() + 1);
            if calls.get() == moment {
                exchange_card(&watcher, &card);
            }
            false
        };
        let mut seen = live::look(question, Some(&*watcher), insert).unwrap();
        let _ = workspace.reconcile(&mut seen, 100);
        assert_eq!(sizes(&workspace, &card), saved, "{moment}");
        if calls.get() < moment {
            break assert!(moment > 5);
        }
        follow_with(&watcher, &mut workspace, everything());
        let doubts = workspace.doubts().map(|it| it.files);
        assert_eq!(doubts, Some(4), "{moment}");
        assert_eq!(sizes(&workspace, &card), saved, "{moment}");
    }
}

/// Its folder is reported as new, and none of its files is known.
#[test]
fn new_photos_on_a_disk_that_may_be_another_one_wait_as_after_a_survey() {
    for is_shared in [true, false] {
        let folder = Folder::new(&["card/1", "card/2", "card/3"]);
        let watcher = Arc::new(Fake::default());
        watcher.is_shared.store(is_shared, Ordering::Relaxed);
        let mut workspace = open_with(&watcher, &folder.root());
        fs::remove_dir_all(folder.at("card")).unwrap();
        let card = || folders(&folder, &["card"]);
        follow_with(&watcher, &mut workspace, card());
        folder.write("card/new", "");
        follow_with(&watcher, &mut workspace, card());
        // Otherwise it is known to be the same disk.
        let expected = is_shared.then_some((0, 1));
        let doubts = workspace.doubts().map(|it| (it.files, it.new));
        assert_eq!(doubts, expected);
    }
}

/// One of them was exchanged. The other was there all the time, so what is being written
/// there says nothing about it, and is no reason to hold anything.
#[cfg(target_os = "linux")]
#[test]
fn only_the_disk_that_may_be_another_one_is_judged() {
    use std::os::unix::fs::MetadataExt;
    let names = ["1", "2", "3", "4", "a", "b", "c", "d"];
    let folder = Folder::new(&names);
    let card = PathBuf::from(format!("/dev/shm/vm-live-card-{}", std::process::id()));
    let device = |path: &Path| fs::metadata(path).unwrap().dev();
    assert_ne!(device(Path::new("/dev/shm")), device(&folder.0));
    let watcher = Arc::new(Fake::default());
    let mut workspace = open_with(&watcher, &folder.root());
    fs::create_dir_all(&card).unwrap();
    for name in CARD {
        let id = asset(&workspace, &folder.at(name));
        fs::write(card.join(name), "x").unwrap();
        fs::remove_file(folder.at(name)).unwrap();
        workspace
            .relink(id, survey::look(&card.join(name)).unwrap())
            .unwrap();
    }
    follow_with(&watcher, &mut workspace, everything());
    let before = workspace.is_in_doubt();
    exchange_card(&watcher, &card);
    for name in &names[4..] {
        folder.write(name, "being written");
    }
    follow_with(&watcher, &mut workspace, everything());
    let doubts = workspace.doubts().map(|it| it.files);
    let all = [&card, &folder.root()].map(|place| sizes(&workspace, place));
    fs::remove_dir_all(&card).unwrap();
    assert_eq!((before, doubts), (false, Some(4)));
    assert_eq!(all, [[1; 4], [13; 4]]);
}

/// A card is pulled out while it is read, and the empty folder below it was there before.
#[test]
fn another_card_that_goes_while_it_is_read_is_not_taken_for_the_right_one() {
    for is_everything in [true, false] {
        let folder = Folder::new(&CARD);
        let root = folder.root();
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &root);
        let saved = sizes(&workspace, &root);
        let number = watcher.number(&root).unwrap();
        exchange_card(&watcher, &root);
        let mut pass = folders(&folder, &[""]);
        pass.everything = is_everything;
        let question = ask(&workspace, pass).unwrap();
        let calls = Cell::new(0);
        let pull = || {
            calls.set(calls.get() + 1);
            // It is asked once for the folder and for each file, so it is watched by now.
            if calls.get() == 1 + CARD.len() {
                watcher.numbers.lock().unwrap().insert(root.clone(), number);
            }
            false
        };
        let mut seen = live::look(question, Some(&*watcher), pull).unwrap();
        // If this is not enough, it is not taken over.
        let _ = workspace.reconcile(&mut seen, 100);
        assert!(calls.get() > CARD.len());
        assert_eq!(sizes(&workspace, &root), saved, "{is_everything}");
    }
}

/// They were listed, and deleted before anybody looked at them.
#[test]
fn files_that_go_while_they_are_listed_do_not_vouch_for_their_disk() {
    for moment in 1..20 {
        let folder = Folder::new(&CARD);
        let root = folder.root();
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &root);
        let saved = sizes(&workspace, &root);
        exchange_card(&watcher, &root);
        follow_with(&watcher, &mut workspace, everything());
        assert_eq!(workspace.doubts().map(|it| it.files), Some(4));

        let calls = Cell::new(0);
        let delete = || {
            calls.set(calls.get() + 1);
            if calls.get() == moment {
                for name in CARD {
                    fs::remove_file(root.join(name)).unwrap();
                }
            }
            false
        };
        let question = ask(&workspace, everything()).unwrap();
        let mut seen = live::look(question, Some(&*watcher), delete).unwrap();
        let _ = workspace.reconcile(&mut seen, 100);
        for name in CARD {
            folder.write(name, "what is copied to the other card then");
        }
        follow_with(&watcher, &mut workspace, files(&folder, &CARD));
        assert_eq!(sizes(&workspace, &root), saved, "{moment}");
    }
}

/// Their folder still says their names. Nothing else is known about them.
#[cfg(unix)]
#[test]
fn a_folder_that_only_says_names_hides_nothing_else() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new(&["a", "b", "sub/c"]);
    let watcher = Arc::new(Fake::default());
    let mut workspace = open_with(&watcher, &folder.root());
    let allow = |mode| {
        fs::set_permissions(folder.at("sub"), fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o644);
    let is_refused = fs::metadata(folder.at("sub/c")).is_err();
    fs::remove_file(folder.at("b")).unwrap();
    folder.write("new", "new");
    let question = ask(&workspace, everything()).unwrap();
    let mut seen = live::look(question, Some(&*watcher), || false).unwrap();
    let applied = workspace.reconcile(&mut seen, 100);
    allow(0o755);
    // Root may look at everything.
    if is_refused {
        assert_eq!(applied.map(|it| it.added.len()), Some(1));
        assert_eq!(workspace.absences().values().sum::<usize>(), 1);
    }
}

/// A path can still be on the same filesystem but name a different file when revisited.
#[test]
fn a_second_replacement_during_a_pass_cannot_update_the_saved_revision() {
    for moment in 1..20 {
        let folder = Folder::new(&["a"]);
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &folder.root());
        let id = asset(&workspace, &folder.at("a"));
        let saved = workspace.revision(id);
        folder.write("a", "first replacement, observed by the pass");
        let intermediate = survey::look(&folder.at("a")).unwrap().revision;
        assert_ne!(intermediate, saved);
        folder.write("replacement", "another file");
        let calls = Cell::new(0);
        let replace = || {
            calls.set(calls.get() + 1);
            if calls.get() == moment {
                fs::rename(folder.at("replacement"), folder.at("a")).unwrap();
            }
            false
        };
        let question = ask(&workspace, files(&folder, &["a"])).unwrap();
        let mut seen = live::look(question, Some(&*watcher), replace).unwrap();
        while workspace.reconcile(&mut seen, 100).is_some() {}
        if calls.get() >= moment {
            assert_ne!(workspace.revision(id), intermediate, "{moment}");
        }
    }
}

/// Some programs delete a file and write it again all the time.
#[test]
fn a_file_that_goes_meanwhile_does_not_hide_the_others() {
    for moment in 1..20 {
        let folder = Folder::new(&["a", "sub/b", "sub/c"]);
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &folder.root());
        folder.write("a", "edited, and gone soon");
        folder.write("sub/b", "edited as well");
        folder.write("sub/new", "new");
        let calls = Cell::new(0);
        let delete = || {
            calls.set(calls.get() + 1);
            if calls.get() == moment {
                fs::remove_file(folder.at("a")).unwrap();
            }
            false
        };
        let question = ask(&workspace, everything()).unwrap();
        let mut seen = live::look(question, Some(&*watcher), delete).unwrap();
        let applied = workspace
            .reconcile(&mut seen, 100)
            .expect("it is taken over");
        assert_eq!(applied.added.len(), 1, "{moment}");
        let b = asset(&workspace, &folder.at("sub/b"));
        assert!(applied.changed.contains(&b), "{moment}");
    }
}

/// Its place is empty before and after, as if nothing had been there.
#[cfg(target_os = "linux")]
#[test]
fn another_card_that_comes_and_goes_during_a_look_is_not_taken_for_the_right_one() {
    use std::os::unix::fs::symlink;
    let disk = PathBuf::from(format!("/dev/shm/vm-live-visit-{}", std::process::id()));
    // It can be there twice, or stay the second time.
    let moments = (1..16).flat_map(|comes| (comes + 1..16).map(move |goes| (comes, goes)));
    let moments = moments.flat_map(|(comes, goes)| {
        let returns = (goes + 1..=16).flat_map(|it| [(it, it + 1), (it, usize::MAX)]);
        returns.map(move |(returns, leaves)| [comes, goes, returns, leaves])
    });
    for moments in moments {
        let folder = Folder::new(&["local", "card/1", "card/2", "card/3", "card/4"]);
        let (root, card) = (folder.root(), folder.at("card"));
        let watcher = Arc::new(Fake::default());
        let mut workspace = open_with(&watcher, &root);
        let saved = sizes(&workspace, &card);
        fs::remove_dir_all(&card).unwrap();
        watcher.exchange(&card);
        follow_with(&watcher, &mut workspace, everything());

        exchange_card(&watcher, &disk);
        let calls = Cell::new(0);
        let visit = || {
            calls.set(calls.get() + 1);
            match moments.iter().position(|&it| it == calls.get()) {
                Some(0 | 2) => symlink(&disk, &card).unwrap(),
                Some(_) => fs::remove_file(&card).unwrap(),
                None => {}
            }
            false
        };
        let question = ask(&workspace, everything()).unwrap();
        let mut seen = live::look(question, Some(&*watcher), visit).unwrap();
        let _ = workspace.reconcile(&mut seen, 100);
        let live = sizes(&workspace, &card);
        follow_with(&watcher, &mut workspace, everything());
        fs::remove_dir_all(&disk).unwrap();
        let sizes = (live, sizes(&workspace, &card));
        assert_eq!(sizes, (saved.clone(), saved), "{moments:?}");
    }
}

/// What is held can only become the right one again by a look that judges all of it.
#[test]
fn a_disk_in_doubt_is_judged_even_if_it_was_there_all_the_time() {
    let folder = Folder::new(&["a", "b", "c"]);
    let watcher = Arc::new(Fake::default());
    let mut workspace = open_with(&watcher, &folder.root());
    fs::rename(folder.root(), folder.0.join("away")).unwrap();
    watcher.exchange(&folder.root());
    for name in ["a", "b", "c"] {
        folder.write(name, "another card in the same reader");
    }
    follow_with(&watcher, &mut workspace, everything());
    assert_eq!(workspace.doubts().map(|it| it.files), Some(3));
    fs::remove_dir_all(folder.root()).unwrap();
    fs::rename(folder.0.join("away"), folder.root()).unwrap();
    follow_with(&watcher, &mut workspace, everything());
    assert_eq!(workspace.doubts(), None);
    assert!(workspace.absences().is_empty());
}

#[test]
fn every_folder_is_watched_before_it_is_read() {
    let folder = Folder::new(&["a", "sub/b"]);
    let watcher = Arc::new(Fake::late());
    let mut workspace = open_with(&watcher, &folder.root());
    let read = BTreeSet::from([folder.root(), folder.at("sub")]);
    assert_eq!(*watcher.folders.lock().unwrap(), read);
    assert_eq!(*watcher.root.lock().unwrap(), Some(folder.root()));
    let found: BTreeSet<_> = known(&workspace, &folder).into_iter().collect();
    let all = is_found(&["a", "late", "sub/b", "sub/late"]);
    assert_eq!(found, BTreeSet::from_iter(all));

    // Also one that arrives later, with others inside.
    folder.write("new/deep/c", "");
    let question = ask(&workspace, folders(&folder, &["new"])).unwrap();
    let mut seen = live::look(question, Some(&*watcher), || false).unwrap();
    assert_eq!(reconcile(&mut workspace, &mut seen).added.len(), 3);
    assert!(
        watcher
            .folders
            .lock()
            .unwrap()
            .contains(&folder.at("new/deep"))
    );
    assert_eq!(counts(&workspace), (7, 4));
}

#[test]
fn known_files_outside_of_the_folder_are_watched_one_by_one() {
    let folder = Folder::new(&["a", "b"]);
    let mut workspace = open(&folder.root());
    let elsewhere = folder.0.join("elsewhere");
    fs::write(&elsewhere, "").unwrap();
    let a = asset(&workspace, &folder.at("a"));
    let found = survey::look(&elsewhere).unwrap();
    workspace.relink(a, found).unwrap();

    let watcher = Arc::new(Fake::late());
    let mut discovery = Discovery::default();
    discovery.watch_with(Some(watcher.clone()));
    let (known, volumes) = (workspace.known(), workspace.volumes().to_vec());
    let survey = discovery.survey(Some(folder.root()), LIMITS, known, volumes);
    workspace.resume(survey.unwrap());
    finish(&mut discovery, &mut workspace);
    let outside = BTreeSet::from([elsewhere.clone()]);
    assert_eq!(*watcher.files.lock().unwrap(), outside);

    // The folder of the file may have been another one meanwhile.
    watcher.files.lock().unwrap().clear();
    let question = ask(&workspace, everything()).unwrap();
    live::look(question, Some(&*watcher), || false).unwrap();
    assert_eq!(*watcher.files.lock().unwrap(), outside);

    fs::write(&elsewhere, "edited").unwrap();
    let applied = follow(&mut workspace, reported(&[elsewhere], &[]));
    assert_eq!(applied.changed, [a]);
}

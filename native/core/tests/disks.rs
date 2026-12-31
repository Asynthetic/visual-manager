//! Which disk is it? Cameras use names again, so another card in the same place can
//! have a file for each one that a workspace knows.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant, SystemTime},
};

use visual_manager_core::{
    canvas::Canvas,
    discovery::{Batch, Discovery, Limits, Poll, Progress, ScanEnd},
    document::{self, Document},
    evidence,
    geometry::Turn,
    identity::{AssetId, FileKey, Locator, Observation},
    live::{self, Hints, Seen},
    scene::Selection,
    survey::{self, Absence, Finding, Scope},
    workspace::{Applied, Doubts, Ingestion, Presence, Workspace},
};

const LIMITS: Limits = Limits {
    max_entries: 10_000,
    max_depth: 8,
};
const COUNT: usize = 40;

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "vm-disks-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    /// Where every card is mounted.
    fn card(&self) -> PathBuf {
        self.0.join("card")
    }

    /// Takes the card out and says where it is now.
    fn take_out(&self, name: &str) -> PathBuf {
        let away = self.0.join(name);
        fs::rename(self.card(), &away).unwrap();
        away
    }

    fn put_in(&self, card: &Path) {
        fs::rename(card, self.card()).unwrap();
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A photo that another program has not touched. All have one size, as uncompressed
/// ones do. `who` stands for what is in it and `hour` for when it was taken.
fn photo(folder: &Path, index: usize, who: u8, hour: u64) {
    write(folder, index, 300_000, who);
    set_time(&path(folder, index), taken(index, hour));
}

fn write(folder: &Path, index: usize, size: usize, who: u8) {
    let bytes = [who, index as u8].repeat(size / 2);
    fs::write(path(folder, index), bytes).unwrap();
}

/// Puts a new file in the place of a photo, as many editors do when they save.
fn replace(folder: &Path, index: usize, size: usize, who: u8) {
    const ASIDE: usize = 9_999;
    write(folder, ASIDE, size, who);
    fs::rename(path(folder, ASIDE), path(folder, index)).unwrap();
}

fn path(folder: &Path, index: usize) -> PathBuf {
    folder.join(format!("DSCF{index:04}.RAF"))
}

fn taken(index: usize, hour: u64) -> Duration {
    Duration::new(1_600_000_000 + hour * 3600 + index as u64, 123_456_700)
}

fn set_time(path: &Path, time: Duration) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + time).unwrap();
}

fn card(folder: &Path, who: u8, hour: u64) {
    fs::create_dir_all(folder).unwrap();
    for index in 0..COUNT {
        photo(folder, index, who, hour);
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

fn survey(workspace: &mut Workspace) -> Applied {
    let mut discovery = Discovery::default();
    let root = workspace.root().map(|root| root.path.clone());
    let volumes = workspace.volumes().to_vec();
    let generation = discovery.survey(root, LIMITS, workspace.known(), volumes);
    workspace.resume(generation.unwrap());
    finish(&mut discovery, workspace)
}

/// Learns the contents of some files, as the app does after each survey.
fn sample(workspace: &mut Workspace) {
    let contents = evidence::read_all(workspace.unsampled(), || false);
    workspace.learn_contents(contents);
}

fn snapshot(workspace: &Workspace) -> Document {
    workspace.snapshot(Canvas::default().looks_at())
}

/// Opens a folder and saves it with or without contents.
fn saved(folder: &Path, with_contents: bool) -> Document {
    let (mut discovery, mut workspace) = (Discovery::default(), Workspace::default());
    let generation = discovery.start(folder.into(), LIMITS).unwrap();
    workspace.begin(generation, folder.into());
    finish(&mut discovery, &mut workspace);
    if with_contents {
        sample(&mut workspace);
    }
    let document = snapshot(&workspace);
    let assets = document.assets.len();
    let sampled = if with_contents { assets.min(32) } else { 0 };
    assert_eq!(document.contents.len(), sampled);
    document
}

/// Goes through a file and looks for everything.
fn reopen(document: &Document) -> (Workspace, Applied) {
    let mut bytes = Vec::new();
    document.write(Path::new("/"), &mut bytes).unwrap();
    let read = document::parse(&bytes).unwrap().resolve(None);
    assert_eq!(read, *document);
    let mut workspace = Workspace::default();
    workspace.restore(read);
    let applied = survey(&mut workspace);
    (workspace, applied)
}

/// How many assets have a file, and how many have another one in its place.
fn found_and_held(workspace: &Workspace) -> (usize, usize) {
    let count = |presence| {
        let assets = workspace.catalog().iter();
        let is_so = |id: &AssetId| workspace.presence(*id) == Some(presence);
        assets.map(|(id, _)| id).filter(is_so).count()
    };
    let held = Presence::Absent(Absence::Replaced);
    (count(Presence::Found), count(held))
}

/// Whether the volume keeps times that need no rounding, and numbers with them. FAT
/// and exFAT do neither.
fn is_exact(folder: &Path) -> bool {
    let path = folder.join("probe");
    fs::write(&path, b"x").unwrap();
    set_time(&path, taken(0, 0));
    let revision = survey::look(&path).unwrap().revision.unwrap();
    fs::remove_file(&path).unwrap();
    revision.modified_ns % 10_000_000 != 0
}

/// The same card in a system that numbers its files anew at every mount and rounds
/// their times.
fn mounted_again(document: &Document, step: i64) -> Document {
    let mut document = document.clone();
    for asset in &mut document.assets {
        let revision = asset.revision.as_mut().unwrap();
        // What was saved is the rounded time, which comes to the same.
        revision.modified_ns -= revision.modified_ns % step;
        revision.file = revision.file.map(|file| file + 1_000_000);
        if let Some(content) = document.contents.get_mut(&asset.key) {
            content.modified_ns = revision.modified_ns;
        }
    }
    document
}

#[test]
fn a_card_with_equal_names_sizes_and_times_is_held() {
    for in_place in [false, true] {
        let folder = Folder::new();
        card(&folder.card(), 1, 0);
        let document = saved(&folder.card(), true);
        // Writing into the same files keeps their numbers.
        if !in_place {
            folder.take_out("away");
        }
        card(&folder.card(), 2, 0);
        let (workspace, applied) = reopen(&document);
        assert_eq!(found_and_held(&workspace), (0, COUNT), "{in_place}");
        assert_eq!(applied, Applied::default());
        assert_eq!(workspace.exchanged(), COUNT);
        let doubts = Doubts {
            files: COUNT,
            new: 0,
            fitting: 0,
            place: folder.card(),
            is_split: false,
            is_all_new: false,
        };
        assert_eq!(workspace.doubts(), Some(doubts));
    }
}

#[test]
fn saving_with_the_wrong_card_keeps_what_was_saved() {
    for (hour, with_contents) in [(0, true), (5, true), (5, false)] {
        let folder = Folder::new();
        card(&folder.card(), 1, 0);
        let document = saved(&folder.card(), with_contents);
        let original = folder.take_out("original");
        card(&folder.card(), 2, hour);
        let (mut workspace, _) = reopen(&document);
        assert_eq!(found_and_held(&workspace), (0, COUNT));
        // Nothing about the wrong card becomes evidence.
        assert!(workspace.unsampled().is_empty());
        let foreign = workspace.catalog().iter().map(|(id, asset)| {
            let path = asset.locator.as_path();
            let revision = survey::look(path).unwrap().revision.unwrap();
            let content = evidence::Content::read(path, &revision, || false);
            (id, content.unwrap())
        });
        let foreign = foreign.collect();
        workspace.learn_contents(foreign);
        let again = snapshot(&workspace);
        assert_eq!(again.assets, document.assets);
        assert_eq!(again.contents, document.contents);
        assert_eq!(again.objects, document.objects);

        folder.take_out("wrong");
        folder.put_in(&original);
        let (workspace, _) = reopen(&again);
        assert_eq!(found_and_held(&workspace), (COUNT, 0));
        assert_eq!((workspace.doubts(), workspace.exchanged()), (None, 0));
    }
}

#[test]
fn uncompressed_photos_taken_later_are_held_without_contents() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), false);
    folder.take_out("away");
    card(&folder.card(), 2, 5);
    let (workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (0, COUNT));
}

/// The limit of a workspace that was saved before contents were.
#[test]
fn without_contents_equal_names_sizes_and_times_are_taken_for_the_same() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), false);
    folder.take_out("away");
    card(&folder.card(), 2, 0);
    let (workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (COUNT, 0));
}

#[test]
fn a_card_with_other_names_adds_nothing_until_the_user_agrees() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    let original = folder.take_out("original");
    fs::create_dir(folder.card()).unwrap();
    for index in 100..159 {
        photo(&folder.card(), index, 2, 5);
    }
    let (mut workspace, applied) = reopen(&document);
    assert_eq!(applied, Applied::default());
    assert_eq!(workspace.absences(), [(Absence::Missing, COUNT)].into());
    let doubts = Doubts {
        files: 0,
        new: 59,
        fitting: 0,
        place: folder.card(),
        is_split: false,
        is_all_new: true,
    };
    assert_eq!(workspace.doubts(), Some(doubts));
    assert_eq!(snapshot(&workspace).assets, document.assets);

    let before = workspace.state();
    assert_eq!(workspace.accept().added.len(), 59);
    assert_ne!(workspace.state(), before);
    assert_eq!(workspace.scene().objects().len(), COUNT + 59);
    assert_eq!(workspace.doubts(), None);
    // They are known from now on, and more of them are nothing new.
    photo(&folder.card(), 200, 2, 5);
    let (workspace, applied) = reopen(&snapshot(&workspace));
    assert_eq!((applied.added.len(), workspace.doubts()), (1, None));

    folder.take_out("wrong");
    folder.put_in(&original);
    let (workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (COUNT, 0));
}

#[test]
fn new_files_on_a_card_that_is_held_are_left_out_too() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    folder.take_out("away");
    card(&folder.card(), 2, 5);
    photo(&folder.card(), 100, 2, 5);
    let (mut workspace, applied) = reopen(&document);
    assert!(applied.added.is_empty());
    let doubts = workspace.doubts().unwrap();
    assert_eq!((doubts.files, doubts.new), (COUNT, 1));
    assert_eq!(workspace.left_out(), 1);
    let applied = workspace.accept();
    assert_eq!(workspace.left_out(), 0);
    assert_eq!((applied.changed.len(), applied.added.len()), (COUNT, 1));
}

#[test]
fn accepting_takes_exactly_the_files_that_were_seen_and_is_an_edit() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    folder.take_out("away");
    card(&folder.card(), 2, 5);
    let (mut workspace, _) = reopen(&document);
    let seen = |index| survey::look(&path(&folder.card(), index)).unwrap().revision;
    let expected: Vec<_> = (0..COUNT).map(seen).collect();
    // Changed again while the question is on screen.
    folder.take_out("wrong");
    card(&folder.card(), 3, 9);

    let before = workspace.state();
    let applied = workspace.accept();
    assert_eq!((applied.changed.len(), applied.added.len()), (COUNT, 0));
    assert_ne!(workspace.state(), before);
    assert_eq!((workspace.doubts(), workspace.exchanged()), (None, 0));
    let accepted = snapshot(&workspace);
    let revisions: Vec<_> = accepted.assets.iter().map(|asset| asset.revision).collect();
    assert_eq!(revisions, expected);
    assert!(accepted.contents.is_empty());
    let state = workspace.state();
    assert_eq!(workspace.accept(), Applied::default(), "nothing is left");
    assert_eq!(workspace.state(), state);

    let (workspace, _) = reopen(&accepted);
    assert_eq!(found_and_held(&workspace), (0, COUNT), "the third card");
    fs::remove_dir_all(folder.card()).unwrap();
    folder.put_in(&folder.0.join("wrong"));
    let (mut workspace, _) = reopen(&accepted);
    assert_eq!(workspace.doubts(), None);
    sample(&mut workspace);
    assert_eq!(snapshot(&workspace).contents.len(), 32);
}

#[test]
fn flags_turns_and_bounds_survive_doubt_acceptance_and_relinking() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let mut workspace = Workspace::default();
    workspace.restore(saved(&folder.card(), true));
    let mut canvas = Canvas::default();
    let some = [3, 7].map(|index| workspace.scene().objects()[index].id);
    canvas.select(some.into_iter().collect::<Selection>());
    assert!(workspace.toggle_flag(&mut canvas));
    assert!(workspace.turn(&mut canvas, Turn::Right));
    assert!(workspace.duplicate(&mut canvas));
    let document = snapshot(&workspace);
    let kept = |workspace: &Workspace| {
        let now = snapshot(workspace);
        let flags: Vec<_> = now.assets.iter().map(|asset| asset.flagged).collect();
        assert_eq!(flags.iter().filter(|&&flagged| flagged).count(), 2);
        assert_eq!(now.objects, document.objects);
    };

    let original = folder.take_out("original");
    card(&folder.card(), 2, 5);
    let (mut workspace, _) = reopen(&document);
    kept(&workspace);
    let held = workspace.absent();
    for known in &held {
        let name = known.locator.as_path().file_name().unwrap();
        let found = survey::look(&original.join(name)).unwrap();
        workspace.relink(known.id, found).unwrap();
    }
    kept(&workspace);
    assert_eq!((workspace.doubts(), workspace.exchanged()), (None, 0));

    let (mut workspace, _) = reopen(&document);
    assert_eq!(workspace.accept().changed.len(), COUNT);
    kept(&workspace);
}

#[test]
fn an_asset_that_was_pointed_elsewhere_is_not_accepted_with_the_rest() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    let original = folder.take_out("original");
    card(&folder.card(), 2, 5);
    let (mut workspace, _) = reopen(&document);
    let right = path(&original, 0);
    let asset = workspace.absent()[0].id;
    let found = survey::look(&right).unwrap();
    workspace.relink(asset, found).unwrap();
    assert_eq!(workspace.doubts().unwrap().files, COUNT - 1);
    assert_eq!(workspace.accept().changed.len(), COUNT - 1);
    let locator = &workspace.catalog().get(asset).unwrap().locator;
    assert_eq!(*locator, Locator::new(right));
}

/// Twenty-five photos that fit and fifteen others under the names of the rest.
fn partly_equal(folder: &Folder) -> Document {
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    folder.take_out("original");
    card(&folder.card(), 1, 0);
    for index in 25..COUNT {
        photo(&folder.card(), index, 2, 5);
    }
    document
}

#[test]
fn a_fitting_file_that_was_pointed_elsewhere_is_not_accepted_with_its_disk() {
    let folder = Folder::new();
    let (mut workspace, _) = reopen(&partly_equal(&folder));
    assert_eq!(found_and_held(&workspace), (25, 15));
    let (asset, _) = workspace.catalog().iter().next().unwrap();
    assert!(workspace.is_unconfirmed(asset));
    let right = path(&folder.0.join("original"), 0);
    let found = survey::look(&right).unwrap();
    let revision = found.revision;
    assert_ne!(workspace.revision(asset), revision);
    workspace.relink(asset, found).unwrap();
    assert!(!workspace.is_unconfirmed(asset));
    workspace.accept();
    assert_eq!(workspace.revision(asset), revision);
    assert_eq!(snapshot(&workspace).assets[0].revision, revision);
}

#[test]
fn accepting_brings_nothing_back_that_only_an_earlier_survey_has_found() {
    let folder = Folder::new();
    let document = partly_equal(&folder);
    let (mut workspace, _) = reopen(&document);
    fs::remove_file(path(&folder.card(), 0)).unwrap();
    survey(&mut workspace);
    assert_eq!(found_and_held(&workspace), (24, 15));
    workspace.accept();
    let (asset, _) = workspace.catalog().iter().next().unwrap();
    let missing = Presence::Absent(Absence::Missing);
    assert_eq!(workspace.presence(asset), Some(missing));
    let accepted = snapshot(&workspace);
    assert_eq!(accepted.assets[0].revision, document.assets[0].revision);
}

#[test]
fn a_fitting_file_on_a_disk_in_doubt_is_unconfirmed_until_the_user_agrees() {
    let folder = Folder::new();
    let document = partly_equal(&folder);
    let (mut workspace, _) = reopen(&document);
    let (asset, known) = workspace.catalog().iter().next().unwrap();
    let found = survey::look(known.locator.as_path()).unwrap();
    assert!(workspace.is_unconfirmed(asset));

    // The next look has not come to it yet.
    let mut discovery = Discovery::default();
    let generation = discovery.start(folder.card(), LIMITS).unwrap();
    discovery.stop();
    workspace.resume(generation);
    assert_eq!(workspace.presence(asset), Some(Presence::Unchecked));
    // Then it has, and what is in doubt may still follow.
    let mut look = |findings, end| {
        let batch = Batch {
            generation,
            observations: Vec::new(),
            progress: Progress::default(),
            findings,
            volumes: Vec::new(),
            folders: Vec::new(),
            flushed_at: Instant::now(),
            end,
        };
        workspace.apply(batch).unwrap();
        workspace.is_unconfirmed(asset)
    };
    assert!(look(vec![Finding::Likely(asset, found)], None));
    // Nothing did, but the survey has not said either that the disk is the right one.
    assert!(look(Vec::new(), Some(ScanEnd::Exhausted)));
    assert_eq!(workspace.doubts().unwrap().fitting, 1);
    workspace.accept();
    assert!(!workspace.is_unconfirmed(asset));
    assert_eq!(workspace.doubts(), None);
}

#[test]
fn a_changed_sample_needs_confirmation_even_on_a_matching_volume() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    for size in [200_000, 300_000] {
        write(&folder.card(), 0, size, 9);
        let (mut workspace, _) = reopen(&document);
        assert_eq!(found_and_held(&workspace), (COUNT - 1, 1), "{size}");
        assert_eq!(snapshot(&workspace).contents, document.contents);
        workspace.accept();
        assert_eq!(found_and_held(&workspace), (COUNT, 0));
        assert_eq!(snapshot(&workspace).contents.len(), 31);
    }
}

#[test]
fn several_size_and_time_changes_on_reopen_require_confirmation() {
    let folder = Folder::new();
    for with_contents in [true, false] {
        card(&folder.card(), 1, 0);
        let document = saved(&folder.card(), with_contents);
        for index in 0..5 {
            write(&folder.card(), index, 200_000 + 2 * index, 9);
        }
        let (workspace, _) = reopen(&document);
        assert_eq!(found_and_held(&workspace), (COUNT - 5, 5));
        assert_eq!(snapshot(&workspace).assets, document.assets);
        assert_eq!(workspace.doubts().unwrap().files, 5);
    }
}

#[test]
fn files_that_differ_in_a_partly_equal_copy_are_held() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    let away = folder.take_out("away");
    fs::create_dir(folder.card()).unwrap();
    for index in 0..COUNT {
        let is_equal = index < 25;
        let (who, hour) = if is_equal { (1, 0) } else { (2, 5) };
        photo(&folder.card(), index, who, hour);
    }
    let number = |folder: &Path| survey::look(&path(folder, 0)).unwrap().file_key;
    assert_ne!(number(&away), number(&folder.card()));
    // More new ones than known ones that fit, so that they could speak for the disk.
    for index in 100..130 {
        photo(&folder.card(), index, 2, 9);
    }
    let (mut workspace, applied) = reopen(&document);
    let is_as_before = |workspace: &Workspace| {
        assert_eq!(found_and_held(workspace), (25, 15));
        assert_eq!((workspace.left_out(), workspace.unconfirmed()), (30, 25));
        // Files that fit are no evidence for as long as the others are in doubt.
        assert!(workspace.unsampled().is_empty());
        let saved = snapshot(workspace);
        let mut both = saved.assets.iter().zip(&document.assets);
        assert!(both.all(|(now, before)| now.revision == before.revision));
        saved
    };
    assert_eq!(applied.added.len(), 0);
    is_as_before(&workspace);
    // Without an answer, neither looking again nor opening again changes anything.
    survey(&mut workspace);
    let saved = is_as_before(&workspace);
    is_as_before(&reopen(&saved).0);

    workspace.accept();
    assert_eq!(found_and_held(&workspace), (40 + 30, 0));
    assert_eq!((workspace.left_out(), workspace.unconfirmed()), (0, 0));

    folder.take_out("wrong");
    folder.put_in(&away);
    let (workspace, _) = reopen(&saved);
    assert_eq!(
        (found_and_held(&workspace), workspace.doubts()),
        ((40, 0), None)
    );
}

#[test]
fn a_copy_that_lost_its_times_requires_confirmation_for_unsampled_files() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let (with, without) = (saved(&folder.card(), true), saved(&folder.card(), false));
    folder.take_out("away");
    card(&folder.card(), 1, 9);
    let (mut workspace, _) = reopen(&with);
    let sampled = with.contents.len();
    assert_eq!(found_and_held(&workspace), (sampled, COUNT - sampled));
    assert_eq!(snapshot(&workspace).assets, with.assets);
    assert_eq!(workspace.doubts().unwrap().files, COUNT - sampled);
    workspace.accept();
    assert_eq!(found_and_held(&reopen(&snapshot(&workspace)).0), (COUNT, 0));
    // One size only, so nothing speaks for them.
    assert_eq!(found_and_held(&reopen(&without).0), (0, COUNT));
}

#[test]
fn a_reused_file_number_cannot_authorize_a_replacement() {
    for size in [200_000, 300_000] {
        let folder = Folder::new();
        let mut document = few(&folder, 1);
        document.assets[0].flagged = true;
        replace(&folder.card(), 0, size, 9);
        let source = path(&folder.card(), 0);
        set_time(&source, taken(0, 1));
        let replacement = survey::look(&source).unwrap().revision.unwrap();
        let saved = document.assets[0].revision.as_mut().unwrap();
        assert_ne!(saved.modified_ns, replacement.modified_ns);
        // Simulate a new card or remount reusing the saved file number.
        saved.file = replacement.file;
        let (workspace, _) = reopen(&document);
        assert_eq!(found_and_held(&workspace), (0, 1));
        let snapshot = snapshot(&workspace);
        assert_eq!(snapshot.assets, document.assets);
        assert_eq!(snapshot.contents, document.contents);
        assert_eq!(snapshot.objects, document.objects);
    }
}

#[test]
fn contradicted_samples_wait_whether_or_not_their_times_match() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    for index in COUNT..64 {
        photo(&folder.card(), index, 1, 0);
    }
    let document = saved(&folder.card(), true);
    // As tools do that write a rating.
    photo(&folder.card(), 0, 9, 0);
    let (workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (63, 1));
    assert_eq!(workspace.doubts().unwrap().files, 1);
    // Another file whose size and time both changed is held as well.
    write(&folder.card(), 1, 200_000, 9);
    assert_eq!(found_and_held(&reopen(&document).0), (62, 2));
}

/// Its old contents must not speak against it for ever.
#[test]
fn agreeing_to_a_photo_changed_with_its_time_kept_ends_the_question() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    photo(&folder.card(), 0, 9, 0);
    let (mut workspace, _) = reopen(&document);
    assert_eq!(workspace.doubts().unwrap().files, 1);
    workspace.accept();
    let (workspace, _) = reopen(&snapshot(&workspace));
    assert_eq!(
        (found_and_held(&workspace), workspace.doubts()),
        ((COUNT, 0), None)
    );
}

/// Agreeing says that this is the right disk, so what was renamed there is found.
#[test]
fn agreeing_finds_photos_that_were_renamed_beside_several_edits() {
    let folder = Folder::new();
    if !is_exact(&folder.0) {
        return; // Its numbers may change at any time.
    }
    card(&folder.card(), 1, 0);
    let mut document = saved(&folder.card(), true);
    for asset in &mut document.assets {
        asset.flagged = true;
    }
    for index in 0..25 {
        write(&folder.card(), index, 200_000 + 2 * index, 9);
    }
    fs::rename(path(&folder.card(), 39), path(&folder.card(), 139)).unwrap();
    photo(&folder.card(), 200, 1, 9);
    let (mut workspace, applied) = reopen(&document);
    assert_eq!(applied.added.len(), 0);
    let doubts = workspace.doubts().unwrap();
    assert_eq!((doubts.files, doubts.new), (25, 2));

    let applied = workspace.accept();
    assert_eq!(applied.added.len(), 1);
    let locators: Vec<_> = workspace.catalog().iter().collect();
    assert_eq!(locators.len(), COUNT + 1);
    let new_name = path(&folder.card(), 139);
    let renamed = locators
        .iter()
        .find(|(_, it)| it.locator.as_path() == new_name);
    assert!(workspace.is_flagged(renamed.unwrap().0));
    assert_eq!(found_and_held(&workspace), (COUNT + 1, 0));
    assert_eq!(reopen(&snapshot(&workspace)).0.doubts(), None);
}

#[test]
fn a_rename_is_not_taken_from_another_disk() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    photo(&folder.card(), 90, 1, 0);
    let document = saved(&folder.card(), true);
    // The same number, size and time under another name.
    fs::rename(path(&folder.card(), 90), path(&folder.card(), 91)).unwrap();
    let is_renamed = |workspace: &Workspace| !workspace.absences().contains_key(&Absence::Missing);
    assert!(is_renamed(&reopen(&document).0));
    card(&folder.card(), 2, 5);
    let (workspace, applied) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (0, COUNT));
    assert!(!is_renamed(&workspace));
    assert_eq!(
        (applied.added.len(), workspace.doubts().unwrap().new),
        (0, 1)
    );
}

#[test]
fn a_rename_is_not_taken_from_a_file_with_other_contents() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    fs::rename(path(&folder.card(), 0), path(&folder.card(), 90)).unwrap();
    assert_eq!(found_and_held(&reopen(&document).0), (COUNT, 0));
    write(&folder.card(), 90, 300_000, 9);
    set_time(&path(&folder.card(), 90), taken(0, 0));
    let (workspace, applied) = reopen(&document);
    assert_eq!(workspace.absences(), [(Absence::Missing, 1)].into());
    assert_eq!(applied.added.len(), 1);
}

#[test]
fn a_card_that_comes_back_is_found_with_its_old_evidence() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    let (mut workspace, _) = reopen(&document);
    let original = folder.take_out("original");
    card(&folder.card(), 2, 0);
    survey(&mut workspace);
    assert_eq!(found_and_held(&workspace), (0, COUNT));
    folder.take_out("wrong");
    survey(&mut workspace);
    assert_eq!(workspace.absences(), [(Absence::Missing, COUNT)].into());
    assert_eq!(workspace.doubts(), None);
    folder.put_in(&original);
    survey(&mut workspace);
    assert_eq!(found_and_held(&workspace), (COUNT, 0));
    assert_eq!((workspace.doubts(), workspace.exchanged()), (None, 0));
    let again = snapshot(&workspace);
    assert_eq!(again.assets, document.assets);
    assert_eq!(again.contents, document.contents);
}

/// A plain copy: other times, and two photos in it were edited. The rest fits by its
/// contents, which must not cost the original what is known about it.
#[test]
fn saving_in_doubt_keeps_the_evidence_of_files_that_fit_as_well() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    for index in COUNT..64 {
        photo(&folder.card(), index, 1, 0);
    }
    let document = saved(&folder.card(), true);
    let is_unread = |index: &usize| {
        let key = document.assets[*index].key;
        !document.contents.contains_key(&key)
    };
    let edited: Vec<_> = (0..64).filter(is_unread).take(2).collect();
    let original = folder.take_out("original");
    fs::create_dir(folder.card()).unwrap();
    for index in 0..64 {
        photo(&folder.card(), index, 1, 30);
    }
    for &index in &edited {
        write(&folder.card(), index, 400_000, 9);
    }
    let (mut workspace, _) = reopen(&document);
    let sampled = document.contents.len();
    assert_eq!(found_and_held(&workspace), (sampled, 64 - sampled));
    let in_doubt = snapshot(&workspace);
    assert_eq!(in_doubt.assets, document.assets);
    assert_eq!(in_doubt.contents, document.contents);
    // Who asks about a file hears what is there now.
    let seen = |index| survey::look(&path(&folder.card(), index)).unwrap().revision;
    let ids: Vec<_> = workspace.catalog().iter().map(|(id, _)| id).collect();
    for (index, &id) in ids.iter().enumerate() {
        if is_unread(&index) {
            assert_eq!(
                workspace.presence(id),
                Some(Presence::Absent(Absence::Replaced))
            );
            assert_eq!(workspace.revision(id), document.assets[index].revision);
        } else {
            assert_eq!(workspace.presence(id), Some(Presence::Found));
            assert_eq!(workspace.revision(id), seen(index));
        }
    }

    // The answer is about the whole disk.
    workspace.accept();
    let accepted = snapshot(&workspace);
    let revisions: Vec<_> = accepted.assets.iter().map(|asset| asset.revision).collect();
    assert_eq!(revisions, (0..64).map(seen).collect::<Vec<_>>());
    sample(&mut workspace);
    assert_eq!(snapshot(&workspace).contents.len(), 32);
    let (workspace, _) = reopen(&accepted);
    assert_eq!(
        (found_and_held(&workspace), workspace.doubts()),
        ((64, 0), None)
    );

    folder.take_out("copy");
    folder.put_in(&original);
    let (workspace, _) = reopen(&in_doubt);
    assert_eq!(
        (found_and_held(&workspace), workspace.doubts()),
        ((64, 0), None)
    );
}

#[test]
fn a_file_that_fits_on_a_disk_in_doubt_teaches_nothing_about_its_contents() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    for index in 25..COUNT {
        photo(&folder.card(), index, 2, 5);
    }
    let away = folder.take_out("away");
    fs::create_dir(folder.card()).unwrap();
    for index in 0..COUNT {
        fs::copy(path(&away, index), path(&folder.card(), index)).unwrap();
        let hour = if index < 25 { 0 } else { 5 };
        set_time(&path(&folder.card(), index), taken(index, hour));
    }
    let (mut workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (25, 15));
    let fitting = workspace.known().into_iter().take(25);
    let read = evidence::read_all(fitting.collect(), || false);
    assert_eq!(read.len(), 25);
    workspace.learn_contents(read);
    assert_eq!(snapshot(&workspace).contents, document.contents);
}

/// Another card with one name in common. That one says more than none would.
#[test]
fn one_colliding_name_does_not_let_another_card_in() {
    for (hour, with_contents) in [(5, true), (5, false), (0, true)] {
        let folder = Folder::new();
        card(&folder.card(), 1, 0);
        let document = saved(&folder.card(), with_contents);
        let original = folder.take_out("original");
        fs::create_dir(folder.card()).unwrap();
        photo(&folder.card(), 0, 2, hour);
        for index in COUNT..COUNT + 59 {
            photo(&folder.card(), index, 2, 5);
        }
        let (workspace, applied) = reopen(&document);
        assert_eq!(applied, Applied::default(), "{hour} {with_contents}");
        assert_eq!(found_and_held(&workspace), (0, 1));
        let doubts = workspace.doubts().unwrap();
        assert_eq!((doubts.files, doubts.new), (1, 59));
        let after = snapshot(&workspace);
        assert_eq!(after.assets, document.assets);
        assert_eq!(after.contents, document.contents);
        folder.take_out("wrong");
        folder.put_in(&original);
        let (workspace, _) = reopen(&after);
        assert_eq!(
            (found_and_held(&workspace), workspace.doubts()),
            ((COUNT, 0), None)
        );
    }
}

/// A small file that a camera writes on every card, at another time on each.
fn index_file(card: &Path, index: usize, hour: u64) {
    let path = card.join(format!("INDEX{index}.CTG"));
    fs::write(&path, [index as u8; 1024]).unwrap();
    set_time(&path, taken(index, hour));
}

#[test]
fn a_file_that_every_card_has_does_not_let_another_one_in() {
    for (common, colliding) in [(1, 0), (1, 1), (1, 2), (2, 0), (2, 1), (3, 1)] {
        let folder = Folder::new();
        fs::create_dir(folder.card()).unwrap();
        for index in 0..common {
            index_file(&folder.card(), index, 0);
        }
        for index in 0..29 {
            photo(&folder.card(), index, 1, 0);
        }
        let document = saved(&folder.card(), true);
        let original = folder.take_out("original");
        fs::create_dir(folder.card()).unwrap();
        for index in 0..common {
            index_file(&folder.card(), index, 500);
        }
        for index in 29 - colliding..90 {
            photo(&folder.card(), index, 2, 500);
        }
        let (workspace, applied) = reopen(&document);
        assert_eq!(applied.added, [], "{common} {colliding}");
        assert_eq!(applied.changed.len(), common, "of which another is there");
        assert_eq!(found_and_held(&workspace), (common, colliding));
        let doubts = workspace.doubts().unwrap();
        assert_eq!((doubts.files, doubts.new), (colliding, 61));
        assert!(!doubts.is_all_new, "some are there");
        // Its picture must not shape the canvas either.
        let is_there = |id: &AssetId| workspace.presence(*id) == Some(Presence::Found);
        let mut there = workspace
            .catalog()
            .iter()
            .map(|(id, _)| id)
            .filter(is_there);
        assert!(there.all(|id| workspace.is_unconfirmed(id)));
        // Saving does not make the common file one of this card.
        let after = snapshot(&workspace);
        assert_eq!(after.assets, document.assets);
        assert_eq!(after.contents, document.contents);

        folder.take_out("wrong");
        folder.put_in(&original);
        let (workspace, _) = reopen(&after);
        assert_eq!(
            (found_and_held(&workspace), workspace.doubts()),
            ((29 + common, 0), None)
        );
    }
}

/// Nothing is learned from it, and the user is asked even before anything else is there.
#[test]
fn a_card_with_nothing_but_a_common_file_is_not_taken_for_the_right_one() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    // The first of all, so its contents are known.
    fs::create_dir(folder.card().join("A")).unwrap();
    index_file(&folder.card().join("A"), 0, 0);
    let document = saved(&folder.card(), true);
    folder.take_out("original");
    fs::create_dir(folder.card()).unwrap();
    fs::create_dir(folder.card().join("A")).unwrap();
    index_file(&folder.card().join("A"), 0, 500);
    let (workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (1, 0));
    let doubts = Doubts {
        files: 0,
        new: 0,
        fitting: 1,
        place: folder.card().join("A"),
        is_split: false,
        is_all_new: false,
    };
    assert_eq!(workspace.doubts(), Some(doubts));
    let after = snapshot(&workspace);
    assert_eq!(after.assets, document.assets);
    // Then photos are taken with it.
    for index in COUNT..COUNT + 5 {
        photo(&folder.card(), index, 2, 501);
    }
    let (workspace, applied) = reopen(&after);
    assert_eq!((applied.added.len(), applied.changed.len()), (0, 1));
    assert_eq!(workspace.doubts().unwrap().new, 5);
}

/// Most photos were deleted from the card, which has numbered the others anew, and new
/// ones were taken.
#[test]
fn one_photo_with_its_size_and_time_speaks_for_a_card_that_was_emptied() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = mounted_again(&saved(&folder.card(), true), 2_000_000_000);
    for index in 1..COUNT {
        fs::remove_file(path(&folder.card(), index)).unwrap();
    }
    photo(&folder.card(), 100, 1, 5);
    let (workspace, applied) = reopen(&document);
    assert_eq!((applied.added.len(), workspace.doubts()), (1, None));
}

/// Agreeing once is enough for a copy of some of the files that has other times.
#[test]
fn a_small_part_of_a_copy_without_its_times_is_asked_about_once() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    folder.take_out("away");
    fs::create_dir(folder.card()).unwrap();
    for index in 0..4 {
        photo(&folder.card(), index, 1, 9);
    }
    photo(&folder.card(), 100, 1, 9);
    let (mut workspace, _) = reopen(&document);
    assert_eq!(workspace.doubts().unwrap().new, 1);
    workspace.accept();
    photo(&folder.card(), 101, 1, 9);
    let (workspace, applied) = reopen(&snapshot(&workspace));
    assert_eq!((applied.added.len(), workspace.doubts()), (1, None));
}

/// Nothing is held and nothing is new, but the times of the copy have to be agreed to.
/// Without them, none of its files could be found under another name.
#[test]
fn a_small_part_of_a_copy_keeps_its_flags_when_it_is_renamed_after_agreeing() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let mut document = saved(&folder.card(), true);
    for asset in &mut document.assets {
        asset.flagged = true;
    }
    folder.take_out("away");
    fs::create_dir(folder.card()).unwrap();
    for index in 0..4 {
        photo(&folder.card(), index, 1, 9);
    }
    // As long as nobody agrees, the evidence stays and the question returns.
    for _ in 0..2 {
        let (mut workspace, _) = reopen(&document);
        assert_eq!(found_and_held(&workspace), (4, 0));
        assert_eq!(workspace.doubts().unwrap().fitting, 4);
        sample(&mut workspace);
        let after = snapshot(&workspace);
        assert_eq!(after.assets, document.assets);
        assert_eq!(after.contents, document.contents);
    }
    let (mut workspace, _) = reopen(&document);
    let state = workspace.state();
    assert_eq!(workspace.accept(), Applied::default());
    assert_ne!(workspace.state(), state, "has to be saved");
    assert_eq!(workspace.doubts(), None);

    let (from, to) = (path(&folder.card(), 1), path(&folder.card(), 500));
    fs::rename(from, &to).unwrap();
    let (workspace, applied) = reopen(&snapshot(&workspace));
    assert_eq!((applied.added.len(), workspace.doubts()), (0, None));
    let mut assets = workspace.catalog().iter();
    let renamed = assets.find(|(_, asset)| asset.locator.as_path() == to);
    assert!(workspace.is_flagged(renamed.unwrap().0));
}

/// The question names the disk with the files that are held, and not the other one.
#[test]
fn accepting_takes_no_file_on_a_disk_that_the_question_did_not_name() {
    let folder = Folder::new();
    let mut workspace = Workspace::default();
    workspace.restore(few(&folder, 3));
    let mut discovery = Discovery::default();
    let generation = discovery.start(folder.card(), LIMITS).unwrap();
    discovery.stop();
    workspace.resume(generation);
    let ids: Vec<_> = workspace.catalog().iter().map(|(id, _)| id).collect();
    let later = |index: usize, volume| {
        let mut found = survey::look(&path(&folder.card(), index)).unwrap();
        found.revision.as_mut().unwrap().modified_ns += 1;
        found.file_key.as_mut().unwrap().volume = volume;
        found
    };
    let findings = vec![
        Finding::Doubtful(ids[0], later(0, 1)),
        Finding::Likely(ids[1], later(1, 1)),
        Finding::Likely(ids[2], later(2, 2)),
    ];
    let batch = Batch {
        generation,
        observations: Vec::new(),
        progress: Progress::default(),
        findings,
        volumes: Vec::new(),
        folders: Vec::new(),
        flushed_at: Instant::now(),
        end: Some(ScanEnd::Exhausted),
    };
    workspace.apply(batch).unwrap();
    let doubts = workspace.doubts().unwrap();
    assert_eq!((doubts.files, doubts.is_split), (1, false));
    let before = snapshot(&workspace).assets;
    let taken = |workspace: &Workspace| {
        let now = snapshot(workspace).assets;
        let pairs = now.iter().zip(&before);
        pairs
            .map(|(now, old)| now.revision != old.revision)
            .collect::<Vec<_>>()
    };
    workspace.accept();
    assert_eq!(taken(&workspace), [true, true, false]);
    // That one is a question of its own.
    let doubts = workspace.doubts().unwrap();
    assert_eq!((doubts.files, doubts.new, doubts.fitting), (0, 0, 1));
    assert!(workspace.is_unconfirmed(ids[2]));
    workspace.accept();
    assert_eq!(taken(&workspace), [true, true, true]);
    assert_eq!(workspace.doubts(), None);
}

#[test]
fn the_last_changed_photo_reopens_after_confirmation_each_time() {
    let folder = Folder::new();
    if !is_exact(&folder.0) {
        return; // Numbers do not last there, so the user is asked.
    }
    let mut document = few(&folder, 3);
    for index in 1..3 {
        fs::remove_file(path(&folder.card(), index)).unwrap();
    }
    for day in 1..4 {
        write(&folder.card(), 0, 200_000 + 2 * day, 9);
        photo(&folder.card(), 100 + day, 1, 5);
        let (mut workspace, applied) = reopen(&document);
        assert_eq!(applied.added.len(), 1);
        assert_eq!(workspace.doubts().unwrap().files, 1);
        assert_eq!(snapshot(&workspace).assets[0], document.assets[0]);
        workspace.accept();
        assert_eq!(found_and_held(&workspace).1, 0);
        sample(&mut workspace);
        document = snapshot(&workspace);
        fs::remove_file(path(&folder.card(), 100 + day)).unwrap();
    }
}

#[test]
fn a_photo_with_another_file_number_waits_even_when_a_neighbour_fits() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    replace(&folder.card(), 0, 200_000, 9);
    // One other is as it was, and the rest is gone.
    for index in 2..COUNT {
        fs::remove_file(path(&folder.card(), index)).unwrap();
    }
    photo(&folder.card(), 100, 1, 0);
    let (workspace, applied) = reopen(&document);
    assert_eq!(applied.added.len(), 1);
    assert_eq!(workspace.doubts().unwrap().files, 1);
    assert_eq!(snapshot(&workspace).assets[0], document.assets[0]);
    // It has another name now.
    fs::rename(path(&folder.card(), 1), path(&folder.card(), 101)).unwrap();
    let (workspace, applied) = reopen(&document);
    assert_eq!(applied.added.len(), 1);
    assert_eq!(workspace.doubts().unwrap().files, 1);
    assert_eq!(snapshot(&workspace).assets[0], document.assets[0]);
    // Nothing is left that does.
    fs::remove_file(path(&folder.card(), 101)).unwrap();
    let (workspace, applied) = reopen(&document);
    assert_eq!(
        (applied.added.len(), found_and_held(&workspace)),
        (0, (0, 1))
    );
}

/// Files on a second disk are counted separately from an uncertain replacement.
#[cfg(unix)]
#[test]
fn missing_files_on_another_disk_are_separate_from_a_replacement() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let mut document = saved(&folder.card(), true);
    for (index, asset) in document.assets.iter_mut().enumerate().skip(1) {
        fs::remove_file(path(&folder.card(), index)).unwrap();
        // Always a volume of its own.
        asset.locator = Locator::new(path(Path::new("/dev"), index));
    }
    replace(&folder.card(), 0, 200_000, 9);
    let (workspace, _) = reopen(&document);
    assert_eq!(
        workspace.absences(),
        [(Absence::Missing, COUNT - 1), (Absence::Replaced, 1)].into()
    );
    assert_eq!(found_and_held(&workspace), (0, 1));
    assert_eq!(workspace.doubts().unwrap().files, 1);
    assert_eq!(snapshot(&workspace).assets, document.assets);
}

/// `count` photos of one size, all sampled.
fn few(folder: &Folder, count: usize) -> Document {
    fs::create_dir(folder.card()).unwrap();
    for index in 0..count {
        photo(&folder.card(), index, 1, 0);
    }
    saved(&folder.card(), true)
}

/// Whether the disk is the right one, a photo changed behind its time has to wait.
#[test]
fn one_contradiction_in_a_small_workspace_makes_no_other_disk() {
    for count in [1, 2] {
        let folder = Folder::new();
        let document = few(&folder, count);
        photo(&folder.card(), 0, 9, 0);
        photo(&folder.card(), 100, 1, 0);
        let (workspace, applied) = reopen(&document);
        assert_eq!(found_and_held(&workspace), (count, 1), "{count}");
        assert_eq!(
            (applied.added.len(), workspace.doubts().unwrap().new),
            (1, 0)
        );
    }
}

#[test]
fn new_files_are_admitted_while_an_uncertain_replacement_waits() {
    let folder = Folder::new();
    let document = few(&folder, 2);
    replace(&folder.card(), 0, 200_000, 9);
    fs::remove_file(path(&folder.card(), 1)).unwrap();
    photo(&folder.card(), 100, 1, 0);
    let (workspace, applied) = reopen(&document);
    assert_eq!(applied.added.len(), 1);
    assert_eq!(workspace.doubts().unwrap().files, 1);
    assert_eq!(snapshot(&workspace).assets[0], document.assets[0]);

    let folder = Folder::new();
    let document = few(&folder, 1);
    fs::remove_file(path(&folder.card(), 0)).unwrap();
    photo(&folder.card(), 100, 1, 0);
    let (workspace, applied) = reopen(&document);
    assert_eq!((applied.added.len(), workspace.doubts()), (1, None));
}

/// What [`Workspace::doubts`] says if a survey finds nothing but these files, which
/// need not exist: known ones that are held, others that fit and strangers, each with
/// its folder and disk.
fn doubts_of(held: &[(&str, u64)], fitting: &[(&str, u64)], new: &[(&str, u64)]) -> Doubts {
    let mut discovery = Discovery::default();
    let mut workspace = Workspace::default();
    let generation = discovery.start("/none".into(), LIMITS).unwrap();
    discovery.stop();
    workspace.begin(generation, "/none".into());
    let mut next = 0;
    let mut files = |places: &[(&str, u64)]| -> Vec<_> {
        let file = |&(folder, volume): &(&str, u64)| {
            next += 1;
            Observation {
                locator: Locator::new(path(Path::new(folder), next)),
                file_key: Some(FileKey {
                    volume,
                    file: next as u64,
                }),
                revision: None,
            }
        };
        places.iter().map(file).collect()
    };
    let (held, fitting, new) = (files(held), files(fitting), files(new));
    let batch = |observations, findings, end| Batch {
        generation,
        observations,
        progress: Progress::default(),
        findings,
        volumes: Vec::new(),
        folders: Vec::new(),
        flushed_at: Instant::now(),
        end,
    };
    let known = held.iter().chain(&fitting).cloned().collect();
    let ids = workspace.apply(batch(known, Vec::new(), None)).unwrap();
    let doubtful = ids.added.into_iter().zip(held);
    let doubtful = doubtful.map(|(id, found)| Finding::Doubtful(id, found));
    let findings = doubtful.chain(new.into_iter().map(Finding::Stranger));
    let end = Some(ScanEnd::Exhausted);
    workspace.apply(batch(Vec::new(), findings.collect(), end));
    workspace.doubts().unwrap()
}

#[test]
fn doubts_name_the_disk_that_holds_the_most_and_say_if_there_are_others() {
    let place = |doubts: Doubts| (doubts.place, doubts.is_split, doubts.is_all_new);
    let (one, two) = (("/none/one", 7), ("/none/two", 3));
    let named = |name: &str, is_split| (PathBuf::from(name), is_split, false);
    let found = doubts_of(&[two, one, one], &[], &[]);
    assert_eq!(place(found), named("/none/one", true));
    let found = doubts_of(&[one, two, two], &[], &[]);
    assert_eq!(place(found), named("/none/two", true));
    // The answer lets the new files in, too, so their disk is another place.
    let found = doubts_of(&[one], &[two], &[one, one]);
    assert_eq!(place(found), named("/none/one", false));
    let found = doubts_of(&[one], &[two], &[two, two]);
    assert_eq!(place(found), named("/none/one", true));
}

/// A disk inside the folder, for example. The rest of the folder is as it was.
#[test]
fn new_files_on_a_disk_of_their_own_are_not_said_to_be_all_there_is() {
    let place = |doubts: Doubts| (doubts.place, doubts.is_split, doubts.is_all_new);
    let (one, two) = (("/none/one", 7), ("/none/two", 3));
    let found = doubts_of(&[], &[("/none", 1)], &[one, one]);
    assert_eq!(place(found), ("/none/one".into(), false, false));
    let found = doubts_of(&[], &[("/none", 1)], &[two, one, one]);
    assert_eq!(place(found), ("/none/one".into(), true, false));
    // Then the folder says it all. What is found outside of it does not count.
    let found = doubts_of(&[], &[("/other", 1)], &[two, one]);
    assert_eq!(place(found), ("/none".into(), false, true));
}

/// Only the right ones are offered once one of them was located.
#[test]
fn moved_files_with_other_contents_are_not_offered() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let mut workspace = Workspace::default();
    workspace.restore(saved(&folder.card(), true));
    let known = workspace.known();
    let sampled = known.iter().filter(|known| known.content.is_some()).count();
    let away = folder.take_out("away");
    let offered = || survey::moved_files(&folder.card(), &away, known.clone()).len();
    assert_eq!(offered(), COUNT);
    card(&away, 2, 0);
    assert_eq!(offered(), COUNT - sampled);
}

/// FAT and exFAT. Both number their files anew at every mount.
#[test]
fn a_volume_that_numbers_anew_and_rounds_times_is_still_the_same_disk() {
    for step in [2_000_000_000, 10_000_000] {
        for with_contents in [true, false] {
            let folder = Folder::new();
            card(&folder.card(), 1, 0);
            let document = mounted_again(&saved(&folder.card(), with_contents), step);
            let (mut workspace, applied) = reopen(&document);
            assert_eq!(found_and_held(&workspace), (COUNT, 0));
            assert_eq!((workspace.doubts(), workspace.exchanged()), (None, 0));
            // Nothing tells such a number from that of another file, so all are read again.
            assert_eq!((applied.added.len(), applied.changed.len()), (0, COUNT));
            // What is known about contents stays valid.
            let again = snapshot(&workspace);
            assert_eq!(again.contents.len(), document.contents.len());
            for asset in &again.assets {
                let content = again.contents.get(&asset.key);
                assert!(content.is_none_or(|it| it.is_of(&asset.revision.unwrap())));
            }
            sample(&mut workspace);
            assert_eq!(snapshot(&workspace).contents.len(), 32);
        }
    }
}

#[test]
fn another_card_in_a_volume_that_numbers_anew_is_held() {
    for step in [2_000_000_000, 10_000_000] {
        for (hour, with_contents) in [(0, true), (5, true), (5, false)] {
            let folder = Folder::new();
            card(&folder.card(), 1, 0);
            let document = mounted_again(&saved(&folder.card(), with_contents), step);
            let original = folder.take_out("original");
            card(&folder.card(), 2, hour);
            let (workspace, _) = reopen(&document);
            assert_eq!(found_and_held(&workspace), (0, COUNT), "{step} {hour}");
            assert_eq!(snapshot(&workspace).assets, document.assets);
            folder.take_out("wrong");
            folder.put_in(&original);
            let (workspace, _) = reopen(&snapshot(&workspace));
            assert_eq!(found_and_held(&workspace), (COUNT, 0));
        }
    }
}

/// A question too many, which one click answers. Nothing there tells the original from
/// a card that is only partly the same.
#[test]
fn even_one_changed_file_on_a_volume_that_numbers_anew_needs_confirmation() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = mounted_again(&saved(&folder.card(), true), 2_000_000_000);
    write(&folder.card(), 0, 200_000, 9);
    assert_eq!(found_and_held(&reopen(&document).0), (COUNT - 1, 1), "one");
    write(&folder.card(), 1, 200_000, 9);
    let (mut workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (COUNT - 2, 2), "two");
    workspace.accept();
    let accepted = mounted_again(&snapshot(&workspace), 2_000_000_000);
    assert_eq!(found_and_held(&reopen(&accepted).0), (COUNT, 0));
}

/// For what changes while the workspace is open.
#[test]
fn a_part_of_the_files_says_nothing_about_the_disk() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    let mut workspace = Workspace::default();
    workspace.restore(document);
    for index in 0..3 {
        photo(&folder.card(), index, 2, 5);
    }
    photo(&folder.card(), 100, 2, 5);
    let mut known = workspace.known();
    let mut some: Vec<_> = known.drain(..3).collect();
    some.push(known.pop().unwrap());
    some.push(known.pop().unwrap());
    let observed = [0, 1, 2, 100].map(|index| survey::look(&path(&folder.card(), index)).unwrap());
    for index in [COUNT - 1, COUNT - 2] {
        fs::remove_file(path(&folder.card(), index)).unwrap();
    }
    let compare = |scope| {
        let (known, observed) = (some.clone(), observed.to_vec());
        survey::compare(known, observed, &mut Vec::new(), || false, scope).unwrap()
    };
    let count = |findings: &[Finding], is_so: fn(&Finding) -> bool| {
        findings.iter().filter(|finding| is_so(finding)).count()
    };
    let present = |finding: &Finding| matches!(finding, Finding::Present(..));
    let doubtful = |finding: &Finding| matches!(finding, Finding::Doubtful(..));
    let (findings, new) = compare(Scope::Part);
    assert_eq!((count(&findings, present), new.len()), (3, 1));
    let (findings, new) = compare(Scope::Whole);
    assert_eq!((count(&findings, doubtful), new.len()), (3, 0));
}

#[test]
fn comparing_contents_stops_when_nobody_waits_for_it() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let mut workspace = Workspace::default();
    workspace.restore(saved(&folder.card(), true));
    let asked = AtomicUsize::new(0);
    let known = workspace.known();
    let observed = (0..COUNT).map(|index| survey::look(&path(&folder.card(), index)).unwrap());
    let compared = survey::compare(
        known.clone(),
        observed.collect(),
        &mut Vec::new(),
        || asked.fetch_add(1, Ordering::Relaxed) >= 10,
        Scope::Whole,
    );
    assert!(compared.is_none());
    assert_eq!(
        asked.load(Ordering::Relaxed),
        12,
        "it asks once more itself"
    );
    let unread = evidence::read_all(known, || true);
    assert!(unread.is_empty());
}

fn look(workspace: &Workspace, paths: &[PathBuf]) -> Seen {
    let (mut hints, now) = (Hints::default(), Instant::now());
    for path in paths {
        hints.file(path.clone(), now);
    }
    let pass = hints.take(now + Duration::from_secs(1)).unwrap();
    let mut question = workspace.question(pass, LIMITS).unwrap();
    question.calm = Duration::ZERO;
    live::look(question, None, || false).unwrap()
}

/// Looks at files that something was reported about while the workspace is open.
fn follow(workspace: &mut Workspace, paths: &[PathBuf]) -> Applied {
    let mut seen = look(workspace, paths);
    let mut all = Applied::default();
    while let Some(applied) = workspace.reconcile(&mut seen, 7) {
        all.added.extend(applied.added);
        all.changed.extend(applied.changed);
    }
    assert!(seen.is_done());
    all
}

#[test]
fn three_photos_edited_at_once_while_open_are_edits() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let (mut workspace, _) = reopen(&saved(&folder.card(), true));
    let edited = [0, 1, 2].map(|index| {
        replace(&folder.card(), index, 200_000, 9);
        path(&folder.card(), index)
    });
    let applied = follow(&mut workspace, &edited);
    assert_eq!((applied.changed.len(), applied.added.len()), (3, 0));
    assert_eq!(found_and_held(&workspace), (COUNT, 0));
    assert_eq!((workspace.doubts(), workspace.exchanged()), (None, 0));
}

#[test]
fn new_files_arrive_although_two_others_are_missing() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    for index in [0, 1] {
        fs::remove_file(path(&folder.card(), index)).unwrap();
    }
    let (mut workspace, _) = reopen(&document);
    assert_eq!(found_and_held(&workspace), (COUNT - 2, 0));
    let new = [100, 101].map(|index| {
        photo(&folder.card(), index, 1, 3);
        path(&folder.card(), index)
    });
    assert_eq!(follow(&mut workspace, &new).added.len(), 2);
    assert_eq!(workspace.doubts(), None);
}

/// Neither if its disk is looked at as a whole nor if only the file is.
#[test]
fn an_event_on_a_held_file_does_not_accept_it() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    let document = saved(&folder.card(), true);
    let original = folder.take_out("original");
    card(&folder.card(), 2, 5);
    photo(&folder.card(), 100, 2, 5);
    let (mut workspace, _) = reopen(&document);
    let doubts = workspace.doubts();
    assert!(doubts.is_some());
    let first = path(&folder.card(), 0);
    replace(&folder.card(), 0, 300_000, 3);
    let applied = follow(&mut workspace, std::slice::from_ref(&first));
    assert_eq!(applied, Applied::default());
    assert_eq!(found_and_held(&workspace), (0, COUNT));
    assert_eq!((workspace.doubts(), workspace.exchanged()), (doubts, COUNT));
    // A new file on such a card is as strange as the others.
    photo(&folder.card(), 101, 2, 6);
    follow(&mut workspace, &[path(&folder.card(), 101)]);
    assert_eq!(workspace.doubts().unwrap().new, 2);
    let after = snapshot(&workspace);
    assert_eq!(after.assets, document.assets);
    assert_eq!(after.contents, document.contents);

    // A survey that was given up leaves the files held, and nothing to agree to.
    let mut discovery = Discovery::default();
    let generation = discovery
        .survey(None, LIMITS, Vec::new(), Vec::new())
        .unwrap();
    workspace.resume(generation);
    workspace.apply(Batch {
        generation,
        observations: Vec::new(),
        progress: Progress::default(),
        findings: Vec::new(),
        volumes: Vec::new(),
        folders: Vec::new(),
        flushed_at: Instant::now(),
        end: Some(ScanEnd::Interrupted),
    });
    assert_eq!(workspace.doubts(), None);
    follow(&mut workspace, std::slice::from_ref(&first));
    assert_eq!(found_and_held(&workspace), (0, COUNT));
    assert_eq!(snapshot(&workspace).assets, document.assets);

    folder.take_out("wrong");
    folder.put_in(&original);
    survey(&mut workspace);
    assert_eq!(found_and_held(&workspace), (COUNT, 0));
}

/// Its only known file is one that every card has, and that fits.
#[test]
fn photos_taken_with_a_card_that_may_be_another_one_are_held_while_open() {
    let folder = Folder::new();
    card(&folder.card(), 1, 0);
    fs::create_dir(folder.card().join("A")).unwrap();
    index_file(&folder.card().join("A"), 0, 0);
    let document = saved(&folder.card(), true);
    folder.take_out("original");
    fs::create_dir(folder.card()).unwrap();
    fs::create_dir(folder.card().join("A")).unwrap();
    index_file(&folder.card().join("A"), 0, 500);
    let (mut workspace, _) = reopen(&document);
    let doubts = workspace.doubts().unwrap();
    assert_eq!((doubts.files, doubts.new, doubts.fitting), (0, 0, 1));
    let new: Vec<_> = (COUNT..COUNT + 5)
        .map(|index| {
            photo(&folder.card(), index, 2, 501);
            path(&folder.card(), index)
        })
        .collect();
    assert_eq!(follow(&mut workspace, &new).added, []);
    assert_eq!(workspace.doubts().unwrap().new, 5);
    // What was asked before the user agreed knows nothing of that.
    let mut seen = look(&workspace, &new);
    assert_eq!(workspace.accept().added.len(), 5);
    assert_eq!(workspace.reconcile(&mut seen, 10), None);
    assert!(!seen.is_done());
    photo(&folder.card(), COUNT + 5, 2, 502);
    let more = [path(&folder.card(), COUNT + 5)];
    assert_eq!(follow(&mut workspace, &more).added.len(), 1);
}

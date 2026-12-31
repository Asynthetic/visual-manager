//! A save that succeeds leaves a file that this build opens again. One that would
//! not is refused before it replaces anything.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use visual_manager_core::{
    canvas::Canvas,
    document::{self, Document, DocumentError, FORMAT},
    geometry::{Point, Size},
    identity::Locator,
    recovery::{self, Recovery},
    store::{self, LoadError, Replace, SaveError},
    workspace::{Sheet, Workspace},
};

/// Most that unknown fields may weigh, and what some of them do. Written out
/// here, so that a change of either is noticed.
const MOST: usize = 512 << 20;
const VALUE: usize = 64;
const LIST: usize = 256;
const MAP: usize = 800;

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "vm-publication-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.0).unwrap().flatten();
        let mut names: Vec<_> = entries
            .map(|entry| entry.file_name().into_string().unwrap())
            // macOS creates metadata sidecars on exFAT and FAT32.
            .filter(|name| !name.starts_with("._"))
            .collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A workspace whose objects all have this unknown field, and one at the top.
fn text(objects: usize, field: &str, top: &str) -> String {
    let (mut assets, mut placed) = (Vec::new(), Vec::new());
    for index in 0..objects {
        let (asset, object) = (2 * index + 1, 2 * index + 2);
        assets.push(format!(r#"{{"id":{asset},"path":"{index}.jpg"}}"#));
        placed.push(format!(
            r#"{{"id":{object},"asset":{asset},"x":{index},"y":0,"width":1,"height":1,"settled":true{field}}}"#
        ));
    }
    format!(
        r#"{{"format":"{FORMAT}","version":1,"id":"{:032x}","paths":"unix","next_key":{},"next_slot":0,"root":{{"path":"/p","scan":false}},"assets":[{}],"objects":[{}]{top}}}"#,
        7,
        2 * objects + 1,
        assets.join(","),
        placed.join(",")
    )
}

/// Empty lists weigh much and take little time and memory.
fn lists(count: usize) -> String {
    format!("[{}[]]", "[],".repeat(count - 1))
}

fn open(path: &Path) -> Result<Document, LoadError> {
    store::open(&store::read(path)?)
}

fn show(document: Document) -> (Workspace, Canvas) {
    let mut workspace = Workspace::default();
    workspace.restore(document);
    let mut canvas = Canvas::default();
    canvas.set_viewport(Size {
        width: 1200.,
        height: 800.,
    });
    canvas.reset();
    canvas.select_all(workspace.scene());
    (workspace, canvas)
}

fn snapshot(workspace: &Workspace, canvas: &Canvas) -> Document {
    workspace.snapshot(workspace.looks_at(canvas))
}

/// Edits a file that can be opened and saves it under each kind of permission.
/// The result can be opened again, or everything is as it was.
fn save_over(text: &str, edit: impl Fn(&mut Workspace, &mut Canvas)) -> Result<(), SaveError> {
    let folder = Folder::new();
    let path = folder.0.join("a.vmanager");
    fs::write(&path, text).unwrap();
    let contents = store::read(&path).unwrap();
    let (mut workspace, mut canvas) = show(store::open(&contents).unwrap());
    let before = snapshot(&workspace, &canvas);
    edit(&mut workspace, &mut canvas);
    let document = snapshot(&workspace, &canvas);
    let known = Replace::Known(contents.revision.unwrap());
    let other = folder.0.join("b.vmanager");
    let saved = store::save(&document, &path, known);
    let saved_as = store::save(&document, &other, Replace::Nothing);
    match saved {
        Ok(_) => {
            saved_as.unwrap();
            assert!(open(&path).expect("what was saved opens") == document);
            assert!(open(&other).expect("what was saved opens") == document);
            Ok(())
        }
        Err(error) => {
            assert!(saved_as.is_err());
            assert_eq!(folder.names(), ["a.vmanager"], "nothing else is left");
            assert!(fs::read(&path).unwrap() == text.as_bytes(), "same bytes");
            assert_eq!(open(&path).unwrap().objects, before.objects);
            if matches!(error, SaveError::TooLarge) {
                // Taking the edit back is enough to save again.
                while workspace.undo(&mut canvas) {}
                store::save(&snapshot(&workspace, &canvas), &path, known).unwrap();
                let again = open(&path).unwrap();
                assert!(again.objects == before.objects);
                assert!(again.record_extra == before.record_extra);
            }
            Err(error)
        }
    }
}

fn copy_to_sheet(workspace: &mut Workspace, canvas: &mut Canvas) {
    assert!(workspace.lay_out(canvas, Sheet::Copy));
}

fn duplicate(workspace: &mut Workspace, canvas: &mut Canvas) {
    assert!(workspace.duplicate(canvas));
}

/// As a reviewer found it: 10,000 objects with 35 small nested entries each. The
/// file with the copies has less than 5 MB.
#[test]
fn a_contact_sheet_of_copies_never_makes_a_file_that_cannot_be_opened() {
    let entries = format!(r#","new":[{}{{"":0}}]"#, r#"{"":0},"#.repeat(34));
    let result = save_over(&text(10_000, &entries, ""), copy_to_sheet);
    assert!(matches!(result, Err(SaveError::TooLarge)), "{result:?}");
}

#[test]
fn a_duplicate_never_makes_a_file_that_cannot_be_opened() {
    let field = |count| format!(r#","new":{}"#, lists(count));
    let result = save_over(&text(1, &field(1_100_000), ""), duplicate);
    assert!(matches!(result, Err(SaveError::TooLarge)), "{result:?}");
    // The same with fields that fit twice.
    save_over(&text(1, &field(1_000_000), ""), duplicate).unwrap();
}

/// Reading and writing draw the line at the same place, to the last unit.
#[test]
fn the_limit_is_the_same_for_reading_and_writing() {
    // The object, the top and the name and list in each of them.
    let fixed = 2 * MAP + 2 * (VALUE + 2) + LIST + VALUE;
    let count = 2_090_000;
    let left = MOST - fixed - count * LIST;
    let field = format!(r#","n":{}"#, lists(count));
    let folder = Folder::new();
    let path = folder.0.join("a.vmanager");
    let make = |length: usize| text(1, &field, &format!(r#","t":"{}""#, "x".repeat(length)));

    fs::write(&path, make(left / 2)).unwrap();
    let mut document = open(&path).expect("exactly at the limit");
    store::save(&document, &path, Replace::Any).unwrap();
    assert!(open(&path).unwrap() == document);

    let before = fs::read(&path).unwrap();
    document
        .extra
        .insert("t".into(), "x".repeat(left / 2 + 1).into());
    let error = store::save(&document, &path, Replace::Any).unwrap_err();
    assert!(matches!(error, SaveError::TooLarge), "{error}");
    assert!(fs::read(&path).unwrap() == before);
    let parsed = document::parse(make(left / 2 + 1).as_bytes());
    assert!(matches!(parsed, Err(DocumentError::TooLarge)));
}

/// Every place that keeps unknown fields counts, and all of them together.
#[test]
fn unknown_fields_count_wherever_they_are() {
    let half = || serde_json::from_str::<serde_json::Value>(&lists(1_100_000)).unwrap();
    let small = r#","links":[{"id":3,"kind":"k","members":[{"asset":1,"role":"r"}]}],"view":{"x":0,"y":0,"zoom":1}"#;
    let text = text(1, "", small).replace(r#""next_key":3"#, r#""next_key":4"#);
    let original = document::parse(text.as_bytes()).unwrap().resolve(None);
    type Place = fn(&mut Document) -> &mut document::Extra;
    let places: [Place; 7] = [
        |document| &mut document.extra,
        |document| &mut document.view_extra,
        |document| &mut document.root_extra,
        |document| document.record_extra.entry(document::Key(1)).or_default(),
        |document| document.record_extra.entry(document::Key(2)).or_default(),
        |document| &mut document.links[0].extra,
        |document| &mut document.links[0].members[0].extra,
    ];
    let save = |document: &Document| {
        let mut bytes = Vec::new();
        let written = document.write("/p".as_ref(), &mut bytes).is_ok();
        let read = document::parse(&bytes).map(|stored| stored.resolve(None));
        assert_eq!(written, read.is_ok(), "both or neither");
        written && read.unwrap() == *document
    };
    for (index, place) in places.iter().enumerate() {
        let mut document = original.clone();
        place(&mut document).insert("new".into(), half());
        assert!(save(&document), "place {index}");
        let next = places[(index + 1) % places.len()];
        next(&mut document).insert("new".into(), half());
        assert!(!save(&document), "place {index} and the next");
    }
    // What belongs to an object that was removed is not written.
    let mut document = original;
    let gone = document.record_extra.entry(document::Key(3)).or_default();
    gone.insert("new".into(), half());
    let mut bytes = Vec::new();
    document.write("/p".as_ref(), &mut bytes).unwrap();
    assert!(bytes.len() < 1000);
}

/// A file at the highest counters that can be read takes one more object. Saving
/// it used to succeed, and opening it again did not.
#[test]
fn counters_have_the_same_limit_for_reading_and_writing() {
    for (key, fits) in [((1_u64 << 52) - 1, true), (1 << 52, false)] {
        let text = text(1, "", "").replace(r#""next_key":3"#, &format!(r#""next_key":{key}"#));
        assert_eq!(save_over(&text, duplicate).is_ok(), fits, "{key}");
    }
}

/// The copy of unsaved work is a workspace like any other.
#[test]
fn a_refused_recovery_copy_keeps_the_previous_one() {
    let folder = Folder::new();
    let field = format!(r#","new":{}"#, lists(1_100_000));
    let text = text(1, &field, "");
    let (mut workspace, mut canvas) = show(document::parse(text.as_bytes()).unwrap().resolve(None));
    let good = snapshot(&workspace, &canvas);
    let mut session = Recovery::open(folder.0.join("r")).unwrap();
    session.write(good.clone(), None).unwrap();
    duplicate(&mut workspace, &mut canvas);
    let error = session.write(snapshot(&workspace, &canvas), None);
    assert!(matches!(error, Err(SaveError::TooLarge)), "{error:?}");
    drop(session);
    let later = Recovery::open(folder.0.join("r")).unwrap();
    let copies = later.abandoned();
    assert_eq!(copies.len(), 1);
    assert!(recovery::read(&copies[0]).unwrap().0 == good);
}

/// The camera computes the center of the view, which can end up a little further
/// out than where it began, or further out than any object.
#[test]
fn a_view_at_the_edge_does_not_prevent_saving() {
    let folder = Folder::new();
    let path = folder.0.join("a.vmanager");
    fs::write(&path, text(1, "", "")).unwrap();
    for (x, zoom) in [(1e12, 0.7), (-1e12, 0.3), (1.5e12, 1.)] {
        let (workspace, _) = show(open(&path).unwrap());
        let center = Point { x, y: -x };
        let document = workspace.snapshot((center, zoom));
        store::save(&document, &path, Replace::Any).unwrap();
        let view = open(&path).unwrap().view.unwrap();
        assert_eq!(view.center.x, x.clamp(-1e12, 1e12));
    }
}

#[test]
fn a_path_that_cannot_be_read_again_is_not_written() {
    let folder = Folder::new();
    let path = folder.0.join("a.vmanager");
    fs::write(&path, text(1, "", "")).unwrap();
    let before = fs::read(&path).unwrap();
    for bad in ["", "a\0b.jpg"] {
        let mut document = open(&path).unwrap();
        document.assets[0].locator = Locator::new(bad.into());
        let error = store::save(&document, &path, Replace::Any).unwrap_err();
        assert!(error.is_about_contents(), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(folder.names(), ["a.vmanager"]);
    }
}

/// Other tools order the fields as they like, by name for example. The version comes
/// after everything that is in the workspace then.
#[test]
fn a_workspace_with_reordered_fields_can_be_replaced() {
    let folder = Folder::new();
    let path = folder.0.join("a.vmanager");
    let new = document::parse(text(1, "", "").as_bytes())
        .unwrap()
        .resolve(None);
    let sorted = |version: u64| {
        let value = serde_json::from_str(&text(500, "", "")).unwrap();
        let fields: std::collections::BTreeMap<String, serde_json::Value> = value;
        let mut fields: Vec<_> = fields
            .into_iter()
            .map(|(name, value)| format!("\"{name}\":{value}"))
            .collect();
        fields.retain(|field| !field.starts_with("\"version"));
        format!("{{{},\"version\":{version}}}", fields.join(","))
    };
    fs::write(&path, sorted(1)).unwrap();
    assert_eq!(open(&path).unwrap().objects.len(), 500);
    store::save(&new, &path, Replace::Any).unwrap();
    assert!(open(&path).unwrap() == new);

    fs::write(&path, sorted(12)).unwrap();
    let error = store::save(&new, &path, Replace::Any).unwrap_err();
    assert!(matches!(error, SaveError::TooNew(12)), "{error}");
    assert_eq!(fs::read_to_string(&path).unwrap(), sorted(12));

    // Something else that only mentions the format.
    let foreign = format!(r#"{{"x":{{"format":"{FORMAT}"}},"version":1}}"#);
    fs::write(&path, &foreign).unwrap();
    let error = store::save(&new, &path, Replace::Any).unwrap_err();
    assert!(matches!(error, SaveError::NotAWorkspace), "{error}");
    assert_eq!(fs::read_to_string(&path).unwrap(), foreign);
}

/// Takes no more than a file may have, and counts.
struct Count(u64);

impl std::io::Write for Count {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Written again, a file of another program can become longer. Numbers get their
/// decimals, for one.
#[test]
#[ignore = "takes most of a minute without --release"]
fn a_file_at_the_size_limit_is_replaced_whole_or_not_at_all() {
    let folder = Folder::new();
    let path = folder.0.join("a.vmanager");
    let most = document::MAX_BYTES as usize;
    let make = |length: usize| {
        let text = text(1, "", "").replace(r#""x":0,"y":0"#, r#""x":1e12,"y":1e12"#);
        text.replace("0.jpg", &"x".repeat(length))
    };
    let full = most - make(0).len();
    fs::write(&path, make(full)).unwrap();
    let contents = store::read(&path).unwrap();
    assert_eq!(contents.bytes.len(), most);
    let known = Replace::Known(contents.revision.unwrap());
    let document = store::open(&contents).unwrap();

    let recovery = folder.0.join("r");
    let mut session = Recovery::open(recovery.clone()).unwrap();
    let previous = Document::new();
    session.write(previous.clone(), None).unwrap();
    for replace in [known, Replace::Any] {
        let error = store::save(&document, &path, replace).unwrap_err();
        assert!(matches!(error, SaveError::TooLarge), "{error}");
    }
    assert!(fs::read(&path).unwrap() == contents.bytes, "same bytes");
    assert_eq!(folder.names(), ["a.vmanager", "r"]);
    let mut count = Count(0);
    document.write(&folder.0, &mut count).unwrap();
    let error = session.write(document, None).unwrap_err();
    assert!(matches!(error, SaveError::TooLarge), "{error}");
    drop(session);
    let copies = Recovery::open(recovery).unwrap().abandoned();
    assert_eq!(copies.len(), 1);
    assert_eq!(recovery::read(&copies[0]).unwrap().0, previous);

    // With exactly as much less, it fits to the last byte.
    let excess = count.0 as usize - most;
    assert!(excess > 0);
    let fits = document::parse(make(full - excess).as_bytes()).unwrap();
    let fits = fits.resolve(None);
    let saved = store::save(&fits, &path, Replace::Any).unwrap();
    assert_eq!(saved.bytes, document::MAX_BYTES);
    assert!(open(&path).unwrap() == fits);
}

//! Kills a process while it saves, which no simulated failure can replace.
//!
//! The test runs itself again as the process to be killed.
#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use visual_manager_core::{
    document::{Asset, Document, Key, Object, Root},
    geometry::{Rect, Turn},
    identity::Locator,
    recovery::{self, Recovery},
    store::{self, Replace},
};

const ROLE: &str = "VM_INTERRUPTION_FOLDER";
const RECORDS: u64 = 3_000;

/// A document in which every object has moved by `shift`.
fn document(shift: f64) -> Document {
    let mut document = Document::new();
    document.root = Some(Root {
        path: "/media".into(),
        scan: true,
    });
    for index in 0..RECORDS {
        let asset = Key(2 * index + 1);
        document.assets.push(Asset {
            key: asset,
            locator: Locator::new(format!("/media/{index}.jpg").into()),
            revision: None,
            pixels: None,
            flagged: false,
        });
        document.objects.push(Object {
            key: Key(2 * index + 2),
            asset,
            bounds: Rect::new(index as f64 + shift, shift, 160.0, 160.0),
            settled: true,
            turn: Turn::None,
        });
    }
    document.next_key = 2 * RECORDS + 1;
    document
}

/// Checks that a file holds one of the documents that were saved, completely.
fn is_whole(path: &Path) -> bool {
    let Ok(document) = store::read(path).and_then(|contents| store::open(&contents)) else {
        return false;
    };
    let Some(first) = document.objects.first() else {
        return false;
    };
    let shift = first.bounds.origin.y;
    let moved = |(index, object): (usize, &Object)| {
        object.bounds.origin.x == index as f64 + shift && object.bounds.origin.y == shift
    };
    document.objects.len() == RECORDS as usize && document.objects.iter().enumerate().all(moved)
}

fn victim(folder: &Path) {
    let mut recovery = Recovery::open(folder.join("Recovery")).unwrap();
    let id = Document::new().id;
    for shift in (0..1000).cycle() {
        let mut document = document(f64::from(shift));
        document.id = id;
        store::save(&document, &folder.join("a.vmanager"), Replace::Any).unwrap();
        recovery.write(document, None).unwrap();
    }
}

#[test]
fn a_killed_process_leaves_whole_files_and_its_recovery_copy() {
    if let Some(folder) = std::env::var_os(ROLE) {
        return victim(&PathBuf::from(folder));
    }
    let folder = std::env::temp_dir().join(format!("vm-interruption-{}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let file = folder.join("a.vmanager");
    store::save(&document(0.0), &file, Replace::Nothing).unwrap();

    for round in 0..40 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(ROLE, &folder)
            .args([
                "--exact",
                "a_killed_process_leaves_whole_files_and_its_recovery_copy",
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // A filesystem without exclusive rename or links can expose the new file
        // while it is being filled. Wait for a complete recovery document before
        // asking whether the process kill leaves a recoverable revision.
        let has_copy = || {
            fs::read_dir(folder.join("Recovery"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .any(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "vmanager")
                        && is_whole(&path)
                })
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !has_copy() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "the writer exited before saving"
            );
            assert!(Instant::now() < deadline, "the process does not save");
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_micros(round * 733));
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();

        assert!(is_whole(&file), "round {round}");
        let recovery = Recovery::open(folder.join("Recovery")).unwrap();
        let abandoned = recovery.abandoned();
        assert_eq!(abandoned.len(), 1, "round {round}");
        assert!(is_whole(&abandoned[0].path), "round {round}");
        recovery::forget(&abandoned[0]);
    }

    // What the killed processes left behind is gone after the next save. A file
    // that is still empty could belong to a save that has just begun, so it is
    // left alone for a minute.
    store::save(&document(0.0), &file, Replace::Any).unwrap();
    let entries = fs::read_dir(&folder).unwrap().flatten();
    let is_new = |entry: &fs::DirEntry| {
        let is_temporary = entry.path().extension().is_some_and(|e| e == "tmp");
        is_temporary && entry.metadata().unwrap().len() == 0
    };
    let old = entries.filter(|entry| !is_new(entry));
    let mut names: Vec<_> = old.map(|entry| entry.file_name()).collect();
    names.retain(|name| !name.to_string_lossy().starts_with("._")); // From macOS on exFAT.
    names.sort();
    assert_eq!(names, ["Recovery", "a.vmanager"]);
    fs::remove_dir_all(folder).unwrap();
}

//! What becomes of a workspace while its files change. Everything that a system would
//! report is made up here, so nothing depends on when it does.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use visual_manager_core::{
    discovery::{Discovery, Limits, Poll},
    identity::{AssetId, Locator},
    workspace::{Applied, Ingestion, Workspace},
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
    let generation = discovery.survey(root, LIMITS, workspace.known(), volumes);
    workspace.resume(generation.unwrap());
    finish(&mut discovery, workspace)
}

fn asset(workspace: &Workspace, path: &Path) -> AssetId {
    let id = workspace.catalog().id(&Locator::new(path.into()));
    id.unwrap_or_else(|| panic!("{} is not known", path.display()))
}

/// Editors that write into the same file keep its number.
#[test]
fn a_file_that_was_written_again_in_place_or_came_back_is_reported() {
    let folder = Folder::new(&["a", "b", "c"]);
    let mut workspace = open(&folder.root());
    assert_eq!(survey(&mut workspace).changed, []);
    let [a, b] = ["a", "b"].map(|name| asset(&workspace, &folder.at(name)));
    folder.write("a", "longer than before");
    folder.rename("b", "../elsewhere");
    assert_eq!(survey(&mut workspace).changed, [a]);
    folder.rename("../elsewhere", "b");
    assert_eq!(survey(&mut workspace).changed, [b]);
    // Twice reported would be twice looked at.
    folder.rename("a", "z");
    assert_eq!(survey(&mut workspace).changed, [a]);
}

//! The contents of the canvas, and what may change them.
//!
//! Discovery adds files, the user arranges objects, and [`Workspace::snapshot`]
//! turns the result into a [`Document`]. Only changes made by the user count as
//! edits that have to be saved: files that were found and proportions that were
//! learned come back by themselves the next time.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    canvas::{Canvas, Edit},
    discovery::{Batch, Generation, Limits, Progress, ScanEnd},
    document::{self, Document, DocumentId, Extra, Key, Link, MAX_LENGTH, Member, Root, View},
    evidence::{self, Content, SAMPLE},
    geometry::{Point, Rect, Turn},
    history::{Change, History, State},
    identity::{
        Asset, AssetId, Catalog, FileKey, Locator, Observation, Reconciled, RelocateError, Revision,
    },
    layout,
    live::{self, Entry, FolderNumber, MOST_HOLDS, Pass, Question, Seen, Stamp},
    previews::Shown,
    scene::{Object, ObjectId, Scene, Selection},
    survey::{Absence, Finding, Known, Scope},
};

/// How far a copy is placed from its original.
const COPY_OFFSET: f64 = 24.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ingestion {
    /// No directory has been opened.
    None,
    Running(Progress),
    Ended(Progress, ScanEnd),
}

/// What an object on the canvas shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub asset: AssetId,
    pub key: Key,
    /// The bounds are final. Until then, the object takes on the proportions of
    /// its media as soon as they are known.
    pub settled: bool,
    /// How far the user turned the media. Other objects of the same asset may show
    /// it another way.
    pub turn: Turn,
}

impl Placed {
    /// What its preview has to show.
    pub fn shown(self) -> Shown {
        Shown {
            asset: self.asset,
            turn: self.turn,
        }
    }
}

/// What [`Workspace::lay_out`] puts on the contact sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sheet {
    /// The selected objects themselves.
    Move,
    /// Further objects of the same assets.
    Copy,
}

/// What is known about the file of an asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// It has not been looked for since the workspace was opened.
    Unchecked,
    Found,
    Absent(Absence),
}

/// The part of an asset that is saved and has no place in the [`Catalog`].
#[derive(Clone, Debug)]
struct Record {
    key: Key,
    revision: Option<Revision>,
    pixels: Option<(u32, u32)>,
    flagged: bool,
    presence: Presence,
}

/// Which objects are shown. Belongs to the session: a workspace opens with all of
/// them, so that nothing seems to be missing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    /// Only those whose asset is flagged.
    Flagged,
}

/// Assets that a batch affected.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub added: Vec<AssetId>,
    /// Now have another file, another path or other contents, or are there again, so
    /// previews have to be checked.
    pub changed: Vec<AssetId>,
}

/// What the last survey held back, because another disk seems to be connected in the
/// place of the one that was saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Doubts {
    /// Known files that have another file in their place.
    pub files: usize,
    /// New files on such a disk.
    pub new: usize,
    /// If there are neither, known files that fit, on a disk where so many others are
    /// gone that these few do not speak for it.
    pub fitting: usize,
    /// A folder that shows which disk is meant: the one that holds the most of the
    /// files above, of the first kind that there is.
    pub place: PathBuf,
    /// Other disks hold some of them, too, or new files if there are known ones here.
    pub is_split: bool,
    /// Nothing that was saved is in the folder that was opened, which is `place` then.
    pub is_all_new: bool,
}

fn seen_at(found: &Observation) -> (&Locator, Option<FileKey>) {
    (&found.locator, found.file_key)
}

/// A folder on the disk that holds the most of these files, and whether there are others.
fn main_folder<'a>(
    files: impl Iterator<Item = (&'a Locator, Option<FileKey>)>,
) -> Option<(&'a Path, bool)> {
    let mut disks: BTreeMap<_, (usize, &Locator)> = BTreeMap::new();
    for (locator, file_key) in files {
        let volume = file_key.map(|key| key.volume);
        disks.entry(volume).or_insert((0, locator)).0 += 1;
    }
    let is_split = disks.len() > 1;
    let (_, first) = disks.into_values().max_by_key(|(count, _)| *count)?;
    Some((first.as_path().parent()?, is_split))
}

/// The scene, the assets placed in it and the discovery that feeds them.
pub struct Workspace {
    scene: Scene<Placed>,
    catalog: Catalog,
    /// One per asset, in the order of the catalog.
    records: Vec<Record>,
    /// Which objects show an asset.
    placements: BTreeSet<(AssetId, ObjectId)>,
    history: History,
    filter: Filter,
    /// Where the canvas looked before the filter, to return there.
    unfiltered: Option<(Point, f64)>,
    /// How many assets are flagged.
    flagged: usize,
    generation: Option<Generation>,
    /// How often the user has said which files are meant since then. What was asked
    /// before says nothing about them.
    choices: u64,
    ingestion: Ingestion,
    /// See [`Self::exchanged`].
    exchanged: usize,
    /// See [`Self::doubts`].
    doubtful: Vec<(AssetId, Observation)>,
    strangers: Vec<Observation>,
    /// What was found of files that fit, but are on a disk in doubt. It takes the place
    /// of what was saved once the user agrees.
    unconfirmed: HashMap<AssetId, Revision>,
    /// Folders whose files are known since the last survey, for [`live::look`].
    judged: Arc<HashSet<FolderNumber>>,
    /// Others that were looked at. The user can still say that they are right.
    unproven: HashMap<FolderNumber, PathBuf>,
    id: DocumentId,
    next_key: u64,
    next_slot: usize,
    root: Option<Root>,
    volumes: Vec<PathBuf>,
    links: Vec<Link>,
    extra: Extra,
    view_extra: Extra,
    root_extra: Extra,
    record_extra: HashMap<Key, Extra>,
    /// What some of the files contain, as of the revision in their record.
    contents: HashMap<AssetId, Content>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            scene: Scene::default(),
            catalog: Catalog::default(),
            records: Vec::new(),
            placements: BTreeSet::new(),
            history: History::default(),
            filter: Filter::All,
            unfiltered: None,
            flagged: 0,
            generation: None,
            choices: 0,
            ingestion: Ingestion::None,
            exchanged: 0,
            doubtful: Vec::new(),
            strangers: Vec::new(),
            unconfirmed: HashMap::new(),
            judged: Arc::default(),
            unproven: HashMap::new(),
            id: DocumentId::random(),
            next_key: 1,
            next_slot: 0,
            root: None,
            volumes: Vec::new(),
            links: Vec::new(),
            extra: Extra::new(),
            view_extra: Extra::new(),
            root_extra: Extra::new(),
            record_extra: HashMap::new(),
            contents: HashMap::new(),
        }
    }
}

impl Workspace {
    /// Replaces the contents for a newly opened directory. Object and asset IDs
    /// from before stay invalid, and only batches from
    /// `generation` are accepted from here on.
    pub fn begin(&mut self, generation: Generation, directory: PathBuf) {
        self.close();
        self.root = Some(Root {
            path: directory,
            scan: true,
        });
        self.resume(generation);
    }

    /// Accepts the batches of `generation` for the present contents.
    pub fn resume(&mut self, generation: Generation) {
        self.generation = Some(generation);
        self.ingestion = Ingestion::Running(Progress::default());
        // Each survey has a watcher of its own.
        self.judged = Arc::default();
        self.unproven.clear();
        self.forget_doubts();
    }

    /// Before everything is looked at and judged anew.
    fn forget_doubts(&mut self) {
        self.exchanged = 0;
        self.doubtful.clear();
        self.strangers.clear();
        // Nobody has agreed that these are the right ones.
        for asset in std::mem::take(&mut self.unconfirmed).into_keys() {
            self.record_mut(asset).presence = Presence::Unchecked;
        }
    }

    /// Empties the workspace. IDs stay invalid, and every batch is ignored.
    pub fn close(&mut self) {
        let (mut scene, mut catalog) = (
            std::mem::take(&mut self.scene),
            std::mem::take(&mut self.catalog),
        );
        scene.clear();
        catalog.clear();
        *self = Self {
            scene,
            catalog,
            ..Self::default()
        };
    }

    /// An empty workspace to be filled on another thread and then put in the
    /// place of this one. Its IDs are valid in neither the present contents nor
    /// any that they get in the meantime.
    pub fn successor(&self) -> Self {
        Self {
            scene: self.scene.successor(),
            catalog: self.catalog.successor(),
            ..Self::default()
        }
    }

    /// Replaces the contents with those of a document. IDs from before stay
    /// invalid. No file is looked at: every asset is [`Presence::Unchecked`].
    pub fn restore(&mut self, document: Document) {
        self.close();
        let mut contents = document.contents;
        let mut ids = HashMap::with_capacity(document.assets.len());
        self.records.reserve(document.assets.len());
        for asset in document.assets {
            let reconciled = self.catalog.observe(Observation {
                locator: asset.locator,
                file_key: None,
                revision: None,
            });
            // `Stored::resolve` has merged assets with the same path.
            let Reconciled::New { id, .. } = reconciled else {
                continue;
            };
            ids.insert(asset.key, id);
            if let Some(content) = contents.remove(&asset.key) {
                self.contents.insert(id, content);
            }
            self.records.push(Record {
                key: asset.key,
                revision: asset.revision,
                pixels: asset.pixels,
                flagged: asset.flagged,
                presence: Presence::Unchecked,
            });
            self.flagged += usize::from(asset.flagged);
        }
        for object in document.objects {
            if let Some(&asset) = ids.get(&object.asset) {
                self.place(
                    object.bounds,
                    Placed {
                        asset,
                        key: object.key,
                        settled: object.settled,
                        turn: object.turn,
                    },
                );
            }
        }
        self.id = document.id;
        self.next_key = document.next_key;
        self.next_slot = document.next_slot;
        self.root = document.root;
        self.volumes = document.volumes;
        self.links = document.links;
        self.extra = document.extra;
        self.view_extra = document.view_extra;
        self.root_extra = document.root_extra;
        self.record_extra = document.record_extra;
    }

    /// Everything that is saved, with the view given by the canvas.
    pub fn snapshot(&self, (center, zoom): (Point, f64)) -> Document {
        let assets = self.catalog.iter().zip(&self.records);
        let keys = |asset| self.records[self.catalog.index(asset).expect("known")].key;
        // The camera can be a little beyond what a document may say.
        let near = |value: f64| value.clamp(-MAX_LENGTH, MAX_LENGTH);
        let center = Point {
            x: near(center.x),
            y: near(center.y),
        };
        Document {
            id: self.id,
            next_key: self.next_key,
            next_slot: self.next_slot,
            view: Some(View { center, zoom }),
            root: self.root.clone(),
            volumes: self.volumes.clone(),
            assets: assets
                .map(|((_, asset), record)| document::Asset {
                    key: record.key,
                    locator: asset.locator.clone(),
                    revision: record.revision,
                    pixels: record.pixels,
                    flagged: record.flagged,
                })
                .collect(),
            objects: self
                .scene
                .paint_order()
                .map(|object| document::Object {
                    key: object.payload.key,
                    asset: keys(object.payload.asset),
                    bounds: object.bounds,
                    settled: object.payload.settled,
                    turn: object.payload.turn,
                })
                .collect(),
            links: self.links.clone(),
            extra: self.extra.clone(),
            view_extra: self.view_extra.clone(),
            root_extra: self.root_extra.clone(),
            record_extra: self.record_extra.clone(),
            contents: (self.contents.iter())
                .map(|(&asset, &content)| (keys(asset), content))
                .collect(),
        }
    }

    /// What a survey has to look for.
    pub fn known(&self) -> Vec<Known> {
        let assets = self.catalog.iter().zip(&self.records);
        assets
            .map(|((id, asset), record)| Known {
                id,
                locator: asset.locator.clone(),
                revision: record.revision,
                content: self.contents.get(&id).copied(),
            })
            .collect()
    }

    /// Files whose contents would help to recognize their disk later, for
    /// [`evidence::read_all`]: a few of each disk, spread over all of its files. None
    /// while a survey runs, and none of a disk that is in doubt.
    pub fn unsampled(&self) -> Vec<Known> {
        match &self.ingestion {
            Ingestion::Ended(_, end) if *end != ScanEnd::Interrupted => {}
            _ => return Vec::new(),
        }
        let in_doubt = self.in_doubt();
        // How many are known already, and which ones are not.
        let mut disks: BTreeMap<_, (usize, Vec<usize>)> = BTreeMap::new();
        let assets = self.catalog.iter().zip(&self.records);
        for (index, ((id, asset), record)) in assets.enumerate() {
            let volume = asset.file_key.map(|key| key.volume);
            if record.presence != Presence::Found || in_doubt.contains(&volume) {
                continue;
            }
            let (sampled, others) = disks.entry(volume).or_default();
            if self.contents.contains_key(&id) {
                *sampled += 1;
            } else if record.revision.is_some_and(|revision| revision.size > 0) {
                others.push(index);
            }
        }
        let assets: Vec<_> = self.catalog.iter().collect();
        let known = |index: usize| {
            let (id, asset) = assets[index];
            Known {
                id,
                locator: asset.locator.clone(),
                revision: self.records[index].revision,
                content: None,
            }
        };
        let some = disks.into_values().flat_map(|(sampled, others)| {
            let wanted = SAMPLE.saturating_sub(sampled);
            let some = evidence::spread(others.len(), wanted);
            some.map(move |index| others[index]).collect::<Vec<_>>()
        });
        some.map(known).collect()
    }

    /// Takes note of what some files contain. This is no edit: it comes back by itself.
    /// Leaves out files that have changed since, and disks that are in doubt.
    pub fn learn_contents(&mut self, contents: Vec<(AssetId, Content)>) {
        let in_doubt = self.in_doubt();
        for (asset, content) in contents {
            let volume = self.volume(asset);
            let is_current = |record: &Record| {
                record.presence == Presence::Found
                    && record.revision.is_some_and(|it| content.is_of(&it))
            };
            if self.record(asset).is_some_and(is_current) && !in_doubt.contains(&volume) {
                self.contents.insert(asset, content);
            }
        }
    }

    /// The disks that hold anything in doubt, whether [`Self::doubts`] names them yet or
    /// not.
    fn in_doubt(&self) -> HashSet<Option<u64>> {
        let fitting = self.unconfirmed.keys().map(|&asset| self.volume(asset));
        self.held_back().chain(fitting).collect()
    }

    /// The disks with files that were held back.
    fn held_back(&self) -> impl Iterator<Item = Option<u64>> {
        let doubtful = self.doubtful().map(|(_, observation)| observation);
        let all = doubtful.chain(&self.strangers);
        all.map(|observation| observation.file_key.map(|key| key.volume))
    }

    /// The disk that the file of an asset was last found on.
    fn volume(&self, asset: AssetId) -> Option<u64> {
        Some(self.catalog.get(asset)?.file_key?.volume)
    }

    /// Files that were held back and that the user has not pointed elsewhere since.
    fn doubtful(&self) -> impl Iterator<Item = &(AssetId, Observation)> + Clone {
        let held = Some(Presence::Absent(Absence::Replaced));
        let is_held = move |it: &&(AssetId, Observation)| self.presence(it.0) == held;
        self.doubtful.iter().filter(is_held)
    }

    /// What has to wait until the user says that it is right, if there is any. Until
    /// then, what was saved about the files stays as it is, whatever is saved
    /// meanwhile.
    pub fn doubts(&self) -> Option<Doubts> {
        let held = self.doubtful().map(|(_, found)| found);
        let (files, new) = (held.clone().count(), self.strangers.len());
        let mut fitting = 0;
        let (place, is_split) = if files > 0 {
            let disks: HashSet<_> = self.held_back().collect();
            main_folder(held.map(seen_at)).map(|(place, _)| (place, disks.len() > 1))
        } else if new > 0 {
            main_folder(self.strangers.iter().map(seen_at))
        } else {
            fitting = self.unconfirmed.len();
            let assets = self.catalog.iter();
            let assets = assets.filter(|(id, _)| self.unconfirmed.contains_key(id));
            main_folder(assets.map(|(_, asset)| (&asset.locator, asset.file_key)))
        }?;
        let root = self.root.as_ref().map(|root| root.path.as_path());
        let root = root.filter(|root| files == 0 && new > 0 && !self.has_files_in(root));
        Some(Doubts {
            files,
            new,
            fitting,
            place: root.unwrap_or(place).into(),
            is_split: is_split && root.is_none(),
            is_all_new: root.is_some(),
        })
    }

    /// How many new files wait for the answer to [`Self::doubts`], at no cost.
    pub fn left_out(&self) -> usize {
        self.strangers.len()
    }

    /// How many files fit while it is not certain that their disk is the right one, at no
    /// cost.
    pub fn unconfirmed(&self) -> usize {
        self.unconfirmed.len()
    }

    /// Whether the file of an asset fits, but it is not certain that its disk is the
    /// right one.
    pub fn is_unconfirmed(&self, asset: AssetId) -> bool {
        self.unconfirmed.contains_key(&asset)
    }

    /// Whether a known file was found in a folder.
    fn has_files_in(&self, folder: &Path) -> bool {
        let mut assets = self.catalog.iter().zip(&self.records);
        assets.any(|((_, asset), record)| {
            record.presence == Presence::Found && asset.locator.as_path().starts_with(folder)
        })
    }

    /// Takes the files of [`Self::doubts`] for the right ones from now on, and their
    /// disks with all that fits there, because the user says so. Takes exactly what the
    /// survey has seen, in case the disk is changed again meanwhile. Disks that were not
    /// asked about stay in doubt, and [`Self::doubts`] names them then.
    pub fn accept(&mut self) -> Applied {
        let mut applied = Applied::default();
        let Some(doubts) = self.doubts() else {
            return applied;
        };
        let asked: HashSet<_> = match doubts.fitting {
            0 => self.held_back().collect(),
            _ => self.in_doubt(),
        };
        let doubtful: Vec<_> = self.doubtful().cloned().collect();
        self.doubtful.clear();
        for (asset, found) in doubtful {
            self.contents.remove(&asset);
            self.note(Finding::Present(asset, found), &mut Applied::default());
            applied.changed.push(asset);
        }
        let fitting = std::mem::take(&mut self.unconfirmed).into_iter();
        let (agreed, others): (HashMap<_, _>, _) =
            fitting.partition(|&(asset, _)| asked.contains(&self.volume(asset)));
        self.unconfirmed = others;
        for (asset, revision) in agreed {
            self.see(asset, Some(revision));
        }
        for (asset, found) in self.take_renamed() {
            let locator = self.catalog.get(asset).expect("known").locator.clone();
            self.note(Finding::Renamed(asset, locator, found), &mut applied);
        }
        let strangers = std::mem::take(&mut self.strangers);
        self.admit(strangers, &mut applied);
        let unproven = std::mem::take(&mut self.unproven).into_iter();
        self.trust(unproven.map(|(number, path)| (path, number)).collect());
        self.exchanged = 0;
        self.choices += 1;
        self.history.record_permanent();
        applied
    }

    /// Takes those of the new files that were held back which are missing ones under
    /// another name. The survey does not look for them on a disk in doubt. As there, all
    /// three values have to be the same, and the match the only one on both sides.
    fn take_renamed(&mut self) -> Vec<(AssetId, Observation)> {
        let mut candidates: HashMap<Revision, (Vec<AssetId>, usize)> = HashMap::new();
        for ((asset, _), record) in self.catalog.iter().zip(&self.records) {
            let is_missing = record.presence == Presence::Absent(Absence::Missing);
            if let Some(revision) = record.revision.filter(|it| is_missing && it.file.is_some()) {
                candidates.entry(revision).or_default().0.push(asset);
            }
        }
        for revision in self.strangers.iter().filter_map(|new| new.revision) {
            if let Some((_, count)) = candidates.get_mut(&revision) {
                *count += 1;
            }
        }
        let asset = |new: &Observation| match candidates.get(&new.revision?)? {
            (assets, 1) if assets.len() == 1 => Some(assets[0]),
            _ => None,
        };
        let renamed = self.strangers.extract_if(.., |new| asset(new).is_some());
        let renamed: Vec<_> = renamed.collect();
        let pair = |new: Observation| Some((asset(&new)?, new));
        renamed.into_iter().filter_map(pair).collect()
    }

    /// Appends one object per newly observed locator, and takes note of what a
    /// survey found out about known ones. Existing objects keep their IDs and
    /// positions. A batch from any other generation, or one arriving after the
    /// end, changes nothing and returns `None`.
    pub fn apply(&mut self, batch: Batch) -> Option<Applied> {
        if self.generation != Some(batch.generation)
            || !matches!(self.ingestion, Ingestion::Running(_))
        {
            return None;
        }
        let mut applied = Applied::default();
        for finding in batch.findings {
            self.note(finding, &mut applied);
        }
        self.admit(batch.observations, &mut applied);
        self.trust(batch.folders);
        if !batch.volumes.is_empty() {
            self.volumes = batch.volumes;
        }
        self.ingestion = match (batch.end, &self.ingestion) {
            (None, _) => Ingestion::Running(batch.progress),
            // The reader vanished, so the totals received so far are the best known.
            (Some(ScanEnd::Interrupted), Ingestion::Running(progress)) => {
                Ingestion::Ended(progress.clone(), ScanEnd::Interrupted)
            }
            (Some(end), _) => Ingestion::Ended(batch.progress, end),
        };
        Some(applied)
    }

    /// Remembers that these folders are on the right disks, as long as they are watched. If
    /// none of the known files at or below one was found, nothing says that of it: another
    /// card can be there that is empty, and what is copied to it later has the same names.
    fn trust(&mut self, mut folders: Vec<(PathBuf, FolderNumber)>) {
        folders.retain(|(_, number)| !self.judged.contains(number));
        if !folders.is_empty() {
            let without = self.folders_without_files(&folders);
            let judged = Arc::make_mut(&mut self.judged);
            for (path, number) in folders {
                if without.contains(&path) {
                    self.unproven.insert(number, path);
                } else {
                    self.unproven.remove(&number);
                    judged.insert(number);
                }
            }
        }
    }

    /// Those of the folders that known files are said to be in, at any depth, although none
    /// of them was found there.
    fn folders_without_files(&self, folders: &[(PathBuf, FolderNumber)]) -> HashSet<PathBuf> {
        let files = |is_found: bool| {
            let assets = self.catalog.iter().zip(&self.records);
            let mut last = None;
            assets.filter_map(move |((id, asset), record)| {
                let is_right =
                    record.presence == Presence::Found && !self.unconfirmed.contains_key(&id);
                let folder = asset.locator.as_path().parent()?;
                // Files of one folder mostly follow one another.
                (is_right == is_found && last.replace(folder) != Some(folder)).then_some(folder)
            })
        };
        let mut without = HashSet::new();
        for folder in files(false) {
            for around in folder.ancestors() {
                if !without.insert(around) {
                    break;
                }
            }
        }
        let read: HashSet<&Path> = folders.iter().map(|(path, _)| path.as_path()).collect();
        without.retain(|path| read.contains(path));
        for folder in files(true) {
            if without.is_empty() {
                break;
            }
            for around in folder.ancestors() {
                without.remove(around);
            }
        }
        without.into_iter().map(Path::to_path_buf).collect()
    }

    /// Whether the last look at everything has held anything back, or found files that fit
    /// on a disk that may be another one.
    pub fn is_in_doubt(&self) -> bool {
        !(self.doubtful.is_empty() && self.strangers.is_empty() && self.unconfirmed.is_empty())
    }

    /// What has to be found out about files that something was reported about, for
    /// [`live::look`]. None if they do not matter here, or a survey runs, which looks at
    /// everything anyway.
    pub fn question(&self, mut pass: Pass, limits: Limits) -> Option<Question> {
        if matches!(self.ingestion, Ingestion::Running(_)) {
            return None;
        }
        let root = self.root.as_ref().filter(|root| root.scan);
        let root = root.map(|root| root.path.clone());
        let id = |path: &Path| self.catalog.id(&Locator::new(path.into()));
        let is_inside = |path: &Path| root.as_ref().is_some_and(|root| path.starts_with(root));
        (pass.entries).retain(|entry| is_inside(&entry.path) || id(&entry.path).is_some());
        if pass.entries.is_empty() && pass.folders.is_empty() && !pass.everything {
            return None;
        }
        // What was written through one name of a file is reported for that one only, which
        // can be gone by now.
        let mut files = BTreeMap::new();
        for entry in &pass.entries {
            let asset = id(&entry.path).and_then(|id| self.catalog.get(id));
            if let Some(key) = asset.and_then(|asset| asset.file_key) {
                let since = files.entry(key).or_insert(entry.since);
                *since = entry.since.min(*since);
            }
        }
        for (key, since) in files {
            let names = self.catalog.assets_for_file(key);
            let names = names.filter_map(|id| self.catalog.get(id));
            pass.entries.extend(names.map(|asset| Entry {
                path: asset.locator.as_path().into(),
                holds: 0,
                since,
            }));
        }
        // Of each, the one that was left for later the most often stays.
        (pass.entries).sort_unstable_by(|a, b| (&a.path, b.holds).cmp(&(&b.path, a.holds)));
        pass.entries.dedup_by(|a, b| a.path == b.path);
        // Some files say nothing about their disk, so nothing on one that is in doubt can
        // be taken for the right one without looking at all of it.
        pass.everything |= self.is_in_doubt();

        let known = |((id, asset), record): ((AssetId, &Asset), &Record)| Known {
            id,
            locator: asset.locator.clone(),
            revision: record.revision,
            content: self.contents.get(&id).copied(),
        };
        let assets = self.catalog.iter().zip(&self.records);
        let known = match pass.everything || !pass.folders.is_empty() {
            true => assets.map(known).collect(),
            false => {
                let hinted = pass.entries.iter().filter_map(|entry| id(&entry.path));
                let hinted: HashSet<_> = hinted.collect();
                let missing = Presence::Absent(Absence::Missing);
                let is_asked = |((id, _), record): &((AssetId, _), &Record)| {
                    record.presence == missing || hinted.contains(id)
                };
                assets.filter(is_asked).map(known).collect()
            }
        };
        let presences = self.catalog.iter().zip(&self.records);
        let away = presences.map(|((id, _), record)| (id, record.presence));
        Some(Question {
            stamp: self.stamp()?,
            pass,
            root,
            known,
            away: away.filter(|it| it.1 != Presence::Found).collect(),
            unconfirmed: self.unconfirmed.keys().copied().collect(),
            is_in_doubt: self.is_in_doubt(),
            judged: self.judged.clone(),
            volumes: self.volumes.clone(),
            limits,
            room: limits.max_entries.saturating_sub(self.catalog.len()),
            calm: live::CALM,
        })
    }

    fn stamp(&self) -> Option<Stamp> {
        let generation = self.generation?;
        let choices = self.choices;
        Some(Stamp {
            generation,
            choices,
        })
    }

    /// Takes over some of what [`live::look`] has seen, at most `most` files. None of this
    /// is an edit. Returns `None` if there was nothing to do. If something is left then,
    /// see [`Seen::is_done`], it is about contents that have changed since, or a survey has
    /// begun.
    pub fn reconcile(&mut self, seen: &mut Seen, most: usize) -> Option<Applied> {
        let is_current = seen.stamp.is_some() && seen.stamp == self.stamp();
        if !is_current || matches!(self.ingestion, Ingestion::Running(_)) {
            return None;
        }
        let mut is_news = false;
        if !std::mem::replace(&mut seen.begun, true) {
            if seen.scope == Scope::Whole {
                self.forget_doubts();
            }
            self.volumes = std::mem::take(&mut seen.volumes);
            if let Some((progress, end)) = seen.read.take() {
                seen.is_all_read = true;
                self.ingestion = Ingestion::Ended(progress, end);
                is_news = true;
            }
        }
        let mut applied = Applied::default();
        let last = seen.findings.len().saturating_sub(most);
        let findings: Vec<_> = seen.findings.drain(last..).rev().collect();
        let last = (seen.new.len()).saturating_sub(most - findings.len());
        let new: Vec<_> = seen.new.drain(last..).rev().collect();
        is_news |= !findings.is_empty() || !new.is_empty();

        // Counting what was replaced since the workspace was saved is up to a look that judges.
        let exchanged = self.exchanged;
        let is_part = seen.scope == Scope::Part;
        let mut counted = 0;
        for finding in findings {
            let Some(asset) = finding.asset().filter(|_| is_part) else {
                self.note(finding, &mut applied);
                continue;
            };
            // What was held stays held until all of its disk was looked at, or the user
            // agrees.
            let held = Some(Presence::Absent(Absence::Replaced));
            if self.presence(asset) == held || self.unconfirmed.contains_key(&asset) {
                continue;
            }
            counted -= isize::from(self.is_counted(asset));
            self.note(finding, &mut applied);
            counted += isize::from(self.is_counted(asset));
        }
        if is_part {
            self.exchanged = exchanged;
        }
        let mut arrived = Vec::with_capacity(new.len());
        for new in new {
            let path = new.locator.as_path();
            if self.catalog.id(&new.locator).is_some() {
                continue; // The user has pointed an asset there.
            }
            let holds = seen.holds(path);
            let twin = self.unseen_twin(&new, seen).filter(|_| holds < MOST_HOLDS);
            if let Some(twin) = twin {
                seen.hold(path, holds);
                seen.hold(twin.as_path(), holds);
            } else {
                arrived.push(new);
            }
        }
        counted += arrived.len() as isize;
        self.admit(arrived, &mut applied);
        if is_part {
            self.look_at_other_names(&applied, seen);
        }
        if !seen.is_all_read
            && let Ingestion::Ended(progress, _) = &mut self.ingestion
        {
            progress.files = progress.files.saturating_add_signed(counted);
            progress.directories = seen.folders.unwrap_or(progress.directories);
        }
        if seen.is_done() {
            self.trust(std::mem::take(&mut seen.judged));
        }
        is_news.then_some(applied)
    }

    /// Leaves files for later that are the same as one of these under another name, if that
    /// was not known when [`Self::question`] was asked or the file was written meanwhile.
    /// Until all names agree, they are looked at together, though not without end.
    fn look_at_other_names(&self, applied: &Applied, seen: &mut Seen) {
        let assets = applied.changed.iter().chain(&applied.added);
        let file = |&id| Some((self.catalog.get(id)?.file_key?, id));
        for (key, id) in assets.filter_map(file).collect::<BTreeMap<_, _>>() {
            let is_behind = |other: &AssetId| {
                self.presence(*other) == Some(Presence::Found)
                    && self.revision(*other) != self.revision(id)
            };
            let mut names: Vec<_> = (self.catalog.assets_for_file(key))
                .filter(is_behind)
                .collect();
            if names.is_empty() {
                continue;
            }
            names.push(id);
            let paths = names.iter().filter_map(|&id| self.catalog.get(id));
            let paths: Vec<_> = paths.map(|asset| asset.locator.as_path()).collect();
            let holds = paths.iter().map(|path| seen.holds(path)).max();
            if let Some(holds) = holds.filter(|&holds| holds < MOST_HOLDS) {
                paths.iter().for_each(|path| seen.hold(path, holds));
            }
        }
    }

    /// Whether [`Progress::files`] contains the file of an asset.
    fn is_counted(&self, asset: AssetId) -> bool {
        let root = self.root.as_ref().filter(|root| root.scan);
        let path = self.catalog.get(asset).map(|asset| asset.locator.as_path());
        self.presence(asset) == Some(Presence::Found)
            && root
                .zip(path)
                .is_some_and(|(root, path)| path.starts_with(&root.path))
    }

    /// Where a new file was until now as far as anybody knows, if nobody has looked there.
    /// It was probably renamed, and the two names have to be looked at together.
    fn unseen_twin(&self, new: &Observation, seen: &Seen) -> Option<Locator> {
        let is_it = |asset: &AssetId| {
            let record = self.record(*asset);
            seen.scope == Scope::Part
                && !seen.looked_at.contains(asset)
                && record
                    .is_some_and(|it| it.presence == Presence::Found && it.revision == new.revision)
        };
        let twin = self.catalog.assets_for_file(new.file_key?).find(is_it)?;
        Some(self.catalog.get(twin)?.locator.clone())
    }

    /// Places files that have arrived. One that is known already stays where it is.
    fn admit(&mut self, observations: Vec<Observation>, applied: &mut Applied) {
        let mut slots = self.free_slots(observations.len()).into_iter();
        for observation in observations {
            let revision = observation.revision;
            match self.catalog.observe(observation) {
                Reconciled::New { id, .. } => {
                    let key = self.new_key();
                    self.records.push(Record {
                        key,
                        revision,
                        pixels: None,
                        flagged: false,
                        presence: Presence::Found,
                    });
                    let (index, slot) = slots.next().expect("one per file");
                    self.next_slot = index + 1;
                    let key = self.new_key();
                    self.place(
                        slot,
                        Placed {
                            asset: id,
                            key,
                            settled: false,
                            turn: Turn::None,
                        },
                    );
                    applied.added.push(id);
                }
                reconciled @ (Reconciled::Repeated(id) | Reconciled::Replaced(id)) => {
                    self.see(id, revision);
                    if matches!(reconciled, Reconciled::Replaced(_)) {
                        applied.changed.push(id);
                    }
                }
            }
        }
        if !applied.added.is_empty() && self.filter != Filter::All {
            self.hide_others();
        }
    }

    /// The file of an asset is there, as this revision if that is known. Returns the
    /// one that was known before.
    fn see(&mut self, asset: AssetId, revision: Option<Revision>) -> Option<Revision> {
        self.unconfirmed.remove(&asset);
        let record = self.record_mut(asset);
        record.presence = Presence::Found;
        let before = record.revision;
        record.revision = revision.or(before);
        if let Some(revision) = revision
            && let Some(content) = self.contents.remove(&asset)
            && let Some(content) = content.of_rounded(&revision)
        {
            self.contents.insert(asset, content);
        }
        before
    }

    fn note(&mut self, finding: Finding, applied: &mut Applied) {
        // The user may have pointed the asset to another file since the survey
        // began. What became of the previous one does not matter then.
        let (Finding::Present(id, Observation { locator, .. })
        | Finding::Doubtful(id, Observation { locator, .. })
        | Finding::Likely(id, Observation { locator, .. })
        | Finding::Absent(id, locator, _)
        | Finding::Renamed(id, locator, _)) = &finding
        else {
            if let Finding::Stranger(observation) = finding {
                self.strangers.push(observation);
            }
            return;
        };
        let current = self.catalog.get(*id).map(|asset| &asset.locator);
        if current != Some(locator) {
            return;
        }
        match finding {
            Finding::Present(id, observation) => {
                let revision = observation.revision;
                if self.is_changed_by(id, observation) {
                    applied.changed.push(id);
                }
                let before = self.see(id, revision);
                self.count_exchange(before, revision);
            }
            // The original may come back, and only what was saved recognizes it then.
            Finding::Likely(id, observation) => {
                let revision = observation.revision;
                if self.is_changed_by(id, observation) {
                    applied.changed.push(id);
                }
                let record = self.record_mut(id);
                record.presence = Presence::Found;
                let before = record.revision;
                self.count_exchange(before, revision);
                self.unconfirmed.extend(revision.map(|it| (id, it)));
            }
            // Nothing that was saved about the file may change.
            Finding::Doubtful(id, observation) => {
                self.record_mut(id).presence = Presence::Absent(Absence::Replaced);
                self.doubtful.push((id, observation));
            }
            Finding::Stranger(_) => {}
            Finding::Absent(id, _, absence) => {
                self.record_mut(id).presence = Presence::Absent(absence);
            }
            Finding::Renamed(id, _, observation) => {
                let locator = observation.locator.clone();
                // Fails if the user pointed another asset to this file meanwhile.
                if self.catalog.relocate(id, locator).is_ok() {
                    self.note(Finding::Present(id, observation), applied);
                    if applied.changed.last() != Some(&id) {
                        applied.changed.push(id);
                    }
                }
            }
        }
    }

    /// Takes note of which file is there, and returns whether it was absent, is another
    /// one or was written again.
    fn is_changed_by(&mut self, asset: AssetId, observation: Observation) -> bool {
        let revisions = self.revision(asset).zip(observation.revision);
        let was_absent = matches!(self.presence(asset), Some(Presence::Absent(_)));
        let reconciled = self.catalog.observe(observation);
        was_absent
            || matches!(reconciled, Reconciled::Replaced(_))
            || revisions.is_some_and(|(before, now)| before != now)
    }

    /// Counts a file that has nothing in common with the one before it.
    fn count_exchange(&mut self, before: Option<Revision>, now: Option<Revision>) {
        if let Some((old, new)) = before.zip(now)
            && old.size != new.size
            && old.modified_ns != new.modified_ns
            && old.file != new.file
        {
            self.exchanged += 1;
        }
    }

    /// The next places of the layout that no object covers, with their numbers.
    fn free_slots(&self, count: usize) -> Vec<(usize, Rect)> {
        /// Slots are searched this often before skipping everything that exists.
        const ROUNDS: usize = 16;
        let mut free = Vec::with_capacity(count);
        let mut next = self.next_slot;
        for round in 0.. {
            if free.len() == count {
                break;
            }
            if round == ROUNDS {
                let beyond = self.scene.full_extent().and_then(layout::first_slot_beyond);
                next = next.max(beyond.unwrap_or(next));
            }
            let slots: Vec<_> = (next..next + count - free.len())
                .map(|index| (index, layout::slot(index)))
                .collect();
            next += slots.len();
            let area = slots.iter().map(|(_, slot)| *slot).reduce(Rect::union);
            let nearby: Vec<_> = area
                .into_iter()
                .flat_map(|area| self.scene.occupying(area))
                .map(|object| object.bounds)
                .collect();
            // Nothing lies beyond everything, unless that would be too far away.
            let is_free = |slot: &Rect| {
                round >= ROUNDS || !nearby.iter().any(|bounds| bounds.intersects(*slot))
            };
            free.extend(slots.into_iter().filter(|(_, slot)| is_free(slot)));
        }
        free
    }

    fn new_key(&mut self) -> Key {
        self.next_key += 1;
        Key(self.next_key - 1)
    }

    fn place(&mut self, bounds: Rect, placed: Placed) -> ObjectId {
        let id = self.scene.insert(bounds, placed);
        self.placements.insert((placed.asset, id));
        id
    }

    fn record_mut(&mut self, asset: AssetId) -> &mut Record {
        let index = self.catalog.index(asset).expect("an asset of this catalog");
        &mut self.records[index]
    }

    fn record(&self, asset: AssetId) -> Option<&Record> {
        self.records.get(self.catalog.index(asset)?)
    }

    pub fn scene(&self) -> &Scene<Placed> {
        &self.scene
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn ingestion(&self) -> &Ingestion {
        &self.ingestion
    }

    /// The survey or scan that the contents come from.
    pub fn generation(&self) -> Option<Generation> {
        self.generation
    }

    /// Files that have another one in their place, as far as the last survey could
    /// tell: those that are held, see [`Self::doubts`], and those that were taken with
    /// nothing in common but the name. An editor has probably written the latter again.
    pub fn exchanged(&self) -> usize {
        let held = Presence::Absent(Absence::Replaced);
        let held = self.records.iter().filter(|it| it.presence == held);
        self.exchanged + held.count()
    }

    pub fn root(&self) -> Option<&Root> {
        self.root.as_ref()
    }

    pub fn volumes(&self) -> &[PathBuf] {
        &self.volumes
    }

    pub fn id(&self) -> DocumentId {
        self.id
    }

    pub fn links(&self) -> &[Link] {
        &self.links
    }

    pub fn presence(&self, asset: AssetId) -> Option<Presence> {
        Some(self.record(asset)?.presence)
    }

    /// What was last known about the file of an asset. For as long as its disk is in
    /// doubt, this is not what is saved.
    pub fn revision(&self, asset: AssetId) -> Option<Revision> {
        let unconfirmed = self.unconfirmed.get(&asset).copied();
        unconfirmed.or(self.record(asset)?.revision)
    }

    /// Size of the media of an asset as displayed, once known.
    pub fn pixels(&self, asset: AssetId) -> Option<(u32, u32)> {
        self.record(asset)?.pixels
    }

    pub fn is_flagged(&self, asset: AssetId) -> bool {
        self.record(asset).is_some_and(|record| record.flagged)
    }

    /// How many assets are flagged, also those without an object.
    pub fn flagged(&self) -> usize {
        self.flagged
    }

    pub fn filter(&self) -> Filter {
        self.filter
    }

    /// Shows only some of the objects, or all again. Nothing moves, and this is no
    /// edit. The canvas stays where it is if that shows something, and otherwise
    /// goes to what is left. Showing all of them returns to the earlier view.
    pub fn show(&mut self, canvas: &mut Canvas, filter: Filter) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.hide_others();
        canvas.prune(&self.scene);
        if filter == Filter::All {
            if let Some((center, zoom)) = self.unfiltered.take() {
                canvas.look_at(center, zoom);
            }
            return;
        }
        self.unfiltered = Some(canvas.looks_at());
        let area = canvas.camera().visible_world(canvas.viewport());
        if self.scene.visible(area).next().is_none() {
            canvas.fit_all(&mut self.scene);
        }
    }

    /// Where the user looks when everything is shown, which is what a document keeps.
    pub fn looks_at(&self, canvas: &Canvas) -> (Point, f64) {
        self.unfiltered.unwrap_or_else(|| canvas.looks_at())
    }

    /// Hides what the filter leaves out.
    fn hide_others(&mut self) {
        let (catalog, records) = (&self.catalog, &self.records);
        match self.filter {
            Filter::All => self.scene.hide(|_| false),
            Filter::Flagged => self.scene.hide(|object| {
                let record = catalog.index(object.payload.asset);
                !record.is_some_and(|index| records[index].flagged)
            }),
        }
    }

    /// Flags what the selected objects show, or removes the flag if all of it has
    /// one. All objects of an asset share its flag.
    pub fn toggle_flag(&mut self, canvas: &mut Canvas) -> bool {
        let assets = self.selected_assets(canvas);
        let flagged = assets.iter().all(|&asset| self.is_flagged(asset));
        self.flag(canvas, !flagged)
    }

    /// Sets the flag of everything that the selected objects show. Returns false
    /// if nothing changed. When the filter then hides the whole selection, the
    /// nearest object that is left takes its place, to go on from there.
    pub fn flag(&mut self, canvas: &mut Canvas, flagged: bool) -> bool {
        let mut assets = self.selected_assets(canvas);
        assets.retain(|&asset| self.is_flagged(asset) != flagged);
        if assets.is_empty() {
            return false;
        }
        let selected = canvas.selection().ids().iter().copied();
        let from = self.scene.bounds_of(selected).map(Rect::middle);
        let mut change = Change::Flag { assets, flagged };
        self.apply_change(canvas, &mut change, true);
        self.history.record(change);
        if canvas.selection().ids().is_empty()
            && let Some(from) = from
        {
            canvas.select_nearest(&mut self.scene, from);
        }
        true
    }

    /// What the selected objects show, each once.
    fn selected_assets(&self, canvas: &Canvas) -> Vec<AssetId> {
        let objects = canvas.selection().ids().iter();
        let assets = objects.filter_map(|&id| Some(self.scene.get(id)?.payload.asset));
        let mut assets: Vec<_> = assets.collect();
        assets.sort_unstable();
        assets.dedup();
        assets
    }

    /// The files that could not be found.
    pub fn absent(&self) -> Vec<Known> {
        let is_absent =
            |known: &Known| matches!(self.presence(known.id), Some(Presence::Absent(_)));
        self.known().into_iter().filter(is_absent).collect()
    }

    /// How many assets are absent, for each reason that occurs.
    pub fn absences(&self) -> HashMap<Absence, usize> {
        let mut counts = HashMap::new();
        for record in &self.records {
            if let Presence::Absent(absence) = record.presence {
                *counts.entry(absence).or_default() += 1;
            }
        }
        counts
    }

    /// For moving and resizing objects with [`Canvas`]. Its edits have to be
    /// handed to [`Workspace::commit`] afterwards.
    pub fn scene_mut(&mut self) -> &mut Scene<Placed> {
        &mut self.scene
    }

    /// The objects that show an asset, in order of insertion.
    pub fn objects_of(&self, asset: AssetId) -> impl Iterator<Item = ObjectId> {
        // No asset has an ID between this one and the next.
        let after = self.placements.range((asset, ObjectId::FIRST)..);
        after
            .take_while(move |(of, _)| *of == asset)
            .map(|&(_, id)| id)
    }

    /// Takes note of the size of the media. Objects that still have the square
    /// they were placed in take on its proportions. All others, including those
    /// that the user has resized, stay exactly as they are.
    pub fn learn_size(&mut self, canvas: &mut Canvas, asset: AssetId, width: u32, height: u32) {
        if width == 0 || height == 0 || self.record(asset).is_none() {
            return;
        }
        self.record_mut(asset).pixels = Some((width, height));
        let ids: Vec<_> = self.objects_of(asset).collect();
        for id in ids {
            self.fit(canvas, id);
        }
        // As on the canvas, a size that was settled stays. If that is undone later,
        // `travel` fits the object.
        let is_open = |placed: &Placed| placed.asset == asset && !placed.settled;
        let absent = self.history.absent().filter(|o| is_open(&o.payload));
        let absent: Vec<_> = absent.map(|o| (o.id, o.payload.turn)).collect();
        for (id, turn) in absent {
            let aspect = f64::from(width) / f64::from(height);
            self.history.refit(id, aspect, turn);
        }
    }

    fn fit(&mut self, canvas: &mut Canvas, id: ObjectId) {
        let Some(placed) = self.scene.get(id).map(|object| object.payload) else {
            return;
        };
        let Some((width, height)) = self.pixels(placed.asset).filter(|_| !placed.settled) else {
            return;
        };
        let (across, down) = placed.turn.sides((width, height));
        let shown = f64::from(across) / f64::from(down);
        canvas.resolve_aspect(&mut self.scene, id, shown);
        self.scene.payload_mut(id).expect("just seen").settled = true;
        let aspect = f64::from(width) / f64::from(height);
        self.history.refit(id, aspect, placed.turn);
    }

    /// Records what the user did with the canvas.
    pub fn commit(&mut self, edit: Edit) {
        let mut settled = Vec::new();
        if edit.resized {
            for (id, ..) in &edit.bounds {
                if let Some(placed) = self.scene.payload_mut(*id)
                    && !std::mem::replace(&mut placed.settled, true)
                {
                    settled.push(*id);
                }
            }
        }
        self.history.record(Change::Arrange {
            bounds: edit.bounds,
            raised: edit.raised,
            settled,
            turns: Vec::new(),
        });
    }

    /// Turns each selected object about its own middle, further than it already
    /// is.
    pub fn turn(&mut self, canvas: &mut Canvas, by: Turn) -> bool {
        self.set_turns(canvas, |turn| turn.and(by))
    }

    /// Shows the selected objects the way their files say.
    pub fn turn_back(&mut self, canvas: &mut Canvas) -> bool {
        self.set_turns(canvas, |_| Turn::None)
    }

    fn set_turns(&mut self, canvas: &mut Canvas, turned: impl Fn(Turn) -> Turn) -> bool {
        let (mut bounds, mut turns) = (Vec::new(), Vec::new());
        for &id in canvas.selection().ids() {
            let Some(object) = self.scene.get(id) else {
                continue;
            };
            let (before, after) = (object.payload.turn, turned(object.payload.turn));
            let rect = object.bounds.turned(before.until(after));
            if before != after && document::fits(rect) {
                bounds.push((id, object.bounds, rect));
                turns.push((id, before, after));
            }
        }
        self.arrange(canvas, bounds, turns)
    }

    fn arrange(
        &mut self,
        canvas: &mut Canvas,
        bounds: Vec<(ObjectId, Rect, Rect)>,
        turns: Vec<(ObjectId, Turn, Turn)>,
    ) -> bool {
        if bounds.is_empty() {
            return false;
        }
        let mut change = Change::Arrange {
            bounds,
            raised: None,
            settled: Vec::new(),
            turns,
        };
        self.apply_change(canvas, &mut change, true);
        self.history.record(change);
        true
    }

    /// Puts what is selected on a contact sheet, in the order of the paths, and
    /// shows it. Everything gets the same room and keeps its proportions. The
    /// sheet starts where the selection does, unless it would cover something else
    /// there or be made of copies: then it goes beside all other objects, including
    /// hidden ones. Returns false if that changes nothing.
    pub fn lay_out(&mut self, canvas: &mut Canvas, sheet: Sheet) -> bool {
        let selection = canvas.selection().clone();
        let selected = selection.ids().iter();
        let mut objects: Vec<_> = selected.filter_map(|&id| self.scene.get(id)).collect();
        let Some(frame) = objects.iter().map(|o| o.bounds).reduce(Rect::union) else {
            return false;
        };
        objects.sort_by_cached_key(|object| {
            let asset = self.catalog.get(object.payload.asset);
            let path = asset.map(|asset| asset.locator.as_path().as_os_str().to_owned());
            (path, object.id)
        });
        // The sheet from its own origin. What is not settled fills its place until
        // its proportions are known.
        let mut places: Vec<Rect> = layout::sheet(objects.len()).collect();
        for (place, object) in places.iter_mut().zip(&objects) {
            if object.payload.settled {
                *place = place.fit_aspect(object.bounds.width / object.bounds.height);
            }
        }
        let size = places.iter().copied().reduce(Rect::union);
        let size = size.expect("something is selected");
        let is_other = |id| sheet == Sheet::Copy || !selection.contains(id);
        let is_free = |corner: Point| {
            const GAP: f64 = layout::CAPTION;
            let area = Rect::new(
                corner.x - GAP,
                corner.y - GAP,
                size.width + 2.0 * GAP,
                size.height + 2.0 * GAP,
            );
            let far = [area.origin.x, area.origin.y, area.right(), area.bottom()];
            far.iter().all(|side| side.abs() <= document::MAX_LENGTH)
                && !self.scene.occupying(area).any(|object| is_other(object.id))
        };
        let others = self.scene.objects().iter().filter(|o| is_other(o.id));
        let others = others.map(|object| object.bounds).reduce(Rect::union);
        let beside = others.map(|all| layout::beside(all, frame.origin, size.width, size.height));
        let mut corners = [frame.origin]
            .into_iter()
            .chain(beside.into_iter().flatten());
        let Some(corner) = corners.find(|&corner| is_free(corner)) else {
            return false;
        };
        let delta = Point {
            x: corner.x - size.origin.x,
            y: corner.y - size.origin.y,
        };
        let places = places.into_iter().map(|place| place.translated(delta));
        let changed = match sheet {
            Sheet::Move => {
                let moved = objects.iter().zip(places);
                let mut bounds: Vec<_> = moved
                    .map(|(object, place)| (object.id, object.bounds, place))
                    .collect();
                bounds.sort_unstable_by_key(|&(id, ..)| id);
                // Rounding must not make an edit of laying it out again.
                let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
                let stays = |&(_, a, b): &(_, Rect, Rect)| {
                    near(a.origin.x, b.origin.x)
                        && near(a.origin.y, b.origin.y)
                        && near(a.width, b.width)
                        && near(a.height, b.height)
                };
                !bounds.iter().all(stays) && self.arrange(canvas, bounds, Vec::new())
            }
            Sheet::Copy => {
                let copies = objects.iter().zip(places);
                let copies = copies.map(|(object, place)| (place, object.payload));
                let copies = copies.collect();
                self.add_copies(canvas, copies);
                true
            }
        };
        canvas.show_selection(&mut self.scene);
        changed
    }

    /// Removes objects from the canvas. The files stay where they are, and the
    /// workspace remembers them, so they are not added again as new ones.
    pub fn remove(&mut self, canvas: &mut Canvas) -> bool {
        let selection = canvas.selection().clone();
        if selection.ids().is_empty() {
            return false;
        }
        let raised = self.scene.raised().to_vec();
        let mut change = Change::Presence {
            adds: false,
            ids: selection.ids().to_vec(),
            absent: Vec::new(),
            raised,
        };
        self.apply_change(canvas, &mut change, true);
        self.history.record(change);
        true
    }

    /// Places copies of the selected objects beside them and selects those.
    pub fn duplicate(&mut self, canvas: &mut Canvas) -> bool {
        let offset = Point {
            x: COPY_OFFSET,
            y: COPY_OFFSET,
        };
        let selected = canvas.selection().ids().iter();
        let copies: Vec<_> = selected
            .filter_map(|&id| self.scene.get(id))
            .map(|object| (object.bounds.translated(offset), object.payload))
            .filter(|&(bounds, _)| document::fits(bounds))
            .collect();
        if copies.is_empty() {
            return false;
        }
        self.add_copies(canvas, copies);
        true
    }

    /// Adds objects above all others, each with a key of its own, and selects them.
    fn add_copies(&mut self, canvas: &mut Canvas, copies: Vec<(Rect, Placed)>) {
        let ids: Vec<_> = copies
            .into_iter()
            .map(|(bounds, placed)| {
                let key = self.new_key();
                // What a later version has noted about an object is true of its copy.
                if let Some(extra) = self.record_extra.get(&placed.key).cloned() {
                    self.record_extra.insert(key, extra);
                }
                self.place(bounds, Placed { key, ..placed })
            })
            .collect();
        let copies: Selection = ids.iter().copied().collect();
        self.scene.raise(&copies);
        canvas.select(copies);
        self.history.record(Change::Presence {
            adds: true,
            ids,
            absent: Vec::new(),
            raised: self.scene.raised().to_vec(),
        });
    }

    /// Takes back the latest action. Returns false if there is none.
    pub fn undo(&mut self, canvas: &mut Canvas) -> bool {
        self.travel(canvas, false)
    }

    pub fn redo(&mut self, canvas: &mut Canvas) -> bool {
        self.travel(canvas, true)
    }

    fn travel(&mut self, canvas: &mut Canvas, forward: bool) -> bool {
        let mut history = std::mem::take(&mut self.history);
        let mut touched = Vec::new();
        let step = |change: &mut Change| {
            self.apply_change(canvas, change, forward);
            if let Change::Arrange { settled, .. } = change {
                touched.clone_from(settled);
            }
        };
        let moved = match forward {
            true => history.redo(step),
            false => history.undo(step),
        };
        self.history = history;
        // The size of the media may have become known since then.
        for id in touched {
            self.fit(canvas, id);
        }
        moved
    }

    fn apply_change(&mut self, canvas: &mut Canvas, change: &mut Change, forward: bool) {
        match change {
            Change::Arrange {
                bounds,
                raised,
                settled,
                turns,
            } => {
                for &(id, before, after) in bounds.iter() {
                    self.scene
                        .set_bounds(id, if forward { after } else { before });
                }
                for &id in settled.iter() {
                    if let Some(placed) = self.scene.payload_mut(id) {
                        placed.settled = forward;
                    }
                }
                for &(id, before, after) in turns.iter() {
                    if let Some(placed) = self.scene.payload_mut(id) {
                        placed.turn = if forward { after } else { before };
                    }
                }
                if let Some((before, after)) = raised {
                    let order = if forward { after } else { before };
                    self.scene.set_raised(order.clone());
                }
            }
            Change::Presence {
                adds,
                ids,
                absent,
                raised,
            } => {
                if *adds == forward {
                    let objects = std::mem::take(absent);
                    let placed = objects.iter().map(|o| (o.payload.asset, o.id));
                    self.placements.extend(placed);
                    self.scene.put_back(objects);
                    self.scene.set_raised(raised.clone());
                } else {
                    *absent = self.scene.remove(&ids.iter().copied().collect());
                    for Object { id, payload, .. } in absent {
                        self.placements.remove(&(payload.asset, *id));
                    }
                }
                // What was put back may have been hidden when it was taken out.
                self.hide_others();
                canvas.prune(&self.scene);
            }
            Change::Flag { assets, flagged } => {
                let flagged = *flagged == forward;
                for &asset in assets.iter() {
                    let record = self.record_mut(asset);
                    let before = std::mem::replace(&mut record.flagged, flagged);
                    self.flagged += usize::from(flagged);
                    self.flagged -= usize::from(before);
                }
                if self.filter != Filter::All {
                    self.hide_others();
                    canvas.prune(&self.scene);
                }
            }
        }
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// Names the present contents, to tell whether they have been saved.
    pub fn state(&self) -> State {
        self.history.state()
    }

    /// Points an asset to the file that the user says is the right one.
    pub fn relink(&mut self, asset: AssetId, found: Observation) -> Result<(), RelocateError> {
        self.catalog.relocate(asset, found.locator.clone())?;
        self.contents.remove(&asset);
        self.note(Finding::Present(asset, found), &mut Applied::default());
        self.choices += 1;
        self.history.record_permanent();
        Ok(())
    }

    /// Reads another folder from now on, because the user says that the media
    /// has moved there.
    pub fn move_root(&mut self, path: PathBuf) {
        if let Some(root) = &mut self.root {
            root.path = path;
            self.choices += 1;
            self.history.record_permanent();
        }
    }

    /// Records that files belong together. Nothing about their objects changes.
    pub fn link(&mut self, kind: &str, members: &[(AssetId, &str)]) -> Option<Key> {
        let members = members.iter().map(|&(asset, role)| {
            Some(Member {
                asset: self.record(asset)?.key,
                role: role.into(),
                extra: Extra::new(),
            })
        });
        let members = members.collect::<Option<_>>()?;
        let id = self.new_key();
        self.links.push(Link {
            id,
            kind: kind.into(),
            members,
            extra: Extra::new(),
        });
        self.history.record_permanent();
        Some(id)
    }

    /// Marks contents that did not come from a saved file as edited.
    pub fn touch(&mut self) {
        self.history.record_permanent();
    }

    /// The locator of the file that an object shows.
    pub fn locator(&self, object: ObjectId) -> Option<&Locator> {
        let asset = self.scene.get(object)?.payload.asset;
        Some(&self.catalog.get(asset)?.locator)
    }
}

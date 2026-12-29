//! The saved form of a workspace.
//!
//! A [`Document`] holds what has to survive a restart and nothing about the
//! running app: no session IDs, volume numbers, jobs or previews. Objects are
//! listed from back to front with their exact bounds, so restoring one never
//! depends on the order in which a folder is read or on the layout algorithm.
//!
//! In a file, paths are relative to the opened folder where possible. That
//! folder is recorded twice, as an absolute path and relative to the document,
//! so that either of them can move. Volume numbers are left out because they
//! change when a disk is connected again; [`Document::volumes`] names the places
//! where disks were mounted instead.
//!
//! [`parse`] treats its input as untrusted. Whatever it accepts can be written
//! again, including unknown fields wherever a map has fields. Values come back
//! equal, not letter by letter: the order of unknown fields and the spelling of
//! numbers can change, and integers beyond 64 bits become floating point. Only what
//! is known about contents is taken again and not kept, see [`WireContent`].

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt,
    hash::{BuildHasher, RandomState},
    io::{self, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
};

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, IgnoredAny, MapAccess, Visitor},
    ser::{Error, SerializeSeq},
};
use serde_json::{Map, Value};

use crate::{
    evidence::{self, Content},
    geometry::{Point, Rect, Turn},
    identity::{Locator, Revision},
    weigh::{self, Shape},
};

/// First field of every document, which tells it from other JSON files.
pub const FORMAT: &str = "visual-manager-workspace";
pub const VERSION: u64 = 1;
pub const EXTENSION: &str = "vmanager";
/// About ten times the size of a workspace with 100,000 files.
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Most assets, and most objects, in one document.
pub const MAX_RECORDS: usize = 1_000_000;
/// Most mount points in one document.
const MAX_VOLUMES: usize = 10_000;
/// Farthest position and largest side. Beyond it, `f64` cannot tell positions
/// apart that differ by less than a thousandth.
pub const MAX_LENGTH: f64 = 1e12;
/// Highest value of the two counters. JSON readers often cannot represent
/// integers beyond 2^53, which leaves room for what is added before the next save.
const MAX_COUNT: u64 = 1 << 52;
/// Far more slots than files can ever be placed in, and few enough to compute.
const MAX_SLOT: usize = 1 << 35;

/// Text. Anything else in its place is kept until it has been compared with all
/// variants of [`WirePath`], so it counts like an unknown field.
const TEXT: Shape = Shape::Record(&[]);
const PATH: Shape = Shape::Record(&[("bytes", TEXT)]);
/// The fields that [`File`] and what it consists of have. Reading them takes
/// little more memory than their text.
const SHAPE: Shape = Shape::Record(&[
    ("format", Shape::Plain),
    ("version", Shape::Plain),
    ("id", Shape::Plain),
    ("paths", Shape::Plain),
    ("next_key", Shape::Plain),
    ("next_slot", Shape::Plain),
    (
        "view",
        Shape::Record(&[
            ("x", Shape::Plain),
            ("y", Shape::Plain),
            ("zoom", Shape::Plain),
        ]),
    ),
    (
        "root",
        Shape::Record(&[("path", PATH), ("relative", PATH), ("scan", Shape::Plain)]),
    ),
    ("volumes", Shape::List(MAX_VOLUMES, &PATH)),
    (
        "assets",
        Shape::List(
            MAX_RECORDS,
            &Shape::Record(&[
                ("id", Shape::Plain),
                ("path", PATH),
                ("file", Shape::Plain),
                ("size", Shape::Plain),
                ("modified_ns", Shape::Plain),
                ("pixels", Shape::Plain),
                ("flagged", Shape::Plain),
                (
                    "content",
                    Shape::Record(&[
                        ("size", Shape::Plain),
                        ("modified_ns", Shape::Plain),
                        ("sum", Shape::Plain),
                    ]),
                ),
            ]),
        ),
    ),
    (
        "objects",
        Shape::List(
            MAX_RECORDS,
            &Shape::Record(&[
                ("id", Shape::Plain),
                ("asset", Shape::Plain),
                ("x", Shape::Plain),
                ("y", Shape::Plain),
                ("width", Shape::Plain),
                ("height", Shape::Plain),
                ("settled", Shape::Plain),
                ("rotation", Shape::Plain),
            ]),
        ),
    ),
    (
        "links",
        Shape::List(
            MAX_RECORDS,
            &Shape::Record(&[
                ("id", Shape::Plain),
                ("kind", Shape::Plain),
                (
                    "members",
                    Shape::List(
                        MAX_RECORDS,
                        &Shape::Record(&[("asset", Shape::Plain), ("role", Shape::Plain)]),
                    ),
                ),
            ]),
        ),
    ),
]);

/// Fields that this version does not know, kept as they were.
pub type Extra = Map<String, Value>;

/// Tells documents apart. A copied file keeps the ID of its original.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DocumentId(u128);

impl DocumentId {
    pub fn random() -> Self {
        // The standard library seeds each state from the system's random source.
        let half = || u128::from(RandomState::new().hash_one(std::time::SystemTime::now()));
        Self(half() << 64 | half())
    }

    fn parse(text: &str) -> Option<Self> {
        let valid = text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
        valid.then(|| u128::from_str_radix(text, 16).ok().map(Self))?
    }
}

impl fmt::Display for DocumentId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// Identifies an asset, an object or a link within one document. All three
/// share one counter, and a key is never used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Key(pub u64);

/// The folder that asset paths are relative to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    pub path: PathBuf,
    /// Whether opening the workspace looks for new files in it.
    pub scan: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub key: Key,
    pub locator: Locator,
    /// The file as last seen. Evidence for recognizing it, not its identity.
    pub revision: Option<Revision>,
    /// Size of the media as displayed, once known.
    pub pixels: Option<(u32, u32)>,
    /// The user marked it as worth coming back to.
    pub flagged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Object {
    pub key: Key,
    pub asset: Key,
    pub bounds: Rect,
    /// False while the object has the square it was placed in and still takes on
    /// the proportions of its media. True bounds are never adjusted.
    pub settled: bool,
    /// How far the user turned the media, after the orientation that its file
    /// asks for. The bounds are those of the turned media.
    pub turn: Turn,
}

/// Files that belong together, such as the still and the motion part of a Live
/// Photo. The kinds and roles are open: unknown ones are kept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub id: Key,
    pub kind: String,
    pub members: Vec<Member>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub asset: Key,
    pub role: String,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    /// World position in the middle of the window.
    pub center: Point,
    pub zoom: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Document {
    pub id: DocumentId,
    /// Higher than every key in use.
    pub next_key: u64,
    /// How many places the layout has given out.
    pub next_slot: usize,
    pub view: Option<View>,
    pub root: Option<Root>,
    /// Where the disks that hold the assets were mounted.
    pub volumes: Vec<PathBuf>,
    /// Including ones without an object, which the user removed from the canvas.
    pub assets: Vec<Asset>,
    /// From back to front.
    pub objects: Vec<Object>,
    pub links: Vec<Link>,
    pub extra: Extra,
    pub view_extra: Extra,
    pub root_extra: Extra,
    /// Unknown fields of single assets and objects.
    pub record_extra: HashMap<Key, Extra>,
    /// What some of the assets contain, always as of their revision.
    pub contents: HashMap<Key, Content>,
}

#[derive(Debug)]
pub enum DocumentError {
    /// Not a workspace at all.
    NotAWorkspace,
    /// Written by a later version of the app.
    TooNew(u64),
    TooLarge,
    /// Damaged, with what is wrong.
    Invalid(String),
}

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NotAWorkspace => f.write_str("this is not a Visual Manager workspace"),
            Self::TooNew(version) => write!(
                f,
                "it was saved by a newer version of Visual Manager (format {version})"
            ),
            Self::TooLarge => f.write_str("it is too large"),
            Self::Invalid(reason) => write!(f, "it is damaged: {reason}"),
        }
    }
}

impl std::error::Error for DocumentError {}

const NO_FOLDER: &str = "it does not say which folder its paths start from";
const NO_PATH: &str = "a path is empty or contains a zero byte";

fn is_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    !bytes.is_empty() && !bytes.contains(&0)
}

fn invalid(reason: impl fmt::Display) -> DocumentError {
    DocumentError::Invalid(reason.to_string())
}

/// A path as text, or as bytes in hexadecimal when it is not valid UTF-8.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum WirePath<'a> {
    #[serde(borrow)]
    Text(Cow<'a, str>),
    Bytes {
        bytes: String,
    },
}

#[cfg(unix)]
impl<'a> WirePath<'a> {
    fn new(path: &'a Path) -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        Ok(match path.to_str() {
            Some(text) => Self::Text(text.into()),
            None => Self::Bytes {
                bytes: path
                    .as_os_str()
                    .as_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            },
        })
    }

    fn decode(self) -> Result<PathBuf, DocumentError> {
        use std::os::unix::ffi::OsStringExt;
        let bytes = match self {
            Self::Text(text) => text.into_owned().into_bytes(),
            Self::Bytes { bytes } => bytes
                .as_bytes()
                .chunks(2)
                .map(|pair| {
                    let digits = std::str::from_utf8(pair).ok().filter(|text| {
                        text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })?;
                    u8::from_str_radix(digits, 16).ok()
                })
                .collect::<Option<_>>()
                .ok_or_else(|| invalid("a path is not valid hexadecimal"))?,
        };
        if bytes.is_empty() || bytes.contains(&0) {
            return Err(invalid(NO_PATH));
        }
        Ok(std::ffi::OsString::from_vec(bytes).into())
    }
}

/// A path in the form that documents use, for data stored beside them.
pub(crate) fn path_to_json(path: &Path) -> Option<Value> {
    serde_json::to_value(WirePath::new(path).ok()?).ok()
}

pub(crate) fn path_from_json(value: &Value) -> Option<PathBuf> {
    WirePath::deserialize(value).ok()?.decode().ok()
}

/// Paths are Unix paths. Another system needs its own rules and a new value of
/// [`File::paths`].
#[cfg(not(unix))]
impl<'a> WirePath<'a> {
    fn new(_: &'a Path) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn decode(self) -> Result<PathBuf, DocumentError> {
        Err(invalid("its paths belong to another operating system"))
    }
}

/// Enough to decide whether the rest can be read.
#[derive(Deserialize)]
struct Header<'a> {
    #[serde(borrow)]
    format: Option<Cow<'a, str>>,
    version: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct WireRoot<'a> {
    #[serde(borrow)]
    path: WirePath<'a>,
    /// From the folder of the document.
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    relative: Option<WirePath<'a>>,
    scan: bool,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Serialize, Deserialize)]
struct WireView {
    x: f64,
    y: f64,
    zoom: f64,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Serialize, Deserialize)]
struct WireAsset<'a> {
    id: Key,
    /// Relative to the root unless it is absolute.
    #[serde(borrow)]
    path: WirePath<'a>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pixels: Option<(u32, u32)>,
    /// Written only when true, so a workspace without flags stays as it was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    flagged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<WireContent>,
    #[serde(flatten)]
    extra: Extra,
}

/// A sum over samples of a file, see [`Content`]. Says which revision it is about,
/// because an earlier version of the app keeps it when it saves the asset with
/// another file. Nothing can be added to it: another way of taking samples needs a
/// field of its own beside this one.
#[derive(Serialize, Deserialize)]
struct WireContent {
    size: u64,
    modified_ns: i64,
    /// As text, because JSON readers often cannot represent such integers.
    sum: String,
}

impl WireContent {
    fn new(content: &Content) -> Self {
        Self {
            size: content.size,
            modified_ns: content.modified_ns,
            sum: format!("{:016x}", content.sum),
        }
    }

    fn decode(&self) -> Result<Content, DocumentError> {
        let valid = self.sum.len() == 16 && self.sum.bytes().all(|byte| byte.is_ascii_hexdigit());
        let sum = valid.then(|| u64::from_str_radix(&self.sum, 16).ok());
        Ok(Content {
            size: self.size,
            modified_ns: self.modified_ns,
            sum: sum
                .flatten()
                .ok_or_else(|| invalid("a file has no valid sum of its contents"))?,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct WireObject {
    id: Key,
    asset: Key,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    settled: bool,
    /// Clockwise, in degrees. Written only when there is one.
    #[serde(default, skip_serializing_if = "is_zero")]
    rotation: u16,
    #[serde(flatten)]
    extra: Extra,
}

fn is_zero(degrees: &u16) -> bool {
    *degrees == 0
}

/// The lists are read as a whole, but written one record at a time.
#[derive(Serialize, Deserialize)]
struct File<'a, A = Vec<WireAsset<'a>>, O = Vec<WireObject>> {
    #[serde(borrow)]
    format: Cow<'a, str>,
    version: u64,
    #[serde(borrow)]
    id: Cow<'a, str>,
    /// Which rules the paths follow.
    #[serde(borrow)]
    paths: Cow<'a, str>,
    next_key: u64,
    next_slot: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    view: Option<WireView>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    root: Option<WireRoot<'a>>,
    #[serde(borrow, default)]
    volumes: Vec<WirePath<'a>>,
    assets: A,
    objects: O,
    #[serde(default)]
    links: Vec<Link>,
    #[serde(flatten)]
    extra: Extra,
}

/// A list whose records are made while it is written.
struct Each<I>(I);

impl<T: Serialize, I: Iterator<Item = io::Result<T>> + Clone> Serialize for Each<I> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut list = serializer.serialize_seq(None)?;
        for record in self.0.clone() {
            list.serialize_element(&record.map_err(S::Error::custom)?)?;
        }
        list.end()
    }
}

/// The version that a workspace states, wherever in it. Reads no further than it has
/// to and keeps nothing. Finds it in all that [`parse`] takes for a workspace, also in
/// one that is damaged further on. None for anything else.
pub(crate) fn stated_version(input: impl Read) -> io::Result<Option<u64>> {
    let mut stated = Stated::default();
    let input = BufReader::new(input.take(MAX_BYTES));
    let end = serde_json::Deserializer::from_reader(input).deserialize_map(&mut stated);
    match (stated, end) {
        (
            Stated {
                is_ours: true,
                version: Some(version),
            },
            _,
        ) => Ok(Some(version)),
        (_, Err(error)) if error.is_io() => Err(error.into()),
        _ => Ok(None),
    }
}

/// What the top level of a file says about it.
#[derive(Default)]
struct Stated {
    is_ours: bool,
    version: Option<u64>,
}

impl<'de> Visitor<'de> for &mut Stated {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a workspace")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while !self.is_ours || self.version.is_none() {
            let Some(name) = map.next_key::<String>()? else {
                break;
            };
            match name.as_str() {
                "format" if !self.is_ours && map.next_value::<String>()? == FORMAT => {
                    self.is_ours = true;
                }
                "version" if self.version.is_none() => self.version = Some(map.next_value()?),
                "format" | "version" => return Err(de::Error::custom("not a workspace")),
                _ => drop(map.next_value::<IgnoredAny>()?),
            }
        }
        Ok(())
    }
}

/// A document whose folder may have moved since it was saved.
#[derive(Debug)]
pub struct Stored {
    document: Document,
    /// The root as seen from the folder of the document.
    relative: Option<PathBuf>,
    /// Paths in the order of `document.assets`, whose locators are placeholders.
    paths: Vec<PathBuf>,
}

/// Reads and checks a document without touching the filesystem.
pub fn parse(bytes: &[u8]) -> Result<Stored, DocumentError> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(DocumentError::TooLarge);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| DocumentError::NotAWorkspace)?;
    let header: Header = match serde_json::from_str(text) {
        Ok(header) => header,
        // Cut short, but clearly meant to be one.
        Err(error) if text.trim_start().starts_with('{') && text.contains(FORMAT) => {
            return Err(invalid(error));
        }
        Err(_) => return Err(DocumentError::NotAWorkspace),
    };
    if header.format.as_deref() != Some(FORMAT) {
        return Err(DocumentError::NotAWorkspace);
    }
    match header.version {
        Some(VERSION) => {}
        Some(version) if version > VERSION => return Err(DocumentError::TooNew(version)),
        _ => return Err(invalid("it has no valid version")),
    }
    if !weigh::is_bearable(bytes, &SHAPE) {
        return Err(DocumentError::TooLarge);
    }
    let file: File = serde_json::from_str(text).map_err(invalid)?;
    if file.paths != "unix" {
        return Err(invalid("its paths belong to another operating system"));
    }

    let mut record_extra = HashMap::new();
    let mut remember = |key, extra: Extra| {
        if !extra.is_empty() {
            record_extra.insert(key, extra);
        }
    };
    let (mut assets, mut paths) = (Vec::new(), Vec::new());
    let mut contents = HashMap::new();
    let placeholder = Locator::new(PathBuf::new());
    for asset in file.assets {
        paths.push(asset.path.decode()?);
        let revision = asset.size.zip(asset.modified_ns);
        let revision = revision.map(|(size, modified_ns)| Revision {
            file: asset.file,
            size,
            modified_ns,
        });
        let content = asset.content.map(|content| content.decode()).transpose()?;
        // An earlier version has pointed the asset to another file since.
        let is_current = |content: &Content| revision.is_some_and(|it| content.is_of(&it));
        if let Some(content) = content.filter(is_current) {
            contents.insert(asset.id, content);
        }
        assets.push(Asset {
            key: asset.id,
            locator: placeholder.clone(),
            revision,
            pixels: asset.pixels,
            flagged: asset.flagged,
        });
        remember(asset.id, asset.extra);
    }
    let mut objects = Vec::with_capacity(file.objects.len());
    for object in file.objects {
        objects.push(Object {
            key: object.id,
            asset: object.asset,
            bounds: Rect::new(object.x, object.y, object.width, object.height),
            settled: object.settled,
            turn: Turn::from_degrees(object.rotation)
                .ok_or_else(|| invalid("an object is turned by no right angle"))?,
        });
        remember(object.id, object.extra);
    }
    let (mut root, mut relative, mut root_extra) = (None, None, Extra::new());
    if let Some(wire) = file.root {
        root_extra = wire.extra;
        relative = wire.relative.map(WirePath::decode).transpose()?;
        root = Some(Root {
            path: wire.path.decode()?,
            scan: wire.scan,
        });
    }
    let (view, view_extra) = file.view.map_or_else(Default::default, |view| {
        let center = Point {
            x: view.x,
            y: view.y,
        };
        let zoom = view.zoom;
        (Some(View { center, zoom }), view.extra)
    });
    let document = Document {
        id: DocumentId::parse(&file.id).ok_or_else(|| invalid("it has no valid ID"))?,
        next_key: file.next_key,
        next_slot: file.next_slot,
        view,
        root,
        volumes: file
            .volumes
            .into_iter()
            .map(WirePath::decode)
            .collect::<Result<_, _>>()?,
        assets,
        objects,
        links: file.links,
        extra: file.extra,
        view_extra,
        root_extra,
        record_extra,
        contents,
    };
    if document
        .root
        .as_ref()
        .is_none_or(|root| !root.path.is_absolute())
        && (document.root.is_some() || paths.iter().any(|path| !path.is_absolute()))
    {
        return Err(invalid(NO_FOLDER));
    }
    document.check()?;
    Ok(Stored {
        document,
        relative,
        paths,
    })
}

impl Stored {
    pub fn id(&self) -> DocumentId {
        self.document.id
    }

    /// Where the root may be now, for a document in this folder. The first is
    /// where it would be if both had moved together, the last where it was.
    pub fn roots(&self, folder: &Path) -> Vec<PathBuf> {
        let Some(root) = &self.document.root else {
            return Vec::new();
        };
        let moved = self
            .relative
            .iter()
            .map(|relative| lexical(&folder.join(relative)));
        let mut roots: Vec<_> = moved.chain([root.path.clone()]).collect();
        roots.dedup();
        roots
    }

    /// Some of the paths below the root, spread over all of them, with what
    /// identified their files.
    pub fn sample(&self, count: usize) -> impl Iterator<Item = (&Path, Option<Revision>)> {
        let below = || {
            let files = self.paths.iter().zip(&self.document.assets);
            files.filter(|(path, _)| path.is_relative())
        };
        let step = below().count().div_ceil(count.max(1)).max(1);
        below()
            .step_by(step)
            .map(|(path, asset)| (path.as_path(), asset.revision))
    }

    /// Some of the files below the root whose contents are known, spread over all of
    /// them.
    pub fn contents(&self, count: usize) -> impl Iterator<Item = (&Path, Content)> {
        let files = self.paths.iter().zip(&self.document.assets);
        let known = files.filter(|(path, _)| path.is_relative());
        let known = known.filter_map(|(path, asset)| {
            let content = self.document.contents.get(&asset.key)?;
            Some((path.as_path(), *content))
        });
        let known: Vec<_> = known.collect();
        evidence::spread(known.len(), count).map(move |index| known[index])
    }

    /// Completes the paths with the folder that they start from. `None` keeps
    /// the one that was saved. Assets that turn out to be one file become one,
    /// which can happen when the folder is now where a single file used to be.
    pub fn resolve(self, root: Option<PathBuf>) -> Document {
        let mut document = self.document;
        if let (Some(current), Some(path)) = (&mut document.root, root) {
            // The disk is somewhere else as well.
            document.volumes.retain(|volume| path.starts_with(volume));
            current.path = path;
        }
        let root = document.root.as_ref().map(|root| root.path.as_path());
        let mut known = HashMap::with_capacity(self.paths.len());
        let mut merged = HashMap::new();
        let mut flagged = HashSet::new();
        let records = &mut document.record_extra;
        let mut paths = self.paths.into_iter();
        document.assets.retain_mut(|asset| {
            let path = paths.next().expect("one path per asset");
            asset.locator = Locator::new(match root {
                Some(root) => root.join(path),
                None => path,
            });
            let first = *known.entry(asset.locator.clone()).or_insert(asset.key);
            if first != asset.key {
                merged.insert(asset.key, first);
                document.contents.remove(&asset.key);
                if asset.flagged {
                    flagged.insert(first);
                }
                for (name, value) in records.remove(&asset.key).unwrap_or_default() {
                    let kept = records.entry(first).or_default();
                    kept.entry(name).or_insert(value);
                }
            }
            first == asset.key
        });
        if !merged.is_empty() {
            for asset in &mut document.assets {
                asset.flagged |= flagged.contains(&asset.key);
            }
            let objects = document.objects.iter_mut().map(|object| &mut object.asset);
            let members = document.links.iter_mut().flat_map(|link| &mut link.members);
            for asset in objects.chain(members.map(|member| &mut member.asset)) {
                *asset = merged.get(asset).copied().unwrap_or(*asset);
            }
        }
        document
    }
}

/// Whether an object with these bounds can be written and then read again.
pub fn fits(bounds: Rect) -> bool {
    let Rect {
        origin,
        width,
        height,
    } = bounds;
    let near = |value: f64| value.abs() <= MAX_LENGTH;
    bounds.is_valid() && [origin.x, origin.y, width, height].into_iter().all(near)
}

impl Document {
    pub fn new() -> Self {
        Self {
            id: DocumentId::random(),
            next_key: 1,
            next_slot: 0,
            view: None,
            root: None,
            volumes: Vec::new(),
            assets: Vec::new(),
            objects: Vec::new(),
            links: Vec::new(),
            extra: Extra::new(),
            view_extra: Extra::new(),
            root_extra: Extra::new(),
            record_extra: HashMap::new(),
            contents: HashMap::new(),
        }
    }

    /// Whether all work in another version of a document is in this one as well, so
    /// that the other is not needed. Says no in doubt: an offer too many is better
    /// than lost work.
    pub fn has_work_of(&self, other: &Self) -> bool {
        // All fields are named here, so that nobody forgets a new one.
        let Self {
            id,
            next_key: _,
            next_slot: _,
            view: _,
            root,
            volumes: _,
            assets,
            objects,
            links,
            extra,
            view_extra,
            root_extra,
            record_extra,
            // Taken by itself, and never without the revision.
            contents: _,
        } = self;
        let same = |(asset, other): (&Asset, &Asset)| {
            let Asset {
                key,
                locator,
                revision,
                pixels: _,
                flagged,
            } = asset;
            *key == other.key
                && *locator == other.locator
                && *revision == other.revision
                && *flagged == other.flagged
        };
        *id == other.id
            && *root == other.root
            && assets.len() == other.assets.len()
            && assets.iter().zip(&other.assets).all(same)
            && *objects == other.objects
            && *links == other.links
            && *extra == other.extra
            && *view_extra == other.view_extra
            && *root_extra == other.root_extra
            && *record_extra == other.record_extra
    }

    /// What both reading and writing insist on, so that a document which was
    /// saved can always be opened.
    pub fn check(&self) -> Result<(), DocumentError> {
        if self.assets.len() > MAX_RECORDS
            || self.objects.len() > MAX_RECORDS
            || self.links.len() > MAX_RECORDS
            || self.volumes.len() > MAX_VOLUMES
            || (self.links.iter()).any(|link| link.members.len() > MAX_RECORDS)
        {
            return Err(DocumentError::TooLarge);
        }
        if !weigh::are_bearable(self.unknown()) {
            return Err(DocumentError::TooLarge);
        }
        if self.next_key > MAX_COUNT || self.next_slot > MAX_SLOT {
            return Err(invalid("a counter is too high"));
        }
        let assets: HashSet<_> = self.assets.iter().map(|asset| asset.key).collect();
        let mut keys = assets.clone();
        let objects = self.objects.iter().map(|object| object.key);
        let mut unique = assets.len() == self.assets.len();
        for key in objects.chain(self.links.iter().map(|link| link.id)) {
            unique &= keys.insert(key);
        }
        if !unique {
            return Err(invalid("an ID is used twice"));
        }
        if keys.iter().any(|key| key.0 >= self.next_key) {
            return Err(invalid("an ID is higher than the next one"));
        }
        let is_relative = |root: &Root| !root.path.is_absolute();
        if self.root.as_ref().is_some_and(is_relative) {
            return Err(invalid("it does not say where its folder is"));
        }
        for object in &self.objects {
            if !fits(object.bounds) {
                return Err(invalid(format_args!(
                    "object {} has no valid position or size",
                    object.key.0
                )));
            }
            if !assets.contains(&object.asset) {
                return Err(invalid(format_args!(
                    "object {} refers to an unknown file",
                    object.key.0
                )));
            }
        }
        let members = self.links.iter().flat_map(|link| &link.members);
        if members
            .into_iter()
            .any(|member| !assets.contains(&member.asset))
        {
            return Err(invalid("a link refers to an unknown file"));
        }
        if self
            .assets
            .iter()
            .any(|asset| matches!(asset.pixels, Some((0, _) | (_, 0))))
        {
            return Err(invalid("a file has no valid size in pixels"));
        }
        let near = |value: f64| value.abs() <= MAX_LENGTH;
        if let Some(view) = self.view
            && !(near(view.center.x) && near(view.center.y) && view.zoom > 0.0 && near(view.zoom))
        {
            return Err(invalid("the view has no valid position or zoom"));
        }
        Ok(())
    }

    /// The same for paths, which [`parse`] checks before a document has them.
    fn check_paths(&self) -> Result<(), DocumentError> {
        let root = self.root.iter().map(|root| root.path.as_path());
        let assets = || self.assets.iter().map(|asset| asset.locator.as_path());
        if !root.chain(assets()).all(is_path) {
            return Err(invalid(NO_PATH));
        }
        if self.root.is_none() && !assets().all(Path::is_absolute) {
            return Err(invalid(NO_FOLDER));
        }
        Ok(())
    }

    /// The unknown fields that are written, each time that they are. Those of an
    /// object that is gone are not.
    fn unknown(&self) -> impl Iterator<Item = &Extra> {
        let view = self.view.is_some().then_some(&self.view_extra);
        let root = self.root.is_some().then_some(&self.root_extra);
        let assets = self.assets.iter().map(|asset| asset.key);
        let objects = self.objects.iter().map(|object| object.key);
        let records = assets.chain(objects);
        let links = self.links.iter().flat_map(|link| {
            let members = link.members.iter().map(|member| &member.extra);
            members.chain([&link.extra])
        });
        [&self.extra]
            .into_iter()
            .chain(view)
            .chain(root)
            .chain(records.filter_map(|key| self.record_extra.get(&key)))
            .chain(links)
    }

    /// Writes the document as it is to be stored in `folder`.
    pub fn write(&self, folder: &Path, output: &mut impl Write) -> io::Result<()> {
        let refuse = |error: DocumentError| io::Error::new(io::ErrorKind::InvalidData, error);
        self.check().map_err(refuse)?;
        self.check_paths().map_err(refuse)?;
        let root = self.root.as_ref().map(|root| root.path.as_path());
        let relative = root.and_then(|root| relative(folder, root));
        let extra = |key| self.record_extra.get(&key).cloned().unwrap_or_default();
        let file = File {
            format: FORMAT.into(),
            version: VERSION,
            id: self.id.to_string().into(),
            paths: "unix".into(),
            next_key: self.next_key,
            next_slot: self.next_slot,
            view: self.view.map(|view| WireView {
                x: view.center.x,
                y: view.center.y,
                zoom: view.zoom,
                extra: self.view_extra.clone(),
            }),
            root: match &self.root {
                Some(root) => Some(WireRoot {
                    path: WirePath::new(&root.path)?,
                    relative: relative.as_deref().map(WirePath::new).transpose()?,
                    scan: root.scan,
                    extra: self.root_extra.clone(),
                }),
                None => None,
            },
            volumes: self
                .volumes
                .iter()
                .map(|volume| WirePath::new(volume))
                .collect::<Result<_, _>>()?,
            assets: Each(self.assets.iter().map(|asset| {
                let path = asset.locator.as_path();
                let below = root.and_then(|root| path.strip_prefix(root).ok());
                let below = below.filter(|path| !path.as_os_str().is_empty());
                Ok(WireAsset {
                    id: asset.key,
                    path: WirePath::new(below.unwrap_or(path))?,
                    file: asset.revision.and_then(|revision| revision.file),
                    size: asset.revision.map(|revision| revision.size),
                    modified_ns: asset.revision.map(|revision| revision.modified_ns),
                    pixels: asset.pixels,
                    flagged: asset.flagged,
                    content: self.contents.get(&asset.key).map(WireContent::new),
                    extra: extra(asset.key),
                })
            })),
            objects: Each(self.objects.iter().map(|object| {
                Ok(WireObject {
                    id: object.key,
                    asset: object.asset,
                    x: object.bounds.origin.x,
                    y: object.bounds.origin.y,
                    width: object.bounds.width,
                    height: object.bounds.height,
                    settled: object.settled,
                    rotation: object.turn.degrees(),
                    extra: extra(object.key),
                })
            })),
            links: self.links.clone(),
            extra: self.extra.clone(),
        };
        serde_json::to_writer(output, &file).map_err(io::Error::from)
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

/// The way from one absolute folder to another, if they share more than the
/// root of the filesystem. Links are not resolved, so whoever follows it has to
/// check that it leads to the right place.
fn relative(from: &Path, to: &Path) -> Option<PathBuf> {
    let plain = |path: &Path| {
        let mut parts = path.components();
        parts.next() == Some(Component::RootDir)
            && parts.all(|part| matches!(part, Component::Normal(_)))
    };
    if !plain(from) || !plain(to) {
        return None;
    }
    let shared = from.components().zip(to.components());
    let shared = shared.take_while(|(a, b)| a == b).count();
    if shared < 2 {
        return None;
    }
    let up = from.components().skip(shared).map(|_| Component::ParentDir);
    let path: PathBuf = up.chain(to.components().skip(shared)).collect();
    Some(match path.as_os_str().is_empty() {
        true => ".".into(),
        false => path,
    })
}

/// Resolves `.` and `..` in an absolute path by name only.
fn lexical(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            part => result.push(part),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stated(text: &str) -> Option<u64> {
        stated_version(text.as_bytes()).unwrap()
    }

    #[test]
    fn the_version_is_found_wherever_a_reader_finds_it() {
        let format = format!(r#""format":"{FORMAT}""#);
        let long = "x".repeat(8 << 10);
        for text in [
            format!(r#"{{{format},"version":7}}"#),
            format!(r#" {{ "assets": [], {format}, "links": [], "version" : 7 }}"#),
            format!(r#"{{"assets":["{long}"],{format},"version":7}}"#),
            format!(r#"{{"new":{{"format":"other","version":3}},{format},"version":7}}"#),
            format!(r#"{{"version":7,"note":"\"format\"",{format}}}"#),
            format!(r#"{{"f\u006frmat":"{FORMAT}","version":7}}"#),
            // Damaged further on, which does not matter.
            format!(r#"{{{format},"version":7,"assets":[{{"id"#),
            format!(r#"{{{format},"version":7,{format}}}"#),
        ] {
            assert_eq!(stated(&text), Some(7), "{:.80}", text);
        }
    }

    #[test]
    fn a_nested_format_is_no_proof() {
        for text in [
            &format!(r#"{{"x":{{"format":"{FORMAT}"}},"version":1}}"#),
            &format!(r#"{{"x":"\"format\":\"{FORMAT}\"","version":1}}"#),
            &format!(r#"[{{"format":"{FORMAT}","version":1}}]"#),
            &format!(r#"{{"format":["{FORMAT}"],"version":1}}"#),
            &format!(r#"{{"format":"{FORMAT}","version":"1"}}"#),
            &format!(r#"{{"format":"{FORMAT}","version":1.5}}"#),
            &format!(r#"{{"format":"{FORMAT}","version":-1}}"#),
            &format!(r#"{{"format":"{FORMAT}","format":"{FORMAT}","version":1}}"#),
            &format!(r#"{{"format":"{FORMAT}","assets":[{{"id"#),
            r#"{"version":1,"assets":[],"forma"#,
            &format!(r#"{{"format":"{FORMAT} 2","version":1}}"#),
            "{}",
            "",
            "null",
            "\u{feff}{}",
        ] {
            assert_eq!(stated(text), None, "{text}");
        }
        assert_eq!(
            stated_version(&b"\xff\xd8\xff\xe0 a photo"[..]).unwrap(),
            None
        );
    }

    #[test]
    fn a_disk_that_fails_is_not_taken_for_a_foreign_file() {
        struct Failing;
        impl io::Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("the disk is gone"))
            }
        }
        let start = format!(r#"{{"format":"{FORMAT}","#);
        let input = io::Read::chain(start.as_bytes(), Failing);
        assert!(stated_version(input).is_err());
    }

    /// Errs towards offering too much. A field that is not compared has to be listed
    /// here as well as in [`Document::has_work_of`].
    #[test]
    fn work_is_the_same_only_if_every_field_of_it_is() {
        let extra = |value: u64| Extra::from_iter([("new".into(), value.into())]);
        let asset = |key, path: &str| Asset {
            key: Key(key),
            locator: Locator::new(path.into()),
            revision: Some(Revision {
                file: Some(1),
                size: 2,
                modified_ns: 3,
            }),
            pixels: None,
            flagged: false,
        };
        let object = |key, asset| Object {
            key: Key(key),
            asset: Key(asset),
            bounds: Rect::new(0., 0., 1., 1.),
            settled: true,
            turn: Turn::None,
        };
        let mut whole = Document::new();
        whole.next_key = 10;
        whole.root = Some(Root {
            path: "/p".into(),
            scan: false,
        });
        whole.assets = vec![asset(1, "/p/a"), asset(2, "/p/b")];
        whole.objects = vec![object(3, 1), object(4, 2)];
        whole.links = vec![Link {
            id: Key(5),
            kind: "k".into(),
            members: vec![Member {
                asset: Key(1),
                role: "r".into(),
                extra: extra(1),
            }],
            extra: extra(1),
        }];
        whole.extra = extra(1);
        whole.root_extra = extra(1);
        whole.view_extra = extra(1);
        whole.record_extra = HashMap::from([(Key(1), extra(1))]);
        assert!(whole.has_work_of(&whole.clone()));

        type Change = fn(&mut Document);
        let work: &[Change] = &[
            |d| d.id = DocumentId(1),
            |d| d.root = None,
            |d| d.root.as_mut().unwrap().path = "/q".into(),
            |d| d.root.as_mut().unwrap().scan = true,
            |d| d.assets.truncate(1),
            |d| d.assets.swap(0, 1),
            |d| d.assets[1].key = Key(7),
            |d| d.assets[1].locator = Locator::new("/p/c".into()),
            |d| d.assets[1].revision = None,
            |d| d.assets[1].revision.as_mut().unwrap().file = None,
            |d| d.assets[1].revision.as_mut().unwrap().size = 9,
            |d| d.assets[1].revision.as_mut().unwrap().modified_ns = 9,
            |d| d.assets[1].flagged = true,
            |d| d.objects.truncate(1),
            |d| d.objects.swap(0, 1),
            |d| d.objects[1].key = Key(7),
            |d| d.objects[1].asset = Key(1),
            |d| d.objects[1].bounds.origin.x = 0.5,
            |d| d.objects[1].settled = false,
            |d| d.objects[1].turn = Turn::from_degrees(90).unwrap(),
            |d| d.links.clear(),
            |d| d.links[0].id = Key(7),
            |d| d.links[0].kind = "l".into(),
            |d| d.links[0].members[0].asset = Key(2),
            |d| d.links[0].members[0].role = "s".into(),
            |d| d.links[0].members[0].extra.clear(),
            |d| d.links[0].extra.clear(),
            |d| d.extra.clear(),
            |d| d.root_extra.clear(),
            |d| d.view_extra.clear(),
            |d| d.record_extra.clear(),
        ];
        // These come back by themselves, and do not count as unsaved work either.
        let rest: &[Change] = &[
            |d| {
                d.view = Some(View {
                    center: Point { x: 1., y: 1. },
                    zoom: 2.,
                });
            },
            |d| d.volumes.push("/disk".into()),
            |d| d.next_key += 1,
            |d| d.next_slot += 1,
            |d| d.assets[1].pixels = Some((1, 2)),
            |d| {
                let content = Content {
                    size: 2,
                    modified_ns: 3,
                    sum: 4,
                };
                d.contents.insert(Key(2), content);
            },
        ];
        for (changes, same) in [(work, false), (rest, true)] {
            for (index, change) in changes.iter().enumerate() {
                let mut other = whole.clone();
                change(&mut other);
                assert_eq!(whole.has_work_of(&other), same, "{same} {index}");
                assert_eq!(other.has_work_of(&whole), same, "{same} {index}");
            }
        }
    }
}

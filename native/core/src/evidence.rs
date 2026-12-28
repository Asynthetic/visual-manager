//! What tells the files that a workspace knows from others with the same names.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use crate::{discovery, identity::Revision};

/// Files copied through FAT or an archive have times in steps of two seconds.
const SAME_TIME_NS: u64 = 2_000_000_000;
/// Paths that are tried to find out where the media is now.
pub(crate) const SAMPLE: usize = 32;

/// How well the files in a folder fit those that a workspace knows. Names prove
/// nothing, because cameras use them again: another folder may well hold other
/// photos called `DSCF0001.JPG`. Nor does the size of uncompressed files, which is
/// the same for all of them.
#[derive(Default)]
pub(crate) struct Evidence {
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
    pub fn gather(root: &Path, sample: &[(&Path, Option<Revision>)]) -> Self {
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
    pub fn is_proof(&self) -> bool {
        let most = |count: usize| 2 * count > self.known;
        most(self.exact) || self.sizes.len() > 1 && most(self.sizes.len())
    }

    pub fn rank(&self) -> (usize, usize) {
        (self.exact, self.fits)
    }
}

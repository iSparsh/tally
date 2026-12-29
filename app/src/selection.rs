use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tally_core::listing::Entries;

const WORD: usize = u64::BITS as usize;

#[derive(Clone, Debug, Default)]
pub struct Selection {
    base: Arc<Entries>,
    marks: Vec<u64>,
    marked: usize,
    loose: BTreeSet<PathBuf>,
    revision: u64,
}

fn bit(index: usize) -> (usize, u64) {
    (index / WORD, 1 << (index % WORD))
}

impl Selection {
    pub fn on(base: &Arc<Entries>) -> Self {
        Self {
            base: base.clone(),
            ..Self::default()
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn touch(&mut self) {
        self.revision = crate::services::next_id();
    }

    pub fn len(&self) -> usize {
        self.marked + self.loose.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn has(&self, index: usize) -> bool {
        let (word, bit) = bit(index);
        self.marks.get(word).is_some_and(|marks| marks & bit != 0)
    }

    pub fn contains(&self, path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        let marked = (self.marked > 0)
            .then(|| self.base.position(path))
            .flatten();
        match marked {
            Some(index) => self.has(index),
            None => self.loose.contains(path),
        }
    }

    pub fn mark(&mut self, index: usize) {
        if self.set(index) {
            self.touch();
        }
    }

    fn set(&mut self, index: usize) -> bool {
        if index >= self.base.len() || self.has(index) {
            return false;
        }
        let (word, bit) = bit(index);
        if self.marks.is_empty() {
            self.marks = vec![0; self.base.len().div_ceil(WORD)];
        }
        self.marks[word] |= bit;
        self.marked += 1;
        true
    }

    pub fn unmark(&mut self, index: usize) {
        if self.has(index) {
            let (word, bit) = bit(index);
            self.marks[word] &= !bit;
            self.marked -= 1;
            if self.marked == 0 {
                self.marks.clear();
            }
            self.touch();
        }
    }

    pub fn insert(&mut self, path: PathBuf) {
        match self.base.position(&path) {
            Some(index) => self.mark(index),
            None => {
                self.loose.insert(path);
                self.touch();
            }
        }
    }

    pub fn remove(&mut self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        match self.base.position(path) {
            Some(index) => self.unmark(index),
            None => {
                self.loose.remove(path);
                self.touch();
            }
        }
    }

    pub fn clear(&mut self) {
        self.marks.clear();
        self.marked = 0;
        self.loose.clear();
        self.touch();
    }

    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.marks.iter().enumerate().flat_map(|(word, &marks)| {
            std::iter::successors(Some(marks), |rest| Some(rest & rest.wrapping_sub(1)))
                .take_while(|rest| *rest != 0)
                .map(move |rest| word * WORD + rest.trailing_zeros() as usize)
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.indices()
            .map(|index| self.base[index].path())
            .chain(self.loose.iter().cloned())
    }

    pub fn based_on(&self, entries: &Arc<Entries>) -> bool {
        Arc::ptr_eq(&self.base, entries)
    }

    pub fn rebase(&mut self, entries: &Arc<Entries>) {
        if self.based_on(entries) {
            return;
        }
        let mut next = Self::on(entries);
        for path in self.iter() {
            match next.base.position(&path) {
                Some(index) => {
                    next.set(index);
                }
                None => {
                    next.loose.insert(path);
                }
            }
        }
        next.touch();
        *self = next;
    }

    pub fn drop_missing(&mut self) {
        if !self.loose.is_empty() {
            self.loose.clear();
            self.touch();
        }
    }
}

impl PartialEq for Selection {
    fn eq(&self, other: &Self) -> bool {
        if self.revision == other.revision {
            return true;
        }
        if self.len() != other.len() {
            return false;
        }
        if Arc::ptr_eq(&self.base, &other.base) {
            return self.marked == other.marked
                && (self.marked == 0 || self.marks == other.marks)
                && self.loose == other.loose;
        }
        self.iter().all(|path| other.contains(path))
    }
}

impl PartialEq<BTreeSet<PathBuf>> for Selection {
    fn eq(&self, other: &BTreeSet<PathBuf>) -> bool {
        self.len() == other.len() && other.iter().all(|path| self.contains(path))
    }
}

impl FromIterator<PathBuf> for Selection {
    fn from_iter<T: IntoIterator<Item = PathBuf>>(paths: T) -> Self {
        let mut selection = Self {
            loose: paths.into_iter().collect(),
            ..Self::default()
        };
        selection.touch();
        selection
    }
}

impl From<BTreeSet<PathBuf>> for Selection {
    fn from(paths: BTreeSet<PathBuf>) -> Self {
        paths.into_iter().collect()
    }
}

impl<'a> IntoIterator for &'a Selection {
    type Item = PathBuf;
    type IntoIter = Box<dyn Iterator<Item = PathBuf> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

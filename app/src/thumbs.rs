use std::collections::{HashMap, VecDeque};
use std::ops::Deref;
use std::path::{Path, PathBuf};

use rune::Image;

const IMAGES_KEPT: usize = 1024;

#[derive(Default)]
pub struct Thumbs {
    images: HashMap<PathBuf, Option<Image>>,
    oldest: VecDeque<PathBuf>,
}

impl Thumbs {
    pub fn insert(&mut self, path: PathBuf, image: Option<Image>) {
        let holds = image.is_some();
        let held = self
            .images
            .insert(path.clone(), image)
            .is_some_and(|old| old.is_some());
        if holds && !held {
            self.oldest.push_back(path);
        } else if !holds && held {
            self.oldest.retain(|other| other != &path);
        }
        while self.oldest.len() > IMAGES_KEPT {
            if let Some(path) = self.oldest.pop_front() {
                self.images.remove(&path);
            }
        }
    }

    pub fn retain(&mut self, keep: impl Fn(&Path, bool) -> bool) {
        self.images
            .retain(|path, image| keep(path, image.is_some()));
        self.oldest
            .retain(|path| matches!(self.images.get(path), Some(Some(_))));
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.oldest.clear();
    }
}

impl Deref for Thumbs {
    type Target = HashMap<PathBuf, Option<Image>>;

    fn deref(&self) -> &Self::Target {
        &self.images
    }
}

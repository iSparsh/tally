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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn replacing_a_failed_image_does_not_evict_newer_images_early() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = |value: u8| cache.rgba(1, 1, vec![value, value, value, 255]);
        let mut thumbs = Thumbs::default();
        let path = PathBuf::from("/tmp/tally-thumbs-first");
        thumbs.insert(path.clone(), Some(image(1)));
        thumbs.insert(path.clone(), None);
        thumbs.insert(path.clone(), Some(image(2)));
        for at in 0..IMAGES_KEPT - 1 {
            thumbs.insert(
                PathBuf::from(format!("/tmp/tally-thumbs-{at}")),
                Some(image(3)),
            );
        }
        assert_eq!(thumbs.oldest.len(), IMAGES_KEPT);
        assert!(thumbs.get(&path).is_some_and(Option::is_some));
        assert_eq!(thumbs.len(), IMAGES_KEPT);
    }
}

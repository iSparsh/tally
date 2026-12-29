use std::collections::{HashMap, VecDeque};
use std::ops::Deref;
use std::path::{Path, PathBuf};

use rune::Image;

const IMAGES_KEPT: usize = 1024;
const FAILURES_KEPT: usize = 8192;

#[derive(Default)]
pub struct Thumbs {
    images: HashMap<PathBuf, Option<Image>>,
    errors: HashMap<PathBuf, String>,
    oldest: VecDeque<PathBuf>,
    failed: VecDeque<PathBuf>,
}

impl Thumbs {
    pub fn insert(&mut self, path: PathBuf, image: Option<Image>) {
        self.errors.remove(&path);
        let holds = image.is_some();
        let (queue, other, kept) = if holds {
            (&mut self.oldest, &mut self.failed, IMAGES_KEPT)
        } else {
            (&mut self.failed, &mut self.oldest, FAILURES_KEPT)
        };
        match self.images.get_mut(&path) {
            Some(held) => {
                let moved = held.is_some() != holds;
                *held = image;
                if moved {
                    other.retain(|other| other != &path);
                    queue.push_back(path);
                }
            }
            None => {
                queue.push_back(path.clone());
                self.images.insert(path, image);
            }
        }
        while queue.len() > kept {
            if let Some(path) = queue.pop_front() {
                self.images.remove(&path);
                self.errors.remove(&path);
            }
        }
    }

    pub fn insert_error(&mut self, path: PathBuf, error: String) {
        self.insert(path.clone(), None);
        self.errors.insert(path, error);
    }

    pub fn error(&self, path: &Path) -> Option<&str> {
        self.errors.get(path).map(String::as_str)
    }

    pub fn retain(&mut self, keep: impl Fn(&Path, bool) -> bool) {
        self.images
            .retain(|path, image| keep(path, image.is_some()));
        self.oldest
            .retain(|path| matches!(self.images.get(path), Some(Some(_))));
        self.failed
            .retain(|path| matches!(self.images.get(path), Some(None)));
        let images = &self.images;
        self.errors
            .retain(|path, _| images.get(path).is_some_and(Option::is_none));
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.errors.clear();
        self.oldest.clear();
        self.failed.clear();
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

    #[test]
    fn a_failed_preview_keeps_its_reason_until_the_next_result() {
        let mut thumbs = Thumbs::default();
        let path = PathBuf::from("/tmp/tally-thumbs-error");
        thumbs.insert_error(path.clone(), "the picture is damaged".into());
        assert_eq!(thumbs.error(&path), Some("the picture is damaged"));
        thumbs.insert(path.clone(), None);
        assert_eq!(thumbs.error(&path), None);
        thumbs.insert_error(path.clone(), "still damaged".into());
        thumbs.retain(|_, _| false);
        assert_eq!(thumbs.error(&path), None);
        assert!(thumbs.is_empty());
    }
}

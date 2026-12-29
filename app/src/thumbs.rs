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
    oldest: VecDeque<(u64, PathBuf)>,
    failed: VecDeque<(u64, PathBuf)>,
    stamps: HashMap<PathBuf, u64>,
    generation: u64,
    live_images: usize,
    live_failed: usize,
}

impl Thumbs {
    fn cleanup_front(&mut self, holds: bool) {
        if holds {
            while let Some((seq, path)) = self.oldest.front() {
                if self.stamps.get(path) == Some(seq) {
                    break;
                }
                self.oldest.pop_front();
            }
        } else {
            while let Some((seq, path)) = self.failed.front() {
                if self.stamps.get(path) == Some(seq) {
                    break;
                }
                self.failed.pop_front();
            }
        }
    }

    fn compact(&mut self, holds: bool) {
        let stamps = &self.stamps;
        if holds {
            self.oldest
                .retain(|(seq, path)| stamps.get(path) == Some(seq));
        } else {
            self.failed
                .retain(|(seq, path)| stamps.get(path) == Some(seq));
        }
    }

    fn evict(&mut self, holds: bool) {
        let kept = if holds { IMAGES_KEPT } else { FAILURES_KEPT };
        loop {
            let live = if holds {
                self.live_images
            } else {
                self.live_failed
            };
            if live <= kept {
                break;
            }
            let next = if holds {
                self.oldest.pop_front()
            } else {
                self.failed.pop_front()
            };
            let Some((seq, path)) = next else {
                break;
            };
            if self.stamps.get(&path).copied() != Some(seq) {
                continue;
            }
            self.stamps.remove(&path);
            self.images.remove(&path);
            self.errors.remove(&path);
            if holds {
                self.live_images = self.live_images.saturating_sub(1);
            } else {
                self.live_failed = self.live_failed.saturating_sub(1);
            }
        }
        let raw = if holds {
            self.oldest.len()
        } else {
            self.failed.len()
        };
        if raw > kept.saturating_mul(2) {
            self.compact(holds);
        }
    }

    pub fn insert(&mut self, path: PathBuf, image: Option<Image>) {
        self.errors.remove(&path);
        let holds = image.is_some();
        let moved = match self.images.get_mut(&path) {
            Some(held) => {
                let moved = held.is_some() != holds;
                *held = image;
                if !moved {
                    return;
                }
                true
            }
            None => {
                self.images.insert(path.clone(), image);
                false
            }
        };
        self.generation = self.generation.wrapping_add(1);
        let seq = self.generation;
        self.stamps.insert(path.clone(), seq);
        if holds {
            if moved {
                self.live_failed = self.live_failed.saturating_sub(1);
            }
            self.live_images += 1;
            self.oldest.push_back((seq, path));
        } else {
            if moved {
                self.live_images = self.live_images.saturating_sub(1);
            }
            self.live_failed += 1;
            self.failed.push_back((seq, path));
        }
        self.cleanup_front(holds);
        self.cleanup_front(!holds);
        self.evict(holds);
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
        let images = &self.images;
        self.stamps.retain(|path, _| images.contains_key(path));
        let stamps = &self.stamps;
        self.oldest
            .retain(|(seq, path)| stamps.get(path) == Some(seq));
        self.failed
            .retain(|(seq, path)| stamps.get(path) == Some(seq));
        self.live_images = self.oldest.len();
        self.live_failed = self.failed.len();
        self.errors.retain(|path, _| {
            images.get(path).is_some_and(Option::is_none) && stamps.contains_key(path)
        });
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.errors.clear();
        self.oldest.clear();
        self.failed.clear();
        self.stamps.clear();
        self.live_images = 0;
        self.live_failed = 0;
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

    #[test]
    fn repeated_failed_and_ready_transitions_keep_eviction_exact() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = |value: u8| cache.rgba(1, 1, vec![value, value, value, 255]);
        let mut thumbs = Thumbs::default();
        let hot = PathBuf::from("/tmp/tally-thumbs-hot");
        for round in 0..16 {
            if round % 2 == 0 {
                thumbs.insert(hot.clone(), Some(image(round)));
            } else {
                thumbs.insert(hot.clone(), None);
            }
        }
        thumbs.insert(hot.clone(), Some(image(99)));
        assert_eq!(thumbs.oldest.len(), 1);
        assert_eq!(thumbs.failed.len(), 0);
        for at in 0..IMAGES_KEPT {
            thumbs.insert(
                PathBuf::from(format!("/tmp/tally-thumbs-live-{at}")),
                Some(image(3)),
            );
        }
        assert!(thumbs.get(&hot).is_none());
        assert_eq!(thumbs.oldest.len(), IMAGES_KEPT);
        assert_eq!(thumbs.len(), IMAGES_KEPT);
        for at in 0..FAILURES_KEPT + 32 {
            thumbs.insert_error(
                PathBuf::from(format!("/tmp/tally-thumbs-failed-{at}")),
                format!("error {at}"),
            );
        }
        assert_eq!(thumbs.failed.len(), FAILURES_KEPT);
        assert_eq!(
            thumbs
                .images
                .values()
                .filter(|image| image.is_none())
                .count(),
            FAILURES_KEPT
        );
        assert_eq!(thumbs.error(Path::new("/tmp/tally-thumbs-failed-0")), None);
        assert_eq!(
            thumbs.error(Path::new("/tmp/tally-thumbs-failed-32")),
            Some("error 32")
        );
    }
}

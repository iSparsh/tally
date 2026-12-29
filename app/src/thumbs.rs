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

    fn trim(&mut self, holds: bool) {
        let kept = if holds { IMAGES_KEPT } else { FAILURES_KEPT };
        let raw = if holds {
            self.oldest.len()
        } else {
            self.failed.len()
        };
        if raw > kept.saturating_mul(2) {
            self.compact(holds);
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
        self.trim(holds);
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
        self.trim(!holds);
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

    #[derive(Default)]
    struct Model {
        images: HashMap<PathBuf, Option<usize>>,
        errors: HashMap<PathBuf, String>,
        oldest: std::collections::VecDeque<PathBuf>,
        failed: std::collections::VecDeque<PathBuf>,
    }

    impl Model {
        fn insert(&mut self, path: PathBuf, image: Option<usize>) {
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

        fn insert_error(&mut self, path: PathBuf, error: String) {
            self.insert(path.clone(), None);
            self.errors.insert(path, error);
        }

        fn retain(&mut self, keep: impl Fn(&Path, bool) -> bool) {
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

        fn clear(&mut self) {
            self.images.clear();
            self.errors.clear();
            self.oldest.clear();
            self.failed.clear();
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut value = self.0;
            value ^= value << 13;
            value ^= value >> 7;
            value ^= value << 17;
            self.0 = value;
            value
        }

        fn below(&mut self, limit: usize) -> usize {
            (self.next() % limit as u64) as usize
        }
    }

    fn keep_residue(path: &Path, residue: usize) -> bool {
        let byte = path
            .as_os_str()
            .as_encoded_bytes()
            .last()
            .copied()
            .unwrap_or(0);
        usize::from(byte) % 7 != residue
    }

    fn check_bounds(thumbs: &Thumbs, model: &Model) {
        let live_images = model
            .images
            .values()
            .filter(|image| image.is_some())
            .count();
        let live_failed = model.images.len() - live_images;
        assert_eq!(thumbs.live_images, live_images);
        assert_eq!(thumbs.live_failed, live_failed);
        assert!(live_images <= IMAGES_KEPT);
        assert!(live_failed <= FAILURES_KEPT);
        assert_eq!(thumbs.stamps.len(), model.images.len());
        assert!(thumbs.oldest.len() <= IMAGES_KEPT * 2);
        assert!(thumbs.failed.len() <= FAILURES_KEPT * 2);
    }

    fn check_exact(thumbs: &Thumbs, model: &Model, image_ids: &[rune::ImageId]) {
        check_bounds(thumbs, model);
        assert_eq!(thumbs.images.len(), model.images.len());
        assert_eq!(thumbs.errors.len(), model.errors.len());
        for (path, expected) in &model.images {
            let held = thumbs
                .images
                .get(path)
                .unwrap_or_else(|| panic!("missing {}", path.display()));
            match expected {
                Some(index) => {
                    assert_eq!(held.as_ref().map(rune::Image::id), Some(image_ids[*index]))
                }
                None => assert!(held.is_none()),
            }
        }
        for (path, error) in &model.errors {
            assert_eq!(thumbs.error(path), Some(error.as_str()));
        }
        let oldest_live: Vec<&PathBuf> = thumbs
            .oldest
            .iter()
            .filter(|(seq, path)| thumbs.stamps.get(path) == Some(seq))
            .map(|(_, path)| path)
            .collect();
        assert_eq!(oldest_live, model.oldest.iter().collect::<Vec<_>>());
        let failed_live: Vec<&PathBuf> = thumbs
            .failed
            .iter()
            .filter(|(seq, path)| thumbs.stamps.get(path) == Some(seq))
            .map(|(_, path)| path)
            .collect();
        assert_eq!(failed_live, model.failed.iter().collect::<Vec<_>>());
    }

    #[test]
    fn pathological_flip_flopping_keeps_queues_bounded() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = cache.rgba(1, 1, vec![7, 8, 9, 255]);
        let mut thumbs = Thumbs::default();
        let hot: Vec<PathBuf> = (0..8)
            .map(|index| PathBuf::from(format!("/tmp/tally-thumbs-hot-{index}")))
            .collect();
        for round in 0..40_000 {
            let path = hot[(round / 2) % hot.len()].clone();
            if round % 2 == 0 {
                thumbs.insert(path, None);
            } else {
                thumbs.insert(path, Some(image.clone()));
            }
        }
        assert!(thumbs.oldest.len() <= IMAGES_KEPT * 2);
        assert!(thumbs.failed.len() <= FAILURES_KEPT * 2);
        assert_eq!(thumbs.live_images, 8);
        assert_eq!(thumbs.live_failed, 0);
        assert_eq!(thumbs.images.len(), 8);
        assert_eq!(thumbs.stamps.len(), 8);
    }

    #[test]
    fn randomized_operations_match_reference_and_respect_caps() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let images: Vec<rune::Image> = (0..12)
            .map(|index| cache.rgba(1, 1, vec![index * 17, index * 9, index * 5, 255]))
            .collect();
        let image_ids: Vec<rune::ImageId> = images.iter().map(rune::Image::id).collect();
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut thumbs = Thumbs::default();
        let mut model = Model::default();
        for round in 0..3_000 {
            let path = PathBuf::from(format!("/tmp/tally-thumbs-hot-{}", rng.below(96)));
            match rng.below(14) {
                0..=4 => {
                    let index = rng.below(images.len());
                    thumbs.insert(path.clone(), Some(images[index].clone()));
                    model.insert(path, Some(index));
                }
                5..=8 => {
                    thumbs.insert(path.clone(), None);
                    model.insert(path, None);
                }
                9..=10 => {
                    let error = format!("error-{round}");
                    thumbs.insert_error(path.clone(), error.clone());
                    model.insert_error(path, error);
                }
                11..=12 => {
                    let residue = rng.below(7);
                    thumbs.retain(|entry, _| keep_residue(entry, residue));
                    model.retain(|entry, _| keep_residue(entry, residue));
                }
                _ => {
                    thumbs.clear();
                    model.clear();
                }
            }
            check_bounds(&thumbs, &model);
            check_exact(&thumbs, &model, &image_ids);
        }
        let mut thumbs = Thumbs::default();
        let mut model = Model::default();
        for index in 0..8_100 {
            let path = PathBuf::from(format!("/tmp/tally-thumbs-big-{index}"));
            let error = format!("big-error-{index}");
            thumbs.insert_error(path.clone(), error.clone());
            model.insert_error(path, error);
        }
        for index in 0..900 {
            let path = PathBuf::from(format!("/tmp/tally-thumbs-big-img-{index}"));
            let image = index % images.len();
            thumbs.insert(path.clone(), Some(images[image].clone()));
            model.insert(path, Some(image));
        }
        check_exact(&thumbs, &model, &image_ids);
        for round in 0..2_000 {
            let index = rng.below(10_000);
            let path = PathBuf::from(format!("/tmp/tally-thumbs-big-{index}"));
            match rng.below(14) {
                0..=4 => {
                    let image = rng.below(images.len());
                    thumbs.insert(path.clone(), Some(images[image].clone()));
                    model.insert(path, Some(image));
                }
                5..=8 => {
                    let error = format!("error-{round}");
                    thumbs.insert_error(path.clone(), error.clone());
                    model.insert_error(path, error);
                }
                9..=10 => {
                    thumbs.insert(path.clone(), None);
                    model.insert(path, None);
                }
                11..=12 => {
                    let residue = rng.below(7);
                    thumbs.retain(|entry, _| keep_residue(entry, residue));
                    model.retain(|entry, _| keep_residue(entry, residue));
                }
                _ => {
                    let image = rng.below(images.len());
                    thumbs.insert(path.clone(), Some(images[image].clone()));
                    model.insert(path, Some(image));
                }
            }
            check_bounds(&thumbs, &model);
            if round % 25 == 0 || round == 1_999 {
                check_exact(&thumbs, &model, &image_ids);
            }
        }
    }
}

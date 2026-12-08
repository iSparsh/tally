use std::path::PathBuf;

use parking_lot::Mutex;

use crate::state::Ui;

static CLIP: Mutex<Option<(Vec<PathBuf>, bool)>> = Mutex::new(None);

pub fn set(_ui: &Ui, paths: Vec<PathBuf>, cut: bool) {
    *CLIP.lock() = Some((paths, cut));
}

pub fn take(_ui: &Ui) -> Option<(Vec<PathBuf>, bool)> {
    CLIP.lock().take()
}

pub fn has() -> bool {
    CLIP.lock().is_some()
}

pub fn summary() -> Option<(usize, bool)> {
    CLIP.lock().as_ref().map(|(paths, cut)| (paths.len(), *cut))
}

pub fn is_cut(path: &std::path::Path) -> bool {
    CLIP.lock()
        .as_ref()
        .is_some_and(|(paths, cut)| *cut && paths.iter().any(|p| p == path))
}

pub fn take_matching(paths: &[PathBuf]) -> Option<bool> {
    let mut guard = CLIP.lock();
    let Some((stored, cut)) = guard.as_ref() else {
        return Some(false);
    };
    if stored == paths {
        let cut = *cut;
        *guard = None;
        Some(cut)
    } else {
        Some(false)
    }
}

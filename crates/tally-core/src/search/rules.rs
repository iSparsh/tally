use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sha2::{Digest, Sha256};

use crate::config::SearchConfig;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchRules {
    pub respect_gitignore: bool,
    pub exclude: Vec<String>,
}

impl SearchRules {
    pub fn from_config(config: &SearchConfig) -> Self {
        let mut exclude = Vec::new();
        if config.use_default_excludes {
            for &name in crate::config::DEFAULT_EXCLUDED_FOLDERS {
                if !config
                    .allow_defaults
                    .iter()
                    .any(|allowed| allowed.trim() == name)
                {
                    exclude.push(name.to_owned());
                }
            }
        }
        for item in &config.exclude {
            let trimmed = item.trim();
            if !trimmed.is_empty() && !exclude.iter().any(|existing| existing == trimmed) {
                exclude.push(trimmed.to_owned());
            }
        }
        Self {
            respect_gitignore: config.respect_gitignore,
            exclude,
        }
    }

    pub fn fingerprint(&self) -> u64 {
        let mut hasher = Sha256::new();
        hasher.update([u8::from(self.respect_gitignore)]);
        let mut items: Vec<&str> = self
            .exclude
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        items.sort_unstable();
        items.dedup();
        for item in items {
            hasher.update(item.as_bytes());
            hasher.update([0]);
        }
        let digest = hasher.finalize();
        u64::from_le_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ])
    }
}

pub(crate) struct CompiledRules {
    pub(crate) respect_gitignore: bool,
    exclude_names: BTreeSet<Vec<u8>>,
    exclude_paths: Vec<PathBuf>,
}

impl CompiledRules {
    pub(crate) fn new(root: &Path, rules: &SearchRules) -> Self {
        let home = dirs::home_dir();
        let mut exclude_names = BTreeSet::new();
        let mut exclude_paths = Vec::new();
        for raw in &rules.exclude {
            let trimmed = raw.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("~/") {
                if let Some(ref home) = home {
                    exclude_paths.push(home.join(rest));
                }
            } else if trimmed == "~" {
                if let Some(ref home) = home {
                    exclude_paths.push(home.clone());
                }
            } else if trimmed.starts_with('/') {
                exclude_paths.push(PathBuf::from(trimmed));
            } else if trimmed.contains('/') {
                exclude_paths.push(root.join(trimmed));
            } else {
                exclude_names.insert(trimmed.as_bytes().to_vec());
            }
        }
        Self {
            respect_gitignore: rules.respect_gitignore,
            exclude_names,
            exclude_paths,
        }
    }

    pub(crate) fn has_excludes(&self) -> bool {
        !self.exclude_names.is_empty() || !self.exclude_paths.is_empty()
    }

    pub(crate) fn has_path_excludes(&self) -> bool {
        !self.exclude_paths.is_empty()
    }

    pub(crate) fn is_excluded_name(&self, name: &[u8]) -> bool {
        self.exclude_names.contains(name)
    }

    pub(crate) fn is_excluded_path(&self, path: &Path) -> bool {
        self.exclude_paths
            .iter()
            .any(|excluded| path == excluded || path.starts_with(excluded))
    }
}

struct IgnoreNode {
    parent: Option<Arc<IgnoreNode>>,
    matcher: Gitignore,
}

#[derive(Clone, Default)]
pub(crate) struct IgnoreChain {
    head: Option<Arc<IgnoreNode>>,
}

impl IgnoreChain {
    pub(crate) fn for_root(root: &Path, respect_gitignore: bool) -> Self {
        if !respect_gitignore {
            return Self::default();
        }
        let mut chain = Self::default();
        let (global, _) = Gitignore::global();
        if !global.is_empty() {
            chain.push(global);
        }
        let mut ancestors = Vec::new();
        let mut cur = root.parent();
        while let Some(dir) = cur {
            ancestors.push(dir);
            if dir.join(".git").exists() {
                break;
            }
            cur = dir.parent();
        }
        for dir in ancestors.into_iter().rev() {
            chain = chain.enter_dir(
                dir,
                dir.join(".gitignore").is_file(),
                dir.join(".git").exists(),
            );
        }
        chain
    }

    pub(crate) fn for_dir(root: &Path, rel: &Path, respect_gitignore: bool) -> Self {
        if !respect_gitignore {
            return Self::default();
        }
        let mut chain = Self::for_root(root, true);
        let mut cur = root.to_path_buf();
        chain = chain.enter_dir(
            &cur,
            cur.join(".gitignore").is_file(),
            cur.join(".git").exists(),
        );
        for comp in rel.components() {
            cur.push(comp);
            chain = chain.enter_dir(
                &cur,
                cur.join(".gitignore").is_file(),
                cur.join(".git").exists(),
            );
        }
        chain
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    pub(crate) fn enter_dir(&self, dir: &Path, has_gitignore: bool, has_git_dir: bool) -> Self {
        if !has_gitignore && !has_git_dir {
            return self.clone();
        }
        let mut builder = GitignoreBuilder::new(dir);
        let mut added = false;
        if has_git_dir {
            let exclude = dir.join(".git/info/exclude");
            if exclude.is_file() {
                let _ = builder.add(&exclude);
                added = true;
            }
        }
        if has_gitignore {
            let file = dir.join(".gitignore");
            if file.is_file() {
                let _ = builder.add(&file);
                added = true;
            }
        }
        if !added {
            return self.clone();
        }
        let Ok(matcher) = builder.build() else {
            return self.clone();
        };
        if matcher.is_empty() {
            return self.clone();
        }
        let mut next = self.clone();
        next.push(matcher);
        next
    }

    pub(crate) fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let mut current = self.head.as_deref();
        while let Some(node) = current {
            match node.matcher.matched(path, is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => current = node.parent.as_deref(),
            }
        }
        false
    }

    fn push(&mut self, matcher: Gitignore) {
        let parent = self.head.take();
        self.head = Some(Arc::new(IgnoreNode { parent, matcher }));
    }
}

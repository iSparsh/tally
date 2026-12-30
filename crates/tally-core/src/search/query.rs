#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum KindFilter {
    #[default]
    Any,
    FileOnly,
    DirOnly,
}

use super::index::{Index, Scratch};
use super::names::EMPTY;

const EXCLUDED: u8 = 1;
const ASCII_FOLDER: u8 = 2;

#[derive(Clone, Copy)]
struct SlashedTerm<'a> {
    full: &'a str,
    head: &'a str,
    tail: &'a str,
}

pub(crate) struct PathFilter<'a> {
    plain: Vec<&'a str>,
    slashed: Vec<SlashedTerm<'a>>,
    slots: Vec<u8>,
    crosses: Vec<u64>,
    scratch: Scratch,
}

impl<'a> PathFilter<'a> {
    pub(crate) fn new(filters: &'a QueryFilters, index: &Index) -> Self {
        let mut plain = Vec::new();
        let mut slashed = Vec::new();
        for term in &filters.excluded_terms {
            if let Some(at) = term.rfind('/') {
                slashed.push(SlashedTerm {
                    full: term.as_str(),
                    head: &term[..=at],
                    tail: &term[at + 1..],
                });
            } else {
                plain.push(term.as_str());
            }
        }
        let slots = vec![0u8; index.folder_slots()];
        let crosses = if slashed.is_empty() || slashed.len() > u64::BITS as usize {
            Vec::new()
        } else {
            vec![0u64; slots.len()]
        };
        Self {
            plain,
            slashed,
            slots,
            crosses,
            scratch: Scratch::default(),
        }
    }

    pub(crate) fn excludes(&mut self, index: &Index, row: usize, leaf: &[u8]) -> bool {
        let parent = index.rows[row].parent();
        let slot = if parent == EMPTY {
            index.blocks.len()
        } else {
            parent as usize
        };
        let mut state = self.slots[slot];
        if state == 0 {
            state = self.folder_state(index, parent, slot);
        }
        if state & EXCLUDED != 0 {
            return true;
        }
        let folder_ascii = state & ASCII_FOLDER != 0;
        if !self.plain.is_empty() {
            if folder_ascii && leaf.is_ascii() {
                if self
                    .plain
                    .iter()
                    .any(|term| contains_ignoring_ascii_case(leaf, term.as_bytes()))
                {
                    return true;
                }
            } else {
                let lower = String::from_utf8_lossy(leaf).to_lowercase();
                if self.plain.iter().any(|term| lower.contains(*term)) {
                    return true;
                }
            }
        }
        if self.slashed.is_empty() {
            return false;
        }
        if !self.crosses.is_empty() && !leaf.contains(&b'/') {
            let mask = self.crosses[slot];
            if mask == 0 {
                return false;
            }
            if folder_ascii && leaf.is_ascii() {
                let mut bits = mask;
                while bits != 0 {
                    let i = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let term = self.slashed[i];
                    if starts_with_ignoring_ascii_case(leaf, term.tail.as_bytes()) {
                        return true;
                    }
                }
            } else {
                let lower = String::from_utf8_lossy(leaf).to_lowercase();
                let mut bits = mask;
                while bits != 0 {
                    let i = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let term = self.slashed[i];
                    if lower.starts_with(term.tail) {
                        return true;
                    }
                }
            }
            return false;
        }
        let rel = index.raw_into(row, &mut self.scratch);
        if rel.is_ascii() {
            self.slashed
                .iter()
                .any(|term| contains_ignoring_ascii_case(rel, term.full.as_bytes()))
        } else {
            let lower = String::from_utf8_lossy(rel).to_lowercase();
            self.slashed.iter().any(|term| lower.contains(term.full))
        }
    }

    fn folder_state(&mut self, index: &Index, parent: u32, slot: usize) -> u8 {
        let (ascii, excluded, cross) = {
            let prefix = index.directory_path_into(parent, &mut self.scratch);
            let ascii = prefix.is_ascii();
            let mut excluded = false;
            if ascii {
                for term in &self.plain {
                    if contains_ignoring_ascii_case(prefix, term.as_bytes()) {
                        excluded = true;
                        break;
                    }
                }
                if !excluded {
                    for term in &self.slashed {
                        if contains_ignoring_ascii_case(prefix, term.full.as_bytes()) {
                            excluded = true;
                            break;
                        }
                    }
                }
            } else {
                let lower = String::from_utf8_lossy(prefix).to_lowercase();
                for term in &self.plain {
                    if lower.contains(*term) {
                        excluded = true;
                        break;
                    }
                }
                if !excluded {
                    for term in &self.slashed {
                        if lower.contains(term.full) {
                            excluded = true;
                            break;
                        }
                    }
                }
            }
            let mut cross = 0u64;
            if !excluded && !self.crosses.is_empty() {
                if ascii {
                    for (i, term) in self.slashed.iter().enumerate() {
                        if term.tail.is_empty() {
                            continue;
                        }
                        if ends_with_ignoring_ascii_case(prefix, term.head.as_bytes()) {
                            cross |= 1u64 << i;
                        }
                    }
                } else {
                    let lower = String::from_utf8_lossy(prefix).to_lowercase();
                    for (i, term) in self.slashed.iter().enumerate() {
                        if term.tail.is_empty() || !lower.ends_with(term.head) {
                            continue;
                        }
                        cross |= 1u64 << i;
                    }
                }
            }
            (ascii, excluded, cross)
        };
        let state = u8::from(excluded) | if ascii { ASCII_FOLDER } else { 0 };
        self.slots[slot] = state;
        if !self.crosses.is_empty() {
            self.crosses[slot] = cross;
        }
        state
    }
}

fn starts_with_ignoring_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn ends_with_ignoring_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack[haystack.len() - needle.len()..].eq_ignore_ascii_case(needle)
}

#[derive(Clone, Default)]
pub(crate) struct QueryFilters {
    pub(crate) kind: KindFilter,
    pub(crate) extensions: Vec<String>,
    pub(crate) excluded_extensions: Vec<String>,
    pub(crate) excluded_terms: Vec<String>,
}

impl QueryFilters {
    pub(crate) fn is_empty(&self) -> bool {
        self.kind == KindFilter::Any
            && self.extensions.is_empty()
            && self.excluded_extensions.is_empty()
            && self.excluded_terms.is_empty()
    }

    pub(crate) fn needs_path(&self) -> bool {
        !self.excluded_terms.is_empty()
    }

    pub(crate) fn matches_leaf(&self, leaf: &[u8], is_dir: bool) -> bool {
        match self.kind {
            KindFilter::Any => {}
            KindFilter::FileOnly if is_dir => return false,
            KindFilter::DirOnly if !is_dir => return false,
            _ => {}
        }
        if !self.extensions.is_empty() {
            if is_dir {
                return false;
            }
            let Some(ext) = extension_of(leaf) else {
                return false;
            };
            if !self
                .extensions
                .iter()
                .any(|wanted| ext.eq_ignore_ascii_case(wanted.as_bytes()))
            {
                return false;
            }
        }
        if !self.excluded_extensions.is_empty()
            && !is_dir
            && let Some(ext) = extension_of(leaf)
            && self
                .excluded_extensions
                .iter()
                .any(|blocked| ext.eq_ignore_ascii_case(blocked.as_bytes()))
        {
            return false;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn matches_excluded_path(&self, rel_path: &[u8]) -> bool {
        if self.excluded_terms.is_empty() {
            return true;
        }
        if rel_path.is_ascii() {
            return !self
                .excluded_terms
                .iter()
                .any(|term| contains_ignoring_ascii_case(rel_path, term.as_bytes()));
        }
        let lower = String::from_utf8_lossy(rel_path).to_lowercase();
        !self
            .excluded_terms
            .iter()
            .any(|term| lower.contains(term.as_str()))
    }
}

fn contains_ignoring_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((first, rest)) = needle.split_first() else {
        return true;
    };
    haystack.iter().enumerate().any(|(at, byte)| {
        byte.eq_ignore_ascii_case(first)
            && haystack[at + 1..]
                .get(..rest.len())
                .is_some_and(|found| found.eq_ignore_ascii_case(rest))
    })
}

fn extension_of(leaf: &[u8]) -> Option<&[u8]> {
    let dot = leaf.iter().rposition(|&b| b == b'.')?;
    if dot == 0 || dot + 1 >= leaf.len() {
        return None;
    }
    Some(&leaf[dot + 1..])
}

fn push_exts(raw: &str, out: &mut Vec<String>) {
    for part in raw.split([',', ';']) {
        let cleaned = part.trim().trim_start_matches('.').to_ascii_lowercase();
        if !cleaned.is_empty()
            && cleaned
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            out.push(cleaned);
        }
    }
}

pub(crate) struct ParsedQuery {
    pub(crate) text: String,
    pub(crate) filters: QueryFilters,
}

pub(crate) fn parse_query(raw: &str) -> ParsedQuery {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || (!trimmed.contains(':')
            && !trimmed.contains('*')
            && !trimmed.contains('!')
            && !trimmed.starts_with('\\'))
    {
        return ParsedQuery {
            text: raw.to_string(),
            filters: QueryFilters::default(),
        };
    }
    let mut filters = QueryFilters::default();
    let mut kept = Vec::new();
    for word in trimmed.split_whitespace() {
        if let Some(escaped) = word.strip_prefix('\\') {
            if !escaped.is_empty() {
                kept.push(escaped);
            }
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if matches!(lower.as_str(), "file:" | "type:file" | "is:file") {
            filters.kind = KindFilter::FileOnly;
            continue;
        }
        if matches!(
            lower.as_str(),
            "dir:" | "folder:" | "type:dir" | "type:folder" | "is:dir" | "is:folder"
        ) {
            filters.kind = KindFilter::DirOnly;
            continue;
        }
        if let Some(rest) = lower.strip_prefix("ext:")
            && !rest.is_empty()
        {
            push_exts(rest, &mut filters.extensions);
            continue;
        }
        if let Some(rest) = lower.strip_prefix("*.")
            && !rest.is_empty()
            && !rest.contains('*')
        {
            push_exts(rest, &mut filters.extensions);
            continue;
        }
        if let Some(rest) = lower.strip_prefix("!ext:")
            && !rest.is_empty()
        {
            push_exts(rest, &mut filters.excluded_extensions);
            continue;
        }
        if let Some(rest) = lower.strip_prefix("!*.")
            && !rest.is_empty()
            && !rest.contains('*')
        {
            push_exts(rest, &mut filters.excluded_extensions);
            continue;
        }
        if let Some(rest) = lower.strip_prefix('!')
            && rest.chars().filter(|c| c.is_alphanumeric()).count() >= 2
        {
            filters.excluded_terms.push(rest.to_string());
            continue;
        }
        kept.push(word);
    }
    let text = if filters.is_empty() {
        raw.to_string()
    } else {
        kept.join(" ")
    };
    ParsedQuery { text, filters }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Vec<&'static [u8]> {
        vec![
            b"keep.md",
            b"TeSt.md",
            b"a/keep.md",
            b"a/my-test.md",
            b"a/TEST/keep.md",
            b"a/tes/t.md",
            b"b/keep.md",
            b"b/tes",
            b"\xc3\xa9t\xc3\xa9/keep.md",
            b"b/T\xc3\x89ST.md",
            b"src/core/x.rs",
            b"src/core.rs",
            b"src/core",
            b"x/src/core/y.txt",
            b"x/src/core",
            b"a/bfile",
            b"a/b/c",
            b"ab/c",
            b"a//b/c",
            b"caf\xe9/test.txt",
            b"caf\xe9/TeSt.txt",
            b"t\xc3\xa9st/file.md",
            b"t\xc3\xa9st\xc3\xa9/file.md",
            b"dir/\xff/leaf.md",
            b"dir/\xff/test.md",
        ]
    }

    #[test]
    fn path_filter_matches_excluded_path_semantics() {
        let mut index = Index::new();
        for path in paths() {
            assert!(index.push_path(path, !path.contains(&b'.')));
        }
        index.finish();
        let filters = [
            vec!["test"],
            vec!["TEST"],
            vec!["a/b"],
            vec!["src/core"],
            vec!["b/c"],
            vec!["/b"],
            vec!["tés"],
            vec!["TÉS"],
            vec!["tést"],
            vec!["café"],
            vec!["é"],
            vec!["dir/leaf"],
            vec!["te"],
            vec!["a/t", "tés"],
            vec!["src/core", "test"],
            vec!["!", "a"],
        ];
        let orders: [&dyn Fn(usize) -> usize; 3] = [&|i| i, &|i| index.len() - 1 - i, &|i| {
            (i * 7 + 3) % index.len()
        }];
        for order in orders {
            for terms in &filters {
                let filters = QueryFilters {
                    excluded_terms: terms.iter().map(|t| t.to_string()).collect(),
                    ..QueryFilters::default()
                };
                let mut filter = PathFilter::new(&filters, &index);
                for at in 0..index.len() {
                    let row = order(at);
                    let entry = index.rows[row];
                    let leaf = index.names.get(entry.name);
                    let expected = filters.matches_excluded_path(&index.raw(row));
                    let actual = !filter.excludes(&index, row, leaf);
                    assert_eq!(
                        actual,
                        expected,
                        "term={terms:?} path={:?}",
                        String::from_utf8_lossy(&index.raw(row))
                    );
                }
            }
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum KindFilter {
    #[default]
    Any,
    FileOnly,
    DirOnly,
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

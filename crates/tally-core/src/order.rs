use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::time::SystemTime;

use foldhash::quality::RandomState;
use rayon::prelude::*;

use crate::entry::{Entry, Sort, SortKey, chain_end, compare_names, split_extension};
use crate::listing::PARALLEL_FROM;

const END: u8 = 0;
const ESCAPE: u8 = 1;
const NUMBER: u8 = 1;
const TEXT: u8 = 2;
const NO_TIME: i128 = i128::MAX;
const NAMES_PER_ARENA: usize = 1024;

struct Key<'a> {
    class: u8,
    rank: i128,
    name: &'a [u8],
    index: u32,
}

struct Names {
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl Names {
    fn iter(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let name = &self.bytes[start..end];
            start = end;
            name
        })
    }
}

fn push_integer(out: &mut Vec<u8>, digits: &[u8]) {
    let zeroes = digits.iter().take_while(|c| **c == b'0').count();
    let digits = &digits[zeroes..];
    out.extend_from_slice(&(digits.len() as u32).to_be_bytes());
    out.extend_from_slice(digits);
}

fn push_number(out: &mut Vec<u8>, chain: &[u8], segments: usize) {
    let mut parts = chain.split(|c| *c == b'.');
    push_integer(out, parts.next().unwrap_or_default());
    out.extend_from_slice(&(segments as u32).to_be_bytes());
    if segments == 2 {
        let fraction = parts.next().unwrap_or_default();
        let kept = fraction
            .iter()
            .rposition(|c| *c != b'0')
            .map_or(0, |last| last + 1);
        out.extend_from_slice(&fraction[..kept]);
        out.push(END);
    } else {
        parts.for_each(|part| push_integer(out, part));
    }
}

fn push_text_byte(out: &mut Vec<u8>, byte: u8) {
    if byte <= ESCAPE {
        out.push(ESCAPE);
    }
    out.push(byte);
}

fn push_text(out: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let (end, segments) = chain_end(bytes, i);
            out.push(NUMBER);
            push_number(out, &bytes[i..end], segments);
            i = end;
            continue;
        }
        let end = bytes[i..]
            .iter()
            .position(u8::is_ascii_digit)
            .map_or(bytes.len(), |run| i + run);
        out.push(TEXT);
        if bytes[i..end]
            .iter()
            .all(|byte| byte.is_ascii() && *byte > ESCAPE)
        {
            out.extend(bytes[i..end].iter().map(u8::to_ascii_lowercase));
        } else {
            let mut utf8 = [0; 4];
            for c in text[i..end].chars().flat_map(char::to_lowercase) {
                for &byte in c.encode_utf8(&mut utf8).as_bytes() {
                    push_text_byte(out, byte);
                }
            }
        }
        out.push(END);
        i = end;
    }
    out.push(END);
}

fn push_natural_key(out: &mut Vec<u8>, name: &str) {
    let (base, extension) = split_extension(name);
    push_text(out, base);
    push_text(out, extension);
}

fn names_of<'a>(names: impl Iterator<Item = &'a str>) -> Names {
    let mut bytes = Vec::new();
    let ends = names
        .map(|name| {
            push_natural_key(&mut bytes, name);
            bytes.len()
        })
        .collect();
    Names { bytes, ends }
}

fn name_arenas<'a, T: Sync>(items: &'a [T], name: impl Fn(&'a T) -> &'a str + Sync) -> Vec<Names> {
    let arena = |part: &'a [T]| names_of(part.iter().map(&name));
    if items.len() >= PARALLEL_FROM {
        items.par_chunks(NAMES_PER_ARENA).map(arena).collect()
    } else {
        items.chunks(NAMES_PER_ARENA).map(arena).collect()
    }
}

fn time_rank(time: Option<SystemTime>) -> i128 {
    time.map_or(NO_TIME, |time| {
        match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => after.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        }
    })
}

fn label_of(entry: &Entry, key: SortKey) -> String {
    match key {
        SortKey::Type => entry.type_label(),
        SortKey::Owner => entry.owner(),
        SortKey::Group => entry.group(),
        SortKey::Permissions => entry.permissions(),
        _ => String::new(),
    }
}

fn label_source(entry: &Entry, key: SortKey) -> Option<u64> {
    match key {
        SortKey::Owner => Some(entry.uid.into()),
        SortKey::Group => Some(entry.gid.into()),
        SortKey::Permissions => Some(u64::from(entry.mode & 0o777) | (entry.kind as u64) << 32),
        _ => None,
    }
}

fn label_ranks(entries: &[Entry], chosen: &[usize], key: SortKey) -> Vec<i128> {
    let mut places: HashMap<String, usize> = HashMap::new();
    let mut known: HashMap<u64, usize> = HashMap::new();
    let seen: Vec<usize> = chosen
        .iter()
        .map(|&i| {
            let entry = &entries[i];
            let mut place = || {
                let next = places.len();
                *places.entry(label_of(entry, key)).or_insert(next)
            };
            match label_source(entry, key) {
                Some(source) => *known.entry(source).or_insert_with(place),
                None => place(),
            }
        })
        .collect();
    ranked(places, seen)
}

fn ranked<S>(places: HashMap<String, usize, S>, seen: Vec<usize>) -> Vec<i128> {
    let labels: Vec<(String, usize)> = places.into_iter().collect();
    let keys = names_of(labels.iter().map(|(label, _)| label.as_str()));
    let mut sorted: Vec<(&[u8], &str, usize)> = keys
        .iter()
        .zip(&labels)
        .map(|(key, (label, place))| (key, label.as_str(), *place))
        .collect();
    sorted.sort_unstable();
    let mut ranks = vec![0; sorted.len()];
    for (rank, (_, _, place)) in sorted.into_iter().enumerate() {
        ranks[place] = rank as i128;
    }
    seen.into_iter().map(|place| ranks[place]).collect()
}

fn folder_ranks(entries: &[Entry], chosen: &[usize]) -> Vec<i128> {
    let mut places: HashMap<String, usize, RandomState> = HashMap::default();
    let mut listed: HashMap<&OsStr, usize, RandomState> = HashMap::default();
    let mut moved: HashMap<Option<&OsStr>, usize, RandomState> = HashMap::default();
    let mut place_of = |parent: Option<&Path>| {
        let folder = parent.map(Path::to_string_lossy).unwrap_or_default();
        match places.get(folder.as_ref()) {
            Some(&place) => place,
            None => {
                let next = places.len();
                places.insert(folder.into_owned(), next);
                next
            }
        }
    };
    let seen: Vec<usize> = chosen
        .iter()
        .map(|&i| {
            let entry = &entries[i];
            if let Some(path) = entry.real_path() {
                let parent = path.parent();
                return *moved
                    .entry(parent.map(Path::as_os_str))
                    .or_insert_with(|| place_of(parent));
            }
            let (folder, leaf) = entry.parts();
            if leaf.is_empty() || leaf == "." {
                return place_of(entry.path().parent());
            }
            *listed
                .entry(folder)
                .or_insert_with(|| place_of(entry.path().parent()))
        })
        .collect();
    ranked(places, seen)
}

pub(crate) fn sort_scored(entries: &mut [Entry]) {
    let arenas = name_arenas(entries, |entry| &entry.name);
    let keys = arenas.iter().flat_map(Names::iter);
    let mut ranked: Vec<(u32, &[u8], &str, usize)> = entries
        .iter()
        .zip(keys)
        .enumerate()
        .map(|(at, (entry, key))| (entry.score(), key, &*entry.name, at))
        .collect();
    let by_rank = |a: &(u32, &[u8], &str, usize), b: &(u32, &[u8], &str, usize)| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(b.1))
            .then_with(|| a.2.cmp(b.2))
            .then_with(|| a.3.cmp(&b.3))
    };
    if ranked.len() >= PARALLEL_FROM {
        ranked.par_sort_unstable_by(by_rank);
    } else {
        ranked.sort_unstable_by(by_rank);
    }
    let mut from: Vec<usize> = ranked.into_iter().map(|ranked| ranked.3).collect();
    for start in 0..from.len() {
        let mut at = start;
        while from[at] != start {
            let next = from[at];
            entries.swap(at, next);
            from[at] = at;
            at = next;
        }
        from[at] = at;
    }
}

pub fn needs_details(sort: Sort) -> bool {
    matches!(
        sort.key,
        SortKey::Size
            | SortKey::Modified
            | SortKey::Accessed
            | SortKey::Created
            | SortKey::Owner
            | SortKey::Group
            | SortKey::Permissions
    )
}

pub fn needs_types(sort: Sort) -> bool {
    sort.key == SortKey::Type
}

pub fn order(entries: &[Entry], chosen: Vec<usize>, sort: Sort) -> Vec<usize> {
    let ranks = match sort.key {
        SortKey::Type | SortKey::Owner | SortKey::Group | SortKey::Permissions => {
            Some(label_ranks(entries, &chosen, sort.key))
        }
        SortKey::Location => Some(folder_ranks(entries, &chosen)),
        _ => None,
    };
    let parallel = chosen.len() >= PARALLEL_FROM;
    let arenas = name_arenas(&chosen, |&index| &entries[index].name);
    let names: Vec<&[u8]> = arenas.iter().flat_map(Names::iter).collect();
    let key = |at: usize, name| {
        let index = chosen[at];
        let entry = &entries[index];
        let folder = entry.is_dir_like();
        let class = match () {
            _ if folder => u8::from(!sort.directories_first),
            _ if sort.hidden_last && entry.hidden => 2,
            _ => 1,
        };
        let rank = match sort.key {
            SortKey::Name => 0,
            SortKey::Size => entry.size_or_folder().unwrap_or(0).into(),
            SortKey::Items => entry.folder_items().unwrap_or(0).into(),
            SortKey::Modified => time_rank(entry.modified),
            SortKey::Accessed => time_rank(entry.accessed),
            SortKey::Created => time_rank(entry.created),
            SortKey::Type
            | SortKey::Owner
            | SortKey::Group
            | SortKey::Permissions
            | SortKey::Location => ranks.as_ref().map_or(0, |ranks| ranks[at]),
        };
        Key {
            class,
            rank,
            name,
            index: index as u32,
        }
    };
    let compare = |a: &Key, b: &Key| {
        a.class.cmp(&b.class).then_with(|| {
            let ord = a
                .rank
                .cmp(&b.rank)
                .then_with(|| a.name.cmp(b.name))
                .then_with(|| {
                    compare_names(&entries[a.index as usize], &entries[b.index as usize])
                });
            if sort.descending { ord.reverse() } else { ord }
        })
    };
    let last = |a: &Key, b: &Key| -> Ordering { compare(a, b).then(a.index.cmp(&b.index)) };
    if parallel {
        crate::process::cap_parallelism();
        let named = names.into_par_iter().enumerate();
        let mut keys: Vec<Key> = named.map(|(at, name)| key(at, name)).collect();
        keys.par_sort_unstable_by(last);
        keys.par_iter().map(|key| key.index as usize).collect()
    } else {
        let named = names.into_iter().enumerate();
        let mut keys: Vec<Key> = named.map(|(at, name)| key(at, name)).collect();
        keys.sort_unstable_by(last);
        keys.into_iter().map(|key| key.index as usize).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{Measured, compare, natural_cmp};
    use std::time::Duration;

    const PIECES: [&str; 22] = [
        "a", "B", "b", "ab", "É", "ß", " ", ".", "..", "-", "0", "1", "01", "10", "1.5", "1.50",
        "1.05", "1.2.3", "1.02.3", ".txt", ".TXT", "~",
    ];
    const KEYS: [SortKey; 11] = [
        SortKey::Name,
        SortKey::Type,
        SortKey::Size,
        SortKey::Modified,
        SortKey::Accessed,
        SortKey::Created,
        SortKey::Owner,
        SortKey::Group,
        SortKey::Permissions,
        SortKey::Location,
        SortKey::Items,
    ];

    fn natural_key(name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        push_natural_key(&mut out, name);
        out
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }

        fn name(&mut self) -> String {
            (0..1 + self.below(6))
                .map(|_| PIECES[self.below(PIECES.len())])
                .collect()
        }
    }

    #[test]
    fn sort_keys_agree_with_natural_comparison() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for _ in 0..200_000 {
            let (a, b) = (random.name(), random.name());
            let by_key = natural_key(&a)
                .cmp(&natural_key(&b))
                .then_with(|| a.cmp(&b));
            assert_eq!(by_key, natural_cmp(&a, &b), "{a:?} {b:?}");
        }
    }

    #[test]
    fn ordering_agrees_with_comparing_entries() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        for count in [300, PARALLEL_FROM + 50] {
            let entries: Vec<Entry> = (0..count)
                .map(|i| {
                    let is_dir = random.below(5) == 0;
                    let time = (random.below(4) > 0).then(|| {
                        SystemTime::UNIX_EPOCH + Duration::from_secs(random.below(50) as u64)
                    });
                    let mut entry = Entry::from_archive(
                        std::path::Path::new("/z"),
                        &[random.name()],
                        format!("{}{}", random.name(), i % 7),
                        is_dir,
                        random.below(20) as u64,
                        time,
                        i,
                    );
                    entry.set_real_path(
                        (random.below(2) > 0)
                            .then(|| std::path::Path::new("/").join(random.name())),
                    );
                    entry.accessed = time;
                    entry.uid = random.below(3) as u32;
                    entry.mode = random.below(8) as u32;
                    entry.set_folder(Measured::whole(
                        random.below(9) as u64,
                        random.below(9) as u64,
                    ));
                    entry
                })
                .collect();
            for key in KEYS {
                for bits in 0..8 {
                    let sort = Sort {
                        key,
                        descending: bits & 1 > 0,
                        directories_first: bits & 2 > 0,
                        hidden_last: bits & 4 > 0,
                    };
                    let sorted = order(&entries, (0..count).collect(), sort);
                    assert_eq!(sorted.len(), count);
                    for pair in sorted.windows(2) {
                        assert_ne!(
                            compare(&entries[pair[0]], &entries[pair[1]], sort),
                            Ordering::Greater,
                            "{sort:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn location_follows_where_a_trashed_file_came_from() {
        let entries = [("a", "/z/a"), ("b", "/y/b")].map(|(name, from)| {
            let mut entry = Entry::from_archive(
                std::path::Path::new("/t"),
                &[],
                name.into(),
                false,
                0,
                None,
                0,
            );
            entry.set_real_path(Some(from.into()));
            entry
        });
        let sort = Sort {
            key: SortKey::Location,
            ..Sort::default()
        };
        assert_eq!(order(&entries, vec![0, 1], sort), [1, 0]);
    }

    #[test]
    fn location_keeps_the_items_of_one_folder_together() {
        let entries = ["/z/k.txt", "/z/m/a.txt", "/z/z.txt"].map(|place| {
            let mut entry = Entry::from_archive(
                std::path::Path::new("/t"),
                &[],
                place.rsplit('/').next().unwrap().into(),
                false,
                0,
                None,
                0,
            );
            entry.set_real_path(Some(place.into()));
            entry
        });
        let sort = Sort {
            key: SortKey::Location,
            ..Sort::default()
        };
        assert_eq!(order(&entries, vec![0, 1, 2], sort), [0, 2, 1]);
    }

    #[test]
    fn natural_key_matches_natural_cmp_on_arbitrary_strings() {
        use tear_pbt::prelude::*;

        const RUNS: usize = 500;

        let name = gens::frequency([
            (
                4,
                gens::vec(gens::usize_range(0..=PIECES.len()), 0..=6).map(|picks| {
                    picks
                        .into_iter()
                        .map(|i| if i == PIECES.len() { "\0" } else { PIECES[i] })
                        .collect::<String>()
                }),
            ),
            (4, gens::string().max_len(40)),
        ]);

        property((name.clone(), name), |_, (a, b)| {
            let by_key = natural_key(&a)
                .cmp(&natural_key(&b))
                .then_with(|| a.cmp(&b));
            prop_assert_eq!(by_key, natural_cmp(&a, &b), "{a:?} {b:?}");
        })
        .id("fuzz-order-natural-key-agrees")
        .runs(RUNS)
        .failure_dir("none")
        .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
        .check();
    }

    #[test]
    fn natural_key_agrees_with_natural_cmp_on_nul_bytes() {
        for (a, b) in [
            ("a0", "a\0"),
            ("a\0", "a.b"),
            ("a\0", "a\x01"),
            ("a\x01", "a\x02"),
        ] {
            let by_key = natural_key(a).cmp(&natural_key(b)).then_with(|| a.cmp(b));
            assert_eq!(by_key, natural_cmp(a, b), "{a:?} {b:?}");
        }
    }

    #[test]
    fn location_orders_awkward_folders_like_comparing_entries() {
        use std::os::unix::ffi::OsStrExt;

        let raw = |bytes: &[u8]| std::path::PathBuf::from(OsStr::from_bytes(bytes));
        let listed = [
            "/",
            "/top",
            "bare",
            "rel/a",
            "/d2/x",
            "/d10/x",
            "/D2/y",
            "/d2/sub/x",
            "/d2//x2",
            "/d2/./x3",
            "/d2/..",
            "/é/x",
            "/É/x",
            "/same/b",
            "/same/a10",
            "/same/a9",
            "/same/A9",
        ];
        let mut entries: Vec<Entry> = listed
            .iter()
            .map(|path| Entry::from_path(*path, false))
            .collect();
        for path in [
            raw(b"/bad\xff/b"),
            raw(b"/bad\xfe/a"),
            raw(b"/same/c"),
            raw(b"/d2/w"),
            raw(b"/"),
            raw(b"lone"),
        ] {
            let mut entry = Entry::from_path("/trash/files/t", false);
            entry.set_real_path(Some(path));
            entries.push(entry);
        }
        for descending in [false, true] {
            let sort = Sort {
                key: SortKey::Location,
                descending,
                ..Sort::default()
            };
            let mut wanted: Vec<usize> = (0..entries.len()).collect();
            wanted.sort_by(|&a, &b| compare(&entries[a], &entries[b], sort).then(a.cmp(&b)));
            assert_eq!(
                order(&entries, (0..entries.len()).collect(), sort),
                wanted,
                "descending {descending}"
            );
        }
    }
}

use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use rayon::prelude::*;

use crate::entry::{Entry, GroupKey, Sort, group_entries};
use crate::listing::{Entries, PARALLEL_FROM};
use crate::order;

const NOWHERE: u32 = u32::MAX;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Row {
    Group(Box<str>),
    Entry(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arrange {
    pub filter: Option<String>,
    pub sort: Sort,
    pub group: GroupKey,
    pub ranked: bool,
}

impl Arrange {
    pub fn ready(&self, entries: &Entries) -> bool {
        let details = order::needs_details(self.sort) || self.group == GroupKey::Modified;
        let types = order::needs_types(self.sort) || self.group == GroupKey::Type;
        self.ranked || ((!details || entries.detailed()) && (!types || entries.typed()))
    }

    pub fn apply(self, entries: &Entries) -> Arrangement {
        entries.index();
        let every = 0..entries.len();
        let (order, groups) = if self.ranked {
            (every.collect(), Vec::new())
        } else {
            let chosen = match &self.filter {
                Some(filter) => matching(entries, &filter.to_lowercase()),
                None => every.collect(),
            };
            let order = order::order(entries, chosen, self.sort);
            let groups = match self.group {
                GroupKey::None => Vec::new(),
                group => {
                    let shown = order.iter().map(|&i| &entries[i]);
                    group_entries(shown, group, chrono::Local::now())
                }
            };
            (order, groups)
        };
        let mut rows = Vec::with_capacity(order.len() + groups.len());
        if self.ranked || self.group == GroupKey::None {
            rows.extend(order.iter().copied().map(Row::Entry));
        }
        for group in groups {
            rows.push(Row::Group(group.label.into()));
            rows.extend(group.indices.into_iter().map(|i| Row::Entry(order[i])));
        }
        Arrangement {
            how: Some(self),
            ..Arrangement::of(entries, order, rows)
        }
    }
}

fn matching(entries: &[Entry], needle: &str) -> Vec<usize> {
    let keep = |i: &usize| mentions(&entries[*i].name, needle);
    if entries.len() < PARALLEL_FROM {
        (0..entries.len()).filter(keep).collect()
    } else {
        crate::process::cap_parallelism();
        (0..entries.len()).into_par_iter().filter(keep).collect()
    }
}

fn mentions(name: &str, needle: &str) -> bool {
    if !name.is_ascii() {
        return name.to_lowercase().contains(needle);
    }
    needle.is_empty()
        || name
            .as_bytes()
            .windows(needle.len())
            .any(|part| part.eq_ignore_ascii_case(needle.as_bytes()))
}

#[derive(Clone, Debug, Default)]
pub struct Arrangement {
    pub order: Vec<usize>,
    pub rows: Vec<Row>,
    row_of: Vec<u32>,
    place_of: Option<Vec<u32>>,
    headers: Vec<usize>,
    stamp: u64,
    how: Option<Arrange>,
}

impl Arrangement {
    pub fn of(entries: &Entries, order: Vec<usize>, rows: Vec<Row>) -> Self {
        let keys = entries.keys();
        let mut headers = Vec::new();
        let mut row_of = vec![NOWHERE; entries.len()];
        let mut stamp = DefaultHasher::new();
        rows.len().hash(&mut stamp);
        for (row, item) in rows.iter().enumerate() {
            match item {
                Row::Entry(i) => {
                    row_of[*i] = row as u32;
                    stamp.write_u64(keys[*i]);
                }
                Row::Group(label) => {
                    headers.push(row);
                    label.hash(&mut stamp);
                }
            }
        }
        let place_of = (!headers.is_empty()).then(|| {
            let mut places = vec![NOWHERE; entries.len()];
            for (place, &i) in order.iter().enumerate() {
                places[i] = place as u32;
            }
            places
        });
        Self {
            order,
            rows,
            row_of,
            place_of,
            headers,
            stamp: stamp.finish(),
            how: None,
        }
    }

    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    pub fn covers(&self) -> usize {
        self.row_of.len()
    }

    pub fn follows(&self, how: &Arrange) -> bool {
        self.how.as_ref() == Some(how)
    }

    pub fn row_of(&self, entry: usize) -> Option<usize> {
        let row = *self.row_of.get(entry)?;
        (row != NOWHERE).then_some(row as usize)
    }

    pub fn place_of(&self, entry: usize) -> Option<usize> {
        let place = *self.place_of.as_ref().unwrap_or(&self.row_of).get(entry)?;
        (place != NOWHERE).then_some(place as usize)
    }

    pub fn headers(&self) -> usize {
        self.headers.len()
    }

    pub fn headers_before(&self, row: usize) -> usize {
        self.headers.partition_point(|header| *header < row)
    }

    pub fn nth_entry_row(&self, nth: usize) -> Option<usize> {
        if nth >= self.order.len() {
            return None;
        }
        let (mut low, mut high) = (0, self.headers.len());
        while low < high {
            let middle = (low + high) / 2;
            if self.headers[middle] - middle <= nth {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Some(nth + low)
    }

    pub fn sections(&self) -> impl Iterator<Item = (Option<usize>, Range<usize>)> + '_ {
        let plain = self
            .headers
            .is_empty()
            .then_some((None, 0..self.rows.len()));
        let grouped = self.headers.iter().enumerate().map(|(i, &header)| {
            let end = self.headers.get(i + 1).copied();
            (Some(header), header + 1..end.unwrap_or(self.rows.len()))
        });
        plain.into_iter().chain(grouped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtering_ignores_case_like_lowercasing_both_sides() {
        let names = [
            "",
            "a",
            "Read.ME",
            "readme",
            "xİy",
            "K",
            "ÉTÉ.txt",
            "été",
            "ΟΔΟΣ",
        ];
        let needles = [
            "", "a", "me", ".me", "readme!", "i", "k", "é", "té.", "ς", "σ",
        ];
        for name in names {
            for needle in needles {
                assert_eq!(
                    mentions(name, needle),
                    name.to_lowercase().contains(needle),
                    "{name:?} {needle:?}"
                );
            }
        }
    }

    #[test]
    fn lookups_agree_with_the_rows_they_describe() {
        let names = ["b.txt", "a.png", "c.txt", "d", "e.rs", "aa.txt"];
        let entries: Entries = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                Entry::from_archive(
                    std::path::Path::new("/z"),
                    &[],
                    (*name).into(),
                    i == 3,
                    i as u64,
                    None,
                    i,
                )
            })
            .collect::<Vec<_>>()
            .into();
        for group in [GroupKey::None, GroupKey::Type] {
            for filter in [None, Some("A".to_owned())] {
                let shown = Arrange {
                    filter,
                    sort: Sort::default(),
                    group,
                    ranked: false,
                }
                .apply(&entries);
                let mut nth = 0;
                for (row, item) in shown.rows.iter().enumerate() {
                    assert_eq!(shown.headers_before(row), row - nth);
                    if let Row::Entry(i) = item {
                        assert_eq!(shown.row_of(*i), Some(row));
                        assert_eq!(shown.nth_entry_row(nth), Some(row));
                        nth += 1;
                    }
                }
                assert_eq!(nth, shown.order.len());
                assert_eq!(shown.nth_entry_row(nth), None);
                for i in 0..entries.len() {
                    let place = shown.order.iter().position(|other| *other == i);
                    assert_eq!(shown.place_of(i), place);
                    assert_eq!(shown.row_of(i).is_some(), place.is_some());
                }
                let covered: usize = shown
                    .sections()
                    .map(|(header, rows)| usize::from(header.is_some()) + rows.len())
                    .sum();
                assert_eq!(covered, shown.rows.len());
            }
        }
    }
}

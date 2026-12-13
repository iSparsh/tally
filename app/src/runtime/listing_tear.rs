use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rune::{Env, Runtime};
use tally_core::location::Location;
use tear_pbt::prelude::*;

use crate::services::Event;
use crate::state::Ui;

const ID: &str =
    "runtime::listing_tear::only_the_newest_listing_reaches_each_pane_in_an_isolated_process";
const SIZE: (f32, f32) = (1280.0, 800.0);
const FRAME: f64 = 1.0 / 60.0;
const REPLY_WAIT: Duration = Duration::from_secs(10);
const REPLY_POLL: Duration = Duration::from_millis(2);
const DIRS: [&str; 2] = ["a", "b"];
const MAX_STEPS: usize = 14;

#[derive(Clone, Debug, Arbitrary)]
enum Step {
    #[arbitrary(weight = 3)]
    Open {
        #[arbitrary(with = gens::usize_range(0..=1))]
        dir: usize,
    },
    Back,
    Reload,
    Split,
    Focus {
        #[arbitrary(with = gens::usize_range(0..=1))]
        pane: usize,
    },
    Close {
        #[arbitrary(with = gens::usize_range(0..=1))]
        pane: usize,
    },
    Unmount,
    Touch {
        #[arbitrary(with = gens::usize_range(0..=1))]
        dir: usize,
    },
    Toggle {
        #[arbitrary(with = gens::usize_range(0..=1))]
        dir: usize,
    },
    Select {
        #[arbitrary(with = gens::usize_range(0..=3))]
        pick: usize,
    },
    #[arbitrary(weight = 5)]
    Deliver {
        #[arbitrary(with = gens::usize_range(0..=3))]
        pick: usize,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct PaneView {
    location: Location,
    generation: u64,
    loading: bool,
    error: Option<String>,
    entries: BTreeSet<PathBuf>,
    selection: BTreeSet<PathBuf>,
}

struct Reply {
    entries: BTreeSet<PathBuf>,
    error: Option<String>,
    listing: tally_core::listing::Listing,
}

struct Trial {
    rt: Runtime<Ui>,
    root: tempfile::TempDir,
    now: f64,
    held: BTreeMap<(u64, u64), Reply>,
    latest: HashMap<u64, u64>,
    answered: HashMap<u64, (BTreeSet<PathBuf>, Option<String>)>,
    shown: HashMap<u64, BTreeSet<PathBuf>>,
    created: BTreeSet<u64>,
    files: usize,
}

fn views(ui: &Ui) -> BTreeMap<u64, PaneView> {
    ui.tabs
        .iter()
        .flat_map(|tab| &tab.panes)
        .map(|p| {
            (
                p.id,
                PaneView {
                    location: p.location.clone(),
                    generation: p.generation,
                    loading: p.loading,
                    error: p.error.clone(),
                    entries: p.entries.iter().map(|e| e.path.clone()).collect(),
                    selection: p.selection.clone(),
                },
            )
        })
        .collect()
}

impl Trial {
    fn open(cx: &mut PropCx) -> Trial {
        let root = tempfile::tempdir().unwrap();
        for dir in DIRS {
            std::fs::create_dir(root.path().join(dir)).unwrap();
            std::fs::write(root.path().join(dir).join("seed.txt"), "x").unwrap();
        }
        let mut ui = Ui::new(Some(Location::local(root.path().join(DIRS[0]))), None);
        ui.window_size = [SIZE.0, SIZE.1];
        ui.last_frame_size = [SIZE.0, SIZE.1];
        let rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(true, 1.0));
        let mut trial = Trial {
            rt,
            root,
            now: 0.0,
            held: BTreeMap::new(),
            latest: HashMap::new(),
            answered: HashMap::new(),
            shown: HashMap::new(),
            created: BTreeSet::new(),
            files: 0,
        };
        trial.record_requests(&BTreeMap::new(), cx);
        trial
    }

    fn dir(&self, dir: usize) -> PathBuf {
        self.root.path().join(DIRS[dir])
    }

    fn frame(&mut self) {
        self.now += FRAME;
        self.rt.frame(self.now);
    }

    fn record_requests(&mut self, before: &BTreeMap<u64, PaneView>, cx: &mut PropCx) {
        let after = views(&self.rt.state);
        let mut waiting = BTreeSet::new();
        for (id, view) in &after {
            self.created.insert(*id);
            if before.get(id).map(|v| v.generation) != Some(view.generation) {
                self.latest.insert(*id, view.generation);
                self.answered.remove(id);
                waiting.insert((*id, view.generation));
            }
        }
        if waiting.len() > 1 {
            cx.collect("several-requests-at-once");
        }
        let services = self.rt.state.services.clone();
        let window = self.rt.state.id;
        let start = Instant::now();
        loop {
            for event in services.drain(window) {
                if let Event::Listed {
                    pane,
                    generation,
                    listing,
                } = event
                {
                    assert!(self.created.contains(&pane), "no-foreign-reply {pane}");
                    self.held.insert(
                        (pane, generation),
                        Reply {
                            entries: listing.entries.iter().map(|e| e.path.clone()).collect(),
                            error: listing.error.clone(),
                            listing,
                        },
                    );
                }
            }
            if waiting.iter().all(|key| self.held.contains_key(key)) {
                break;
            }
            assert!(start.elapsed() < REPLY_WAIT, "reply-timeout {waiting:?}");
            std::thread::sleep(REPLY_POLL);
        }
    }

    fn act(&mut self, step: &Step, cx: &mut PropCx) {
        let before = views(&self.rt.state);
        let root = self.root.path().to_path_buf();
        match *step {
            Step::Open { dir } => {
                let location = Location::local(self.dir(dir));
                let again = self.rt.state.pane().history.contains(&location);
                if again {
                    cx.collect("return-to-earlier-folder");
                }
                self.rt.update(|s, _| s.navigate(location));
            }
            Step::Back => self.rt.update(|s, _| s.go_back()),
            Step::Reload => self.rt.update(|s, _| s.reload_current()),
            Step::Split => {
                if self.rt.state.tab().panes.len() == 1 {
                    cx.collect("split-same-folder");
                }
                self.rt.update(|s, _| s.toggle_split());
            }
            Step::Focus { pane } => self.rt.update(|s, _| s.focus_pane(0, pane)),
            Step::Close { pane } => {
                let closing = self.rt.state.tab().panes.get(pane).map(|p| p.id);
                if self.rt.state.tab().panes.len() > 1
                    && let Some(id) = closing
                    && self
                        .latest
                        .get(&id)
                        .is_some_and(|g| !self.answered_for(id, *g))
                {
                    cx.collect("close-with-reply-in-flight");
                }
                self.rt.update(|s, _| s.close_pane(0, pane));
            }
            Step::Unmount => {
                let covered = self.rt.state.tabs.iter().flat_map(|t| &t.panes).any(|p| {
                    matches!(&p.location, Location::Local(path) if path.starts_with(&root))
                        && self
                            .latest
                            .get(&p.id)
                            .is_some_and(|g| !self.answered_for(p.id, *g))
                });
                if covered {
                    cx.collect("unmount-with-reply-in-flight");
                }
                self.rt.update(|s, tx| {
                    let event = Event::Unmounted {
                        mounts: vec![root.clone()],
                        roots: Vec::new(),
                    };
                    super::handle_event(s, event, tx, &mut HashMap::new());
                });
            }
            Step::Touch { dir } => {
                let path = self.dir(dir);
                if path.is_dir() {
                    self.files += 1;
                    std::fs::write(path.join(format!("new-{}.txt", self.files)), "x").unwrap();
                }
            }
            Step::Toggle { dir } => {
                let path = self.dir(dir);
                if path.is_dir() {
                    std::fs::remove_dir_all(&path).unwrap();
                } else {
                    std::fs::create_dir(&path).unwrap();
                }
            }
            Step::Select { pick } => {
                let entry = {
                    let pane = self.rt.state.pane();
                    let entries: Vec<_> = pane.visible_entries().map(|e| e.path.clone()).collect();
                    (!entries.is_empty()).then(|| entries[pick % entries.len()].clone())
                };
                if let Some(path) = entry {
                    self.rt.update(|s, _| s.pane_mut().select_only(path));
                }
            }
            Step::Deliver { pick } => {
                self.deliver(pick, cx);
                self.frame();
                return;
            }
        }
        self.record_requests(&before, cx);
        self.frame();
    }

    fn answered_for(&self, pane: u64, generation: u64) -> bool {
        self.latest.get(&pane) == Some(&generation) && self.answered.contains_key(&pane)
    }

    fn deliver(&mut self, pick: usize, cx: &mut PropCx) {
        if self.held.is_empty() {
            return;
        }
        let key = *self.held.keys().nth(pick % self.held.len()).unwrap();
        let reply = self.held.remove(&key).unwrap();
        let (pane, generation) = key;
        let before = views(&self.rt.state);
        let live = before.contains_key(&pane) && self.latest.get(&pane) == Some(&generation);
        let newer = self.latest.get(&pane).is_some_and(|g| *g > generation);
        let same_place = before
            .get(&pane)
            .is_some_and(|v| v.location == reply.listing.location);
        cx.collect(match (live, before.contains_key(&pane), same_place) {
            (true, _, _) => "deliver-newest",
            (false, false, _) => "deliver-to-closed-pane",
            (false, true, true) => "deliver-old-reply-same-folder",
            (false, true, false) => "deliver-old-reply-other-folder",
        });
        if !live && newer && same_place && reply.entries != self.held_or_answered(pane) {
            cx.collect("old-same-folder-reply-differs");
        }
        let entries = reply.entries.clone();
        let error = reply.error.clone();
        let listing = reply.listing;
        self.rt.update(|s, tx| {
            let event = Event::Listed {
                pane,
                generation,
                listing,
            };
            super::handle_event(s, event, tx, &mut HashMap::new());
        });
        let after = views(&self.rt.state);
        if !live {
            prop_assert_eq!(&after, &before, "superseded-reply-changes-nothing");
            return;
        }
        for (id, view) in &before {
            if *id != pane {
                prop_assert_eq!(after.get(id), Some(view), "reply-stays-in-its-pane");
            }
        }
        let shown = &after[&pane];
        let kept: BTreeSet<_> = before[&pane]
            .selection
            .intersection(&entries)
            .cloned()
            .collect();
        if kept.is_empty() {
            prop_assert_eq!(
                shown.selection.len(),
                usize::from(!entries.is_empty()),
                "one-file-selected-when-none-survive"
            );
        } else {
            prop_assert_eq!(
                &shown.selection,
                &kept,
                "selection-kept-for-surviving-files"
            );
        }
        self.answered.insert(pane, (entries.clone(), error));
        self.shown.insert(pane, entries);
    }

    fn held_or_answered(&self, pane: u64) -> BTreeSet<PathBuf> {
        let generation = self.latest.get(&pane).copied().unwrap_or_default();
        self.held
            .get(&(pane, generation))
            .map(|r| r.entries.clone())
            .or_else(|| self.answered.get(&pane).map(|(e, _)| e.clone()))
            .unwrap_or_default()
    }

    fn check(&self) {
        for (id, view) in views(&self.rt.state) {
            prop_assert!(
                view.selection.is_subset(&view.entries),
                "selection-within-listing"
            );
            if let Location::Local(dir) = &view.location {
                prop_assert!(
                    view.entries
                        .iter()
                        .all(|e| e.parent() == Some(dir.as_path())),
                    "entries-belong-to-location"
                );
            }
            prop_assert_eq!(
                Some(view.generation),
                self.latest.get(&id).copied(),
                "generation-follows-last-request"
            );
            match self.answered.get(&id) {
                Some((entries, error)) => {
                    prop_assert!(!view.loading, "newest-reply-ends-loading");
                    prop_assert_eq!(&view.entries, entries, "newest-reply-shown");
                    prop_assert_eq!(&view.error, error, "newest-error-shown");
                }
                None => {
                    prop_assert!(view.loading, "loading-until-newest-reply");
                    prop_assert_eq!(view.error, None, "no-error-while-loading");
                    let empty = BTreeSet::new();
                    let shown = self.shown.get(&id).unwrap_or(&empty);
                    prop_assert!(
                        view.entries.is_subset(shown),
                        "loading-shows-only-accepted-entries"
                    );
                }
            }
        }
    }

    fn finish(mut self, cx: &mut PropCx) {
        while !self.held.is_empty() {
            self.deliver(0, cx);
            self.frame();
            self.check();
        }
        let window = self.rt.state.id;
        let services = self.rt.state.services.clone();
        services.detach(window);
        services.registry.remove(window);
    }
}

fn newest_listing_property() {
    property(gens::vec(Step::arbitrary(), 1..=MAX_STEPS), |cx, steps| {
        let mut trial = Trial::open(cx);
        trial.check();
        for step in &steps {
            trial.act(step, cx);
            trial.check();
        }
        if !trial.dir(0).is_dir() || !trial.dir(1).is_dir() {
            cx.collect("folder-missing-at-end");
        }
        trial.finish(cx);
    })
    .id(ID)
    .check();
}

#[test]
fn only_the_newest_listing_reaches_each_pane_in_an_isolated_process() {
    crate::isolated_test::run(ID, newest_listing_property);
}

#[test]
fn history_navigation_hides_previous_rows_while_loading() {
    crate::isolated_test::run(
        "runtime::listing_tear::history_navigation_hides_previous_rows_while_loading",
        || {
            let root = tempfile::tempdir().unwrap();
            for name in DIRS {
                let path = root.path().join(name);
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join(format!("{name}.txt")), "x").unwrap();
            }
            let a = Location::local(root.path().join("a"));
            let b = Location::local(root.path().join("b"));
            let mut ui = Ui::new(Some(a.clone()), None);
            ui.window_size = [SIZE.0, SIZE.1];
            ui.last_frame_size = ui.window_size;
            let mut rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(true, 1.0));
            let visible = |rt: &Runtime<Ui>, name: &str| {
                rt.elements()
                    .into_iter()
                    .any(|e| e.role == "option" && e.label.as_deref() == Some(name))
            };
            let mut leaked = Vec::new();
            rt.update(|s, _| s.navigate(b.clone()));
            for (i, (old, new, name)) in [(&b, &a, "b.txt"), (&a, &b, "a.txt")]
                .into_iter()
                .enumerate()
            {
                let listing = tally_core::listing::list(old, Default::default());
                rt.update(|s, tx| {
                    let event = Event::Listed {
                        pane: s.pane().id,
                        generation: s.pane().generation,
                        listing,
                    };
                    super::handle_event(s, event, tx, &mut HashMap::new());
                });
                rt.frame(i as f64);
                assert!(visible(&rt, name), "missing initial row {name}");
                rt.update(|s, _| if i == 0 { s.go_back() } else { s.go_forward() });
                rt.frame(i as f64 + FRAME);
                assert_eq!(&rt.state.pane().location, new);
                assert!(rt.state.pane().loading);
                assert!(rt.state.pane().entries.is_empty());
                assert!(rt.state.pane().rows.is_empty());
                assert!(
                    !rt.elements().iter().any(|e| e.role == "option"
                        && e.label.as_deref() == Some(name)
                        && !e.inert)
                );
                rt.frame(i as f64 + 0.5);
                rt.frame(i as f64 + 0.5 + FRAME);
                if visible(&rt, name) {
                    leaked.push(name);
                }
            }
            assert!(
                leaked.is_empty(),
                "visible rows from previous folders: {leaked:?}"
            );
        },
    );
}

use std::time::{Duration, Instant};

use tally_core::config::TypingMode;
use tally_core::listing::{ListOptions, Listing, list};

use super::*;
use crate::services::{Event, Reply};

const FOLDERS: [&str; 4] = ["ash", "birch", "cedar", "dogwood"];
const ARCHIVES: [&str; 2] = [
    "~/good/pack.tar.gz",
    "archive:///tmp/cell/home/good/pack.tar.gz!inner",
];
const OUTSIDER: &str = "outsider";
const TABS: u8 = 2;
const SECRET: &str = "secret";
const JOURNEY_RUNS: usize = 100;
const JOURNEY_STEPS: usize = 40;
const PATIENCE: Duration = Duration::from_secs(3);
const REST: Duration = Duration::from_millis(1);

#[derive(Clone, Debug, Arbitrary)]
enum Move {
    #[arbitrary(weight = 8)]
    Go(u8),
    #[arbitrary(weight = 3)]
    GoToFile(u8),
    #[arbitrary(weight = 9)]
    Back,
    #[arbitrary(weight = 4)]
    Forward,
    #[arbitrary(weight = 6)]
    Open(u8),
    #[arbitrary(weight = 6)]
    Close(u8),
    #[arbitrary(weight = 6)]
    Switch(u8),
    #[arbitrary(weight = 3)]
    Search(bool),
    #[arbitrary(weight = 3)]
    SelectAll,
    #[arbitrary(weight = 7)]
    Remove,
    #[arbitrary(weight = 3)]
    Add(u8, u8),
    #[arbitrary(weight = 3)]
    Unlock,
    #[arbitrary(weight = 4)]
    Late,
    #[arbitrary(weight = 4)]
    Settle,
}

#[derive(Clone)]
struct Trail {
    pane: u64,
    stops: Vec<Location>,
    at: usize,
}

impl Trail {
    fn new(pane: u64, start: Location) -> Self {
        Self {
            pane,
            stops: vec![start],
            at: 0,
        }
    }

    fn here(&self) -> &Location {
        &self.stops[self.at]
    }

    fn go(&mut self, to: Location) {
        if self.here() != &to {
            self.stops.truncate(self.at + 1);
            self.stops.push(to);
            self.at += 1;
        }
    }

    fn step(&mut self, forward: bool) {
        let here = self.here().clone();
        let (before, after) = self.stops.split_at(self.at);
        let ahead: Vec<Location> = if forward {
            after[1..].to_vec()
        } else {
            before.iter().rev().cloned().collect()
        };
        let Some(passed) = ahead
            .iter()
            .position(|stop| stop != &here && reachable(stop))
        else {
            if forward {
                self.stops.truncate(self.at + 1);
            } else {
                self.stops.drain(..self.at);
                self.at = 0;
            }
            return;
        };
        let rest = ahead[passed..].to_vec();
        if forward {
            self.stops.truncate(self.at + 1);
            self.stops.extend(rest);
            self.at += 1;
        } else {
            let later = self.stops.split_off(self.at);
            self.stops = rest.into_iter().rev().collect();
            self.at = self.stops.len() - 1;
            self.stops.extend(later);
        }
    }
}

struct Journey {
    app: App,
    trails: Vec<Trail>,
    active: usize,
}

fn reachable(stop: &Location) -> bool {
    stop.native_path().is_none_or(Path::is_dir)
}

fn folder(at: u8) -> PathBuf {
    home().join(pick(&FOLDERS, at))
}

fn grow(at: u8) {
    let folder = folder(at);
    fs::create_dir_all(&folder).unwrap();
    for name in ["one", "two"] {
        put(
            &folder.join(format!("{}-{name}.txt", pick(&FOLDERS, at))),
            b"x",
        );
    }
}

fn place(at: u8) -> Location {
    let at = usize::from(at) % (FOLDERS.len() + ARCHIVES.len());
    match at.checked_sub(FOLDERS.len()) {
        Some(archive) => Location::from_input(
            &ARCHIVES[archive].replace('~', &home().to_string_lossy()),
            None,
        ),
        None => Location::local(folder(at as u8)),
    }
}

fn names(listing: &Listing) -> Vec<PathBuf> {
    let mut names: Vec<PathBuf> = listing.entries.iter().map(|entry| entry.path()).collect();
    names.sort();
    names
}

impl Journey {
    fn trail(&mut self) -> &mut Trail {
        &mut self.trails[self.active]
    }

    fn ui(&mut self) -> &mut Ui {
        &mut self.app.rt.state
    }

    fn settle(&mut self) {
        let began = Instant::now();
        loop {
            self.app.frame(FRAMES[1]);
            let ui = &self.app.rt.state;
            let panes = || ui.tabs.iter().flat_map(|tab| &tab.panes);
            let still = panes().all(|pane| match &pane.search {
                Some(search) => search.done,
                None => !pane.loading && !pane.filling() && pane.shown.follows(&pane.how()),
            });
            let there = panes()
                .zip(&self.trails)
                .all(|(pane, trail)| &pane.location == trail.here());
            if still && there {
                return;
            }
            prop_assert!(
                began.elapsed() < PATIENCE,
                "never settled: panes at {:?}, expected {:?}",
                panes().map(|pane| &pane.location).collect::<Vec<_>>(),
                self.trails.iter().map(Trail::here).collect::<Vec<_>>()
            );
            std::thread::sleep(REST);
        }
    }

    fn arrived(&mut self) {
        let ui = self.ui();
        let pane = ui.pane();
        prop_assert!(!ui.search_open, "the search box stayed open");
        prop_assert!(ui.search_edit.text.is_empty(), "the search text stayed");
        prop_assert!(pane.filter.is_none(), "the filter stayed");
        prop_assert!(pane.search.is_none(), "the search stayed");
        prop_assert!(pane.selection.is_empty(), "the selection stayed");
        prop_assert!(pane.cursor.is_none(), "the cursor stayed");
        prop_assert!(pane.entries.is_empty(), "the old files stayed");
    }

    fn late(&mut self) {
        let ui = self.ui();
        let window = ui.id;
        let pane = ui.pane();
        let (id, stale) = (pane.id, pane.generation - 1);
        let found = list(
            &Location::local(Path::new(CELL).join(OUTSIDER)),
            ListOptions::default(),
        );
        let events = [
            Event::Found {
                pane: id,
                generation: stale,
                shown: pane.how().apply(&found.entries),
                entries: found.entries.clone(),
            },
            Event::Listed {
                pane: id,
                generation: stale,
                listing: Listing {
                    location: pane.location.clone(),
                    ..found.clone()
                },
                reply: Reply::default(),
            },
            Event::Redirected {
                pane: id,
                generation: stale,
                location: found.location,
                select: None,
            },
        ];
        for event in events {
            ui.services.push(window, event);
        }
        self.app.frame(FRAMES[1]);
    }

    fn take(&mut self, step: &Move) {
        match *step {
            Move::Go(to) => {
                let to = place(to);
                if reachable(&to) {
                    let locked = |place: &Location| match place {
                        Location::Archive(archive) => Some(archive.source.clone()),
                        _ => None,
                    };
                    let (from, password) = {
                        let pane = self.ui().pane();
                        (pane.location.clone(), pane.archive_password.clone())
                    };
                    let kept = locked(&to).is_some() && locked(&from) == locked(&to);
                    self.ui().navigate(to.clone());
                    self.trail().go(to);
                    self.arrived();
                    prop_assert_eq!(
                        &self.ui().pane().archive_password,
                        &password.filter(|_| kept),
                        "the archive password is for one archive"
                    );
                }
            }
            Move::GoToFile(to) => {
                let to = folder(to);
                let file = fs::read_dir(&to).ok().and_then(|mut read| read.next());
                if let Some(Ok(file)) = file {
                    self.ui().navigate(Location::local(file.path()));
                    let trail = self.trail();
                    trail.stops.truncate(trail.at + 1);
                    trail.go(Location::local(to));
                    self.arrived();
                }
            }
            Move::Back | Move::Forward => {
                self.settle();
                let forward = matches!(step, Move::Forward);
                self.app
                    .command(if forward { "forward" } else { "back" }, Value::Null);
                self.trail().step(forward);
                self.settle();
            }
            Move::Open(at) => {
                let to = place(at);
                if reachable(&to) {
                    self.ui().add_tab(to.clone());
                    let pane = self.ui().pane().id;
                    self.trails.push(Trail::new(pane, to));
                    self.active = self.trails.len() - 1;
                }
            }
            Move::Close(at) => {
                let at = usize::from(at) % self.trails.len();
                self.ui().close_tab(at);
                if self.trails.len() > 1 {
                    let watched = self.trails[self.active].pane;
                    self.trails.remove(at);
                    self.active = self
                        .trails
                        .iter()
                        .position(|trail| trail.pane == watched)
                        .unwrap_or(at.min(self.trails.len() - 1));
                }
            }
            Move::Switch(at) => {
                self.active = usize::from(at) % self.trails.len();
                self.ui().active_tab = self.active;
            }
            Move::Search(deep) => {
                let here = self.trail().here().clone();
                if self.ui().pane().location != here {
                    self.settle();
                }
                let ui = self.ui();
                ui.search_open = true;
                ui.search_edit.replace_text("one");
                let scope = if deep {
                    TypingMode::Search
                } else {
                    TypingMode::Filter
                };
                crate::actions::set_search_scope(ui, scope);
            }
            Move::SelectAll => self.app.command("select-all", Value::Null),
            Move::Remove => {
                let trail = &self.trails[self.active];
                let shown = |stop: &Location| self.trails.iter().any(|trail| trail.here() == stop);
                let passed = trail.stops[..trail.at].iter().rev();
                if let Some(gone) = passed.filter(|stop| !shown(stop)).find_map(|stop| {
                    let path = stop.native_path()?;
                    (path != home()).then_some(path)
                }) {
                    let _ = fs::remove_dir_all(gone);
                }
            }
            Move::Add(at, name) => {
                let path = folder(at);
                if path.is_dir() {
                    put(&path.join(format!("one-{name}.txt")), b"new");
                } else {
                    grow(at);
                }
            }
            Move::Unlock => {
                self.take(&Move::Go(FOLDERS.len() as u8));
                self.ui().pane_mut().archive_password = Some(SECRET.into());
            }
            Move::Late => self.late(),
            Move::Settle => self.settle(),
        }
    }

    fn check(&self) {
        self.app.check("journey");
        let ui = &self.app.rt.state;
        prop_assert_eq!(ui.active_tab, self.active, "another tab became active");
        prop_assert_eq!(ui.tabs.len(), self.trails.len(), "tabs went missing");
        for (tab, trail) in ui.tabs.iter().zip(&self.trails) {
            let pane = tab.active_pane();
            prop_assert_eq!(pane.id, trail.pane, "the tabs changed places");
            for entry in pane.entries.iter() {
                let path = entry.path();
                prop_assert!(
                    !path.starts_with(Path::new(CELL).join(OUTSIDER)),
                    "a late answer was shown"
                );
                if let (Some(shown), None) = (trail.here().native_path(), &pane.search) {
                    prop_assert_eq!(path.parent(), Some(shown), "files from another folder");
                }
            }
        }
    }

    fn check_settled(&mut self) {
        let ui = self.ui();
        if ui.pane().search.is_some() || ui.pane().filter.is_some() {
            crate::actions::clear_search(ui);
        }
        ui.reload_current();
        self.settle();
        self.check();
        let here = self.trail().here().clone();
        if here.native_path().is_some() {
            let pane = self.app.rt.state.pane();
            let shown = Listing {
                location: here.clone(),
                entries: pane.entries.clone(),
                error: None,
            };
            prop_assert_eq!(
                names(&shown),
                names(&list(&here, ListOptions::default())),
                "the list differs from the disk"
            );
        }
    }
}

fn journey(steps: Vec<Move>) {
    furnish();
    (0..FOLDERS.len()).for_each(|at| grow(at as u8));
    let outside = Path::new(CELL).join(OUTSIDER);
    fs::create_dir_all(&outside).unwrap();
    put(&outside.join("one-outside.txt"), b"x");
    let mut app = App::new(true, None, 0);
    let start = place(0);
    app.rt.state.navigate(start.clone());
    let trail = {
        let pane = app.rt.state.pane();
        Trail {
            pane: pane.id,
            stops: pane.history.clone(),
            at: pane.history_index,
        }
    };
    let mut journey = Journey {
        app,
        trails: vec![trail],
        active: 0,
    };
    (0..TABS).for_each(|at| journey.take(&Move::Open(at)));
    for step in &steps {
        journey.take(step);
        journey.check();
        journey.app.frame(FRAMES[1]);
        journey.check();
    }
    journey.settle();
    journey.check();
    journey.check_settled();
}

#[test]
fn going_places_always_ends_in_the_right_one() {
    if !seal("fuzz::journey::going_places_always_ends_in_the_right_one") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    property(
        gens::vec(Move::arbitrary(), 1..=JOURNEY_STEPS),
        |_, steps| journey(steps),
    )
    .id("window-journey")
    .runs(JOURNEY_RUNS)
    .slow_case_ms(None)
    .failure_dir("none")
    .check();
}

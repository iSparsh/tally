use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::scenario::{self, ALL, MODES, Mode, Scenario, Tree, World, tree};
use crate::tracer::{self, Disk, Interruption, Outcome};

const ROLE: &str = "TALLY_INTERRUPTED_ROLE";
const SCENARIO: &str = "TALLY_INTERRUPTED_SCENARIO";
const MODE: &str = "TALLY_INTERRUPTED_MODE";
const HERE: &str = "TALLY_INTERRUPTED_HERE";
const THERE: &str = "TALLY_INTERRUPTED_THERE";
const WORK: &str = "work";
const RECOVER: &str = "recover";
const REPORT: &str = "report";
const OK: &str = "ok";
const OTHER_DRIVE: &str = "/dev/shm";
const FAILURES: [i32; 2] = [libc::EIO, libc::ENOSPC];
const RECOVERY_STRIDE: usize = 7;
const HIDDEN: &str = ".tally";
const PART: &str = ".part";

type Case = (Scenario, Mode);

struct Place {
    mode: Mode,
    _here: tempfile::TempDir,
    _there: Option<tempfile::TempDir>,
    world: World,
}

impl Place {
    fn new((scenario, mode): Case) -> Self {
        let here = tempfile::tempdir().unwrap();
        let there = scenario
            .crosses_drives()
            .then(|| tempfile::tempdir_in(OTHER_DRIVE).unwrap());
        let world = World {
            here: here.path().to_owned(),
            there: there.as_ref().unwrap_or(&here).path().to_owned(),
        };
        world.prepare(scenario);
        Self {
            mode,
            _here: here,
            _there: there,
            world,
        }
    }

    fn command(&self, scenario: Scenario, role: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env(ROLE, role)
            .env(SCENARIO, format!("{scenario:?}"))
            .env(MODE, format!("{:?}", self.mode))
            .env(HERE, &self.world.here)
            .env(THERE, &self.world.there)
            .env("TALLY_STATE_DIR", self.world.state())
            .env("TALLY_TRASH_DIR", self.world.trash())
            .env("GIO_USE_VFS", "local");
        command
    }
}

pub fn main() {
    if let Ok(role) = std::env::var(ROLE) {
        return play(&role);
    }
    let chosen: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let wanted = |scenario: &Scenario| {
        chosen.is_empty() || chosen.iter().any(|name| *name == format!("{scenario:?}"))
    };
    let cases = ALL
        .into_iter()
        .filter(wanted)
        .flat_map(|scenario| MODES.map(|mode| (scenario, mode)))
        .filter(|(scenario, mode)| *mode == Mode::Usual || scenario.writes_files());
    for case in cases {
        let calls = finishes_and_flushes(case);
        let expected = finished_tree(case);
        let trash = finished_trash(case);
        let killed = AtomicUsize::new(0);
        (0..calls).into_par_iter().for_each(|at| {
            killed.fetch_add(
                usize::from(survives_a_kill(case, at, &expected, &trash)),
                Ordering::Relaxed,
            );
        });
        assert_eq!(killed.into_inner(), calls, "{case:?} was not swept");
        let failures: Vec<(usize, i32)> = (0..calls)
            .flat_map(|at| FAILURES.map(|error| (at, error)))
            .collect();
        failures
            .par_iter()
            .for_each(|(at, error)| survives_a_failure(case, *at, *error, &expected));
        println!("{case:?}: {calls} kills, {} failures", failures.len());
    }
}

fn play(role: &str) {
    let folder = |name: &str| PathBuf::from(std::env::var_os(name).unwrap());
    let world = World {
        here: folder(HERE),
        there: folder(THERE),
    };
    let scenario = Scenario::named(&std::env::var(SCENARIO).unwrap());
    let named = std::env::var(MODE).unwrap();
    let mode = MODES
        .into_iter()
        .find(|mode| format!("{mode:?}") == named)
        .unwrap();
    if role == RECOVER {
        tracer::wait_for_tracer();
        scenario.recover(mode);
        tracer::finished();
        return;
    }
    let work = scenario.start(mode, &world);
    tracer::wait_for_tracer();
    let report = work();
    tracer::finished();
    let text = if report.ok() {
        OK.to_owned()
    } else {
        report
            .failed
            .iter()
            .map(|(_, why)| why.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    fs::write(world.here.join(REPORT), text).unwrap();
}

fn finishes_and_flushes(case: Case) -> usize {
    let (scenario, _) = case;
    let place = Place::new(case);
    let mut disk = Disk::new(place.world.sources(), place.world.results());
    let command = place.command(scenario, WORK);
    let watched = scenario.writes_before_removing().then_some(&mut disk);
    let Outcome {
        calls, finished, ..
    } = tracer::run_watched(command, Interruption::Nothing, watched).unwrap();
    assert!(finished && calls > 0);
    assert_eq!(report(&place.world), OK, "{scenario:?}");
    assert_eq!(place.world.unfinished(), 0, "{scenario:?}");
    calls
}

fn finished_tree(case: Case) -> [Tree; 2] {
    let (scenario, _) = case;
    let place = Place::new(case);
    tracer::run(place.command(scenario, WORK), Interruption::Nothing).unwrap();
    trees(&place.world)
}

fn finished_trash(case: Case) -> Tree {
    let (scenario, _) = case;
    let place = Place::new(case);
    tracer::run(place.command(scenario, WORK), Interruption::Nothing).unwrap();
    trash(&place.world)
}

fn trash(world: &World) -> Tree {
    tree(&world.trash())
        .into_iter()
        .filter(|(path, _)| !path.to_string_lossy().ends_with("-directorysizes"))
        .map(|(path, contents)| {
            let dated = path.extension().is_some_and(|kind| kind == "trashinfo");
            let kept = if dated {
                Vec::new()
            } else if path == Path::new("directorysizes") {
                without_dates(&contents)
            } else {
                contents
            };
            (path, kept)
        })
        .collect()
}

fn without_dates(sizes: &[u8]) -> Vec<u8> {
    String::from_utf8_lossy(sizes)
        .lines()
        .flat_map(|line| line.split(' ').enumerate())
        .filter(|(at, _)| *at != 1)
        .flat_map(|(_, word)| word.bytes().chain(*b" "))
        .collect()
}

fn report(world: &World) -> String {
    fs::read_to_string(world.here.join(REPORT)).unwrap()
}

fn trees(world: &World) -> [Tree; 2] {
    [tree(&world.sources()), tree(&world.results())]
}

fn staged(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        name.starts_with(HIDDEN) || name.ends_with(PART)
    })
}

fn whole(scenario: Scenario, world: &World, before: &[Tree; 2], expected: &[Tree; 2], when: &str) {
    let known: Vec<&Vec<u8>> = before
        .iter()
        .chain(expected)
        .flat_map(Tree::values)
        .collect();
    for (path, contents) in trees(world).iter().flatten() {
        assert!(
            staged(path) || known.contains(&contents) || contents == scenario::DRAFTED,
            "{scenario:?} left a torn file at {} {when}",
            path.display()
        );
    }
}

fn nothing_lost(scenario: Scenario, world: &World, before: &[Tree; 2], when: &str) {
    if scenario.deletes() {
        return;
    }
    let mut found: Vec<Vec<u8>> = trees(world)
        .into_iter()
        .chain([tree(&world.trash())])
        .flatten()
        .filter(|(path, _)| !staged(path))
        .map(|(_, contents)| contents)
        .collect();
    found.sort();
    for contents in scenario::originals() {
        assert!(
            found.binary_search(&contents).is_ok(),
            "{scenario:?} lost an original {when}: {}",
            String::from_utf8_lossy(&contents[..contents.len().min(20)])
        );
    }
    for (path, contents) in &before[1] {
        let there = world.results().join(path);
        let now = fs::read(&there).ok();
        let new = there.is_dir()
            || scenario::originals()
                .iter()
                .any(|new| Some(new) == now.as_ref());
        let replaced = scenario.replaces() && new;
        assert!(
            now.as_ref() == Some(contents) || replaced,
            "{scenario:?} lost {} {when}",
            path.display()
        );
    }
}

fn nothing_unfinished(scenario: Scenario, world: &World, when: &str) {
    for root in [world.sources(), world.results()] {
        for entry in walkdir::WalkDir::new(&root) {
            let path = entry.unwrap().into_path();
            assert!(
                !staged(path.strip_prefix(&root).unwrap()),
                "{scenario:?} left {} {when}",
                path.display()
            );
        }
    }
}

fn survives_a_kill(case: Case, at: usize, expected: &[Tree; 2], trashed: &Tree) -> bool {
    let (scenario, mode) = case;
    let place = Place::new(case);
    let world = &place.world;
    let before = trees(world);
    let outcome = tracer::run(place.command(scenario, WORK), Interruption::Kill(at)).unwrap();
    if outcome.finished {
        return false;
    }
    let when = format!("{mode:?} after a kill at call {at} ({:?})", outcome.hit);
    whole(scenario, world, &before, expected, &when);
    let again = Interruption::Kill(at / RECOVERY_STRIDE);
    tracer::run(place.command(scenario, RECOVER), again).unwrap();
    let when = format!("{when} and another during recovery");
    whole(scenario, world, &before, expected, &when);
    tracer::run(place.command(scenario, RECOVER), Interruption::Nothing).unwrap();
    whole(scenario, world, &before, expected, &when);
    nothing_lost(scenario, world, &before, &when);
    nothing_unfinished(scenario, world, &when);
    assert_eq!(world.unfinished(), 0, "{scenario:?} kept its record {when}");
    assert!(
        &trees(world) == expected && (scenario.replaces() || &trash(world) == trashed),
        "{scenario:?} ended differently {when}: {:?} {:?}",
        trees(world).map(|tree| tree.into_keys().collect::<Vec<_>>()),
        trash(world).keys(),
    );
    true
}

fn survives_a_failure(case: Case, at: usize, error: i32, expected: &[Tree; 2]) {
    let (scenario, mode) = case;
    let place = Place::new(case);
    let world = &place.world;
    let before = trees(world);
    let outcome =
        tracer::run(place.command(scenario, WORK), Interruption::Fail(at, error)).unwrap();
    let Some(call) = outcome.hit else {
        return;
    };
    let when = format!("{mode:?} after call {at} ({call}) failed with {error}");
    let told = report(world);
    whole(scenario, world, &before, expected, &when);
    if told == OK {
        assert_eq!(
            &trees(world),
            expected,
            "{scenario:?} claimed success {when}"
        );
    }
    if !told.contains(HIDDEN) && !told.contains(PART) {
        nothing_unfinished(scenario, world, &when);
        nothing_lost(scenario, world, &before, &when);
    }
}

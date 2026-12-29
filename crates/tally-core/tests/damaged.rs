mod own_home;
mod record;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use tally_core::agent::WindowDef;
use tally_core::config::Config;
use tally_core::journal::{self, Journal};
use tally_core::location::{Location, file_uri};
use tally_core::operations::OpContext;
use tally_core::session::Session;
use tally_core::state::State;
use tally_core::task::Task;
use tally_core::trash;
use tear_pbt::prelude::*;

use record::{checked, lines};

const TRASH: &str = "TALLY_TRASH_DIR";
const HIDDEN: &str = ".tally-0b2c5f0e-5a0c-4a39-9a11-3d1e8a0f4c21";
const PARKED: &str = ".tally-6f0f3a55-0f4e-4a51-8d5c-2b1f3f6f9e10";
const PART: &str = "clip.part";
const OTHER_PART: &str = "theirs.part";
const PRECIOUS: &str = "only copy";
const USER_FILES: [&str; 6] = ["one", "two", "trip/photo", "tally", ".hidden", OTHER_PART];
const USER_PATHS: [&str; 5] = ["one", "trip", "tally", ".hidden", "."];
const RUNS: usize = 1_500;
const ENDLESS: u64 = 1 << 40;

#[derive(Clone, Debug, Arbitrary)]
enum Damage {
    #[arbitrary(weight = 3)]
    Cut(u16),
    #[arbitrary(weight = 3)]
    Change(u16, u8),
    Remove(u16, u8),
    Insert(u16, u8),
    Repeat(u16, u8),
}

impl Damage {
    fn apply(&self, bytes: &mut Vec<u8>) {
        let at = |place: u16| usize::from(place) % bytes.len().max(1);
        match *self {
            Self::Cut(place) => {
                let place = at(place);
                bytes.truncate(place);
            }
            Self::Change(place, value) => {
                let place = at(place);
                if let Some(byte) = bytes.get_mut(place) {
                    *byte = value;
                }
            }
            Self::Remove(place, length) => {
                let start = at(place);
                let end = bytes.len().min(start + usize::from(length));
                bytes.drain(start..end);
            }
            Self::Insert(place, value) => {
                let place = at(place).min(bytes.len());
                bytes.insert(place, value);
            }
            Self::Repeat(place, length) => {
                let start = at(place);
                let end = bytes.len().min(start + usize::from(length));
                let piece = bytes[start..end].to_vec();
                bytes.splice(start..start, piece);
            }
        }
    }
}

fn damages() -> Gen<Vec<Damage>> {
    gens::vec(Damage::arbitrary(), 1..=3)
}

fn damage(path: &Path, damages: &[Damage]) {
    let mut bytes = fs::read(path).unwrap();
    for damage in damages {
        damage.apply(&mut bytes);
    }
    fs::write(path, bytes).unwrap();
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| (entry.path().to_owned(), fs::read(entry.path()).unwrap()))
        .collect()
}

#[test]
fn a_damaged_record_never_costs_a_file() {
    let misled = gens::usize_range(0..=3 * USER_PATHS.len());
    property((misled, damages()), |cx, (misled, damages)| {
        let dir = tempfile::tempdir().unwrap();
        let records = dir.path().join("records");
        let home = dir.path().join("home");
        fs::create_dir_all(home.join("trip")).unwrap();
        fs::create_dir(&records).unwrap();
        for name in USER_FILES {
            fs::write(home.join(name), name).unwrap();
        }
        let before = files(&home);
        fs::create_dir(home.join(HIDDEN)).unwrap();
        fs::write(home.join(HIDDEN).join("item"), "half a copy").unwrap();
        fs::write(home.join(PARKED), PRECIOUS).unwrap();
        fs::write(home.join(PART), "half a copy").unwrap();
        let journal = Journal::begin_in(
            &records,
            &Task::Copy {
                paths: vec![home.join("one"), home.join("two")],
                dest: home.join("trip"),
            },
        )
        .unwrap();
        journal
            .parked(&home.join("renamed"), &home.join(PARKED))
            .unwrap();
        journal.done(&home.join("one")).unwrap();
        journal.flushed().unwrap();
        journal.leave();
        let record = fs::read_dir(&records).unwrap().next().unwrap().unwrap();
        let mut lines = lines(&fs::read_to_string(record.path()).unwrap());
        for (name, claim) in [(PART, "\"Name\""), (OTHER_PART, "\"Empty\"")] {
            let path = file_uri(&home.join(name));
            lines.push(format!(
                r#"{{"Partial":{{"path":"{path}","source":"{path}","claim":{claim},"mount":null}}}}"#
            ));
        }
        lines.push(format!(r#"{{"Stage":"{}"}}"#, file_uri(&home.join(HIDDEN))));
        if let Some(user) = USER_PATHS.get(misled / 3) {
            cx.collect("points at a user file");
            let hidden = [HIDDEN, PARKED, PART][misled % 3];
            for line in &mut lines {
                *line = line.replace(hidden, user);
            }
            let text = if misled % 2 == 0 {
                checked(&lines)
            } else {
                lines[0] = lines[0].replacen("\"version\":4", "\"version\":3", 1);
                lines.remove(1);
                lines.join("\n") + "\n"
            };
            fs::write(record.path(), text).unwrap();
            prop_assert_eq!(journal::unfinished_in(&records).len(), 1);
        } else {
            fs::write(record.path(), checked(&lines)).unwrap();
            damage(&record.path(), &damages);
        }

        for record in journal::unfinished_in(&records) {
            let _ = record.clean();
            record.forget();
        }

        let after = files(&home);
        for (path, contents) in &before {
            prop_assert_eq!(after.get(path), Some(contents), "{}", path.display());
        }
        prop_assert!(
            files(dir.path())
                .values()
                .any(|contents| contents == PRECIOUS.as_bytes()),
            "a renamed file was lost"
        );
    })
    .id("a_damaged_record_never_costs_a_file")
    .runs(RUNS)
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}

#[test]
fn an_endless_record_still_gives_back_what_it_noted_first() {
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    fs::create_dir(&records).unwrap();
    let task = Task::Copy {
        paths: vec![dir.path().join("one"), dir.path().join("two")],
        dest: dir.path().to_owned(),
    };
    let journal = Journal::begin_in(&records, &task).unwrap();
    let parked = dir.path().join(PARKED);
    fs::write(&parked, PRECIOUS).unwrap();
    journal
        .parked(&dir.path().join("renamed"), &parked)
        .unwrap();
    journal.leave();
    let record = fs::read_dir(&records).unwrap().next().unwrap().unwrap();
    let file = fs::File::options().write(true).open(record.path()).unwrap();
    file.set_len(ENDLESS).unwrap();
    drop(file);

    let found = journal::unfinished_in(&records).remove(0);
    assert_eq!(found.left, 2);
    found.clean().unwrap();
    let kept = fs::read(dir.path().join("renamed")).unwrap();
    assert_eq!(kept, PRECIOUS.as_bytes());
}

#[test]
fn a_damaged_trash_record_never_costs_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("trash");
    fs::create_dir(&root).unwrap();
    unsafe { std::env::set_var(TRASH, &root) };
    property(damages(), |_, damages| {
        let home = tempfile::tempdir_in(dir.path()).unwrap();
        let path = home.path().join("letter 100%");
        fs::write(&path, PRECIOUS).unwrap();
        let report = trash::trash_paths(std::slice::from_ref(&path), &OpContext::default());
        let item = report.trashed[0].clone();
        damage(&item.info_path, &damages);

        for item in trash::list_items().unwrap() {
            if item
                .original_path
                .parent()
                .is_some_and(|folder| folder.starts_with(dir.path()))
            {
                let _ = trash::restore(&[item]);
            }
        }

        let kept: Vec<_> = files(dir.path())
            .into_iter()
            .filter(|(_, contents)| contents == PRECIOUS.as_bytes())
            .collect();
        prop_assert_eq!(kept.len(), 1, "{kept:?}");
        for (path, _) in kept {
            fs::remove_file(path).unwrap();
        }
    })
    .id("a_damaged_trash_record_never_costs_a_file")
    .runs(RUNS)
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}

#[test]
fn damaged_settings_always_load() {
    property(damages(), |_, damages| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");

        Config::default().save_to(&path).unwrap();
        damage(&path, &damages);
        let text = fs::read(&path).unwrap();
        let loaded = Config::load_from(&path);
        prop_assert_eq!(
            fs::read(&path).unwrap(),
            text,
            "loading changed the settings"
        );
        if loaded.error.is_none() {
            loaded.config.save_to(&path).unwrap();
            let again = Config::load_from(&path);
            prop_assert!(again.error.is_none(), "{:?}", again.error);
        }

        let mut state = State::default();
        state.remember_location(&Location::home(), 4);
        state.save_to(&path).unwrap();
        damage(&path, &damages);
        State::load_from(&path).save_to(&path).unwrap();

        Session::running(vec![WindowDef::single("~/a b")])
            .save_to(&path)
            .unwrap();
        damage(&path, &damages);
        let _ = Session::take_from(&path);
        prop_assert!(!path.exists(), "a damaged session would be read again");
    })
    .id("damaged_settings_always_load")
    .runs(RUNS)
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}

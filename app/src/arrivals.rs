use std::path::{Path, PathBuf};

use tally_core::operations::OpReport;

use crate::state::{Pane, Ui};

pub struct Arrival {
    job: u64,
    pane: u64,
    folder: PathBuf,
    cursor: Option<PathBuf>,
    selected: usize,
    earlier: Vec<PathBuf>,
    pub then_rename: bool,
}

impl Arrival {
    fn untouched(&self, pane: &Pane) -> bool {
        let same_place = pane.location.transfer_destination().as_ref() == Some(&self.folder);
        let typing = pane.search.is_some() || pane.filter.is_some() || !pane.query.is_empty();
        same_place
            && !typing
            && if pane.pending_selection.is_empty() {
                pane.cursor == self.cursor && pane.selection.len() == self.selected
            } else {
                pane.pending_selection == self.earlier
            }
    }
}

pub fn expect(ui: &mut Ui, job: u64, landing: &[&Path]) {
    if ui.chooser.is_some() {
        return;
    }
    let shown = ui.pane();
    let found = std::iter::once(shown)
        .chain(&ui.tabs[ui.active_tab].panes)
        .find_map(|pane| {
            let folder = pane.location.transfer_destination()?;
            landing
                .contains(&folder.as_path())
                .then_some((pane, folder))
        });
    let Some((pane, folder)) = found else { return };
    let arrival = Arrival {
        job,
        pane: pane.id,
        folder,
        cursor: pane.cursor.clone(),
        selected: pane.selection.len(),
        earlier: pane.pending_selection.clone(),
        then_rename: false,
    };
    ui.arrivals.push(arrival);
}

pub fn forget(ui: &mut Ui, job: u64) {
    ui.arrivals.retain(|arrival| arrival.job != job);
}

pub fn select(ui: &mut Ui, job: u64, report: &OpReport) {
    let Some(at) = ui.arrivals.iter().position(|arrival| arrival.job == job) else {
        return;
    };
    let arrival = ui.arrivals.remove(at);
    if report.cancelled || ui.inline_edit.is_some() || ui.location_edit.is_some() {
        return;
    }
    let Some(pane) = ui.tabs[ui.active_tab]
        .panes
        .iter_mut()
        .find(|pane| pane.id == arrival.pane)
    else {
        return;
    };
    if !arrival.untouched(pane) {
        return;
    }
    let mut new: Vec<PathBuf> = report
        .created
        .iter()
        .chain(
            [&report.copied, &report.moved, &report.completed]
                .into_iter()
                .flatten()
                .map(|(_, to)| to),
        )
        .filter_map(|path| {
            let name = path.strip_prefix(&arrival.folder).ok()?.iter().next()?;
            let hidden = name.as_encoded_bytes().starts_with(b".");
            (pane.show_hidden || !hidden).then(|| arrival.folder.join(name))
        })
        .collect();
    if new.is_empty() {
        return;
    }
    new.extend(arrival.earlier.iter().cloned());
    new.sort();
    new.dedup();
    for other in &mut ui.arrivals {
        if other.pane == pane.id && other.untouched(pane) {
            other.earlier.clone_from(&new);
            other.cursor = new.first().cloned();
            other.selected = new.len();
        }
    }
    if arrival.then_rename {
        ui.name_next = new.first().cloned();
    }
    pane.pending_selection = new;
}

pub fn expect_to_name(ui: &mut Ui, job: u64, folder: &Path) {
    expect(ui, job, &[folder]);
    if let Some(arrival) = ui.arrivals.iter_mut().find(|arrival| arrival.job == job) {
        arrival.then_rename = true;
    }
}

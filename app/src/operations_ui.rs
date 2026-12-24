use std::time::{Duration, Instant};

use rune::{Cursor, El, Icon, ScrollSpec, col, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Divider, Kit, Placement,
    Popover, Progress, Toast,
};
use tally_core::entry::format_size;
use tally_core::journal::{Kind, Unfinished};
use tally_core::operations::{Conflict, OpReport};

use crate::actions;
use crate::depth;
use crate::diagnostics::shown_name;
use crate::lucide;
use crate::services::JobView;
use crate::state::{OperationsAnchor, Ui};

pub const TOOLBAR_POPOVER_KEY: &str = "operations-toolbar";
pub const SIDEBAR_POPOVER_KEY: &str = "operations-sidebar";

const OPERATIONS_WIDTH: f32 = 360.0;
const OPERATIONS_LIST_MAX: f32 = 280.0;
const OPERATIONS_GAP: f32 = 8.0;
const OPERATIONS_PADDING: f32 = 12.0;
const JOB_LIST_GAP: f32 = 8.0;
const JOB_ROW_GAP: f32 = 4.0;
const SIDEBAR_CARD_PAD: f32 = 8.0;
const SIDEBAR_CARD_GAP: f32 = 4.0;
const SIDEBAR_HEADER_GAP: f32 = 8.0;
const SIDEBAR_ICON_SIZE: f32 = 14.0;
const SHOWN_AFTER: Duration = Duration::from_millis(400);
const LINGER: Duration = Duration::from_secs(4);
const PACE_EVERY: Duration = Duration::from_millis(500);
const PACE_WEIGHT: f64 = 0.3;
const PACE_SAMPLES: u32 = 4;
const STALLED_AFTER: Duration = Duration::from_secs(8);
const SEE_PROGRESS: &str = "Open Tally to see progress";
const UNFINISHED_SHOWN: usize = 2;
const CANCELLED_LEAD: &str = "Cancelled · ";
const MAX_RUNNING_PERCENT: u8 = 99;
const MAX_RUNNING_FRACTION: f32 = 0.99;

#[derive(Clone, Debug)]
pub struct Pace {
    at: Instant,
    bytes: u64,
    rate: f64,
    samples: u32,
}

impl Pace {
    pub fn follow(pace: &mut Option<Self>, progress: &tally_core::operations::Progress) {
        let now = Instant::now();
        let bytes = progress.done_bytes;
        let Some(last) = pace.as_mut().filter(|last| bytes >= last.bytes) else {
            *pace = Some(Self {
                at: now,
                bytes,
                rate: 0.0,
                samples: 0,
            });
            return;
        };
        let passed = now - last.at;
        if passed < PACE_EVERY {
            return;
        }
        let rate = (bytes - last.bytes) as f64 / passed.as_secs_f64();
        last.rate = if last.samples == 0 {
            rate
        } else {
            last.rate + PACE_WEIGHT * (rate - last.rate)
        };
        last.at = now;
        last.bytes = bytes;
        last.samples = last.samples.saturating_add(1);
    }

    fn left(&self, progress: &tally_core::operations::Progress) -> Option<String> {
        if self.samples < PACE_SAMPLES || self.rate < 1.0 {
            return None;
        }
        let bytes = progress.total_bytes.checked_sub(progress.done_bytes)?;
        let seconds = (bytes as f64 / self.rate).ceil() as u64;
        Some(match seconds {
            0..60 => format!("{} s left", seconds.max(1)),
            60..3600 => format!("{} min left", seconds.div_ceil(60)),
            _ => format!("{} h left", seconds.div_ceil(3600)),
        })
    }
}

impl JobView {
    pub fn shown(&self) -> bool {
        let long = self
            .started
            .is_none_or(|started| self.ended.unwrap_or_else(Instant::now) - started >= SHOWN_AFTER);
        long && (self.running || self.ended.is_some_and(|ended| ended.elapsed() < LINGER))
    }

    fn stalled(&self) -> bool {
        self.running && !self.paused && self.heard.is_some_and(|at| at.elapsed() >= STALLED_AFTER)
    }

    fn moving(&self) -> bool {
        self.running && !self.paused && !self.queued && self.shown() && !self.stalled()
    }

    fn changes_in(&self) -> Option<Duration> {
        if self.running {
            let shown = self
                .started
                .and_then(|at| SHOWN_AFTER.checked_sub(at.elapsed()));
            let stalled = self
                .heard
                .filter(|_| !self.paused)
                .and_then(|at| STALLED_AFTER.checked_sub(at.elapsed()));
            return shown.into_iter().chain(stalled).min();
        }
        LINGER
            .checked_sub(self.ended?.elapsed())
            .filter(|_| self.shown())
    }
}

pub fn poll(s: &mut Ui, tx: &mut rune::Tx) -> bool {
    let next = s.jobs.iter().filter_map(JobView::changes_in).min();
    if let Some(next) = next {
        tx.wake_after(next);
    }
    let shown: Vec<_> = s
        .jobs
        .iter()
        .map(|job| (job.shown(), job.stalled()))
        .collect();
    s.services
        .stay_awake(s.id, s.jobs.iter().any(JobView::moving));
    let changed = shown != s.jobs_shown;
    s.jobs_shown = shown;
    changed
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JobPhase {
    Queued,
    Preparing,
    Running {
        fraction: f32,
        percent: u8,
    },
    Paused {
        fraction: Option<f32>,
        percent: Option<u8>,
    },
    Finishing,
    Cancelling,
    Completed,
    Cancelled,
    Failed {
        count: usize,
    },
}

pub fn job_phase(job: &JobView, cancelling: bool) -> JobPhase {
    if !job.running {
        if let Some(report) = &job.report {
            if !report.failed.is_empty() {
                return JobPhase::Failed {
                    count: report.failed.len(),
                };
            }
            if report.cancelled {
                return JobPhase::Cancelled;
            }
            return JobPhase::Completed;
        }
        return JobPhase::Completed;
    }
    if cancelling {
        return JobPhase::Cancelling;
    }
    let p = &job.progress;
    let (done, total) = if p.total_bytes > 0 {
        (p.done_bytes, p.total_bytes)
    } else {
        (p.done_items, p.total_items)
    };
    let progress = running_progress(done, total);
    if job.paused {
        let (fraction, percent) = progress.unzip();
        return JobPhase::Paused { fraction, percent };
    }
    if job.queued {
        return JobPhase::Queued;
    }
    match progress {
        None => JobPhase::Preparing,
        Some(_) if done >= total => JobPhase::Finishing,
        Some((fraction, percent)) => JobPhase::Running { fraction, percent },
    }
}

fn running_progress(done: u64, total: u64) -> Option<(f32, u8)> {
    let percent = (u128::from(done) * 100)
        .checked_div(u128::from(total))?
        .min(u128::from(MAX_RUNNING_PERCENT)) as u8;
    let fraction = (done as f64 / total as f64).min(f64::from(MAX_RUNNING_FRACTION)) as f32;
    Some((fraction, percent))
}

pub fn progress_bar_value(phase: JobPhase) -> Option<f32> {
    match phase {
        JobPhase::Running { fraction, .. } => Some(fraction),
        JobPhase::Paused { fraction, .. } => Some(fraction.unwrap_or(0.0)),
        JobPhase::Queued => Some(0.0),
        JobPhase::Completed | JobPhase::Failed { .. } => Some(1.0),
        JobPhase::Cancelled => None,
        JobPhase::Preparing | JobPhase::Finishing | JobPhase::Cancelling => None,
    }
}

pub fn job_summary(job: &JobView, phase: JobPhase) -> String {
    let p = &job.progress;
    match phase {
        JobPhase::Cancelling => "Cancelling…".into(),
        JobPhase::Finishing => {
            if p.total_bytes > 0 {
                format!("Finishing… · {}", format_size(p.total_bytes))
            } else {
                "Finishing…".into()
            }
        }
        JobPhase::Paused { percent, .. } => match percent {
            Some(pct) => format!("Paused · {pct}%"),
            None => "Paused".into(),
        },
        JobPhase::Running { percent, .. } => {
            if p.total_bytes > 0 {
                format!(
                    "{percent}% · {} / {}",
                    format_size(p.done_bytes),
                    format_size(p.total_bytes)
                )
            } else {
                format!("{} / {}", p.done_items, p.total_items)
            }
        }
        JobPhase::Queued => "Queued".into(),
        JobPhase::Preparing => {
            if p.done_bytes > 0 {
                format!("Preparing… · {}", format_size(p.done_bytes))
            } else {
                "Preparing…".into()
            }
        }
        JobPhase::Failed { count } => format!("{count} failed"),
        JobPhase::Cancelled => "Cancelled".into(),
        JobPhase::Completed => match &job.report {
            Some(report) if report.bytes > 0 => {
                format!("{} · {}", report.summary(), format_size(report.bytes))
            }
            Some(report) => report.summary(),
            None => "Done".into(),
        },
    }
}

pub fn compact_status(phase: JobPhase) -> String {
    match phase {
        JobPhase::Cancelling => "Cancelling…".into(),
        JobPhase::Finishing => "Finishing…".into(),
        JobPhase::Paused { .. } => "Paused".into(),
        JobPhase::Running { percent, .. } => format!("{percent}%"),
        JobPhase::Queued => "Queued".into(),
        JobPhase::Preparing => "Preparing…".into(),
        JobPhase::Failed { .. } => "Failed".into(),
        JobPhase::Cancelled => "Cancelled".into(),
        JobPhase::Completed => "Done".into(),
    }
}

fn active_verb(label: &str) -> String {
    match label {
        "Copy" => "Copying".into(),
        "Move" => "Moving".into(),
        "Extract" => "Extracting".into(),
        "Compress" => "Compressing".into(),
        "Delete" => "Deleting".into(),
        "Move to Trash" | "Trash" => "Moving to Trash".into(),
        "Empty Trash" => "Emptying Trash".into(),
        other => other.to_string(),
    }
}

fn job_icon(label: &str) -> &'static Icon {
    match label {
        "Copy" => &lucide::COPY,
        "Move" => &lucide::ARROW_LEFT_RIGHT,
        "Extract" | "Compress" => &lucide::ARCHIVE,
        "Delete" | "Move to Trash" | "Trash" | "Empty Trash" => &lucide::TRASH_2,
        _ => &lucide::LIST_CHECKS,
    }
}

fn current_item_name(job: &JobView) -> Option<String> {
    let current = &job.progress.current;
    current.file_name().map(|_| shown_name(current))
}

fn waiting_for(job: &JobView) -> String {
    match &job.destination {
        Some(folder) => format!("Waiting for “{}”…", shown_name(folder)),
        None => "Waiting for the drive…".into(),
    }
}

fn sidebar_detail(job: &JobView, phase: JobPhase) -> Option<String> {
    let current = current_item_name(job);
    let p = &job.progress;
    let moving = matches!(phase, JobPhase::Running { .. } | JobPhase::Preparing);
    if moving && job.stalled() {
        return Some(waiting_for(job));
    }
    match phase {
        JobPhase::Cancelling => Some("Stopping operation…".into()),
        JobPhase::Finishing => Some("Finishing writes…".into()),
        JobPhase::Running { .. } | JobPhase::Paused { .. } => {
            if p.total_bytes > 0 {
                let sizes = format!(
                    "{} / {}",
                    format_size(p.done_bytes),
                    format_size(p.total_bytes)
                );
                let left = job
                    .pace
                    .as_ref()
                    .filter(|_| !job.paused)
                    .and_then(|pace| pace.left(p));
                Some(match left {
                    Some(left) => format!("{sizes} · {left}"),
                    None => sizes,
                })
            } else if p.total_items > 0 {
                Some(format!("{} / {} items", p.done_items, p.total_items))
            } else {
                current
            }
        }
        JobPhase::Queued | JobPhase::Preparing => current,
        JobPhase::Cancelled => job.report.as_deref().and_then(after_cancelled),
        JobPhase::Failed { .. } | JobPhase::Completed => job.report.as_ref().map(|r| r.summary()),
    }
}

struct IndicatorModel {
    icon: &'static Icon,
    title: String,
    status: String,
    detail: Option<String>,
    bar_value: Option<f32>,
    a11y_label: String,
    failed: bool,
    stopped: bool,
}

fn build_indicator_model(s: &Ui) -> Option<IndicatorModel> {
    let active: Vec<&JobView> = s
        .jobs
        .iter()
        .filter(|job| job.running && job.shown())
        .collect();
    if active.is_empty() {
        let inspected = s.operations_open && s.operations_anchor == OperationsAnchor::Sidebar;
        let latest = s
            .jobs
            .iter()
            .rfind(|job| job.shown())
            .or_else(|| s.jobs.last().filter(|_| inspected))?;
        let phase = job_phase(latest, false);
        let status = compact_status(phase);
        let title = latest.label.clone();
        let a11y_label = format!("{title}, {status}");
        return Some(IndicatorModel {
            icon: if phase == JobPhase::Completed {
                &lucide::CHECK
            } else {
                job_icon(&latest.label)
            },
            title,
            status,
            detail: sidebar_detail(latest, phase),
            bar_value: progress_bar_value(phase),
            a11y_label,
            failed: matches!(phase, JobPhase::Failed { .. }),
            stopped: phase == JobPhase::Cancelled,
        });
    }
    if active.len() == 1 {
        let job = active[0];
        let phase = job_phase(job, s.cancelling_jobs.contains(&job.id));
        let title = active_verb(&job.label);
        let status = compact_status(phase);
        let a11y_label = format!("{title}, {status}");
        return Some(IndicatorModel {
            icon: job_icon(&job.label),
            title,
            status,
            detail: sidebar_detail(job, phase),
            bar_value: progress_bar_value(phase),
            a11y_label,
            failed: false,
            stopped: false,
        });
    }
    let queued = active.iter().filter(|job| job.queued).count();
    let current = active
        .iter()
        .copied()
        .find(|job| !job.queued)
        .unwrap_or(active[0]);
    let phase = job_phase(current, s.cancelling_jobs.contains(&current.id));
    let status = compact_status(phase);
    let bar_value = progress_bar_value(phase);
    let detail = if queued > 0 && queued < active.len() {
        Some(format!("{} · {queued} queued", current.label))
    } else {
        sidebar_detail(current, phase)
    };
    let title = format!("{} operations", active.len());
    let a11y_label = format!("{title}, {status}");
    Some(IndicatorModel {
        icon: &lucide::LIST_CHECKS,
        title,
        status,
        detail,
        bar_value,
        a11y_label,
        failed: false,
        stopped: false,
    })
}

pub fn sidebar_indicator(s: &Ui, k: &Kit) -> Option<El> {
    let model = build_indicator_model(s)?;
    let open = s.operations_open && s.operations_anchor == OperationsAnchor::Sidebar;
    let icon_color = if model.failed {
        k.c.danger.icon
    } else {
        k.c.icon_base
    };
    let surface_fill = if open {
        if k.dark { k.c.layer_02 } else { k.c.layer_01 }
    } else if k.dark {
        k.c.layer_01
    } else {
        k.c.bg_base
    };
    let mut card =
        col()
            .key("sidebar-operations-card")
            .role("button")
            .label(model.a11y_label)
            .focusable(true)
            .press_on_return()
            .w_full()
            .padding(SIDEBAR_CARD_PAD)
            .gap(SIDEBAR_CARD_GAP)
            .radius(k.radius.md)
            .fill(surface_fill)
            .hover(k.c.hover)
            .cursor(Cursor::Pointer)
            .help("Inspect active file operations")
            .on_press(|s: &mut Ui| {
                if s.operations_open && s.operations_anchor == OperationsAnchor::Sidebar {
                    s.operations_open = false;
                } else {
                    s.operations_anchor = OperationsAnchor::Sidebar;
                    s.operations_open = true;
                }
            })
            .child(
                row()
                    .w_full()
                    .gap(SIDEBAR_HEADER_GAP)
                    .items_center()
                    .child(rune::icon(model.icon, SIDEBAR_ICON_SIZE).color(icon_color))
                    .child(
                        text(model.title.clone())
                            .font(k.ty.text_small_medium)
                            .color(k.c.text_base)
                            .truncate()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0),
                    )
                    .child(text(model.status.clone()).font(k.ty.text_xsmall).color(
                        if model.failed {
                            k.c.danger.fg
                        } else {
                            k.c.text_muted
                        },
                    )),
            );
    if !model.stopped {
        card = card.child(
            Progress::new(model.bar_value)
                .value_text(model.status)
                .build(k)
                .label(model.title),
        );
    }
    if let Some(detail) = model.detail {
        card = card.child(
            text(detail)
                .font(k.ty.text_xsmall)
                .color(k.c.text_faint)
                .truncate_middle()
                .w_full()
                .min_w(0.0),
        );
    }
    let card = k.focus_ring(depth::raised(k, card), 2.0, 2.0);
    Some(
        Popover::new(SIDEBAR_POPOVER_KEY)
            .trigger(card)
            .open(open)
            .build_trigger(k),
    )
}

pub fn tracker(s: &Ui, k: &Kit) -> Option<El> {
    let model = build_indicator_model(s)?;
    let color = if model.failed {
        k.c.danger.icon
    } else {
        k.c.icon_base
    };
    let status = match model.detail {
        Some(detail) => format!("{} · {detail}", model.status),
        None => model.status,
    };
    let mut toast = Toast::new("operation-tracker", model.title)
        .description(status)
        .lead(rune::icon(model.icon, SIDEBAR_ICON_SIZE).color(color))
        .action(k, "Show", false, |s: &mut Ui, _| {
            s.operations_anchor = OperationsAnchor::Toolbar;
            s.operations_open = true;
        });
    if let Some(fraction) = model.bar_value {
        toast = toast.progress(fraction);
    }
    Some(toast.build(k))
}

pub fn broken_settings(s: &Ui, k: &Kit) -> Option<El> {
    let error = s.services.config_error()?;
    Some(
        Toast::new("broken-settings", "Settings file has a mistake")
            .description(error)
            .lead(rune::icon(&lucide::CIRCLE_X, SIDEBAR_ICON_SIZE).color(k.c.danger.icon))
            .action(k, "Open File", true, |s: &mut Ui, _| {
                let path = tally_core::config::Config::path();
                actions::open_entry(s, path, Default::default());
            })
            .action(k, "Use Defaults", true, |s: &mut Ui, _| {
                s.services.replace_config();
            })
            .build(k),
    )
}

pub fn unfinished(s: &Ui, k: &Kit) -> Vec<El> {
    s.unfinished
        .iter()
        .take(UNFINISHED_SHOWN)
        .enumerate()
        .map(|(index, record)| {
            let label = actions::kind_label(record.task.kind());
            Toast::new(
                format!("unfinished-{index}"),
                format!("{label} didn’t finish"),
            )
            .description(unfinished_detail(record))
            .lead(rune::icon(&lucide::HISTORY, SIDEBAR_ICON_SIZE).color(k.c.warning.icon))
            .on_close(move |s: &mut Ui| {
                if index < s.unfinished.len() {
                    actions::dismiss_unfinished(s, index);
                }
            })
            .action(k, "Continue", true, move |s: &mut Ui, _| {
                if index < s.unfinished.len() {
                    let record = s.unfinished.remove(index);
                    actions::resume(s, record);
                }
            })
            .build(k)
        })
        .collect()
}

fn unfinished_detail(record: &Unfinished) -> String {
    let left = match record.task.items().as_slice() {
        [only] => format!("“{}”", shown_name(only)),
        _ => format!("{} of {} items left", record.left, record.total),
    };
    let folder = record.task.destination().map(shown_name);
    match (record.task.kind(), folder) {
        (Kind::Copy | Kind::Move, Some(folder)) => format!("{left} for “{folder}”"),
        (Kind::Extract, Some(folder)) => format!("Some files are already in “{folder}”"),
        (Kind::Compress, Some(folder)) => format!("The archive isn’t in “{folder}” yet"),
        (Kind::Undo | Kind::Redo | Kind::History, _) => "Some items are still to do".into(),
        _ => left,
    }
}

pub fn background_notice(s: &Ui) -> Option<(String, String)> {
    let mut running = s.jobs.iter().filter(|job| job.running);
    let first = running.next()?;
    let title = match running.count() {
        0 => return Some(alone_notice(&first.label)),
        more => format!("{} operations in the background", more + 1),
    };
    Some((title, SEE_PROGRESS.into()))
}

pub fn alone_notice(label: &str) -> (String, String) {
    let title = format!("{} in the background", active_verb(label));
    (title, SEE_PROGRESS.into())
}

pub fn question_notice(conflict: &Conflict) -> (String, String) {
    (
        "Tally needs an answer".into(),
        format!(
            "“{}” already exists in “{}”",
            shown_name(&conflict.destination),
            conflict
                .destination
                .parent()
                .map(shown_name)
                .unwrap_or_default()
        ),
    )
}

pub fn finished_notice(label: &str, report: &OpReport) -> (String, String) {
    let title = if !report.failed.is_empty() {
        format!("{label} didn’t finish")
    } else if report.cancelled {
        format!("{label} cancelled")
    } else {
        format!("{label} finished")
    };
    let detail = if report.cancelled && report.failed.is_empty() {
        after_cancelled(report).unwrap_or_default()
    } else {
        report.summary()
    };
    (title, detail)
}

fn after_cancelled(report: &OpReport) -> Option<String> {
    Some(report.summary().strip_prefix(CANCELLED_LEAD)?.to_owned())
}

fn phase_status(k: &Kit, phase: JobPhase, summary: String) -> El {
    match phase {
        JobPhase::Queued => Badge::new(summary).variant(BadgeVariant::Subtle).build(k),
        JobPhase::Paused { .. } => Badge::new(summary).variant(BadgeVariant::Warning).build(k),
        JobPhase::Failed { .. } => Badge::new(summary).variant(BadgeVariant::Danger).build(k),
        _ => text(summary).font(k.ty.text_xsmall).color(k.c.text_muted),
    }
}

pub fn overlay(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    if !s.operations_open {
        return;
    }
    let sidebar_has_anchor =
        s.sidebar_open && s.chooser.is_none() && build_indicator_model(s).is_some();
    let (popover_key, placement) = match s.operations_anchor {
        OperationsAnchor::Sidebar if sidebar_has_anchor => {
            (SIDEBAR_POPOVER_KEY, Placement::TopStart)
        }
        _ => (TOOLBAR_POPOVER_KEY, Placement::BottomEnd),
    };
    let mut body = col().w_full().gap(OPERATIONS_GAP);
    if s.jobs.is_empty() {
        body = body.child(
            text("No file operations yet")
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    }
    let mut job_list = col()
        .role("list")
        .label("File operations")
        .w_full()
        .gap(JOB_LIST_GAP)
        .max_h(OPERATIONS_LIST_MAX)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    for (index, job) in s.jobs.iter().rev().enumerate() {
        if index > 0 {
            job_list = job_list.child(Divider::horizontal().build(k));
        }
        let id = job.id;
        let running = job.running;
        let paused = job.paused;
        let cancelling = s.cancelling_jobs.contains(&id);
        let phase = job_phase(job, cancelling);
        let summary = job_summary(job, phase);
        let bar_value = progress_bar_value(phase);
        let failed = matches!(phase, JobPhase::Failed { .. });
        let mut item = col()
            .key(format!("operation-job-{id}"))
            .role("listitem")
            .label(format!("{}, {}", job.label, summary))
            .w_full()
            .gap(JOB_ROW_GAP)
            .child(
                row()
                    .w_full()
                    .gap(OPERATIONS_GAP)
                    .justify_between()
                    .items_center()
                    .child(
                        row()
                            .gap(SIDEBAR_HEADER_GAP)
                            .items_center()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .child(rune::icon(job_icon(&job.label), SIDEBAR_ICON_SIZE).color(
                                if failed {
                                    k.c.danger.icon
                                } else {
                                    k.c.icon_muted
                                },
                            ))
                            .child(
                                text(job.label.clone())
                                    .font(k.ty.text_small_medium)
                                    .color(k.c.text_base)
                                    .truncate()
                                    .shrink()
                                    .min_w(0.0),
                            ),
                    )
                    .child(phase_status(k, phase, summary.clone())),
            );
        if phase != JobPhase::Cancelled && (!failed || job.diagnostic.is_none()) {
            item = item.child(
                Progress::new(bar_value)
                    .value_text(summary)
                    .build(k)
                    .label(job.label.clone()),
            );
        }
        if running && let Some(current) = current_item_name(job) {
            item = item.child(
                text(current)
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .truncate_middle()
                    .w_full()
                    .min_w(0.0),
            );
        }
        if running {
            let controls = row()
                .gap(JOB_ROW_GAP)
                .justify_end()
                .child(
                    Button::new(if paused { "Resume" } else { "Pause" })
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .disabled(cancelling)
                        .on_press(move |s: &mut Ui| {
                            if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                                job.paused = !job.paused;
                                job.heard = Some(Instant::now());
                                s.services.pause_operation(id, job.paused);
                            }
                        })
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE),
                )
                .child(
                    Button::new(if cancelling {
                        "Cancelling…"
                    } else {
                        "Cancel"
                    })
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .disabled(cancelling)
                    .on_press(move |s: &mut Ui| {
                        actions::cancel_job(s, id);
                    })
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE),
                );
            item = item.child(controls);
        } else if let Some(diagnostic) = job.diagnostic.clone() {
            let mut callout = Callout::danger().hide_icon();
            if !diagnostic.summary.is_empty() && diagnostic.summary != diagnostic.title {
                callout = callout.child(
                    text(crate::diagnostics::plain_cause(&diagnostic.summary))
                        .font(k.ty.text_small)
                        .color(k.c.text_base)
                        .wrap_anywhere()
                        .w_full(),
                );
            } else {
                callout = callout.description(diagnostic.title.clone());
            }
            if let Some(retry) = job.report.as_ref().and_then(|report| report.again.clone()) {
                callout = callout.action(
                    Button::new("Try Again")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| {
                            actions::try_again(s, id, (*retry).clone());
                        })
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE),
                );
            }
            callout = callout.action(
                Button::new("More Info")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut Ui| {
                        actions::open_error_report(s, diagnostic.clone());
                    })
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE),
            );
            item = item.child(callout.build(k));
        }
        job_list = job_list.child(item);
    }
    body = body.child(job_list);
    Popover::new(popover_key)
        .open(true)
        .title("File Operations")
        .placement(placement)
        .width(OPERATIONS_WIDTH)
        .padding(OPERATIONS_PADDING)
        .on_close(|s: &mut Ui| s.operations_open = false)
        .child(body)
        .build_overlay(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tally_core::operations::{OpReport, Progress as OpProgress};

    fn running_job(
        done_bytes: u64,
        total_bytes: u64,
        done_items: u64,
        total_items: u64,
    ) -> JobView {
        JobView {
            id: 1,
            label: "Copy".into(),
            progress: OpProgress {
                operation: "Copy".into(),
                current: PathBuf::from("/tmp/fixture/archive.iso"),
                done_items,
                total_items,
                done_bytes,
                total_bytes,
                paused: false,
            },
            running: true,
            paused: false,
            ..Default::default()
        }
    }

    #[test]
    fn running_job_at_full_bytes_reports_finishing_never_completed() {
        let job = running_job(100_000, 100_000, 1, 1);
        let phase = job_phase(&job, false);
        assert_eq!(phase, JobPhase::Finishing);
        assert_eq!(progress_bar_value(phase), None);
        let summary = job_summary(&job, phase);
        assert!(summary.contains("Finishing"), "{summary}");
        assert!(!summary.contains("100%"), "{summary}");
        assert!(!summary.contains("Done"), "{summary}");
    }

    #[test]
    fn a_job_that_is_waiting_shows_a_still_bar() {
        let mut job = running_job(0, 0, 0, 0);
        job.queued = true;
        assert_eq!(progress_bar_value(job_phase(&job, false)), Some(0.0));
        job.paused = true;
        assert_eq!(progress_bar_value(job_phase(&job, false)), Some(0.0));
    }

    #[test]
    fn running_job_in_flight_clamps_below_hundred_percent() {
        let job = running_job(99_999, 100_000, 0, 1);
        let phase = job_phase(&job, false);
        assert_eq!(
            phase,
            JobPhase::Running {
                fraction: MAX_RUNNING_FRACTION,
                percent: MAX_RUNNING_PERCENT,
            }
        );
        let summary = job_summary(&job, phase);
        assert!(summary.starts_with("99%"), "{summary}");
    }

    #[test]
    fn cancelling_overrides_running_and_finishing_until_done() {
        let mut job = running_job(100_000, 100_000, 1, 1);
        assert_eq!(job_phase(&job, true), JobPhase::Cancelling);
        assert_eq!(compact_status(JobPhase::Cancelling), "Cancelling…");

        job.running = false;
        job.report = Some(std::sync::Arc::new(OpReport {
            operation: "Copy".into(),
            cancelled: true,
            ..Default::default()
        }));
        assert_eq!(job_phase(&job, true), JobPhase::Cancelled);
        assert_eq!(job_summary(&job, JobPhase::Cancelled), "Cancelled");
    }

    #[test]
    fn completed_only_appears_after_done_event() {
        let mut job = running_job(512, 512, 1, 1);
        assert_eq!(job_phase(&job, false), JobPhase::Finishing);
        job.running = false;
        job.report = Some(std::sync::Arc::new(OpReport {
            operation: "Copy".into(),
            items: 1,
            bytes: 512,
            ..Default::default()
        }));
        let phase = job_phase(&job, false);
        assert_eq!(phase, JobPhase::Completed);
        assert_eq!(progress_bar_value(phase), Some(1.0));
        assert!(job_summary(&job, phase).contains("1 item"));
    }

    #[test]
    fn error_details_preview_is_byte_identical_to_clipboard_and_wraps_long_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let board = rune::clipboard::memory();
        let mut ui = Ui::new(
            Some(tally_core::location::Location::local(
                tmp.path().to_path_buf(),
            )),
            None,
        );
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        let mut rt = rune::Runtime::new(
            ui,
            crate::view::view,
            (1280.0, 800.0),
            rune::Env::new(false, 1.0),
        );
        rt.use_clipboard(&board);

        let long_dir = "segment_without_spaces_".repeat(12);
        let tricky = PathBuf::from(format!("/tmp/fixture/{long_dir}/line1\nline2.dat"));
        let mut op = OpReport {
            operation: "Copy".into(),
            ..Default::default()
        };
        op.failed.push((
            tricky,
            "Failed writing smb://alice:s3cr3t@nas.local/share?password=hidden".into(),
        ));
        let report = crate::diagnostics::ErrorReport::from_op_report(
            "Copy",
            &op,
            Some(&tally_core::location::Location::local(format!(
                "/tmp/fixture/{long_dir}"
            ))),
        );
        let expected = report.prompt();
        rt.update(move |s, _| actions::open_error_report(s, report));
        rt.frame(0.0);

        let dialog_rect = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "dialog")
            .expect("error details dialog")
            .rect;
        let preview_code = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.path.contains("error-prompt-preview")
                    && e.text.as_deref() == Some(expected.as_str())
            })
            .expect("prompt preview text node matching report.prompt() byte-for-byte");
        assert!(
            preview_code.rect[2] <= dialog_rect[2] + 1.0,
            "preview width {} exceeded dialog width {}",
            preview_code.rect[2],
            dialog_rect[2]
        );
        let items_box = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("error-items-box"))
            .expect("affected items box");
        assert!(
            items_box.rect[2] <= dialog_rect[2] + 1.0,
            "items box width {} exceeded dialog width {}",
            items_box.rect[2],
            dialog_rect[2]
        );

        rt.click("copy-prompt-button");
        rt.frame(0.1);
        rt.frame(0.2);
        assert_eq!(
            board.text().as_deref().map(String::as_str),
            Some(expected.as_str())
        );
        assert_eq!(
            preview_code.text.as_deref(),
            board.text().as_deref().map(String::as_str)
        );
    }

    #[test]
    fn failed_job_in_inspector_opens_error_details_and_escapes_multiline_item_name() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ui = Ui::new(
            Some(tally_core::location::Location::local(
                tmp.path().to_path_buf(),
            )),
            None,
        );
        ui.sidebar_open = true;
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        let mut op = OpReport {
            operation: "Copy".into(),
            ..Default::default()
        };
        op.failed.push((
            PathBuf::from("/tmp/fixture/alpha\nbeta.txt"),
            "Permission denied".into(),
        ));
        let diagnostic = crate::diagnostics::ErrorReport::from_op_report(
            "Copy",
            &op,
            Some(&tally_core::location::Location::local("/tmp/fixture")),
        );
        ui.jobs.push(JobView {
            id: 77,
            label: "Copy".into(),
            progress: OpProgress {
                operation: "Copy".into(),
                current: PathBuf::from("/tmp/fixture/alpha\nbeta.txt"),
                done_items: 1,
                total_items: 1,
                ..Default::default()
            },
            running: false,
            report: Some(op.into()),
            diagnostic: Some(diagnostic),
            ..Default::default()
        });
        assert_eq!(
            current_item_name(&ui.jobs[0]).as_deref(),
            Some("alpha\\nbeta.txt")
        );
        ui.operations_open = true;
        ui.operations_anchor = OperationsAnchor::Sidebar;

        let mut rt = rune::Runtime::new(
            ui,
            crate::view::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let more_info = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "button" && e.label.as_deref() == Some("More Info"))
            .expect("More Info button inside failed job callout");
        rt.click(&more_info.path);
        rt.frame(0.1);
        assert!(matches!(
            rt.state.dialog,
            Some(crate::state::Dialog::ErrorDetails { .. })
        ));
    }
}

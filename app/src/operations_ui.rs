use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rune::{Cursor, El, Icon, ScrollSpec, col, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, ControlSize, Divider, Kit, Loader,
    Placement, Popover, Progress, ProgressCircle, Toast,
};
use tally_core::entry::format_size;
use tally_core::journal::{Kind, Unfinished};
use tally_core::operations::{Conflict, OpReport, SET_OWNER, SET_PERMISSIONS};

use crate::actions;
use crate::diagnostics::shown_name;
use crate::lucide;
use crate::services::JobView;
use crate::state::Ui;

const POPOVER_KEY: &str = "operations";

const OPERATIONS_WIDTH: f32 = 360.0;
const OPERATIONS_LIST_MAX: f32 = 400.0;
const OPERATIONS_GAP: f32 = 8.0;
const OPERATIONS_PADDING: f32 = 12.0;
const JOB_LIST_GAP: f32 = 8.0;
const JOB_ROW_GAP: f32 = 4.0;
const ICON_GAP: f32 = 8.0;
const ICON_SIZE: f32 = 14.0;
const TRIGGER_HEIGHT: f32 = 28.0;
const TRIGGER_PAD: f32 = 8.0;
const TRIGGER_GAP: f32 = 6.0;
const RING_SIZE: f32 = 16.0;
const RING_WIDTH: f32 = 2.0;
const SHOWN_AFTER: Duration = Duration::from_millis(400);
const LINGER: Duration = Duration::from_secs(4);
const PACE_EVERY: Duration = Duration::from_millis(500);
const PACE_WEIGHT: f64 = 0.3;
const PACE_SAMPLES: u32 = 4;
const STALLED_AFTER: Duration = Duration::from_secs(8);
const TIME_TICK: Duration = Duration::from_secs(1);
const MIN_TICK: Duration = Duration::from_millis(50);
const TRAIL_KEPT: usize = 100;
const TRAIL_HEIGHT: f32 = 132.0;
const TRAIL_ROW: f32 = 22.0;
const TRAIL_FADE: f32 = 20.0;
const TRAIL_ICON: f32 = 12.0;
const FACT_LABEL: f32 = 48.0;
const TITLE: &str = "File Operations";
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

    fn speed(&self) -> Option<String> {
        (self.samples >= PACE_SAMPLES && self.rate >= 1.0)
            .then(|| format!("{}/s", format_size(self.rate as u64)))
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
    pub fn follow(&mut self, mut progress: tally_core::operations::Progress) {
        if !self.is_plugin() {
            Pace::follow(&mut self.pace, &progress);
            for path in std::mem::take(&mut progress.passed) {
                self.pass(path);
            }
            self.pass(progress.current.clone());
        }
        self.progress = progress;
        self.heard = Some(Instant::now());
    }

    fn pass(&mut self, path: PathBuf) {
        if path.file_name().is_none() || self.trail.back() == Some(&path) {
            return;
        }
        if self.trail.len() >= TRAIL_KEPT {
            self.trail.pop_front();
        }
        self.trail.push_back(path);
    }

    pub fn shown(&self) -> bool {
        let long = self
            .started
            .is_none_or(|started| self.ended.unwrap_or_else(Instant::now) - started >= SHOWN_AFTER);
        let unseen = self.failed() && !self.seen;
        unseen || long && (self.running || self.ended.is_some_and(|ended| ended.elapsed() < LINGER))
    }

    fn failed(&self) -> bool {
        !self.running
            && self
                .report
                .as_ref()
                .is_some_and(|report| !report.failed.is_empty())
    }

    fn stalled(&self) -> bool {
        !self.is_plugin()
            && self.running
            && !self.paused
            && self.heard.is_some_and(|at| at.elapsed() >= STALLED_AFTER)
    }

    fn moving(&self) -> bool {
        self.running && !self.paused && !self.queued && self.shown() && !self.stalled()
    }

    fn changes_in(&self, ticking: bool) -> Option<Duration> {
        if self.running {
            let shown = self
                .started
                .and_then(|at| SHOWN_AFTER.checked_sub(at.elapsed()));
            let stalled = self
                .heard
                .filter(|_| !self.paused && !self.is_plugin())
                .and_then(|at| STALLED_AFTER.checked_sub(at.elapsed()));
            let clock = ticking
                .then(|| {
                    self.started.map(|at| {
                        let subsec = Duration::from_nanos(u64::from(at.elapsed().subsec_nanos()));
                        TIME_TICK.saturating_sub(subsec).max(MIN_TICK)
                    })
                })
                .flatten();
            return shown.into_iter().chain(stalled).chain(clock).min();
        }
        LINGER
            .checked_sub(self.ended?.elapsed())
            .filter(|_| self.shown())
    }
}

pub fn poll(s: &mut Ui, tx: &mut rune::Tx) -> bool {
    if s.operations_open {
        for job in s.jobs.iter_mut().filter(|job| !job.running) {
            job.seen = true;
        }
    }
    let next = s
        .jobs
        .iter()
        .filter_map(|job| job.changes_in(s.operations_open))
        .min();
    if let Some(next) = next {
        tx.wake_after(next);
    }
    let shown: Vec<_> = s
        .jobs
        .iter()
        .map(|job| {
            let secs = if s.operations_open && job.running {
                job.started.map_or(0, |at| at.elapsed().as_secs())
            } else {
                0
            };
            (job.shown(), job.stalled(), secs)
        })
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
            if job.is_plugin() {
                "Running".into()
            } else if p.done_bytes > 0 {
                format!("Preparing… · {}", format_size(p.done_bytes))
            } else {
                "Preparing…".into()
            }
        }
        JobPhase::Failed { count } => {
            if job.is_plugin() {
                "Failed".into()
            } else {
                format!("{count} failed")
            }
        }
        JobPhase::Cancelled => "Cancelled".into(),
        JobPhase::Completed => {
            if job.is_plugin() {
                job.note.clone().unwrap_or_else(|| "Finished".into())
            } else {
                match &job.report {
                    Some(report) if report.bytes > 0 => {
                        format!("{} · {}", report.summary(), format_size(report.bytes))
                    }
                    Some(report) => report.summary(),
                    None => "Done".into(),
                }
            }
        }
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

fn compact_status_for(job: &JobView, phase: JobPhase) -> String {
    if job.is_plugin() {
        return match phase {
            JobPhase::Preparing => "Running".into(),
            JobPhase::Completed => "Finished".into(),
            other => compact_status(other),
        };
    }
    compact_status(phase)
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

fn job_title(job: &JobView, phase: JobPhase) -> String {
    let subject = match (&job.first, job.items) {
        (Some(only), 1) => format!("“{}”", shown_name(only)),
        (Some(_), many) if many > 1 => format!("{many} items"),
        _ => return job.label.clone(),
    };
    let tense = |now: &str, done: &str, asked: &str| match phase {
        JobPhase::Completed => done.to_owned(),
        JobPhase::Failed { .. } | JobPhase::Cancelled | JobPhase::Queued => asked.to_owned(),
        _ => now.to_owned(),
    };
    match job.label.as_str() {
        "Copy" => format!("{} {subject}", tense("Copying", "Copied", "Copy")),
        "Move" => format!("{} {subject}", tense("Moving", "Moved", "Move")),
        "Extract" => format!("{} {subject}", tense("Extracting", "Extracted", "Extract")),
        "Compress" => format!(
            "{} {subject}",
            tense("Compressing", "Compressed", "Compress")
        ),
        "Delete" => format!("{} {subject}", tense("Deleting", "Deleted", "Delete")),
        "Restore" => format!("{} {subject}", tense("Restoring", "Restored", "Restore")),
        "Rename" | "Batch Rename" => {
            format!("{} {subject}", tense("Renaming", "Renamed", "Rename"))
        }
        SET_PERMISSIONS => format!(
            "{} permissions of {subject}",
            tense("Changing", "Changed", "Change")
        ),
        SET_OWNER => format!(
            "{} ownership of {subject}",
            tense("Changing", "Changed", "Change")
        ),
        "Move to Trash" | "Trash" => {
            format!("{} {subject} to Trash", tense("Moving", "Moved", "Move"))
        }
        label => label.to_owned(),
    }
}

fn job_opened(s: &Ui, job: &JobView) -> bool {
    job.opened
        .unwrap_or_else(|| job.running && s.jobs.iter().filter(|job| job.running).count() == 1)
}

fn span(time: Duration) -> String {
    match time.as_secs() {
        0 => "Less than a second".into(),
        seconds @ 1..60 => format!("{seconds} s"),
        seconds @ 60..3600 => format!("{} min {} s", seconds / 60, seconds % 60),
        seconds => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

fn job_facts(job: &JobView) -> Vec<(&'static str, String)> {
    let mut facts = Vec::new();
    let home = tally_core::location::Location::home();
    let place = |path: &Path| match home.native_path().map(|home| path.strip_prefix(home)) {
        Some(Ok(rest)) if rest.as_os_str().is_empty() => "Home".to_owned(),
        Some(Ok(rest)) => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    };
    if let Some(from) = job.first.as_deref().and_then(Path::parent) {
        facts.push(("From", place(from)));
    }
    if let Some(to) = &job.destination {
        facts.push(("To", place(to)));
    }
    let (p, report) = (&job.progress, job.report.as_ref());
    let files = report.map_or(p.done_items, |report| report.items);
    let bytes = report.map_or(p.done_bytes, |report| report.bytes);
    let mut done = Vec::new();
    if job.running && p.total_items > 0 {
        if job.is_plugin() {
            done.push(format!("{files} of {}", p.total_items));
        } else {
            done.push(format!("{files} of {} items", p.total_items));
        }
    } else if files > 0 {
        let noun = if files == 1 { "item" } else { "items" };
        done.push(format!("{files} {noun}"));
    }
    if bytes > 0 {
        done.push(format_size(bytes));
    }
    if !done.is_empty() {
        facts.push(("Done", done.join(" · ")));
    }
    if job.running && !job.is_plugin() {
        let speed = job.pace.as_ref().and_then(Pace::speed);
        facts.push((
            "Speed",
            if job.paused {
                "Paused".into()
            } else {
                speed.unwrap_or_else(|| "Measuring…".into())
            },
        ));
    }
    if let Some(started) = job.started {
        let time = job.ended.unwrap_or_else(Instant::now) - started;
        facts.push(("Time", span(time)));
    }
    facts
}

fn trail_row(k: &Kit, job: &JobView, path: &Path, last: bool) -> El {
    let failed = job
        .report
        .as_ref()
        .is_some_and(|report| report.failed.iter().any(|(at, _)| at == path));
    let stopped = last && job.report.as_ref().is_some_and(|report| report.cancelled);
    let current = last && job.running;
    let (icon, color) = if failed {
        (&lucide::X, k.c.danger.icon)
    } else if stopped {
        (&lucide::X, k.c.icon_muted)
    } else if current {
        (&lucide::ARROW_RIGHT, k.c.icon_base)
    } else {
        (&lucide::CHECK, k.c.icon_faint)
    };
    row()
        .role("listitem")
        .w_full()
        .h(TRAIL_ROW)
        .gap(ICON_GAP)
        .items_center()
        .child(rune::icon(icon, TRAIL_ICON).color(color))
        .child(
            text(shown_name(path))
                .font(k.ty.text_xsmall)
                .color(if current {
                    k.c.text_base
                } else if failed {
                    k.c.danger.fg
                } else {
                    k.c.text_muted
                })
                .truncate_middle()
                .grow(1.0)
                .min_w(0.0),
        )
}

fn job_details(k: &Kit, job: &JobView) -> El {
    let mut details = col().w_full().gap(OPERATIONS_GAP).pt(JOB_ROW_GAP);
    if !job.trail.is_empty() {
        let last = job.trail.len() - 1;
        let rows = job.trail.iter().enumerate();
        details = details.child(
            col()
                .key(format!("operation-files-{}", job.id))
                .role("list")
                .label("Files")
                .w_full()
                .max_h(TRAIL_HEIGHT)
                .scroll(ScrollSpec::stick_bottom())
                .scroll_edge_fade(TRAIL_FADE)
                .children(rows.map(|(at, path)| trail_row(k, job, path, at == last))),
        );
    }
    let mut facts = col().w_full().gap(JOB_ROW_GAP);
    for (label, value) in job_facts(job) {
        facts = facts.child(
            row()
                .w_full()
                .gap(OPERATIONS_GAP)
                .child(
                    text(label)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_faint)
                        .w(FACT_LABEL),
                )
                .child(
                    text(value.clone())
                        .font(k.ty.text_xsmall.features("'tnum' 1"))
                        .color(k.c.text_muted)
                        .truncate_middle()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    details.child(facts)
}

fn job_icon(job: &JobView) -> &'static Icon {
    if job.is_plugin() {
        return &lucide::PLUG;
    }
    match job.label.as_str() {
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

fn external_message(job: &JobView) -> Option<String> {
    let raw = job.progress.current.to_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let text = crate::diagnostics::sanitize_toast_text(raw);
    (!text.is_empty()).then_some(text)
}

fn waiting_for(job: &JobView) -> String {
    match &job.destination {
        Some(folder) => format!("Waiting for “{}”…", shown_name(folder)),
        None => "Waiting for the drive…".into(),
    }
}

fn progress_detail(job: &JobView, phase: JobPhase) -> Option<String> {
    if job.is_plugin() {
        return match phase {
            JobPhase::Cancelling => Some("Stopping…".into()),
            JobPhase::Finishing => external_message(job).or_else(|| Some("Finishing…".into())),
            JobPhase::Running { .. } | JobPhase::Preparing | JobPhase::Queued => {
                external_message(job).or_else(|| {
                    (job.progress.total_items > 0).then(|| {
                        format!("{} / {}", job.progress.done_items, job.progress.total_items)
                    })
                })
            }
            JobPhase::Completed => job.note.clone().or_else(|| Some("Finished".into())),
            JobPhase::Failed { .. } => job.note.clone(),
            JobPhase::Cancelled | JobPhase::Paused { .. } => None,
        };
    }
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
    title: String,
    status: String,
    detail: Option<String>,
    bar_value: Option<f32>,
    a11y_label: String,
    failed: bool,
    stopped: bool,
    finished: bool,
}

impl IndicatorModel {
    fn help(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{} · {detail}", self.title),
            None => self.title.clone(),
        }
    }
}

fn build_indicator_model(s: &Ui) -> Option<IndicatorModel> {
    let active: Vec<&JobView> = s
        .jobs
        .iter()
        .filter(|job| job.running && job.shown())
        .collect();
    if active.is_empty() {
        let latest = s.jobs.iter().rfind(|job| job.shown())?;
        let phase = job_phase(latest, false);
        let status = compact_status_for(latest, phase);
        let title = latest.label.clone();
        let a11y_label = format!("{title}, {status}");
        return Some(IndicatorModel {
            title,
            status,
            detail: progress_detail(latest, phase),
            bar_value: progress_bar_value(phase),
            a11y_label,
            failed: matches!(phase, JobPhase::Failed { .. }),
            stopped: phase == JobPhase::Cancelled,
            finished: phase == JobPhase::Completed,
        });
    }
    if active.len() == 1 {
        let job = active[0];
        let phase = job_phase(job, s.cancelling_jobs.contains(&job.id));
        let title = active_verb(&job.label);
        let status = compact_status_for(job, phase);
        let a11y_label = format!("{title}, {status}");
        return Some(IndicatorModel {
            title,
            status,
            detail: progress_detail(job, phase),
            bar_value: progress_bar_value(phase),
            a11y_label,
            failed: false,
            stopped: false,
            finished: false,
        });
    }
    let queued = active.iter().filter(|job| job.queued).count();
    let current = active
        .iter()
        .copied()
        .find(|job| !job.queued && !job.paused)
        .or_else(|| active.iter().copied().find(|job| !job.queued))
        .unwrap_or(active[0]);
    let phase = job_phase(current, s.cancelling_jobs.contains(&current.id));
    let status = compact_status_for(current, phase);
    let bar_value = progress_bar_value(phase);
    let detail = if queued > 0 && queued < active.len() {
        Some(format!("{} · {queued} queued", current.label))
    } else {
        progress_detail(current, phase)
    };
    let title = format!("{} operations", active.len());
    let a11y_label = format!("{title}, {status}");
    Some(IndicatorModel {
        title,
        status,
        detail,
        bar_value,
        a11y_label,
        failed: false,
        stopped: false,
        finished: false,
    })
}

pub fn active(s: &Ui) -> bool {
    s.operations_open || s.jobs.iter().any(JobView::shown)
}

pub fn toggle(s: &mut Ui) {
    s.operations_open = !s.operations_open;
}

pub fn trigger(s: &Ui, k: &Kit) -> El {
    let model = build_indicator_model(s);
    let mark = |icon, color| rune::icon(icon, ICON_SIZE).color(color);
    let lead = match &model {
        None => mark(&lucide::LIST_CHECKS, k.c.icon_base),
        Some(model) if model.failed => mark(&lucide::CIRCLE_X, k.c.danger.icon),
        Some(model) if model.finished => mark(&lucide::CHECK, k.c.icon_base),
        Some(model) if model.stopped => mark(&lucide::X, k.c.icon_base),
        Some(model) => match model.bar_value {
            Some(value) => ProgressCircle::new(value)
                .size(RING_SIZE)
                .thickness(RING_WIDTH)
                .color(k.c.icon_base)
                .track_color(k.c.icon_faint)
                .build(k),
            None => Loader::new().size(RING_SIZE).build(k),
        },
    };
    let label = model
        .as_ref()
        .map_or_else(|| TITLE.into(), |model| model.a11y_label.clone());
    let help = model
        .as_ref()
        .map_or_else(|| TITLE.into(), IndicatorModel::help);
    let mut button = row()
        .key("operations-button")
        .role("button")
        .label(label)
        .focusable(true)
        .press_on_return()
        .h(TRIGGER_HEIGHT)
        .px(TRIGGER_PAD)
        .gap(TRIGGER_GAP)
        .items_center()
        .radius(k.radius.md)
        .hover(k.c.hover)
        .cursor(Cursor::Pointer)
        .help(help)
        .press_scale(crate::view::PRESS_SCALE)
        .on_press(toggle)
        .child(lead);
    if s.operations_open {
        button = button.fill(k.c.pressed);
    }
    if let Some(model) = model
        && s.window_size[0] >= crate::view::COMPACT_WIDTH
    {
        button = button.child(
            text(model.status)
                .font(k.ty.text_small.features("'tnum' 1"))
                .color(if model.failed {
                    k.c.danger.fg
                } else {
                    k.c.text_base
                }),
        );
    }
    Popover::new(POPOVER_KEY)
        .trigger(k.focus_ring(button, 2.0, 2.0))
        .open(s.operations_open)
        .build_trigger(k)
}

pub fn broken_settings(s: &Ui, k: &Kit) -> Option<El> {
    let error = s.services.config_error()?;
    Some(
        Toast::new("broken-settings", "Settings file has a mistake")
            .description(error)
            .lead(rune::icon(&lucide::CIRCLE_X, ICON_SIZE).color(k.c.danger.icon))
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

pub fn broken_plugins(s: &Ui, k: &Kit) -> Option<El> {
    let error = s.services.plugins_store_error()?;
    Some(
        Toast::new("broken-plugins", "Plugins file has a mistake")
            .description(error)
            .lead(rune::icon(&lucide::CIRCLE_X, ICON_SIZE).color(k.c.danger.icon))
            .action(k, "Open File", true, |s: &mut Ui, _| {
                let path = tally_core::plugins::state_path();
                actions::open_entry(s, path, Default::default());
            })
            .action(k, "Reset", true, |s: &mut Ui, _| {
                s.services.reset_plugins_store();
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
            .lead(rune::icon(&lucide::HISTORY, ICON_SIZE).color(k.c.warning.icon))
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
    finished_notice_with(label, report, false, None)
}

pub fn finished_notice_with(
    label: &str,
    report: &OpReport,
    external: bool,
    note: Option<&str>,
) -> (String, String) {
    let title = if !report.failed.is_empty() {
        format!("{label} didn’t finish")
    } else if report.cancelled {
        format!("{label} cancelled")
    } else {
        format!("{label} finished")
    };
    let detail = if external {
        if report.cancelled && report.failed.is_empty() {
            String::new()
        } else {
            note.unwrap_or_default().to_owned()
        }
    } else if report.cancelled && report.failed.is_empty() {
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
        .label(TITLE)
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
        let title = job_title(job, phase);
        let opened = job_opened(s, job);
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
                    .key(format!("operation-title-{id}"))
                    .role("button")
                    .label(if opened {
                        "Hide Details"
                    } else {
                        "Show Details"
                    })
                    .focusable(true)
                    .press_on_return()
                    .on_press(move |s: &mut Ui| {
                        let opened = !s
                            .jobs
                            .iter()
                            .find(|job| job.id == id)
                            .is_some_and(|job| job_opened(s, job));
                        if let Some(job) = s.jobs.iter_mut().find(|job| job.id == id) {
                            job.opened = Some(opened);
                        }
                    })
                    .w_full()
                    .gap(OPERATIONS_GAP)
                    .justify_between()
                    .items_center()
                    .child(
                        row()
                            .gap(ICON_GAP)
                            .items_center()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .child(rune::icon(job_icon(job), ICON_SIZE).color(if failed {
                                k.c.danger.icon
                            } else {
                                k.c.icon_muted
                            }))
                            .child(
                                text(title)
                                    .font(k.ty.text_small_medium)
                                    .color(k.c.text_base)
                                    .truncate_middle()
                                    .shrink()
                                    .min_w(0.0),
                            ),
                    )
                    .child(phase_status(
                        k,
                        phase,
                        if running || job.is_plugin() {
                            compact_status_for(job, phase)
                        } else {
                            summary.clone()
                        },
                    ))
                    .child(
                        rune::icon(
                            if opened {
                                &lucide::CHEVRON_DOWN
                            } else {
                                &lucide::CHEVRON_RIGHT
                            },
                            ICON_SIZE,
                        )
                        .color(k.c.icon_muted),
                    ),
            );
        if running {
            item = item.child(
                Progress::new(bar_value)
                    .value_text(summary)
                    .build(k)
                    .label(job.label.clone()),
            );
        }
        if running && let Some(detail) = progress_detail(job, phase) {
            item = item.child(
                text(detail)
                    .font(k.ty.text_xsmall.features("'tnum' 1"))
                    .color(k.c.text_muted)
                    .truncate_middle()
                    .w_full()
                    .min_w(0.0),
            );
        }
        if !running
            && job.is_plugin()
            && phase == JobPhase::Completed
            && let Some(note) = &job.note
        {
            item = item.child(
                text(note.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted)
                    .wrap_anywhere()
                    .w_full()
                    .min_w(0.0),
            );
        }
        if opened {
            item = item.child(job_details(k, job));
        } else if running && let Some(current) = job.trail.back() {
            item = item.child(trail_row(k, job, current, true));
        }
        if running {
            let mut controls = row().gap(JOB_ROW_GAP).justify_end();
            if job.pausable() {
                controls = controls.child(
                    Button::new(if paused { "Resume" } else { "Pause" })
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .disabled(cancelling)
                        .on_press(move |s: &mut Ui| {
                            if let Some(job) =
                                s.jobs.iter_mut().find(|j| j.id == id && j.pausable())
                            {
                                job.paused = !job.paused;
                                job.heard = Some(Instant::now());
                                s.services.pause_operation(id, job.paused);
                            }
                        })
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE),
                );
            }
            controls = controls.child(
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
    let dismiss = |s: &mut Ui| s.operations_open = false;
    Popover::new(POPOVER_KEY)
        .open(true)
        .title(TITLE)
        .placement(Placement::BottomEnd)
        .width(OPERATIONS_WIDTH)
        .padding(OPERATIONS_PADDING)
        .on_close(dismiss)
        .child(body)
        .build_overlay(k, layer);
    if !s.modal_open()
        && let Some(panel) = layer.pop()
    {
        layer.push(panel.modal(true, dismiss));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                ..Default::default()
            },
            running: true,
            paused: false,
            ..Default::default()
        }
    }

    #[test]
    fn files_passed_between_two_updates_still_reach_the_list() {
        let at = |name: &str| OpProgress {
            current: PathBuf::from("/from").join(name),
            ..Default::default()
        };
        let mut job = running_job(0, 10, 0, 4);
        job.follow(at("a"));
        job.follow(at("d").after(at("c").after(at("b").after(at("b")))));
        job.follow(at("d"));
        let names: Vec<_> = job.trail.iter().map(|path| shown_name(path)).collect();
        assert_eq!(names, ["a", "b", "c", "d"]);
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

    #[test]
    fn external_running_job_never_stalls_has_no_speed_and_ticks_time() {
        let past = Instant::now() - Duration::from_secs(12);
        let mut job = JobView {
            id: 99,
            label: "Slow Script".into(),
            running: true,
            kind: crate::services::JobKind::Plugin,
            started: Some(past),
            heard: Some(past),
            first: Some(PathBuf::from("/tmp/fixture/a.txt")),
            items: 1,
            ..Default::default()
        };
        assert!(!job.stalled());
        assert!(job.changes_in(true).is_some());
        assert!(job.changes_in(false).is_none());

        let phase = job_phase(&job, false);
        assert_eq!(phase, JobPhase::Preparing);
        assert_eq!(job_summary(&job, phase), "Running");
        assert_eq!(compact_status_for(&job, phase), "Running");
        assert_eq!(progress_detail(&job, phase), None);

        let facts = job_facts(&job);
        assert!(facts.iter().all(|(k, _)| *k != "Speed"));
        assert!(facts.iter().any(|(k, v)| *k == "Time" && v == "12 s"));

        job.follow(OpProgress {
            operation: "Slow Script".into(),
            done_items: 1,
            total_items: 3,
            current: PathBuf::from("Resizing 1/3"),
            ..Default::default()
        });
        assert!(job.trail.is_empty());
        let phase = job_phase(&job, false);
        assert_eq!(
            progress_detail(&job, phase).as_deref(),
            Some("Resizing 1/3")
        );
    }
}

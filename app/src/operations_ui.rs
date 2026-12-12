use rune::{Cursor, El, Icon, ScrollSpec, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Placement, Popover, Progress};
use tally_core::entry::format_size;

use crate::actions;
use crate::lucide;
use crate::services::JobView;
use crate::state::{OperationsAnchor, Ui};

pub const TOOLBAR_POPOVER_KEY: &str = "operations-toolbar";
pub const SIDEBAR_POPOVER_KEY: &str = "operations-sidebar";

const OPERATIONS_WIDTH: f32 = 360.0;
const OPERATIONS_LIST_MAX: f32 = 280.0;
const OPERATIONS_GAP: f32 = 8.0;
const OPERATIONS_PADDING: f32 = 10.0;
const SIDEBAR_CARD_PAD: f32 = 8.0;
const SIDEBAR_CARD_GAP: f32 = 6.0;
const SIDEBAR_ICON_SIZE: f32 = 14.0;
const MAX_RUNNING_PERCENT: u8 = 99;
const MAX_RUNNING_FRACTION: f32 = 0.99;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JobPhase {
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
    let bytes_finishing = p.total_bytes > 0 && p.done_bytes >= p.total_bytes;
    let items_finishing = p.total_bytes == 0 && p.total_items > 0 && p.done_items >= p.total_items;
    if job.paused {
        let (fraction, percent) = if p.total_bytes > 0 {
            let pct = ((p.done_bytes.saturating_mul(100)) / p.total_bytes)
                .min(u64::from(MAX_RUNNING_PERCENT)) as u8;
            let frac = (p.done_bytes as f64 / p.total_bytes as f64)
                .clamp(0.0, f64::from(MAX_RUNNING_FRACTION)) as f32;
            (Some(frac), Some(pct))
        } else if p.total_items > 0 {
            let pct = ((p.done_items.saturating_mul(100)) / p.total_items)
                .min(u64::from(MAX_RUNNING_PERCENT)) as u8;
            let frac = (p.done_items as f64 / p.total_items as f64)
                .clamp(0.0, f64::from(MAX_RUNNING_FRACTION)) as f32;
            (Some(frac), Some(pct))
        } else {
            (None, None)
        };
        return JobPhase::Paused { fraction, percent };
    }
    if bytes_finishing || items_finishing {
        return JobPhase::Finishing;
    }
    if p.total_bytes > 0 {
        let pct = ((p.done_bytes.saturating_mul(100)) / p.total_bytes)
            .min(u64::from(MAX_RUNNING_PERCENT)) as u8;
        let frac = (p.done_bytes as f64 / p.total_bytes as f64)
            .clamp(0.0, f64::from(MAX_RUNNING_FRACTION)) as f32;
        return JobPhase::Running {
            fraction: frac,
            percent: pct,
        };
    }
    if p.total_items > 0 {
        let pct = ((p.done_items.saturating_mul(100)) / p.total_items)
            .min(u64::from(MAX_RUNNING_PERCENT)) as u8;
        let frac = (p.done_items as f64 / p.total_items as f64)
            .clamp(0.0, f64::from(MAX_RUNNING_FRACTION)) as f32;
        return JobPhase::Running {
            fraction: frac,
            percent: pct,
        };
    }
    JobPhase::Preparing
}

pub fn progress_bar_value(phase: JobPhase) -> Option<f32> {
    match phase {
        JobPhase::Running { fraction, .. } => Some(fraction),
        JobPhase::Paused { fraction, .. } => fraction,
        JobPhase::Completed | JobPhase::Cancelled | JobPhase::Failed { .. } => Some(1.0),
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
        JobPhase::Paused {
            percent: Some(pct), ..
        } => format!("Paused · {pct}%"),
        JobPhase::Paused { percent: None, .. } => "Paused".into(),
        JobPhase::Running { percent, .. } => format!("{percent}%"),
        JobPhase::Preparing => "Preparing…".into(),
        JobPhase::Failed { count } => format!("{count} failed"),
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
    let name = job
        .progress
        .current
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())?;
    Some(crate::diagnostics::sanitize_text(&name))
}

fn sidebar_detail(job: &JobView, phase: JobPhase) -> Option<String> {
    let current = current_item_name(job);
    let p = &job.progress;
    match phase {
        JobPhase::Cancelling => Some("Stopping operation…".into()),
        JobPhase::Finishing => match current {
            Some(name) => Some(format!("{name} · Finishing writes")),
            None => Some("Finishing writes".into()),
        },
        JobPhase::Running { .. } | JobPhase::Paused { .. } => {
            if p.total_bytes > 0 {
                let bytes = format!(
                    "{} / {}",
                    format_size(p.done_bytes),
                    format_size(p.total_bytes)
                );
                Some(match current {
                    Some(name) => format!("{name} · {bytes}"),
                    None => bytes,
                })
            } else if p.total_items > 0 {
                let items = format!("{} / {} items", p.done_items, p.total_items);
                Some(match current {
                    Some(name) => format!("{name} · {items}"),
                    None => items,
                })
            } else {
                current
            }
        }
        JobPhase::Preparing => current,
        JobPhase::Failed { .. } | JobPhase::Cancelled | JobPhase::Completed => {
            job.report.as_ref().map(|r| r.summary())
        }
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
}

fn build_indicator_model(s: &Ui) -> Option<IndicatorModel> {
    let active: Vec<&JobView> = s.jobs.iter().filter(|j| j.running).collect();
    if active.is_empty() {
        if !(s.operations_open && s.operations_anchor == OperationsAnchor::Sidebar) {
            return None;
        }
        let latest = s.jobs.last()?;
        let phase = job_phase(latest, false);
        let status = compact_status(phase);
        let title = latest.label.clone();
        let a11y_label = format!("{title}, {status}");
        return Some(IndicatorModel {
            icon: job_icon(&latest.label),
            title,
            status,
            detail: sidebar_detail(latest, phase),
            bar_value: progress_bar_value(phase),
            a11y_label,
            failed: matches!(phase, JobPhase::Failed { .. }),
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
        });
    }
    let all_cancelling = active.iter().all(|j| s.cancelling_jobs.contains(&j.id));
    let all_paused = active.iter().all(|j| j.paused);
    let total_bytes: u64 = active
        .iter()
        .map(|j| j.progress.total_bytes)
        .fold(0, u64::saturating_add);
    let done_bytes: u64 = active
        .iter()
        .map(|j| j.progress.done_bytes)
        .fold(0, u64::saturating_add);
    let all_known_bytes = active.iter().all(|j| j.progress.total_bytes > 0);
    let all_finishing = active
        .iter()
        .all(|j| matches!(job_phase(j, s.cancelling_jobs.contains(&j.id)), JobPhase::Finishing));
    let (status, bar_value) = if all_cancelling {
        ("Cancelling…".into(), None)
    } else if all_paused {
        ("Paused".into(), None)
    } else if all_finishing {
        ("Finishing…".into(), None)
    } else if all_known_bytes && total_bytes > 0 {
        if done_bytes >= total_bytes {
            ("Finishing…".into(), None)
        } else {
            let pct = ((done_bytes.saturating_mul(100)) / total_bytes)
                .min(u64::from(MAX_RUNNING_PERCENT)) as u8;
            let frac = (done_bytes as f64 / total_bytes as f64)
                .clamp(0.0, f64::from(MAX_RUNNING_FRACTION)) as f32;
            (format!("{pct}%"), Some(frac))
        }
    } else {
        ("Running…".into(), None)
    };
    let primary = active.last().copied().unwrap_or(active[0]);
    let detail = if total_bytes > 0 {
        Some(format!(
            "{} · {} / {}",
            primary.label,
            format_size(done_bytes),
            format_size(total_bytes)
        ))
    } else {
        current_item_name(primary).or_else(|| Some(primary.label.clone()))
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
    let mut card = col()
        .key("sidebar-operations-card")
        .role("button")
        .label(model.a11y_label)
        .focusable(true)
        .w_full()
        .padding(SIDEBAR_CARD_PAD)
        .gap(SIDEBAR_CARD_GAP)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(
            1.0,
            if open {
                k.c.border_active
            } else {
                k.c.border_muted
            },
        )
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
                .gap(6.0)
                .items_center()
                .child(rune::icon(model.icon, SIDEBAR_ICON_SIZE).color(icon_color))
                .child(
                    text(model.title.clone())
                        .font(k.ty.text_small_medium)
                        .color(k.c.text_base)
                        .truncate()
                        .grow(1.0)
                        .shrink(),
                )
                .child(
                    text(model.status.clone())
                        .font(k.ty.text_xsmall)
                        .color(if model.failed {
                            k.c.danger.fg
                        } else {
                            k.c.text_muted
                        }),
                ),
        )
        .child(
            Progress::new(model.bar_value)
                .label(model.title)
                .value_text(model.status)
                .build(k),
        );
    if let Some(detail) = model.detail {
        card = card.child(
            text(detail)
                .font(k.ty.text_xsmall)
                .color(k.c.text_faint)
                .truncate_middle()
                .w_full(),
        );
    }
    Some(
        Popover::new(SIDEBAR_POPOVER_KEY)
            .trigger(card)
            .open(open)
            .build_trigger(k),
    )
}

pub fn overlay(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    if !s.operations_open {
        return;
    }
    let sidebar_has_anchor = s.sidebar_open
        && s.chooser.is_none()
        && build_indicator_model(s).is_some();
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
        .w_full()
        .gap(10.0)
        .max_h(OPERATIONS_LIST_MAX)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    for job in s.jobs.iter().rev() {
        let id = job.id;
        let running = job.running;
        let paused = job.paused;
        let cancelling = s.cancelling_jobs.contains(&id);
        let phase = job_phase(job, cancelling);
        let summary = job_summary(job, phase);
        let bar_value = progress_bar_value(phase);
        let mut item = col()
            .key(format!("operation-job-{id}"))
            .w_full()
            .gap(4.0)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .justify_between()
                    .items_center()
                    .child(
                        text(job.label.clone())
                            .font(k.ty.text_small_medium)
                            .color(k.c.text_base)
                            .truncate()
                            .shrink(),
                    )
                    .child(
                        text(summary.clone())
                            .font(k.ty.text_xsmall)
                            .color(match phase {
                                JobPhase::Failed { .. } => k.c.danger.fg,
                                _ => k.c.text_muted,
                            }),
                    ),
            )
            .child(
                Progress::new(bar_value)
                    .label(job.label.clone())
                    .value_text(summary)
                    .build(k),
            );
        if running && let Some(current) = current_item_name(job) {
            item = item.child(
                text(current)
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .truncate_middle(),
            );
        }
        if running {
            let controls = row()
                .gap(4.0)
                .justify_end()
                .child(
                    Button::new(if paused { "Resume" } else { "Pause" })
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .disabled(cancelling)
                        .on_press(move |s: &mut Ui| {
                            if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                                job.paused = !job.paused;
                                s.services.pause_operation(id, job.paused);
                            }
                        })
                        .build(k),
                )
                .child(
                    Button::new(if cancelling { "Cancelling…" } else { "Cancel" })
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .disabled(cancelling)
                        .on_press(move |s: &mut Ui| {
                            s.cancelling_jobs.insert(id);
                            s.services.cancel_operation(id);
                        })
                        .build(k),
                );
            item = item.child(controls);
        } else if let Some(report) = &job.report
            && !report.failed.is_empty()
        {
            let label = job.label.clone();
            let report = report.clone();
            item = item.child(
                row().justify_end().child(
                    Button::new("More Info")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| {
                            let diagnostic = crate::diagnostics::ErrorReport::from_op_report(
                                &label,
                                &report,
                                Some(&s.pane().location),
                            );
                            actions::open_error_report(s, diagnostic);
                        })
                        .build(k),
                ),
            );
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

    fn running_job(done_bytes: u64, total_bytes: u64, done_items: u64, total_items: u64) -> JobView {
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
            report: None,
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
        job.report = Some(OpReport {
            operation: "Copy".into(),
            cancelled: true,
            ..Default::default()
        });
        assert_eq!(job_phase(&job, true), JobPhase::Cancelled);
        assert_eq!(job_summary(&job, JobPhase::Cancelled), "Cancelled");
    }

    #[test]
    fn completed_only_appears_after_done_event() {
        let mut job = running_job(512, 512, 1, 1);
        assert_eq!(job_phase(&job, false), JobPhase::Finishing);
        job.running = false;
        job.report = Some(OpReport {
            operation: "Copy".into(),
            items: 1,
            bytes: 512,
            ..Default::default()
        });
        let phase = job_phase(&job, false);
        assert_eq!(phase, JobPhase::Completed);
        assert_eq!(progress_bar_value(phase), Some(1.0));
        assert!(job_summary(&job, phase).contains("1 item"));
    }
}

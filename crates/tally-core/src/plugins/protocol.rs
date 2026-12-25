use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::manifest::{has_forbidden_chars, sanitize_line, sanitize_multiline};

pub const MAX_LINE_BYTES: usize = 64 * 1024;
pub const MAX_ROWS: usize = 256;
pub const MAX_TEXT_FIELD_BYTES: usize = 4096;
pub const MAX_LABEL_CHARS: usize = 256;
pub const MAX_PREVIEW_LINES: usize = 1000;
pub const MAX_PREVIEW_BYTES: usize = 64 * 1024;
pub const MAX_PROGRESS_MESSAGES: usize = 8192;
pub const MAX_PROGRESS_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Request {
    Run {
        action: String,
        paths: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
        settings: Map<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<Map<String, Value>>,
    },
    Targets {
        settings: Map<String, Value>,
    },
    Send {
        target: String,
        paths: Vec<String>,
        settings: Map<String, Value>,
    },
    Preview {
        path: String,
        out_dir: String,
        width: u32,
        height: u32,
        settings: Map<String, Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub done: u64,
    pub total: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendTarget {
    pub id: String,
    pub label: String,
    pub detail: String,
    pub icon: Option<String>,
    pub ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewContent {
    Text(String),
    Png { path: PathBuf, dir: PathBuf },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done {
        message: Option<String>,
        copy: Option<String>,
    },
    OperationError(String),
    Targets(Vec<SendTarget>),
    Preview(PreviewContent),
}

#[derive(Deserialize)]
struct RawReply {
    op: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    copy: Option<String>,
    #[serde(default)]
    done: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    targets: Option<Vec<RawTarget>>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    png: Option<String>,
}

#[derive(Deserialize)]
struct RawTarget {
    id: String,
    label: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    ready: Option<bool>,
    #[serde(default)]
    state: Option<String>,
}

pub enum ParsedLine {
    Progress(ProgressUpdate),
    Final(Outcome),
}

pub fn parse_reply_line(line: &str, expected: &str, out_dir: Option<&Path>) -> Result<ParsedLine> {
    let reply: RawReply = serde_json::from_str(line)?;
    match reply.op.as_str() {
        "progress" => {
            let done = reply.done.unwrap_or(0);
            let total = reply.total.unwrap_or(0);
            if total > 0 && done > total {
                bail!("invalid progress: done ({done}) exceeds total ({total})");
            }
            let message = reply
                .message
                .map(|m| sanitize_line(&m, MAX_LABEL_CHARS))
                .unwrap_or_default();
            Ok(ParsedLine::Progress(ProgressUpdate {
                done,
                total,
                message,
            }))
        }
        "error" => {
            let message = reply
                .message
                .map(|m| sanitize_line(&m, MAX_TEXT_FIELD_BYTES))
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "The plugin reported an error.".to_owned());
            Ok(ParsedLine::Final(Outcome::OperationError(message)))
        }
        "done" if expected == "done" => {
            let message = reply
                .message
                .map(|m| sanitize_line(&m, MAX_LABEL_CHARS))
                .filter(|m| !m.is_empty());
            let copy = reply
                .copy
                .filter(|c| !c.contains('\0') && c.len() <= MAX_LINE_BYTES);
            Ok(ParsedLine::Final(Outcome::Done { message, copy }))
        }
        "targets" if expected == "targets" => {
            let raw = reply
                .targets
                .ok_or_else(|| anyhow::anyhow!("targets reply is missing `targets` array"))?;
            if raw.len() > MAX_ROWS {
                bail!("targets reply exceeds {MAX_ROWS} rows");
            }
            let mut seen = HashSet::new();
            let mut out = Vec::with_capacity(raw.len());
            for item in raw {
                check_id_field(&item.id, "target id")?;
                if !seen.insert(item.id.clone()) {
                    bail!("duplicate target id `{}`", item.id);
                }
                let label = sanitize_line(&item.label, MAX_LABEL_CHARS);
                if label.is_empty() {
                    continue;
                }
                let ready = match (item.ready, item.state.as_deref()) {
                    (Some(flag), _) => flag,
                    (None, Some(state)) => {
                        state.eq_ignore_ascii_case("ready") || state.eq_ignore_ascii_case("online")
                    }
                    (None, None) => true,
                };
                out.push(SendTarget {
                    id: item.id,
                    label,
                    detail: sanitize_line(&item.detail, MAX_LABEL_CHARS),
                    icon: item
                        .icon
                        .map(|i| sanitize_line(&i, 64))
                        .filter(|i| !i.is_empty()),
                    ready,
                });
            }
            Ok(ParsedLine::Final(Outcome::Targets(out)))
        }
        "preview" if expected == "preview" => match (reply.text, reply.png) {
            (Some(text), None) => Ok(ParsedLine::Final(Outcome::Preview(PreviewContent::Text(
                sanitize_multiline(&text, MAX_PREVIEW_LINES, MAX_PREVIEW_BYTES),
            )))),
            (None, Some(png_name)) => {
                let dir =
                    out_dir.ok_or_else(|| anyhow::anyhow!("preview output directory missing"))?;
                let candidate = PathBuf::from(&png_name);
                let resolved = if candidate.is_absolute() {
                    candidate
                } else {
                    dir.join(candidate)
                };
                let canonical_dir = std::fs::canonicalize(dir)?;
                let canonical_png = std::fs::canonicalize(&resolved)?;
                if !canonical_png.starts_with(&canonical_dir) {
                    bail!("preview png path escapes output directory");
                }
                Ok(ParsedLine::Final(Outcome::Preview(PreviewContent::Png {
                    path: canonical_png,
                    dir: canonical_dir,
                })))
            }
            _ => bail!("preview reply must contain either `text` or `png`"),
        },
        other => bail!("unexpected plugin reply `{other}` (expected `{expected}`)"),
    }
}

fn check_id_field(id: &str, kind: &str) -> Result<()> {
    if id.is_empty() || id.len() > MAX_LABEL_CHARS || has_forbidden_chars(id) {
        bail!("invalid {kind}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicate_target_ids_and_invalid_progress() {
        let dup =
            r#"{"op":"targets","targets":[{"id":"a","label":"One"},{"id":"a","label":"Two"}]}"#;
        assert!(parse_reply_line(dup, "targets", None).is_err());

        let bad_progress = r#"{"op":"progress","done":5,"total":3}"#;
        assert!(parse_reply_line(bad_progress, "done", None).is_err());
    }

    #[test]
    fn parses_targets_and_done_replies() {
        let line = r#"{"op":"targets","targets":[{"id":"laptop","label":"Work Laptop","detail":"Online","ready":true},{"id":"phone","label":"Phone","state":"offline"}]}"#;
        let ParsedLine::Final(Outcome::Targets(targets)) =
            parse_reply_line(line, "targets", None).unwrap()
        else {
            panic!("expected targets");
        };
        assert_eq!(targets.len(), 2);
        assert!(targets[0].ready);
        assert!(!targets[1].ready);
    }
}

use std::path::PathBuf;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::app::OwningApp;

// The tray and `RecordingMode` must agree on this exact string: it is the only marker of a webinar.
pub const WEBINAR_NAME: &str = "Webinar";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    Call,
    Webinar,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingMeta {
    pub started_at: DateTime<Local>,
    pub ended_at: Option<DateTime<Local>>,
    pub owning_app: OwningApp,
    // Never inside a vault.
    pub audio_path: PathBuf,
}

impl RecordingMeta {
    pub fn mode(&self) -> RecordingMode {
        if self.owning_app.bundle_id.is_none() && self.owning_app.name == WEBINAR_NAME {
            RecordingMode::Webinar
        } else {
            RecordingMode::Call
        }
    }

    pub fn note_title(&self) -> String {
        let suffix = match self.mode() {
            RecordingMode::Call if self.owning_app.bundle_id.is_some() => " call",
            RecordingMode::Call | RecordingMode::Webinar => "",
        };
        format!(
            "{}{suffix} — {}",
            self.owning_app.name,
            self.started_at.format("%Y-%m-%d %H:%M")
        )
    }

    // vagus writes `--source` unquoted into YAML, and the name can be any bundle id or `--label`.
    pub fn source(&self) -> String {
        format!(
            "{} · {}",
            yaml_safe(&self.owning_app.name),
            self.started_at.format("%Y-%m-%d %H:%M")
        )
    }
}

// Must yield a plain YAML scalar, or the indexer skips the note.
fn yaml_safe(name: &str) -> String {
    // Newlines would start a second frontmatter field.
    let collapsed = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::with_capacity(collapsed.len());
    let mut chars = collapsed.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // A colon followed by a space opens a nested mapping.
            ':' if chars.peek().is_none_or(|n| *n == ' ') => out.push('-'),
            // A hash after a space starts a comment.
            '#' if out.ends_with(' ') => {}
            // A quote or backtick can turn the value into a quoted scalar.
            '"' | '\'' | '`' => {}
            other => out.push(other),
        }
    }
    // A leading YAML indicator would change how the value parses.
    let cleaned = out
        .trim()
        .trim_start_matches(|c: char| "#&*!|>%@,-?:[]{}".contains(c))
        .trim();
    if cleaned.is_empty() {
        "Unknown app".to_string()
    } else {
        cleaned.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Recording,
    PendingTranscription,
    Transcribing,
    PendingNote,
    Done,
    Failed,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, JobStatus::Done | JobStatus::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::OwningApp;
    use chrono::TimeZone;

    fn sample() -> RecordingMeta {
        RecordingMeta {
            started_at: Local.with_ymd_and_hms(2026, 5, 29, 14, 5, 0).unwrap(),
            ended_at: None,
            owning_app: OwningApp::from_bundle_id("us.zoom.xos"),
            audio_path: PathBuf::from("/tmp/rec.wav"),
        }
    }

    #[test]
    fn title_and_source_render_app_and_time() {
        let m = sample();
        assert_eq!(m.note_title(), "Zoom call — 2026-05-29 14:05");
        assert_eq!(m.source(), "Zoom · 2026-05-29 14:05");
    }

    #[test]
    fn title_omits_call_when_no_bundle_id() {
        let mut m = sample();
        m.owning_app = OwningApp::unknown();
        assert_eq!(m.note_title(), "Unknown app — 2026-05-29 14:05");
    }

    #[test]
    fn mode_is_call_for_attributed_recordings() {
        assert_eq!(sample().mode(), RecordingMode::Call);
        let mut unknown = sample();
        unknown.owning_app = OwningApp::unknown();
        assert_eq!(unknown.mode(), RecordingMode::Call);
    }

    #[test]
    fn mode_is_webinar_for_the_tap_only_path() {
        let mut m = sample();
        m.owning_app = OwningApp {
            bundle_id: None,
            name: WEBINAR_NAME.to_string(),
        };
        assert_eq!(m.mode(), RecordingMode::Webinar);
        assert_eq!(m.note_title(), "Webinar — 2026-05-29 14:05");
        assert_eq!(m.source(), "Webinar · 2026-05-29 14:05");
    }

    #[test]
    fn source_is_yaml_frontmatter_safe() {
        let at = Local.with_ymd_and_hms(2026, 5, 29, 14, 5, 0).unwrap();
        let src = |name: &str| {
            RecordingMeta {
                started_at: at,
                ended_at: None,
                owning_app: OwningApp {
                    bundle_id: None,
                    name: name.to_string(),
                },
                audio_path: PathBuf::from("/tmp/x.wav"),
            }
            .source()
        };
        assert_eq!(src("My Call: part 2"), "My Call- part 2 · 2026-05-29 14:05");
        assert_eq!(
            src("evil\ninjected: true"),
            "evil injected- true · 2026-05-29 14:05"
        );
        assert_eq!(src("#tag"), "tag · 2026-05-29 14:05");
        assert_eq!(src("\"quoted\""), "quoted · 2026-05-29 14:05");
        assert_eq!(src("###"), "Unknown app · 2026-05-29 14:05");
    }

    #[test]
    fn terminal_states() {
        assert!(JobStatus::Done.is_terminal());
        assert!(JobStatus::Failed.is_terminal());
        assert!(!JobStatus::Recording.is_terminal());
        assert!(!JobStatus::Transcribing.is_terminal());
    }
}

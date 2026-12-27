use std::num::TryFromIntError;
use std::path::PathBuf;
use std::process::ExitStatus;

use thiserror::Error;

pub type Result<T, E = VagusError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum VagusError {
    #[error(
        "$VAGUS_BIN is set to `{}` but nothing runnable is there — fix or unset it.",
        _0.display()
    )]
    OverrideMissing(PathBuf),
    #[error(
        "`vagus` not found ({looked_in}). Install it (`brew install vagus`) or set $VAGUS_BIN — the app doesn't see your shell PATH."
    )]
    NotFound { looked_in: String },
    #[error("`{} --version` failed (exit {status}): {stderr}", bin.display())]
    ProbeFailed {
        bin: PathBuf,
        status: ExitStatus,
        stderr: String,
    },
    #[error("running `{}`", bin.display())]
    Probe {
        bin: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("spawning `{} add-note`", bin.display())]
    Spawn {
        bin: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("vagus stdin unavailable")]
    StdinUnavailable,
    #[error("writing note body to vagus stdin")]
    WriteBody(#[source] std::io::Error),
    #[error("waiting for vagus")]
    Wait(#[source] std::io::Error),
    #[error("vagus add-note failed (exit {status}): {stderr}")]
    AddNoteFailed { status: ExitStatus, stderr: String },
    #[error("vagus add-note printed no path")]
    NoPathPrinted,
    #[error("serializing transcript provenance")]
    Provenance(#[source] serde_json::Error),
}

#[derive(Debug, Error)]
pub enum NoteError {
    #[error("current-note path must not be empty")]
    EmptyPath,
    #[error("{action} {}{purpose}", path.display())]
    File {
        action: &'static str,
        path: PathBuf,
        purpose: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("{step}")]
    Refresh {
        step: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("reading or writing the note")]
    Io(#[from] std::io::Error),
    #[error("{} has no state line to flip", _0.display())]
    NoStateLine(PathBuf),
    #[error(
        "refusing to retain an unexpectedly large note prefix ({bytes} bytes) while rewriting {}",
        path.display()
    )]
    PrefixTooLarge { bytes: u64, path: PathBuf },
    #[error(
        "refusing an unexpectedly large note prefix ({bytes} bytes) after adding provenance to {}",
        path.display()
    )]
    PrefixTooLargeWithProvenance { bytes: usize, path: PathBuf },
    #[error("updating transcript provenance in {}", path.display())]
    UpdateProvenance {
        path: PathBuf,
        #[source]
        source: Box<NoteError>,
    },
    #[error("validating current-note prefix before provenance refresh")]
    ValidatePrefix(#[source] Box<NoteError>),
    #[error("invalid_current_note_provenance_prefix")]
    InvalidProvenancePrefix(#[source] Box<NoteError>),
    #[error("current-note frontmatter is missing, unterminated or exceeds the prefix limit")]
    FrontmatterUnbounded,
    #[error("current-note frontmatter is missing")]
    FrontmatterMissing,
    #[error("note has no leading YAML frontmatter")]
    NoLeadingFrontmatter,
    #[error("note has unterminated YAML frontmatter")]
    UnterminatedFrontmatter,
    #[error("note prefix is not UTF-8")]
    PrefixEncoding(#[source] std::str::Utf8Error),
    #[error("current-note provenance exceeds the prefix limit")]
    RefreshedPrefixTooLarge,
    #[error("transcript provenance exceeds the prefix limit")]
    ProvenanceTooLarge(#[source] Option<serde_json::Error>),
    #[error("serializing transcript provenance")]
    Serialize(#[source] serde_json::Error),
    #[error("current-note prefix length overflow")]
    PrefixLength(#[source] TryFromIntError),
    #[error("{0}")]
    Arithmetic(&'static str),
}

impl NoteError {
    pub(crate) fn file(
        action: &'static str,
        path: &std::path::Path,
        purpose: &'static str,
    ) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.to_path_buf();
        move |source| Self::File {
            action,
            path,
            purpose,
            source,
        }
    }

    pub(crate) fn refresh(step: &'static str) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Refresh { step, source }
    }
}

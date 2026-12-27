#![forbid(unsafe_code)]

mod compiled;
mod document;
pub mod heuristics;
pub mod review;

pub use compiled::{CompiledLexicon, Correction};
pub use document::{
    LEXICON_SCHEMA, LexiconDocument, LexiconError, LexiconRule, MAX_LEXICON_BYTES,
    MAX_RULE_TEXT_CHARS, MAX_RULES, RuleKind, RuleSource,
};
pub use heuristics::{Suspect, SuspectKind, find_suspects};
pub use review::{Decision, ReviewIo, ReviewSummary, run_review};

//! Headless CLI for the `corti` binary.
//!
//! `corti` with no arguments launches the menu-bar tray app (today's behavior). A handful of flags branch
//! off in [`crate::main`] *before* the Tauri event loop starts, run a one-shot task, and `std::process::exit`
//! — the tray, detector, and pipeline worker never start:
//!
//! ```text
//! corti --redo <recording> [--local|--aws|--backend <b>] [--print]
//! corti --list
//! corti --review <note.md>... [--lexicon <path>] [--dry-run]
//! corti --lexicon list | add <from> <to> | remove <id> | test <text>
//! corti --help | --version
//! ```
//!
//! `--redo` re-transcribes an already-captured recording with the (optionally overridden) backend and files
//! a fresh vagus note — the manual re-run for a recording transcribed by the wrong backend (e.g. AWS when
//! you wanted on-device Parakeet). It reuses the same transcription core as the pipeline worker
//! ([`crate::transcribe::transcribe_recording`]) and the same queue/vagus plumbing, so the result matches a
//! live capture. Because vagus filing isn't idempotent, a re-do files a *new* note and reports the old one
//! (from the queue) rather than deleting anything.
//!
//! Arg parsing is hand-rolled (no external crate), mirroring `crates/corti-tap/src/main.rs`.
//!
//! Tests cover the pure parser/resolver logic; the real transcription (`transcribe_recording`, which needs
//! a model dir or AWS creds) and vagus filing are exercised by manual/integration runs, not CI unit tests.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{Local, NaiveDateTime, TimeZone};
use corti_core::{ErrorChain, JobStatus, OwningApp, RecordingMeta};
use corti_queue::{Job, JobUpdate, Queue};
use corti_vagus::Vagus;

use crate::config::{AppConfig, BackendChoice};
use crate::transcribe::Backend;

const USAGE: &str = "\
corti — menu-bar call recorder + transcriber

USAGE:
    corti                                  launch the menu-bar tray app (default)
    corti --input <wav> [options]          transcribe a WAV to a note at a path you choose (primitive)
    corti --redo <recording> [options]     re-transcribe a tracked recording and file via vagus
    corti --list                           list tracked recordings and their pipeline status
    corti --review <note.md>... [options]  review old transcripts and learn corrections into the lexicon
    corti --lexicon <command>              manage the learned correction lexicon
    corti --help | -h                      show this help
    corti --version | -V                   show the version

INPUT OPTIONS (--input):
    -o, --output <path>      write the rendered note here (default: stdout)
    --title <text>           note title (default: derived from the input filename)
    --source <text>          note `source` frontmatter (default: derived from the input filename)
    --backend <aws|local>    backend to use (default: the configured backend)
    --local | --aws          shorthand for --backend local|aws
    --no-aec                 transcribe the input as-is (skip offline echo cancellation)

REDO OPTIONS (--redo):
    --backend <aws|local>    backend to use for this run (default: the configured backend)
    --local | --aws          shorthand for --backend local|aws
    --print                  print the transcript to stdout; do NOT file a note or touch the queue

REVIEW OPTIONS (--review):
    --lexicon <path>         the lexicon file to grow (default: ~/.local/share/corti/lexicon.json)
    --dry-run                show suspects and take decisions, but write nothing

LEXICON COMMANDS (--lexicon):
    list                     print every rule (id, from → to, source)
    add <from> <to>          add a word or phrase correction (case-insensitive, whole words)
    remove <id>              remove one rule by id
    test <text>              print <text> with the current rules applied

--review walks each note's turns and flags what looks wrong: near-misses to word-bank terms and existing
corrections, two spellings of one name, unknown capitalised words, and leftover fillers. For each suspect
you keep it, replace it (which saves a rule), add a phrase rule, skip that kind, or quit. Each accepted rule
is written immediately after a re-read and revision check, so it is live for the next session; the note
itself is never rewritten.

--input is the plain primitive: you give it an exact WAV and an exact --output path, it transcribes and
writes a note (frontmatter + title + transcript) — no cache/queue/vagus, nothing is filed or indexed. AEC
runs automatically on a 2-channel (mic+tap) WAV and is skipped on a mono or *-clean.wav input. A 2-channel
input writes a sibling <name>-clean.wav. To index a note written into the vault, run `vagus index`.

--redo is the convenience path: <recording> may be a recordings-cache filename, a path, a *-clean.wav, or
a bare stem (bare names resolve under ~/Library/Caches/corti/recordings, or $CORTI_RECORDINGS_DIR); it
files through vagus and reflects the new note in the queue/tray history.";

/// A parsed command line. `Run` is the default (no/blank args) and launches the tray.
#[derive(Debug, PartialEq)]
pub enum Cli {
    Run,
    Redo(RedoArgs),
    Transcribe(TranscribeArgs),
    List,
    Review(ReviewArgs),
    Lexicon(LexiconCommand),
    Help,
    Version,
}

/// Options for `--review`: notes to walk and where the lexicon lives.
#[derive(Debug, PartialEq)]
pub struct ReviewArgs {
    pub notes: Vec<String>,
    /// Lexicon path override; `None` ⇒ the app's private lexicon.
    pub lexicon: Option<String>,
    /// `--dry-run`: decide, but write nothing.
    pub dry_run: bool,
}

/// `--lexicon <command>`.
#[derive(Debug, PartialEq)]
pub enum LexiconCommand {
    List,
    Add { from: String, to: String },
    Remove { id: String },
    Test { text: String },
}

/// Options for `--redo`: corti resolves the recording (cache dir + queue) and files through vagus.
#[derive(Debug, PartialEq)]
pub struct RedoArgs {
    /// The recording as typed (filename, path, `-clean.wav`, or bare stem).
    pub input: String,
    /// Backend override for this run; `None` ⇒ the configured/env backend.
    pub backend: Option<BackendChoice>,
    /// `--print`: dump the transcript to stdout instead of filing a note.
    pub print_only: bool,
}

/// Options for `--input`: the low-level primitive — caller supplies exact paths, corti transcribes and
/// renders a note. No cache/queue/vagus resolution; nothing is filed or indexed.
#[derive(Debug, PartialEq)]
pub struct TranscribeArgs {
    /// Exact path to the input WAV.
    pub input: String,
    /// Where to write the rendered note; `None` ⇒ stdout.
    pub output: Option<String>,
    /// Note title override; `None` ⇒ derived from the input filename.
    pub title: Option<String>,
    /// Note `source` (frontmatter) override; `None` ⇒ derived from the input filename.
    pub source: Option<String>,
    /// Backend override for this run; `None` ⇒ the configured/env backend.
    pub backend: Option<BackendChoice>,
    /// `--no-aec`: transcribe the input as-is (skip offline echo cancellation).
    pub no_aec: bool,
}

/// Parse the process arguments, exiting with usage on error. Thin wrapper over [`parse_from`] (which is the
/// unit-tested core).
pub fn parse() -> Cli {
    parse_from(std::env::args().skip(1)).unwrap_or_else(|msg| {
        eprintln!("corti: {msg}\n\n{USAGE}");
        std::process::exit(1);
    })
}

/// The testable parser: `Ok(Cli)` or `Err(usage message)`.
fn parse_from<I: Iterator<Item = String>>(mut args: I) -> Result<Cli, String> {
    let Some(first) = args.next() else {
        return Ok(Cli::Run); // no args ⇒ launch the tray (unchanged default)
    };
    match first.as_str() {
        "--help" | "-h" => Ok(Cli::Help),
        "--version" | "-V" => Ok(Cli::Version),
        "--list" => match args.next() {
            Some(extra) => Err(format!("--list takes no arguments (got `{extra}`)")),
            None => Ok(Cli::List),
        },
        "--review" => {
            let mut notes = Vec::new();
            let mut lexicon = None;
            let mut dry_run = false;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--lexicon" => {
                        lexicon = Some(args.next().ok_or("--lexicon requires a path")?);
                    }
                    "--dry-run" => dry_run = true,
                    other if other.starts_with("--") => {
                        return Err(format!("unknown option to --review: `{other}`"));
                    }
                    note => notes.push(note.to_string()),
                }
            }
            if notes.is_empty() {
                return Err("--review requires at least one note path".to_string());
            }
            Ok(Cli::Review(ReviewArgs {
                notes,
                lexicon,
                dry_run,
            }))
        }
        "--lexicon" => {
            let command = args
                .next()
                .ok_or("--lexicon requires a command (list|add|remove|test)")?;
            let command = match command.as_str() {
                "list" => LexiconCommand::List,
                "add" => LexiconCommand::Add {
                    from: args.next().ok_or("--lexicon add requires <from> <to>")?,
                    to: args.next().ok_or("--lexicon add requires <from> <to>")?,
                },
                "remove" => LexiconCommand::Remove {
                    id: args.next().ok_or("--lexicon remove requires a rule id")?,
                },
                "test" => LexiconCommand::Test {
                    text: args.by_ref().collect::<Vec<_>>().join(" "),
                },
                other => {
                    return Err(format!(
                        "unknown --lexicon command `{other}` (expected list|add|remove|test)"
                    ));
                }
            };
            if let Some(extra) = args.next() {
                return Err(format!(
                    "--lexicon takes no further arguments (got `{extra}`)"
                ));
            }
            Ok(Cli::Lexicon(command))
        }
        "--redo" => {
            let input = args
                .next()
                .ok_or("--redo requires a recording (filename, path, or stem)")?;
            let mut backend = None;
            let mut print_only = false;
            // `while let` (not `for`) so `--backend` can consume the following value, mirroring corti-tap.
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--backend" => {
                        let v = args
                            .next()
                            .ok_or("--backend requires a value (aws|local)")?;
                        backend = Some(parse_backend_flag(&v)?);
                    }
                    "--local" => backend = Some(BackendChoice::Local),
                    "--aws" => backend = Some(BackendChoice::Aws),
                    "--print" | "--no-file" | "--stdout" => print_only = true,
                    "--file" => print_only = false,
                    other => return Err(format!("unknown option to --redo: `{other}`")),
                }
            }
            Ok(Cli::Redo(RedoArgs {
                input,
                backend,
                print_only,
            }))
        }
        "--input" => {
            let input = args
                .next()
                .ok_or("--input requires a path to a .wav file")?;
            let mut output = None;
            let mut title = None;
            let mut source = None;
            let mut backend = None;
            let mut no_aec = false;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--output" | "-o" => {
                        output = Some(args.next().ok_or("--output requires a path")?);
                    }
                    "--title" => title = Some(args.next().ok_or("--title requires a value")?),
                    "--source" => source = Some(args.next().ok_or("--source requires a value")?),
                    "--backend" => {
                        let v = args
                            .next()
                            .ok_or("--backend requires a value (aws|local)")?;
                        backend = Some(parse_backend_flag(&v)?);
                    }
                    "--local" => backend = Some(BackendChoice::Local),
                    "--aws" => backend = Some(BackendChoice::Aws),
                    "--no-aec" => no_aec = true,
                    other => return Err(format!("unknown option to --input: `{other}`")),
                }
            }
            Ok(Cli::Transcribe(TranscribeArgs {
                input,
                output,
                title,
                source,
                backend,
                no_aec,
            }))
        }
        other => Err(format!("unknown argument: `{other}`")),
    }
}

fn parse_backend_flag(v: &str) -> Result<BackendChoice, String> {
    match v.to_ascii_lowercase().as_str() {
        "aws" => Ok(BackendChoice::Aws),
        "local" => Ok(BackendChoice::Local),
        other => Err(format!("unknown backend `{other}` (expected aws|local)")),
    }
}

/// Run a parsed command (everything except `Run`, which [`crate::main`] handles by launching the tray) and
/// return a process exit code (0 ok, 1 error/usage).
pub fn dispatch(cli: Cli) -> i32 {
    let result = match cli {
        Cli::Run => return 0, // main intercepts Run before dispatch; never reached.
        Cli::Help => {
            println!("{USAGE}");
            return 0;
        }
        Cli::Version => {
            println!("corti {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Cli::List => run_list(),
        Cli::Redo(args) => run_redo(args),
        Cli::Transcribe(args) => run_transcribe(args),
        Cli::Review(args) => run_review(args),
        Cli::Lexicon(command) => run_lexicon(command),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("corti: {e:#}");
            1
        }
    }
}

/// `--review`: walk each note's turns, flag suspects, and grow the lexicon one accepted rule at a time.
fn run_review(args: ReviewArgs) -> Result<()> {
    use corti_lexicon::{CompiledLexicon, find_suspects, run_review};

    let path = match args.lexicon.as_deref() {
        Some(path) => PathBuf::from(path),
        None => crate::lexicon::lexicon_path()?,
    };
    let mut document = crate::lexicon::load_at(&path)?;
    let bank: Vec<String> = crate::word_bank::load()
        .map(|bank| bank.entries().to_vec())
        .unwrap_or_default();
    let mut io = StdReviewIo {
        dry_run: args.dry_run,
    };
    for note in &args.notes {
        let text = std::fs::read_to_string(note).with_context(|| format!("reading {note}"))?;
        let transcript = corti_core::DiarizedTranscript::parse_markdown(&text);
        if transcript.segments.is_empty() {
            eprintln!("{note}: no transcript turns found; skipped");
            continue;
        }
        let compiled = CompiledLexicon::compile(&document).context("compiling the lexicon")?;
        let suspects = find_suspects(&transcript.segments, &bank, &compiled);
        println!(
            "{note}: {} turn(s), {} suspect(s){}",
            transcript.segments.len(),
            suspects.len(),
            if args.dry_run { " (dry run)" } else { "" }
        );
        let now = chrono::Utc::now().to_rfc3339();
        let dry_run = args.dry_run;
        let mut revision = document.revision();
        let mut latest = document.clone();
        let summary = run_review(&suspects, &mut io, &now, |rule| {
            if dry_run {
                return Ok(());
            }
            let saved = crate::lexicon::add_rule_checked(&path, rule, revision)
                .map_err(|error| format!("{error:#}"))?;
            revision = saved.revision();
            latest = saved;
            Ok(())
        });
        document = latest;
        println!(
            "{note}: reviewed {}, kept {}, rules added {}, skipped {}, refused {}{}",
            summary.reviewed,
            summary.kept,
            summary.rules_added,
            summary.skipped,
            summary.refused,
            if summary.quit { ", quit" } else { "" }
        );
        if summary.quit {
            break;
        }
    }
    println!(
        "lexicon: {} rule(s) at revision {} ({})",
        document.rules().len(),
        document.revision(),
        path.display()
    );
    if document.rules().is_empty() {
        println!("no corrections yet; the next live session runs without a lexicon");
    } else {
        println!("corrections apply to the next transcript and the next live session");
    }
    Ok(())
}

/// Terminal prompts for the review session: one line per suspect, one key per decision.
struct StdReviewIo {
    dry_run: bool,
}

impl corti_lexicon::ReviewIo for StdReviewIo {
    fn decide(
        &mut self,
        suspect: &corti_lexicon::Suspect,
        index: usize,
        total: usize,
    ) -> corti_lexicon::Decision {
        use corti_lexicon::Decision;
        println!();
        println!(
            "[{index}/{total}] {}",
            corti_lexicon::review::describe(suspect)
        );
        println!("    {}", suspect.context);
        loop {
            print!(
                "    (k)eep · r <text> replace · a <from> => <to> phrase rule · (s)kip this kind · (q)uit{} > ",
                if self.dry_run { " [dry run]" } else { "" }
            );
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
                return Decision::Quit;
            }
            let line = line.trim();
            let (key, rest) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "" | "k" | "keep" => return Decision::Keep,
                "s" | "skip" => return Decision::SkipKind,
                "q" | "quit" => return Decision::Quit,
                "r" | "replace" if !rest.trim().is_empty() => {
                    return Decision::Rule {
                        to: rest.trim().to_string(),
                    };
                }
                "a" | "add" => {
                    if let Some((from, to)) = rest.split_once("=>")
                        && !from.trim().is_empty()
                        && !to.trim().is_empty()
                    {
                        return Decision::RuleFrom {
                            from: from.trim().to_string(),
                            to: to.trim().to_string(),
                        };
                    }
                    println!("    a needs `a <from> => <to>`");
                }
                _ => println!("    k, r <text>, a <from> => <to>, s, or q"),
            }
        }
    }

    fn notify(&mut self, message: &str) {
        println!("    {message}");
    }
}

/// `--lexicon`: inspect or edit the learned correction lexicon by hand.
fn run_lexicon(command: LexiconCommand) -> Result<()> {
    use corti_lexicon::{CompiledLexicon, LexiconRule, RuleSource};

    let path = crate::lexicon::lexicon_path()?;
    let document = crate::lexicon::load_at(&path)?;
    match command {
        LexiconCommand::List => {
            if document.rules().is_empty() {
                println!("no rules ({})", path.display());
                return Ok(());
            }
            println!(
                "{} rule(s) at revision {} ({})",
                document.rules().len(),
                document.revision(),
                path.display()
            );
            for rule in document.rules() {
                println!(
                    "{}  {:<8} {:?}  {} → {}",
                    rule.id,
                    format!("{:?}", rule.source).to_lowercase(),
                    rule.kind,
                    rule.from,
                    rule.to
                );
            }
        }
        LexiconCommand::Add { from, to } => {
            let rule = LexiconRule::new(
                &from,
                &to,
                RuleSource::Manual,
                chrono::Utc::now().to_rfc3339(),
            )
            .context("building the rule")?;
            let id = rule.id.clone();
            let saved = crate::lexicon::add_rule_checked(&path, rule, document.revision())?;
            println!(
                "added {id}: {from} → {to} (revision {}, {} rule(s))",
                saved.revision(),
                saved.rules().len()
            );
        }
        LexiconCommand::Remove { id } => {
            let next = document.without_rule(&id).context("removing the rule")?;
            crate::lexicon::save_at(&path, &next)?;
            println!(
                "removed {id} (revision {}, {} rule(s))",
                next.revision(),
                next.rules().len()
            );
        }
        LexiconCommand::Test { text } => {
            let compiled = CompiledLexicon::compile(&document).context("compiling the lexicon")?;
            let ids = compiled.matching_rule_ids(&text);
            match compiled.apply(&text) {
                Some(applied) => {
                    println!("{applied}");
                    eprintln!("applied: {}", ids.join(", "));
                }
                None => {
                    println!("{text}");
                    eprintln!("no rule applies");
                }
            }
        }
    }
    Ok(())
}

/// `--list`: every tracked recording, newest first, with its status and filed note (if any).
fn run_list() -> Result<()> {
    let queue = Queue::open().context("opening the job queue")?;
    let jobs = queue.all().context("reading recordings")?;
    if jobs.is_empty() {
        println!("no recordings tracked yet");
        return Ok(());
    }
    // `all()` is oldest-first; show newest first.
    for job in jobs.iter().rev() {
        let when = job.started_at.format("%Y-%m-%d %H:%M");
        let note = job
            .note_path
            .as_deref()
            .map(|p| format!("  → {}", p.display()))
            .unwrap_or_default();
        println!(
            "{:<23}  {:<16}  {when}  {:<12}{note}",
            job.id,
            job.owning_app,
            status_label(job.status),
        );
    }
    Ok(())
}

/// A short, lowercase label for a pipeline status (the `--list` column).
fn status_label(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Recording => "recording",
        JobStatus::PendingTranscription => "pending",
        JobStatus::Transcribing => "transcribing",
        JobStatus::PendingNote => "filing",
        JobStatus::Done => "done",
        JobStatus::Failed => "failed",
    }
}

/// `--redo`: re-transcribe `args.input` with the (optionally overridden) backend, then file a fresh note (or
/// print it with `--print`).
fn run_redo(args: RedoArgs) -> Result<()> {
    // Load config, then let the CLI backend flag win for THIS run. Env (`CORTI_TRANSCRIBE_BACKEND`) still
    // applies underneath when no flag is given.
    let mut cfg = AppConfig::load();
    if let Some(choice) = args.backend {
        cfg.transcribe_backend = choice;
    }
    let backend_label = cfg.backend_name();
    if backend_label == "none" {
        bail!(
            "the requested transcription backend is not compiled into this build (have: {})",
            compiled_backends()
        );
    }
    // Open the queue best-effort: a missing/locked queue must not block re-doing an on-disk file. When it
    // opens it gives us the authoritative recording metadata + the old note path, and lets us reflect the
    // new note back so `--list`/tray history point at it.
    let queue = Queue::open()
        .map_err(|e| {
            eprintln!(
                "[corti] queue unavailable ({e}); resolving from disk only",
                e = ErrorChain(&e)
            )
        })
        .ok();

    let resolved = resolve_recording(&args.input, queue.as_ref())?;
    let authority_audio = resolved
        .audio
        .with_file_name(format!("{}.wav", resolved.id));
    let original_backend = match queue.as_ref() {
        Some(queue) => {
            crate::jobs::durable_original_backend(queue, &resolved.id, &authority_audio)?
        }
        None => crate::checkpoint::FilingCheckpoint::load(&authority_audio)
            .ok()
            .and_then(|checkpoint| checkpoint.original_backend),
    };
    let selected = match cfg.transcribe_backend {
        BackendChoice::Local => crate::transcribe::FirstAsrBackend::Local,
        BackendChoice::Aws => crate::transcribe::FirstAsrBackend::Aws,
    };
    require_redo_backend(args.backend, selected, original_backend)?;
    let mut recording_quality = load_redo_quality(
        queue.as_ref(),
        &resolved.id,
        &resolved.audio,
        resolved.capture_processing.as_ref(),
    )?;
    let aec_cfg = cfg.aec_config();
    let already_clean = resolved
        .audio
        .file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with("-clean.wav"));
    let offline_aec = crate::transcribe::recording_aec_plan(
        resolved.capture_processing.as_ref(),
        cfg.aec_enabled,
        &aec_cfg,
        already_clean,
    );
    eprintln!(
        "[corti] re-transcribing {} (id {}) with {backend_label}; offline AEC {}",
        resolved.audio.display(),
        resolved.id,
        if offline_aec.is_some() { "on" } else { "off" },
    );

    let provenance_cfg = cfg.clone();
    let backend = Backend::init(cfg);
    let mut evidence = None;
    let evidence_request = (!args.print_only
        && resolved.had_row
        && provenance_cfg.evidence.enabled)
        .then_some(crate::evidence::integration::BatchRequest {
            output: &mut evidence,
            capture: resolved.capture_processing.as_ref(),
            already_clean,
            kind: corti_transcribe::evidence::StageKind::FallbackAsr,
        });
    let (decoded, used, aec_outcome, audio_evidence) =
        crate::transcribe::transcribe_recording_with_evidence(
            &backend,
            offline_aec.as_ref(),
            crate::transcribe::TranscriptionAttempt::fresh(&resolved.id)
                .with_capture_processing(resolved.capture_processing.as_ref())
                .with_quality(&mut recording_quality.quality),
            &resolved.meta,
            &resolved.audio,
            evidence_request,
        )
        .map_err(|error| {
            recording_quality.retain_failed_attempt(
                error,
                &resolved.id,
                &resolved.audio,
                args.print_only,
            )
        })?;
    recording_quality.quality = decoded.quality;
    let transcript = decoded.transcript;
    eprintln!(
        "[corti] transcribed {} segment(s) from {}",
        transcript.segments.len(),
        used.display(),
    );

    settle_successful_redo_quality(
        decoded.decode_complete,
        args.backend,
        backend.identity(),
        original_backend,
        &mut recording_quality,
    )?;
    let body = crate::provenance::quality_body(
        &resolved.meta,
        &transcript,
        Some(&recording_quality.quality),
        Some(recording_quality.storage_status),
    );
    if args.print_only {
        // Print mode retains source-time and partial-coverage markers; vault/queue remain untouched.
        print!("{body}");
        return Ok(());
    }

    crate::transcribe::persist_recording_quality(
        &resolved.id,
        &resolved.audio,
        &recording_quality,
    )?;
    if let Some(evidence) = evidence.as_mut() {
        evidence.final_prose(&transcript, false);
        evidence.settle_quality(&recording_quality.quality);
        let _ = evidence.persist(&resolved.meta.audio_path);
    }

    let aec_execution = redo_aec_execution(
        resolved.capture_processing.as_ref(),
        offline_aec.as_ref(),
        aec_outcome,
        already_clean,
    );
    let mut provenance = crate::provenance::from_config_with_aec(
        &provenance_cfg,
        corti_vagus::provenance::GenerationMode::Batch,
        aec_execution,
        audio_evidence,
    );
    crate::provenance::attach_quality(
        &mut provenance,
        &recording_quality.quality,
        Some(recording_quality.storage_status),
    )?;
    let vagus = Vagus::discover()
        .context("vagus not available (needed to file the note; pass --print to skip filing)")?;
    let note = vagus
        .add_note(
            &resolved.meta.note_title(),
            &resolved.meta.source(),
            &body,
            &provenance,
        )
        .context("filing the note into vagus")?;
    println!("filed note: {}", note.display());

    // Best-effort: point the queue row at the new note. The note is already filed, so this column is purely
    // cosmetic — a brief lock race against a running tray is harmless and just skips the update.
    if resolved.had_row
        && let Some(q) = &queue
        && let Err(e) = q.update(
            &resolved.id,
            JobUpdate {
                status: Some(JobStatus::Done),
                note_path: Some(note.clone()),
                ..Default::default()
            },
        )
    {
        eprintln!(
            "[corti] note filed, but could not update the queue row for {} ({e})",
            resolved.id,
            e = ErrorChain(&e)
        );
    }

    // Report (never delete) the stale note from the earlier run so you can remove it yourself.
    if let Some(old) = resolved.old_note
        && old != note
    {
        println!("previous note left in place (delete it if you no longer want it):");
        println!("  {}", old.display());
    }

    Ok(())
}

/// Read every existing quality authority before redo. Checkpoints/jobs are transient historical
/// inputs; their stale live entries cannot undo recovery already retained with the recording.
fn load_redo_quality(
    queue: Option<&Queue>,
    id: &str,
    audio: &Path,
    capture: Option<&corti_capture::CaptureProcessing>,
) -> Result<crate::transcribe::RecordingQuality> {
    let mut quality = crate::transcribe::load_recording_quality(id, audio, capture)?;
    if let Some(queue) = queue {
        crate::jobs::merge_durable_settled_quality(queue, id, &mut quality.quality)?;
    }
    let authority_audio = audio.with_file_name(format!("{id}.wav"));
    if crate::checkpoint::path_for(&authority_audio).exists()
        && let Some(checkpoint) =
            crate::checkpoint::FilingCheckpoint::load(&authority_audio)?.quality
    {
        crate::jobs::merge_historical_quality(&mut quality.quality, &checkpoint)?;
    }
    Ok(quality)
}

/// An explicit local redo is the user-authorized recovery path, even for legacy/changed origins.
/// Settings changes alone cannot authorize a different automatic backend or a new upload.
fn require_redo_backend(
    explicit: Option<BackendChoice>,
    selected: crate::transcribe::FirstAsrBackend,
    original: Option<crate::transcribe::FirstAsrBackend>,
) -> Result<()> {
    let authorized = if explicit == Some(BackendChoice::Local) {
        selected == crate::transcribe::FirstAsrBackend::Local
    } else {
        original == Some(selected)
    };
    if authorized {
        Ok(())
    } else {
        anyhow::bail!("redo backend is changed or unknown; use --redo <id> --local")
    }
}

/// A partial decode cannot settle historical or current processing loss. Historical origin remains a
/// separate fact; neither current configuration nor explicit local recovery may rewrite it.
fn settle_successful_redo_quality(
    decode_complete: bool,
    explicit: Option<BackendChoice>,
    actual: crate::transcribe::FirstAsrBackend,
    original: Option<crate::transcribe::FirstAsrBackend>,
    quality: &mut crate::transcribe::RecordingQuality,
) -> Result<()> {
    if !decode_complete || !quality.storage_complete() {
        return Ok(());
    }
    let outcome = match explicit {
        Some(BackendChoice::Local) if actual == crate::transcribe::FirstAsrBackend::Local => {
            corti_core::BatchRecoveryOutcome::ExplicitLocalWholeFileSuccess
        }
        Some(BackendChoice::Local) => corti_core::BatchRecoveryOutcome::DifferentBackend,
        _ if original == Some(actual) => {
            corti_core::BatchRecoveryOutcome::SameBackendWholeFileSuccess
        }
        _ => corti_core::BatchRecoveryOutcome::UnknownBackend,
    };
    quality.quality.resolve_processing_after_batch(outcome)?;
    Ok(())
}

fn redo_aec_execution<'a>(
    processing: Option<&'a corti_capture::CaptureProcessing>,
    offline: Option<&'a crate::transcribe::OfflineAec>,
    outcome: crate::transcribe::OfflineAecOutcome,
    already_clean: bool,
) -> crate::provenance::AecExecution<'a> {
    let capture_fallback = processing.is_some_and(|processing| {
        matches!(
            &processing.aec,
            corti_capture::CaptureAecState::RawFallback { .. }
        )
    });
    if let Some(aec) = offline {
        return crate::provenance::AecExecution::Offline {
            config: &aec.config,
            lookahead_seconds: aec.lookahead_seconds,
            outcome,
            capture_fallback,
        };
    }
    if already_clean {
        return match processing.map(|processing| &processing.aec) {
            Some(corti_capture::CaptureAecState::RawFallback {
                config,
                lookahead_seconds,
            }) => crate::provenance::AecExecution::Offline {
                config,
                lookahead_seconds: *lookahead_seconds,
                outcome: crate::transcribe::OfflineAecOutcome::Applied,
                capture_fallback: true,
            },
            _ => crate::provenance::AecExecution::PreprocessedUnknown,
        };
    }
    processing.map_or(
        crate::provenance::AecExecution::Disabled,
        crate::provenance::AecExecution::Capture,
    )
}

/// `--input`: the low-level primitive. Transcribe an explicit WAV and render a note to `--output` (or
/// stdout). No cache/queue/vagus resolution — the caller owns the paths and any filing/indexing.
fn run_transcribe(args: TranscribeArgs) -> Result<()> {
    let mut cfg = AppConfig::load();
    if let Some(choice) = args.backend {
        cfg.transcribe_backend = choice;
    }
    let backend_label = cfg.backend_name();
    if backend_label == "none" {
        bail!(
            "the requested transcription backend is not compiled into this build (have: {})",
            compiled_backends()
        );
    }

    let input = Path::new(&args.input);
    if !input.exists() {
        bail!("no such file: {}", input.display());
    }
    let name = input
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = stem_from_name(&name);
    // The file-to-file AEC pass runs by default here — `--input` is the one path that still sees audio corti
    // did not capture and clean in flight. `--no-aec` forces it off, and an already-`-clean.wav` is never
    // re-cancelled (write_clean_wav itself reports "nothing to do" for a mono/tap-only WAV via Ok(None)).
    let aec_enabled = !args.no_aec && !name.ends_with("-clean.wav");
    let job_id = if stem.is_empty() {
        "input".to_string()
    } else {
        stem.clone()
    };
    let meta = derive_meta_from_stem(&stem, input);
    let mut recording_quality = crate::transcribe::load_recording_quality(&job_id, input, None)?;

    eprintln!(
        "[corti] transcribing {} with {backend_label}; AEC {}",
        input.display(),
        if aec_enabled { "on" } else { "off" },
    );
    let aec_cfg = cfg.aec_config();
    let offline_aec = aec_enabled.then(|| crate::transcribe::OfflineAec::current(aec_cfg));
    let provenance_cfg = cfg.clone();
    let backend = Backend::init(cfg);
    let (decoded, used, aec_outcome, audio_evidence) = crate::transcribe::transcribe_recording(
        &backend,
        offline_aec.as_ref(),
        crate::transcribe::TranscriptionAttempt::fresh(&job_id)
            .with_quality(&mut recording_quality.quality),
        &meta,
        input,
    )
    .context("transcription failed")?;
    recording_quality.quality = decoded.quality;
    let transcript = decoded.transcript;
    eprintln!(
        "[corti] transcribed {} segment(s) from {}",
        transcript.segments.len(),
        used.display(),
    );

    let aec_execution = if let Some(aec) = offline_aec.as_ref() {
        crate::provenance::AecExecution::Offline {
            config: &aec.config,
            lookahead_seconds: aec.lookahead_seconds,
            outcome: aec_outcome,
            capture_fallback: false,
        }
    } else if name.ends_with("-clean.wav") {
        crate::provenance::AecExecution::PreprocessedUnknown
    } else {
        crate::provenance::AecExecution::Disabled
    };
    let mut provenance = crate::provenance::from_config_with_aec(
        &provenance_cfg,
        corti_vagus::provenance::GenerationMode::Batch,
        aec_execution,
        audio_evidence,
    );
    // A fresh explicit input does not establish ownership of any previous processing-loss history.
    crate::provenance::attach_quality(
        &mut provenance,
        &recording_quality.quality,
        Some(recording_quality.storage_status),
    )?;
    let title = args.title.unwrap_or_else(|| meta.note_title());
    let source = args.source.unwrap_or_else(|| meta.source());
    let body = crate::provenance::quality_body(
        &meta,
        &transcript,
        Some(&recording_quality.quality),
        Some(recording_quality.storage_status),
    );
    let note = render_note(&title, &source, &body, &provenance, Local::now())
        .context("rendering transcript provenance")?;

    match &args.output {
        Some(path) => {
            std::fs::write(path, &note).with_context(|| format!("writing note to {path}"))?;
            println!("wrote note: {path}");
        }
        None => print!("{note}"),
    }
    Ok(())
}

/// Render a standalone note — YAML frontmatter + an H1 title + `body` — mirroring what `vagus add-note`
/// produces, so a note written by `--input --output` matches one filed by `--redo`/vagus. corti renders
/// this itself on purpose: the `vagus` CLI can only file into its own inbox with its own generated
/// filename, and `--input` exists precisely to let the caller choose the path. This duplicates vagus's
/// frontmatter shape (`created`/`status`/`source`); keep it in sync if vagus's note format changes.
fn render_note(
    title: &str,
    source: &str,
    body: &str,
    provenance: &corti_vagus::provenance::TranscriptProvenance,
    created: chrono::DateTime<Local>,
) -> Result<String> {
    Ok(format!(
        "---\ncreated: {}\nstatus: inbox\nsource: {source}\n{}---\n\n# {title}\n\n{body}",
        created.format("%Y-%m-%dT%H:%M"),
        provenance.frontmatter_line()?,
    ))
}

/// A recording resolved for re-transcription: which audio file to feed the backend, the metadata for the
/// note, and bookkeeping about its queue row.
struct Resolved {
    /// The durable id (queue job id / recording stem).
    id: String,
    /// The audio file to transcribe (raw 2-track WAV, or a `-clean.wav` when the raw is gone).
    audio: PathBuf,
    /// Metadata for the filed note (authoritative from the queue, else synthesized from the filename).
    meta: RecordingMeta,
    /// The note filed by the previous run, if any (reported so the user can delete the stale one).
    old_note: Option<PathBuf>,
    /// Capture-time processing identity; absent for pre-v3/foreign recordings.
    capture_processing: Option<corti_capture::CaptureProcessing>,
    /// Whether a queue row exists (⇒ safe to write the new note path back).
    had_row: bool,
}

/// Resolve the `--redo` argument to a [`Resolved`]. Prefers the durable queue row (authoritative metadata +
/// the old note); falls back to the on-disk file and metadata synthesized from the filename.
fn resolve_recording(input: &str, queue: Option<&Queue>) -> Result<Resolved> {
    let path = Path::new(input);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .with_context(|| format!("`{input}` is not a recording path"))?;
    let stem = stem_from_name(&name);
    if stem.is_empty() {
        bail!("`{input}` has no recording stem to identify");
    }
    let has_parent = path.parent().is_some_and(|p| !p.as_os_str().is_empty());

    // The durable row (by stem) is authoritative for app/timestamps and carries the old note path.
    let row = match queue {
        Some(q) => q.get(&stem).context("reading the job queue")?,
        None => None,
    };

    let audio = if has_parent {
        // An explicit path: honor exactly what was given.
        if !path.exists() {
            bail!("no such file: {}", path.display());
        }
        path.to_path_buf()
    } else {
        resolve_audio_in_cache(&stem, &name, row.as_ref())?
    };

    let (id, meta, old_note, capture_processing, had_row) = match &row {
        Some(job) => (
            job.id.clone(),
            job.meta(),
            job.note_path.clone(),
            crate::transcribe::decode_capture_processing(job.capture_processing.as_deref())?,
            true,
        ),
        None => (
            stem.clone(),
            derive_meta_from_stem(&stem, &audio),
            None,
            None,
            false,
        ),
    };

    Ok(Resolved {
        id,
        audio,
        meta,
        old_note,
        capture_processing,
        had_row,
    })
}

/// Resolve a bare filename/stem to an audio file in the recordings cache. Prefers the WAV the row was
/// recorded to; with no row, looks up the literal name, then `<stem>.wav`. The `-clean.wav` fallback covers
/// legacy/raw recovery and explicit-input derivatives; marker-positive ordinary capture creates no sibling.
fn resolve_audio_in_cache(stem: &str, name: &str, row: Option<&Job>) -> Result<PathBuf> {
    if let Some(job) = row {
        if job.audio_path.exists() {
            return Ok(job.audio_path.clone());
        }
        let clean = corti_capture::clean_wav_path(&job.audio_path);
        if clean.exists() {
            return Ok(clean);
        }
        bail!(
            "recording `{stem}` is tracked but its audio file is gone (pruned by the 30-day retention?); \
             nothing to re-transcribe"
        );
    }

    let dir = corti_capture::recordings_dir().context("resolving the recordings cache dir")?;
    let literal = dir.join(name);
    if literal.exists() {
        return Ok(literal);
    }
    let raw = dir.join(format!("{stem}.wav"));
    if raw.exists() {
        return Ok(raw);
    }
    let clean = dir.join(format!("{stem}-clean.wav"));
    if clean.exists() {
        return Ok(clean);
    }
    bail!(
        "no recording found for `{name}` in {} (looked for {stem}.wav and {stem}-clean.wav)",
        dir.display()
    );
}

/// Recover the canonical recording stem (= queue job id) from a file name: drop a trailing `.wav`, then a
/// trailing `-clean` (the AEC-output suffix). `20260608-160056-slack-clean.wav` → `20260608-160056-slack`.
fn stem_from_name(name: &str) -> String {
    let no_wav = name.strip_suffix(".wav").unwrap_or(name);
    no_wav.strip_suffix("-clean").unwrap_or(no_wav).to_string()
}

/// Synthesize a [`RecordingMeta`] for a recording that isn't in the queue, from its filename. The
/// `YYYYMMDD-HHMMSS-` prefix gives the start time; the trailing slug gives a humanized app name. `bundle_id`
/// stays `None` (unrecoverable), which also keeps `note_title()` from inventing a `" call"` suffix. A
/// bad/short prefix falls back to "now" so re-do still works on a hand-named file.
fn derive_meta_from_stem(stem: &str, audio: &Path) -> RecordingMeta {
    RecordingMeta {
        started_at: parse_stem_timestamp(stem).unwrap_or_else(Local::now),
        ended_at: None,
        owning_app: owning_app_from_stem(stem),
        audio_path: audio.to_path_buf(),
    }
}

/// Parse the `YYYYMMDD-HHMMSS` prefix of a recording stem into a local datetime. `None` if the prefix isn't
/// a valid timestamp (e.g. a hand-named file).
fn parse_stem_timestamp(stem: &str) -> Option<chrono::DateTime<Local>> {
    // The timestamp prefix is exactly 15 chars: 8 (date) + 1 (`-`) + 6 (time).
    let prefix: String = stem.chars().take(15).collect();
    let naive = NaiveDateTime::parse_from_str(&prefix, "%Y%m%d-%H%M%S").ok()?;
    Local.from_local_datetime(&naive).single()
}

/// The [`OwningApp`] from a recording stem. For a corti stem (timestamp prefix) the app is the trailing
/// slug: `20260608-160056-microsoft-teams` → `Microsoft Teams`. For an arbitrary `--input` filename with no
/// timestamp, the whole stem is humanized (`team-standup` → `Team Standup`). An empty slug falls back to
/// [`OwningApp::unknown`].
fn owning_app_from_stem(stem: &str) -> OwningApp {
    let slug = if parse_stem_timestamp(stem).is_some() {
        stem.get(16..).unwrap_or("") // after the 16-char `YYYYMMDD-HHMMSS-` prefix
    } else {
        stem
    }
    .trim_matches('-');
    if slug.is_empty() {
        OwningApp::unknown()
    } else {
        OwningApp {
            bundle_id: None,
            name: humanize_slug(slug),
        }
    }
}

/// Title-case a dash-separated recording slug: `slack` → `Slack`, `microsoft-teams` → `Microsoft Teams`.
fn humanize_slug(slug: &str) -> String {
    slug.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Comma-separated list of transcription backends compiled into this build (for error messages).
fn compiled_backends() -> String {
    let mut v = Vec::new();
    if cfg!(feature = "aws") {
        v.push("aws");
    }
    if cfg!(feature = "local") {
        v.push("local");
    }
    if v.is_empty() {
        "none".to_string()
    } else {
        v.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redo_backend_requires_known_origin_except_explicit_local_recovery() {
        use crate::transcribe::FirstAsrBackend::{Aws, Local};
        for original in [None, Some(Local), Some(Aws)] {
            assert!(require_redo_backend(Some(BackendChoice::Local), Local, original).is_ok());
            for selected in [Local, Aws] {
                assert_eq!(
                    require_redo_backend(None, selected, original).is_ok(),
                    original == Some(selected)
                );
            }
        }
        assert!(require_redo_backend(Some(BackendChoice::Aws), Aws, None).is_err());
        assert!(require_redo_backend(Some(BackendChoice::Aws), Aws, Some(Local)).is_err());
        assert!(require_redo_backend(Some(BackendChoice::Aws), Aws, Some(Aws)).is_ok());
        assert!(require_redo_backend(Some(BackendChoice::Local), Aws, Some(Aws)).is_err());
        for (explicit, selected) in [(None, Local), (None, Aws), (Some(BackendChoice::Aws), Aws)] {
            let mut calls = 0;
            let result = require_redo_backend(explicit, selected, None).map(|()| {
                calls += 1;
            });
            assert!(result.is_err());
            assert_eq!(
                calls, 0,
                "unknown default/AWS redo must refuse before execution"
            );
        }
    }

    #[test]
    fn partial_redo_decode_cannot_resolve_prior_or_current_processing_loss() {
        use crate::transcribe::{FirstAsrBackend, RecordingQuality, RecordingStorageStatus};
        let mut quality = redo_processing_quality(true);
        let prior = quality
            .spans
            .iter()
            .find(|span| span.class == corti_core::QualityClass::ProcessingLoss)
            .copied()
            .unwrap();
        quality
            .insert_span(corti_core::QualitySpan {
                cause: corti_core::QualityCause::DecodeFailure,
                stage: corti_core::QualityStage::Batch,
                ..prior
            })
            .unwrap();
        let expected = quality.clone();
        let mut quality = RecordingQuality {
            quality,
            storage_status: RecordingStorageStatus::AudioDurable,
            settled_snapshot: None,
        };
        settle_successful_redo_quality(
            false,
            Some(BackendChoice::Local),
            FirstAsrBackend::Local,
            Some(FirstAsrBackend::Local),
            &mut quality,
        )
        .unwrap();
        assert_eq!(
            quality.quality, expected,
            "partial local decode must retain both prior and current failure obligations"
        );
    }

    fn redo_processing_quality(source_loss: bool) -> corti_core::QualityRecord {
        use corti_core::{
            CaptureEpoch, CaptureEpochReason, QualityCause, QualityClass, QualityRecord,
            QualityResolution, QualitySpan, QualityStage, QualityTrack,
        };
        let mut quality = QualityRecord::observed();
        quality
            .insert_epoch(CaptureEpoch {
                id: 0,
                source_start_ns: Some(0),
                source_rate_hz: 8_000,
                source_frame_base: 0,
                retained_start_frame: 0,
                retained_rate_hz: 8_000,
                mic_channels: 1,
                tap_channels: 1,
                reason: CaptureEpochReason::Start,
            })
            .unwrap();
        quality
            .insert_span(QualitySpan {
                epoch: 0,
                start_frame: 2,
                end_frame: 4,
                track: QualityTrack::Both,
                cause: QualityCause::TeeDrop,
                class: QualityClass::ProcessingLoss,
                stage: QualityStage::Live,
                resolution: QualityResolution::Outstanding,
            })
            .unwrap();
        if source_loss {
            quality
                .insert_span(QualitySpan {
                    epoch: 0,
                    start_frame: 6,
                    end_frame: 8,
                    track: QualityTrack::Both,
                    cause: QualityCause::RingOverflow,
                    class: QualityClass::SourceLoss,
                    stage: QualityStage::Capture,
                    resolution: QualityResolution::Outstanding,
                })
                .unwrap();
        }
        quality
    }

    #[test]
    fn local_redo_after_backend_refusal_recovers_processing_without_rewriting_source() {
        use crate::transcribe::{FirstAsrBackend, RetryOrigin};
        use corti_core::{
            QualityCause, QualityClass, QualityCoverage, QualityResolution, QualityStage,
            QualityTrack, SourceCompleteness,
        };
        for prior_loss in [false, true] {
            for source_loss in [false, true] {
                for coverage in [QualityCoverage::Observed, QualityCoverage::LegacyUnknown] {
                    let dir = std::env::temp_dir().join(format!(
                        "corti-redo-refusal-{}-{prior_loss}-{source_loss}-{coverage:?}",
                        std::process::id()
                    ));
                    std::fs::create_dir_all(&dir).unwrap();
                    let audio = dir.join("recording.wav");
                    let mut captured = redo_processing_quality(source_loss);
                    captured
                        .spans
                        .retain(|span| span.class == QualityClass::SourceLoss);
                    captured.coverage = coverage;
                    let mut store = corti_core::quality_store::QualityStore::begin(
                        &audio,
                        "recording",
                        &captured,
                    )
                    .unwrap();
                    let mut writer = hound::WavWriter::create(
                        &audio,
                        hound::WavSpec {
                            channels: 2,
                            sample_rate: 8_000,
                            bits_per_sample: 32,
                            sample_format: hound::SampleFormat::Float,
                        },
                    )
                    .unwrap();
                    for _ in 0..32 {
                        writer.write_sample(0.0_f32).unwrap();
                    }
                    writer.finalize().unwrap();
                    store.prepare_finalization(&captured, 16).unwrap();
                    store.complete_after_audio_sync(16).unwrap();
                    drop(store);
                    let mut live = captured.clone();
                    if prior_loss {
                        live.insert_span(corti_core::QualitySpan {
                            epoch: 0,
                            start_frame: 8,
                            end_frame: 10,
                            track: QualityTrack::Mic,
                            cause: QualityCause::MicTapMismatch,
                            class: QualityClass::ProcessingLoss,
                            stage: QualityStage::Live,
                            resolution: QualityResolution::Outstanding,
                        })
                        .unwrap();
                    }
                    let mut processing = corti_capture::CaptureProcessing::disabled();
                    processing.quality = Some(captured.clone());
                    let immutable_carrier = serde_json::to_string(&processing).unwrap();
                    let queue = Queue::open_at(dir.join("queue.sqlite")).unwrap();
                    let id = queue
                        .enqueue_with_capture_processing(
                            &RecordingMeta {
                                audio_path: audio.clone(),
                                started_at: Local::now(),
                                ended_at: None,
                                owning_app: OwningApp::unknown(),
                            },
                            Some(&immutable_carrier),
                        )
                        .unwrap();
                    let payload = crate::jobs::with_settled_quality(
                        crate::jobs::retry_payload_with_origin(
                            &id,
                            None,
                            Some(FirstAsrBackend::Local),
                        ),
                        Some(&live),
                    )
                    .unwrap();
                    queue
                        .jobs()
                        .enqueue_recording(
                            crate::jobs::RETRY_TRANSCRIPTION,
                            &payload,
                            5,
                            chrono::Utc::now(),
                        )
                        .unwrap();
                    let claim = queue.jobs().claim_due(chrono::Utc::now()).unwrap().unwrap();
                    let origin = RetryOrigin::Retry(Some(FirstAsrBackend::Local));
                    let mut external_effects = 0;
                    assert!(
                        origin
                            .dispatch(FirstAsrBackend::Aws, || {
                                external_effects += 1;
                                Ok(())
                            })
                            .is_err()
                    );
                    assert_eq!(
                        external_effects, 0,
                        "refusal must precede staging, ASR and hosted work"
                    );
                    let mut refused =
                        load_redo_quality(Some(&queue), &id, &audio, Some(&processing)).unwrap();
                    crate::pipeline::mark_refused_recovery_quality(&mut refused.quality).unwrap();
                    let first_refusal = refused.quality.clone();
                    crate::pipeline::mark_refused_recovery_quality(&mut refused.quality).unwrap();
                    assert_eq!(
                        refused.quality, first_refusal,
                        "a refusal cannot duplicate an already-pending processing obligation"
                    );
                    let note = dir.join("synthetic-note.md");
                    let mut checkpoint = crate::checkpoint::FilingCheckpoint::new(
                        corti_core::DiarizedTranscript::default(),
                        Some(note.clone()),
                        None,
                    );
                    checkpoint.quality = Some(refused.quality.clone());
                    checkpoint.quality_storage = Some(refused.storage_status);
                    checkpoint.original_backend = origin.first_backend(FirstAsrBackend::Aws);
                    checkpoint.store(&audio).unwrap();
                    crate::jobs::complete_with_retained_quality(
                        &queue,
                        &id,
                        &audio,
                        &note,
                        checkpoint.quality.as_ref(),
                    )
                    .unwrap();
                    std::fs::remove_file(crate::checkpoint::path_for(&audio)).unwrap();
                    queue.jobs().complete(&claim).unwrap();
                    drop(queue);
                    let queue = Queue::open_at(dir.join("queue.sqlite")).unwrap();
                    assert_eq!(queue.get(&id).unwrap().unwrap().status, JobStatus::Done);
                    let original =
                        crate::jobs::durable_original_backend(&queue, &id, &audio).unwrap();
                    assert_eq!(original, None);
                    let mut redo =
                        load_redo_quality(Some(&queue), &id, &audio, Some(&processing)).unwrap();
                    require_redo_backend(
                        Some(BackendChoice::Local),
                        FirstAsrBackend::Local,
                        original,
                    )
                    .unwrap();
                    settle_successful_redo_quality(
                        true,
                        Some(BackendChoice::Local),
                        FirstAsrBackend::Local,
                        original,
                        &mut redo,
                    )
                    .unwrap();
                    crate::transcribe::persist_recording_quality(&id, &audio, &redo).unwrap();
                    let reopened = load_redo_quality(None, &id, &audio, Some(&processing)).unwrap();
                    let expected = if source_loss {
                        SourceCompleteness::Incomplete
                    } else if coverage == QualityCoverage::LegacyUnknown {
                        SourceCompleteness::Unknown
                    } else {
                        SourceCompleteness::Complete
                    };
                    assert_eq!(
                        reopened.quality.completeness(),
                        expected,
                        "backend refusal must not poison source coverage across later authorized recovery"
                    );
                    assert_eq!(refused.quality.coverage, coverage);
                    assert_eq!(
                        refused.quality.completeness(),
                        SourceCompleteness::Incomplete
                    );
                    assert!(refused.quality.requires_batch_recovery());
                    assert_eq!(
                        refused.quality.overflow.outstanding_omitted_spans
                            [QualityClass::ProcessingLoss.index()],
                        u64::from(!prior_loss)
                    );
                    assert!(!reopened.quality.requires_batch_recovery());
                    assert_eq!(reopened.quality.coverage, coverage);
                    assert_eq!(reopened.quality.epochs, captured.epochs);
                    assert_eq!(
                        reopened
                            .quality
                            .spans
                            .iter()
                            .filter(|span| span.class == QualityClass::SourceLoss)
                            .copied()
                            .collect::<Vec<_>>(),
                        captured.spans
                    );
                    assert_eq!(
                        queue
                            .get(&id)
                            .unwrap()
                            .unwrap()
                            .capture_processing
                            .as_deref(),
                        Some(immutable_carrier.as_str())
                    );
                    drop(queue);
                    std::fs::remove_dir_all(dir).unwrap();
                }
            }
        }
    }

    #[test]
    fn redo_in_progress_retains_source_coverage_through_finalization() {
        redo_storage_phase_roundtrip(false);
    }

    #[test]
    fn redo_finalizing_retains_source_coverage_through_finalization() {
        redo_storage_phase_roundtrip(true);
    }

    fn redo_storage_phase_roundtrip(finalizing: bool) {
        use corti_core::{QualityCoverage, SourceCompleteness};
        for (coverage, imported_unknown) in [
            (QualityCoverage::Observed, false),
            (QualityCoverage::LegacyUnknown, false),
            (QualityCoverage::Observed, true),
        ] {
            for source_loss in [false, true] {
                for persist_first in [false, true] {
                    let dir = std::env::temp_dir().join(format!("corti-redo-phase-{}-{finalizing}-{coverage:?}-{imported_unknown}-{source_loss}-{persist_first}", std::process::id()));
                    std::fs::create_dir_all(&dir).unwrap();
                    let audio = dir.join("recording.wav");
                    let mut captured = redo_processing_quality(source_loss);
                    captured.coverage = coverage;
                    let mut store = corti_core::quality_store::QualityStore::begin(
                        &audio,
                        "recording",
                        &captured,
                    )
                    .unwrap();
                    let mut writer = hound::WavWriter::create(
                        &audio,
                        hound::WavSpec {
                            channels: 2,
                            sample_rate: 8_000,
                            bits_per_sample: 32,
                            sample_format: hound::SampleFormat::Float,
                        },
                    )
                    .unwrap();
                    for _ in 0..32 {
                        writer.write_sample(0.0_f32).unwrap();
                    }
                    writer.finalize().unwrap();
                    if finalizing {
                        store.prepare_finalization(&captured, 16).unwrap();
                    }
                    let mut provisional =
                        load_redo_quality(None, "recording", &audio, None).unwrap();
                    if imported_unknown {
                        crate::jobs::merge_historical_quality(
                            &mut provisional.quality,
                            &corti_core::QualityRecord::default(),
                        )
                        .unwrap();
                    }
                    assert!(!provisional.storage_complete());
                    settle_successful_redo_quality(
                        true,
                        Some(BackendChoice::Local),
                        crate::transcribe::FirstAsrBackend::Local,
                        None,
                        &mut provisional,
                    )
                    .unwrap();
                    assert!(
                        provisional.quality.requires_batch_recovery(),
                        "unfinished storage cannot authorize processing recovery"
                    );
                    let mut provenance =
                        corti_vagus::provenance::TranscriptProvenance::legacy_unknown(
                            corti_vagus::provenance::GenerationMode::Batch,
                        );
                    crate::provenance::attach_quality(
                        &mut provenance,
                        &provisional.quality,
                        Some(provisional.storage_status),
                    )
                    .unwrap();
                    assert_eq!(
                        provenance.configuration["source_completeness"],
                        serde_json::json!(if source_loss { "incomplete" } else { "unknown" })
                    );
                    let mut checkpoint = crate::checkpoint::FilingCheckpoint::new(
                        corti_core::DiarizedTranscript::default(),
                        None,
                        None,
                    );
                    checkpoint.quality = Some(provisional.quality.clone());
                    checkpoint.quality_storage = Some(provisional.storage_status);
                    checkpoint.store(&audio).unwrap();
                    assert_eq!(
                        crate::checkpoint::FilingCheckpoint::load(&audio)
                            .unwrap()
                            .quality,
                        Some(provisional.quality.clone())
                    );
                    if persist_first {
                        crate::transcribe::persist_recording_quality(
                            "recording",
                            &audio,
                            &provisional,
                        )
                        .unwrap();
                    }
                    if !finalizing {
                        store.prepare_finalization(&captured, 16).unwrap();
                    }
                    store.complete_after_audio_sync(16).unwrap();
                    if !persist_first {
                        crate::transcribe::persist_recording_quality(
                            "recording",
                            &audio,
                            &provisional,
                        )
                        .unwrap();
                    }
                    let mut settled = load_redo_quality(None, "recording", &audio, None).unwrap();
                    assert!(settled.storage_complete());
                    settle_successful_redo_quality(
                        true,
                        Some(BackendChoice::Local),
                        crate::transcribe::FirstAsrBackend::Local,
                        None,
                        &mut settled,
                    )
                    .unwrap();
                    assert!(!settled.quality.requires_batch_recovery());
                    crate::transcribe::persist_recording_quality("recording", &audio, &settled)
                        .unwrap();
                    let reopened = load_redo_quality(None, "recording", &audio, None).unwrap();
                    let retained_coverage = if imported_unknown {
                        QualityCoverage::LegacyUnknown
                    } else {
                        coverage
                    };
                    let expected = if source_loss {
                        SourceCompleteness::Incomplete
                    } else if retained_coverage == QualityCoverage::LegacyUnknown {
                        SourceCompleteness::Unknown
                    } else {
                        SourceCompleteness::Complete
                    };
                    assert_eq!(
                        reopened.quality.completeness(),
                        expected,
                        "storage phase must not become permanent source uncertainty; finalizing={finalizing}, persist_first={persist_first}"
                    );
                    assert_eq!(reopened.quality.coverage, retained_coverage);
                    assert_eq!(reopened.quality.epochs, captured.epochs);
                    drop(store);
                    std::fs::remove_dir_all(dir).unwrap();
                }
            }
        }
    }

    #[test]
    fn redo_history_overlay_splits_live_overlap_but_never_recovers_new_batch_failure() {
        use corti_core::{
            BatchRecoveryOutcome, QualityCause, QualityClass, QualityResolution, QualityStage,
        };
        let mut recovered = redo_processing_quality(true);
        recovered
            .resolve_processing_after_batch(BatchRecoveryOutcome::SameBackendWholeFileSuccess)
            .unwrap();
        let mut imported = redo_processing_quality(true);
        imported.spans[0].start_frame = 0;
        imported.spans[0].end_frame = 6;
        let batch = corti_core::QualitySpan {
            start_frame: 2,
            end_frame: 4,
            cause: QualityCause::DecodeFailure,
            stage: QualityStage::Batch,
            ..imported.spans[0]
        };
        imported.insert_span(batch).unwrap();
        crate::jobs::merge_historical_quality(&mut recovered, &imported).unwrap();
        let live: Vec<_> = recovered
            .spans
            .iter()
            .filter(|span| span.stage == QualityStage::Live)
            .map(|span| (span.start_frame, span.end_frame, span.resolution))
            .collect();
        assert_eq!(
            live,
            vec![
                (0, 2, QualityResolution::Outstanding),
                (2, 4, QualityResolution::RecoveredByBatch),
                (4, 6, QualityResolution::Outstanding)
            ]
        );
        assert!(recovered.spans.contains(&batch));
        let mut old_checkpoint = imported.clone();
        old_checkpoint
            .resolve_processing_after_batch(BatchRecoveryOutcome::SameBackendWholeFileSuccess)
            .unwrap();
        crate::jobs::merge_historical_quality(&mut recovered, &old_checkpoint).unwrap();
        assert!(
            recovered.spans.contains(&batch),
            "an old successful checkpoint cannot erase a later failure at identical batch frames"
        );
        assert_eq!(
            recovered.source_completeness(),
            corti_core::SourceCompleteness::Incomplete
        );
        assert!(recovered.requires_batch_recovery());
        let mut omitted = redo_processing_quality(false);
        omitted
            .record_omitted_spans(
                QualityClass::ProcessingLoss,
                QualityResolution::Outstanding,
                1,
            )
            .unwrap();
        crate::jobs::merge_historical_quality(&mut recovered, &omitted).unwrap();
        assert_eq!(
            recovered.overflow.outstanding_omitted_spans[QualityClass::ProcessingLoss.index()],
            1
        );
    }

    #[test]
    fn redo_history_overlay_stays_bounded_when_overlap_splits_at_the_span_cap() {
        let mut recovered = redo_processing_quality(false);
        let template = recovered.spans[0];
        recovered.spans.clear();
        for index in 0..corti_core::MAX_QUALITY_SPANS as u64 {
            recovered
                .insert_span(corti_core::QualitySpan {
                    start_frame: index * 4,
                    end_frame: index * 4 + 1,
                    resolution: corti_core::QualityResolution::RecoveredByBatch,
                    ..template
                })
                .unwrap();
        }
        let mut imported = redo_processing_quality(false);
        imported.spans[0].start_frame = 0;
        imported.spans[0].end_frame = corti_core::MAX_QUALITY_SPANS as u64 * 4 + 1;
        crate::jobs::merge_historical_quality(&mut recovered, &imported).unwrap();
        recovered.validate().unwrap();
        assert!(recovered.spans.len() <= corti_core::MAX_QUALITY_SPANS);
        assert!(recovered.requires_batch_recovery());
        assert!(
            recovered.overflow.outstanding_omitted_spans
                [corti_core::QualityClass::ProcessingLoss.index()]
                > 0
        );
    }

    #[test]
    fn redo_retains_live_mismatch_while_retry_payload_exists() {
        use corti_core::quality_store::{QualityReadStatus, QualityStorageState, load_quality};
        use corti_core::{
            QualityCause, QualityClass, QualityCoverage, QualityRecord, QualityResolution,
            QualitySpan, QualityStage, QualityTrack,
        };
        let dir =
            std::env::temp_dir().join(format!("corti-redo-live-history-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("recording.wav");
        let captured = redo_processing_quality(false);
        let mut settled = captured.clone();
        settled
            .insert_span(QualitySpan {
                epoch: 0,
                start_frame: 8,
                end_frame: 10,
                track: QualityTrack::Mic,
                cause: QualityCause::MicTapMismatch,
                class: QualityClass::ProcessingLoss,
                stage: QualityStage::Live,
                resolution: QualityResolution::Outstanding,
            })
            .unwrap();
        let mut processing = corti_capture::CaptureProcessing::disabled();
        processing.quality = Some(captured);
        let immutable_capture = serde_json::to_string(&processing).unwrap();
        let queue = Queue::open_at(dir.join("queue.sqlite")).unwrap();
        let meta = RecordingMeta {
            audio_path: audio.clone(),
            started_at: Local::now(),
            ended_at: None,
            owning_app: OwningApp::unknown(),
        };
        let id = queue
            .enqueue_with_capture_processing(&meta, Some(&immutable_capture))
            .unwrap();
        let payload = crate::jobs::with_settled_quality(
            crate::jobs::retry_payload_with_origin(
                &id,
                None,
                Some(crate::transcribe::FirstAsrBackend::Local),
            ),
            Some(&settled),
        )
        .unwrap();
        queue
            .jobs()
            .enqueue_recording(
                crate::jobs::RETRY_TRANSCRIPTION,
                &payload,
                5,
                chrono::Utc::now(),
            )
            .unwrap();
        let mut loaded = load_redo_quality(Some(&queue), &id, &audio, Some(&processing)).unwrap();
        let mismatches: Vec<_> = loaded
            .quality
            .spans
            .iter()
            .filter(|span| span.cause == QualityCause::MicTapMismatch)
            .collect();
        assert_eq!(
            mismatches.len(),
            1,
            "redo must load retained live history before any batch recovery"
        );
        assert_eq!(mismatches[0].start_frame, 8);
        assert_eq!(mismatches[0].end_frame, 10);
        assert!(
            !loaded.storage_complete(),
            "settled jobs cannot certify missing capture authority"
        );
        let partial = loaded.quality.clone();
        let mut expected = settled.clone();
        expected.coverage = QualityCoverage::LegacyUnknown;
        assert_eq!(
            partial, expected,
            "missing authority preserves every known fact"
        );
        settle_successful_redo_quality(
            true,
            Some(BackendChoice::Local),
            crate::transcribe::FirstAsrBackend::Local,
            None,
            &mut loaded,
        )
        .unwrap();
        assert_eq!(loaded.quality, partial);
        crate::transcribe::persist_recording_quality(&id, &audio, &loaded).unwrap();
        let authority = corti_core::quality_store::quality_sidecar_path(&audio).unwrap();
        let stored = load_quality(&audio, &id, None).unwrap();
        assert_eq!(stored.status, QualityReadStatus::LegacyUnknown);
        let snapshot = stored.snapshot.unwrap();
        assert_eq!(snapshot.state(), QualityStorageState::LegacyUnknown);
        assert_eq!(snapshot.expected_retained_frames(), None);
        assert_eq!(
            snapshot.quality(),
            &QualityRecord::default(),
            "history retention cannot invent capture epochs or completeness"
        );
        assert_eq!(snapshot.settled_quality(), Some(&partial));
        let reloaded = load_redo_quality(Some(&queue), &id, &audio, Some(&processing)).unwrap();
        assert_eq!(reloaded.quality, partial);
        assert_eq!(reloaded.settled_snapshot.as_ref(), Some(&partial));
        assert_eq!(
            reloaded.storage_status,
            crate::transcribe::RecordingStorageStatus::LegacyUnknown
        );
        assert!(!reloaded.storage_complete());
        assert_eq!(
            queue
                .jobs()
                .recording_payload(crate::jobs::RETRY_TRANSCRIPTION, &id)
                .unwrap(),
            Some(payload.clone()),
            "retaining history leaves the retry payload unchanged"
        );
        assert_eq!(
            queue.get(&id).unwrap().unwrap().capture_processing,
            Some(immutable_capture.clone())
        );
        std::fs::write(&authority, b"synthetic corrupt authority").unwrap();
        assert!(load_redo_quality(Some(&queue), &id, &audio, Some(&processing)).is_err());
        assert_eq!(
            std::fs::read(&authority).unwrap(),
            b"synthetic corrupt authority"
        );
        assert_eq!(
            queue
                .jobs()
                .recording_payload(crate::jobs::RETRY_TRANSCRIPTION, &id)
                .unwrap(),
            Some(payload),
            "corrupt-file refusal leaves the retry payload unchanged"
        );
        assert_eq!(
            queue.get(&id).unwrap().unwrap().capture_processing,
            Some(immutable_capture)
        );
        drop(queue);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_local_redo_after_done_cleanup_resolves_tee_loss_without_inventing_origin() {
        use crate::transcribe::{FirstAsrBackend, RecordingStorageStatus};
        use corti_core::quality_store::{QualityStore, quality_sidecar_path};
        use corti_core::{DiarizedTranscript, SourceCompleteness};
        let dir = std::env::temp_dir().join(format!("corti-redo-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for source_loss in [false, true] {
            let id = if source_loss {
                "source-loss"
            } else {
                "tee-only"
            };
            let audio = dir.join(format!("{id}.wav"));
            let db = dir.join(format!("{id}.sqlite"));
            let captured = redo_processing_quality(source_loss);
            let mut settled = captured.clone();
            settled
                .insert_span(corti_core::QualitySpan {
                    epoch: 0,
                    start_frame: 8,
                    end_frame: 10,
                    track: corti_core::QualityTrack::Mic,
                    cause: corti_core::QualityCause::MicTapMismatch,
                    class: corti_core::QualityClass::ProcessingLoss,
                    stage: corti_core::QualityStage::Live,
                    resolution: corti_core::QualityResolution::Outstanding,
                })
                .unwrap();
            let mut store = QualityStore::begin(&audio, id, &captured).unwrap();
            let mut writer = hound::WavWriter::create(
                &audio,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: 8_000,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                },
            )
            .unwrap();
            for _ in 0..32 {
                writer.write_sample(0.0_f32).unwrap();
            }
            writer.finalize().unwrap();
            store.prepare_finalization(&captured, 16).unwrap();
            store.complete_after_audio_sync(16).unwrap();
            drop(store);
            let authority = quality_sidecar_path(&audio).unwrap();
            let original_bytes = std::fs::read(&authority).unwrap();
            let mut processing = corti_capture::CaptureProcessing::disabled();
            processing.quality = Some(captured.clone());
            let immutable_carrier = serde_json::to_string(&processing).unwrap();
            let queue = Queue::open_at(&db).unwrap();
            let meta = RecordingMeta {
                audio_path: audio.clone(),
                started_at: Local::now(),
                ended_at: None,
                owning_app: OwningApp::unknown(),
            };
            assert_eq!(
                queue
                    .enqueue_with_capture_processing(&meta, Some(&immutable_carrier))
                    .unwrap(),
                id
            );
            let jobs = queue.jobs();
            let now = chrono::Utc::now();
            jobs.enqueue_recording(
                crate::jobs::RETRY_TRANSCRIPTION,
                &crate::jobs::with_settled_quality(
                    crate::jobs::retry_payload_with_origin(id, None, Some(FirstAsrBackend::Local)),
                    Some(&settled),
                )
                .unwrap(),
                5,
                now,
            )
            .unwrap();
            let claimed = jobs.claim_due(now).unwrap().unwrap();
            let note = dir.join(format!("{id}-synthetic-note.md"));
            let mut checkpoint = crate::checkpoint::FilingCheckpoint::new(
                DiarizedTranscript::default(),
                Some(note.clone()),
                None,
            );
            checkpoint.quality = Some(settled.clone());
            checkpoint.quality_storage = Some(RecordingStorageStatus::AudioDurable);
            checkpoint.original_backend = Some(FirstAsrBackend::Local);
            checkpoint.store(&audio).unwrap();
            let pending =
                corti_core::quality_store::quality_temporary_paths(&audio).unwrap()[0].clone();
            std::fs::write(&pending, b"synthetic publication owner").unwrap();
            assert!(
                crate::jobs::complete_with_retained_quality(
                    &queue,
                    id,
                    &audio,
                    &note,
                    checkpoint.quality.as_ref()
                )
                .is_err()
            );
            assert_ne!(queue.get(id).unwrap().unwrap().status, JobStatus::Done);
            assert!(
                jobs.recording_payload(crate::jobs::RETRY_TRANSCRIPTION, id)
                    .unwrap()
                    .is_some()
            );
            assert!(crate::checkpoint::path_for(&audio).exists());
            std::fs::remove_file(pending).unwrap();
            crate::jobs::complete_with_retained_quality(
                &queue,
                id,
                &audio,
                &note,
                checkpoint.quality.as_ref(),
            )
            .unwrap();
            std::fs::remove_file(crate::checkpoint::path_for(&audio)).unwrap();
            jobs.complete(&claimed).unwrap();
            drop(queue);

            let queue = Queue::open_at(&db).unwrap();
            assert_eq!(queue.get(id).unwrap().unwrap().status, JobStatus::Done);
            let original = crate::jobs::durable_original_backend(&queue, id, &audio).unwrap();
            assert_eq!(original, None);
            let mut quality =
                load_redo_quality(Some(&queue), id, &audio, Some(&processing)).unwrap();
            assert!(quality.storage_complete());
            assert_eq!(quality.quality, settled);
            assert_eq!(
                quality.quality.completeness(),
                SourceCompleteness::Incomplete
            );
            require_redo_backend(Some(BackendChoice::Local), FirstAsrBackend::Local, original)
                .unwrap();
            let before_print = std::fs::read(&authority).unwrap();
            settle_successful_redo_quality(
                true,
                Some(BackendChoice::Local),
                FirstAsrBackend::Local,
                original,
                &mut quality,
            )
            .unwrap();
            assert_eq!(
                std::fs::read(&authority).unwrap(),
                before_print,
                "print-only settlement is read-only"
            );
            assert!(!quality.quality.requires_batch_recovery());
            assert_eq!(
                quality.quality.completeness(),
                if source_loss {
                    SourceCompleteness::Incomplete
                } else {
                    SourceCompleteness::Complete
                }
            );
            assert_eq!(
                crate::jobs::durable_original_backend(&queue, id, &audio).unwrap(),
                None
            );
            assert_eq!(
                queue
                    .get(id)
                    .unwrap()
                    .unwrap()
                    .capture_processing
                    .as_deref(),
                Some(immutable_carrier.as_str())
            );
            crate::transcribe::persist_recording_quality(id, &audio, &quality).unwrap();
            let reopened = load_redo_quality(None, id, &audio, Some(&processing)).unwrap();
            assert_eq!(reopened.quality, quality.quality);
            assert_eq!(reopened.quality.epochs, captured.epochs);
            let mut later_failure = reopened.quality.clone();
            let failed_batch = corti_core::QualitySpan {
                epoch: 0,
                start_frame: 8,
                end_frame: 10,
                track: corti_core::QualityTrack::Mic,
                cause: corti_core::QualityCause::DecodeFailure,
                class: corti_core::QualityClass::ProcessingLoss,
                stage: corti_core::QualityStage::Batch,
                resolution: corti_core::QualityResolution::Outstanding,
            };
            later_failure.insert_span(failed_batch).unwrap();
            corti_core::quality_store::persist_settled_quality(
                &audio,
                id,
                reopened.settled_snapshot.as_ref(),
                &later_failure,
            )
            .unwrap();
            // Replaying an older successful checkpoint is not another successful whole-file call.
            crate::jobs::complete_with_retained_quality(
                &queue,
                id,
                &audio,
                &note,
                Some(&quality.quality),
            )
            .unwrap();
            let latest = load_redo_quality(Some(&queue), id, &audio, Some(&processing)).unwrap();
            assert!(latest.quality.spans.contains(&failed_batch));
            assert!(latest.quality.requires_batch_recovery());
            let mut retained: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&authority).unwrap()).unwrap();
            assert!(
                retained
                    .as_object_mut()
                    .unwrap()
                    .remove("settled_quality")
                    .is_some()
            );
            assert_eq!(
                retained,
                serde_json::from_slice::<serde_json::Value>(&original_bytes).unwrap(),
                "all capture/storage fields remain frozen"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_local_redo_requires_verified_storage_and_actual_local_execution() {
        use crate::transcribe::{FirstAsrBackend, RecordingQuality, RecordingStorageStatus};
        for status in [
            RecordingStorageStatus::LegacyUnknown,
            RecordingStorageStatus::InProgress,
            RecordingStorageStatus::Finalizing,
            RecordingStorageStatus::AudioUnverified,
            RecordingStorageStatus::FrameCountMismatch,
            RecordingStorageStatus::InterruptedPublication,
        ] {
            let captured = redo_processing_quality(false);
            let mut quality = RecordingQuality {
                quality: captured.clone(),
                storage_status: status,
                settled_snapshot: None,
            };
            settle_successful_redo_quality(
                true,
                Some(BackendChoice::Local),
                FirstAsrBackend::Local,
                None,
                &mut quality,
            )
            .unwrap();
            assert_eq!(quality.quality, captured);
        }
        let captured = redo_processing_quality(false);
        let mut quality = RecordingQuality {
            quality: captured.clone(),
            storage_status: RecordingStorageStatus::AudioDurable,
            settled_snapshot: None,
        };
        for original in [None, Some(FirstAsrBackend::Aws)] {
            settle_successful_redo_quality(
                true,
                Some(BackendChoice::Local),
                FirstAsrBackend::Aws,
                original,
                &mut quality,
            )
            .unwrap();
            assert_eq!(quality.quality, captured);
        }
    }

    /// Parse from a slice of `&str` args (post-binary-name), like `parse_from(env::args().skip(1))`.
    fn p(args: &[&str]) -> Result<Cli, String> {
        parse_from(args.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn parses_top_level_commands() {
        assert_eq!(p(&[]), Ok(Cli::Run));
        assert_eq!(p(&["--help"]), Ok(Cli::Help));
        assert_eq!(p(&["-h"]), Ok(Cli::Help));
        assert_eq!(p(&["--version"]), Ok(Cli::Version));
        assert_eq!(p(&["-V"]), Ok(Cli::Version));
        assert_eq!(p(&["--list"]), Ok(Cli::List));
        assert!(p(&["--list", "extra"]).is_err());
        assert!(p(&["--bogus"]).is_err());
    }

    #[test]
    fn parses_redo_with_options() {
        assert_eq!(
            p(&["--redo", "rec.wav"]),
            Ok(Cli::Redo(RedoArgs {
                input: "rec.wav".into(),
                backend: None,
                print_only: false,
            }))
        );
        assert_eq!(
            p(&["--redo", "rec.wav", "--local"]),
            Ok(Cli::Redo(RedoArgs {
                input: "rec.wav".into(),
                backend: Some(BackendChoice::Local),
                print_only: false,
            }))
        );
        assert_eq!(
            p(&["--redo", "rec.wav", "--backend", "aws", "--print"]),
            Ok(Cli::Redo(RedoArgs {
                input: "rec.wav".into(),
                backend: Some(BackendChoice::Aws),
                print_only: true,
            }))
        );
        // `--file` flips print_only back off; last write wins.
        assert_eq!(
            p(&["--redo", "rec.wav", "--print", "--file"]),
            Ok(Cli::Redo(RedoArgs {
                input: "rec.wav".into(),
                backend: None,
                print_only: false,
            }))
        );
    }

    #[test]
    fn parses_review_and_lexicon_commands() {
        assert_eq!(
            p(&[
                "--review",
                "a.md",
                "b.md",
                "--dry-run",
                "--lexicon",
                "/tmp/lex.json"
            ]),
            Ok(Cli::Review(ReviewArgs {
                notes: vec!["a.md".into(), "b.md".into()],
                lexicon: Some("/tmp/lex.json".into()),
                dry_run: true,
            }))
        );
        assert!(p(&["--review"]).is_err());
        assert!(p(&["--review", "a.md", "--nope"]).is_err());
        assert_eq!(
            p(&["--lexicon", "list"]),
            Ok(Cli::Lexicon(LexiconCommand::List))
        );
        assert_eq!(
            p(&["--lexicon", "add", "corty", "Corti"]),
            Ok(Cli::Lexicon(LexiconCommand::Add {
                from: "corty".into(),
                to: "Corti".into()
            }))
        );
        assert_eq!(
            p(&["--lexicon", "remove", "r-abc"]),
            Ok(Cli::Lexicon(LexiconCommand::Remove { id: "r-abc".into() }))
        );
        assert_eq!(
            p(&["--lexicon", "test", "we", "ship", "corty"]),
            Ok(Cli::Lexicon(LexiconCommand::Test {
                text: "we ship corty".into()
            }))
        );
        assert!(p(&["--lexicon"]).is_err());
        assert!(p(&["--lexicon", "add", "only-from"]).is_err());
        assert!(p(&["--lexicon", "list", "extra"]).is_err());
    }

    #[test]
    fn redo_error_cases() {
        assert!(p(&["--redo"]).is_err()); // missing recording
        assert!(p(&["--redo", "r.wav", "--backend"]).is_err()); // --backend needs a value
        assert!(p(&["--redo", "r.wav", "--backend", "xx"]).is_err()); // bad backend value
        assert!(p(&["--redo", "r.wav", "--nope"]).is_err()); // unknown option
    }

    #[test]
    fn clean_redo_of_raw_capture_fallback_reports_the_offline_derivative() {
        let config = corti_aec::AecConfig {
            filter_len: 4_096,
            ..Default::default()
        };
        let processing = corti_capture::CaptureProcessing {
            quality: None,
            schema_version: corti_capture::CAPTURE_PROCESSING_SCHEMA_VERSION,
            aec: corti_capture::CaptureAecState::RawFallback {
                config,
                lookahead_seconds: 7.0,
            },
        };
        match redo_aec_execution(
            Some(&processing),
            None,
            crate::transcribe::OfflineAecOutcome::NotRequested,
            true,
        ) {
            crate::provenance::AecExecution::Offline {
                config,
                lookahead_seconds,
                outcome,
                capture_fallback,
            } => {
                assert_eq!(config.filter_len, 4_096);
                assert_eq!(lookahead_seconds, 7.0);
                assert_eq!(outcome, crate::transcribe::OfflineAecOutcome::Applied);
                assert!(capture_fallback);
            }
            _ => panic!("clean raw-fallback derivative must retain its exact offline provenance"),
        }
    }

    #[test]
    fn parses_input_with_options() {
        assert_eq!(
            p(&["--input", "rec.wav"]),
            Ok(Cli::Transcribe(TranscribeArgs {
                input: "rec.wav".into(),
                output: None,
                title: None,
                source: None,
                backend: None,
                no_aec: false,
            }))
        );
        assert_eq!(
            p(&[
                "--input",
                "/a/b.wav",
                "-o",
                "/out/note.md",
                "--title",
                "My Call",
                "--source",
                "Slack",
                "--local",
                "--no-aec",
            ]),
            Ok(Cli::Transcribe(TranscribeArgs {
                input: "/a/b.wav".into(),
                output: Some("/out/note.md".into()),
                title: Some("My Call".into()),
                source: Some("Slack".into()),
                backend: Some(BackendChoice::Local),
                no_aec: true,
            }))
        );
        // `--output` long form.
        assert_eq!(
            p(&["--input", "x.wav", "--output", "y.md"]),
            Ok(Cli::Transcribe(TranscribeArgs {
                input: "x.wav".into(),
                output: Some("y.md".into()),
                title: None,
                source: None,
                backend: None,
                no_aec: false,
            }))
        );
    }

    #[test]
    fn input_error_cases() {
        assert!(p(&["--input"]).is_err()); // missing input path
        assert!(p(&["--input", "x.wav", "--output"]).is_err()); // --output needs a value
        assert!(p(&["--input", "x.wav", "--title"]).is_err()); // --title needs a value
        assert!(p(&["--input", "x.wav", "--backend", "xx"]).is_err()); // bad backend
        assert!(p(&["--input", "x.wav", "--nope"]).is_err()); // unknown option
    }

    #[test]
    fn renders_note_like_vagus() {
        let created = Local.with_ymd_and_hms(2026, 6, 8, 16, 0, 56).unwrap();
        let provenance = corti_vagus::provenance::TranscriptProvenance::legacy_unknown(
            corti_vagus::provenance::GenerationMode::Batch,
        );
        let note = render_note(
            "Slack call — 2026-06-08 16:00",
            "Slack · 2026-06-08 16:00",
            "> Auto-captured by corti from Slack.\n\n## Transcript\n\n**[00:00] Me:** hi\n",
            &provenance,
            created,
        )
        .unwrap();
        assert!(note.starts_with(
            "---\ncreated: 2026-06-08T16:00\nstatus: inbox\nsource: Slack · 2026-06-08 16:00\ncorti: {"
        ));
        assert!(note.contains(r#""mode":"batch""#));
        assert!(note.contains("\n# Slack call — 2026-06-08 16:00\n"));
        assert!(note.contains("## Transcript\n\n**[00:00] Me:** hi\n"));
    }

    #[test]
    fn stem_strips_clean_and_wav() {
        assert_eq!(
            stem_from_name("20260608-160056-slack.wav"),
            "20260608-160056-slack"
        );
        assert_eq!(
            stem_from_name("20260608-160056-slack-clean.wav"),
            "20260608-160056-slack"
        );
        assert_eq!(
            stem_from_name("20260608-160056-slack"),
            "20260608-160056-slack"
        );
        assert_eq!(
            stem_from_name("20260608-160056-slack-clean"),
            "20260608-160056-slack"
        );
    }

    #[test]
    fn parses_stem_timestamp() {
        let dt = parse_stem_timestamp("20260608-160056-slack").unwrap();
        assert_eq!(
            dt.format("%Y-%m-%d %H:%M:%S").to_string(),
            "2026-06-08 16:00:56"
        );
        assert!(parse_stem_timestamp("not-a-timestamp").is_none());
        assert!(parse_stem_timestamp("short").is_none());
    }

    #[test]
    fn humanizes_app_slug() {
        assert_eq!(owning_app_from_stem("20260608-160056-slack").name, "Slack");
        assert_eq!(
            owning_app_from_stem("20260608-160056-microsoft-teams").name,
            "Microsoft Teams"
        );
        assert!(
            owning_app_from_stem("20260608-160056-slack")
                .bundle_id
                .is_none()
        );
        // Empty slug ⇒ Unknown app.
        assert_eq!(owning_app_from_stem("20260608-160056-").name, "Unknown app");
        // Arbitrary `--input` filename (no timestamp prefix): humanize the whole stem.
        assert_eq!(owning_app_from_stem("team-standup").name, "Team Standup");
        assert_eq!(owning_app_from_stem("meeting").name, "Meeting");
    }

    #[test]
    fn resolves_explicit_path_without_queue() {
        let dir = std::env::temp_dir().join(format!("corti-cli-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Raw WAV given as an explicit path: honored verbatim, meta synthesized from the name.
        let raw = dir.join("20260608-160056-slack.wav");
        std::fs::write(&raw, b"x").unwrap();
        let r = resolve_recording(raw.to_str().unwrap(), None).unwrap();
        assert_eq!(r.audio, raw);
        assert!(!r.had_row);
        assert_eq!(r.id, "20260608-160056-slack");
        assert_eq!(r.meta.owning_app.name, "Slack");

        // A -clean.wav explicit path is honored verbatim and shares the raw recording's stem/id.
        let clean = dir.join("20260608-160056-slack-clean.wav");
        std::fs::write(&clean, b"x").unwrap();
        let rc = resolve_recording(clean.to_str().unwrap(), None).unwrap();
        assert_eq!(rc.audio, clean);
        assert_eq!(rc.id, "20260608-160056-slack");

        // Missing explicit path ⇒ error.
        assert!(resolve_recording(dir.join("nope.wav").to_str().unwrap(), None).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

use std::fmt;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::NoteError;
use crate::provenance::TranscriptProvenance;

type Result<T> = std::result::Result<T, NoteError>;

pub const STATE_TRANSCRIBING: &str = "State: transcribing";
// The trailing space pads this to the width of `STATE_TRANSCRIBING`, so the flip overwrites in
// place.
pub const STATE_TRANSCRIBED: &str = "State: transcribed ";

const MAX_PREFIX_BYTES: usize = 64 * 1024;
const BODY_MOVE_BYTES: usize = 64 * 1024;

// Exposes no path and no read, so a holder can only rewrite this recording's own note.
#[derive(Clone)]
pub struct CurrentNote {
    path: PathBuf,
}

impl CurrentNote {
    // The path must come from `vagus add-note --print-path` or this recording's own checkpoint.
    pub fn from_returned_path(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if path.as_os_str().is_empty() {
            return Err(NoteError::EmptyPath);
        }
        Ok(Self { path })
    }

    pub fn rewrite_transcript(
        &self,
        new_body: &str,
        provenance: &TranscriptProvenance,
    ) -> Result<()> {
        rewrite_body_with_provenance(&self.path, new_body, provenance)
    }

    // Not atomic: a crash mid-move can leave an incomplete rewrite, and callers must serialize it
    // with appends and state flips.
    pub fn refresh_provenance(&self, provenance: &TranscriptProvenance) -> Result<()> {
        refresh_provenance_in_place(&self.path, provenance)
    }
}

impl fmt::Debug for CurrentNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CurrentNote(<opaque-current-path>)")
    }
}

// `flush` does nothing for a `File`; only `sync_all` makes the chunk survive a crash.
pub fn append(path: &Path, text: &str) -> Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(NoteError::file("opening", path, " for append"))?;
    f.write_all(text.as_bytes())
        .map_err(NoteError::file("appending to", path, ""))?;
    f.sync_all()
        .map_err(NoteError::file("syncing appended chunk in", path, ""))?;
    Ok(())
}

// Call before the path reaches the queue: the directory sync is what makes the new name durable.
pub fn sync_created(path: &Path) -> Result<()> {
    let file = std::fs::File::open(path).map_err(NoteError::file(
        "opening newly-created note",
        path,
        "",
    ))?;
    file.sync_all()
        .map_err(NoteError::file("syncing newly-created note", path, ""))?;
    if let Some(parent) = path.parent() {
        let dir = std::fs::File::open(parent).map_err(NoteError::file(
            "opening note directory",
            parent,
            "",
        ))?;
        dir.sync_all()
            .map_err(NoteError::file("syncing note directory", parent, ""))?;
    }
    Ok(())
}

// Overwrites in place, because a rename or truncation would break a `tail -f` follower.
pub fn flip_state(path: &Path) -> Result<()> {
    const _: () = assert!(STATE_TRANSCRIBING.len() == STATE_TRANSCRIBED.len());
    let off = state_line_offset_in_file(path)?
        .ok_or_else(|| NoteError::NoStateLine(path.to_path_buf()))?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(NoteError::file("opening", path, " to flip its state line"))?;
    f.seek(SeekFrom::Start(off))?;
    f.write_all(STATE_TRANSCRIBED.as_bytes())?;
    f.sync_all()
        .map_err(NoteError::file("syncing state line in", path, ""))?;
    Ok(())
}

// Truncates the same file rather than renaming, so a follower keeps its inode.
pub fn rewrite_body(path: &Path, new_body: &str) -> Result<()> {
    rewrite_body_inner(path, new_body, None)
}

// A live note that falls back to batch must not keep `mode: live` over its batch transcript.
pub fn rewrite_body_with_provenance(
    path: &Path,
    new_body: &str,
    provenance: &TranscriptProvenance,
) -> Result<()> {
    rewrite_body_inner(path, new_body, Some(provenance))
}

fn rewrite_body_inner(
    path: &Path,
    new_body: &str,
    provenance: Option<&TranscriptProvenance>,
) -> Result<()> {
    // A live note can be arbitrarily long, so the scan holds one line rather than the whole
    // transcript.
    let keep = match state_line_offset_in_file(path)? {
        Some(offset) => offset,
        // Only a hand-edited note has no state line; losing its title heading is acceptable in a
        // repair.
        None => frontmatter_end_in_file(path)?,
    };
    if keep > MAX_PREFIX_BYTES as u64 {
        return Err(NoteError::PrefixTooLarge {
            bytes: keep,
            path: path.to_path_buf(),
        });
    }
    let mut prefix = Vec::with_capacity(keep as usize);
    std::fs::File::open(path)?
        .take(keep)
        .read_to_end(&mut prefix)
        .map_err(NoteError::file(
            "reading prefix of",
            path,
            " to rewrite its body",
        ))?;
    if let Some(provenance) = provenance {
        prefix = upsert_provenance(&prefix, provenance).map_err(|source| {
            NoteError::UpdateProvenance {
                path: path.to_path_buf(),
                source: Box::new(source),
            }
        })?;
        if prefix.len() > MAX_PREFIX_BYTES {
            return Err(NoteError::PrefixTooLargeWithProvenance {
                bytes: prefix.len(),
                path: path.to_path_buf(),
            });
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(NoteError::file("opening", path, " to rewrite its body"))?;
    f.write_all(&prefix)?;
    f.write_all(new_body.as_bytes())?;
    f.sync_all()
        .map_err(NoteError::file("syncing rewritten body in", path, ""))?;
    Ok(())
}

// `take` bounds even a malformed prefix with no newline.
fn bounded_frontmatter_prefix(file: &mut std::fs::File) -> Result<Vec<u8>> {
    let mut reader = BufReader::new(file.take(MAX_PREFIX_BYTES as u64));
    let mut prefix = Vec::with_capacity(MAX_PREFIX_BYTES);
    let mut first = true;
    loop {
        let start = prefix.len();
        if reader.read_until(b'\n', &mut prefix)? == 0 {
            return Err(NoteError::FrontmatterUnbounded);
        }
        let line = &prefix[start..];
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if first {
            if line != b"---" {
                return Err(NoteError::FrontmatterMissing);
            }
            first = false;
        } else if line == b"---" {
            return Ok(prefix);
        }
    }
}

fn refresh_provenance_in_place(path: &Path, provenance: &TranscriptProvenance) -> Result<()> {
    refresh_provenance_with_io(path, provenance, &mut RefreshIo::default())
}

#[derive(Default)]
struct RefreshIo {
    #[cfg(test)]
    writes_before_failure: Option<usize>,
}

impl RefreshIo {
    fn before_write(&mut self) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(remaining) = &mut self.writes_before_failure {
            if *remaining == 0 {
                return Err(std::io::Error::other("injected current-note write failure"));
            }
            *remaining -= 1;
        }
        Ok(())
    }
}

fn refresh_provenance_with_io(
    path: &Path,
    provenance: &TranscriptProvenance,
    io: &mut RefreshIo,
) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(NoteError::refresh(
            "opening current note for provenance refresh",
        ))?;
    let old_len = file
        .metadata()
        .map_err(NoteError::refresh("reading current-note length"))?
        .len();
    let prefix = bounded_frontmatter_prefix(&mut file)
        .map_err(|source| NoteError::ValidatePrefix(Box::new(source)))?;
    let replacement = upsert_provenance(&prefix, provenance)
        .map_err(|source| NoteError::InvalidProvenancePrefix(Box::new(source)))?;
    if replacement.len() > MAX_PREFIX_BYTES {
        return Err(NoteError::RefreshedPrefixTooLarge);
    }
    let old_prefix = u64::try_from(prefix.len()).map_err(NoteError::PrefixLength)?;
    let new_prefix = u64::try_from(replacement.len()).map_err(NoteError::PrefixLength)?;
    let body_len = old_len
        .checked_sub(old_prefix)
        .ok_or(NoteError::Arithmetic(
            "current-note prefix exceeds its file length",
        ))?;
    let new_len = new_prefix
        .checked_add(body_len)
        .ok_or(NoteError::Arithmetic("current-note length overflow"))?;
    if replacement == prefix {
        return Ok(());
    }

    // Everything above validates before the first write; growth moves backwards and shrinkage
    // forwards so no write overtakes bytes still to be read.
    let mut buffer = [0_u8; BODY_MOVE_BYTES];
    if new_prefix > old_prefix {
        let mut remaining = body_len;
        while remaining != 0 {
            let chunk_len = remaining.min(BODY_MOVE_BYTES as u64);
            let offset = remaining - chunk_len;
            move_body_chunk(
                &mut file,
                &mut buffer[..chunk_len as usize],
                old_prefix,
                new_prefix,
                offset,
                io,
            )?;
            remaining = offset;
        }
    } else if new_prefix < old_prefix {
        let mut copied = 0_u64;
        while copied < body_len {
            let chunk_len = (body_len - copied).min(BODY_MOVE_BYTES as u64);
            move_body_chunk(
                &mut file,
                &mut buffer[..chunk_len as usize],
                old_prefix,
                new_prefix,
                copied,
                io,
            )?;
            copied = copied
                .checked_add(chunk_len)
                .ok_or(NoteError::Arithmetic("current-note body offset overflow"))?;
        }
    }
    file.seek(SeekFrom::Start(0))?;
    io.before_write()?;
    file.write_all(&replacement)
        .map_err(NoteError::refresh("writing current-note provenance prefix"))?;
    file.set_len(new_len)
        .map_err(NoteError::refresh("setting refreshed current-note length"))?;
    file.sync_all().map_err(NoteError::refresh(
        "syncing current-note provenance refresh",
    ))
}

fn move_body_chunk(
    file: &mut std::fs::File,
    buffer: &mut [u8],
    old_prefix: u64,
    new_prefix: u64,
    offset: u64,
    io: &mut RefreshIo,
) -> Result<()> {
    let source = old_prefix
        .checked_add(offset)
        .ok_or(NoteError::Arithmetic("current-note source offset overflow"))?;
    let target = new_prefix
        .checked_add(offset)
        .ok_or(NoteError::Arithmetic("current-note target offset overflow"))?;
    file.seek(SeekFrom::Start(source))?;
    file.read_exact(buffer).map_err(NoteError::refresh(
        "reading current-note body during provenance refresh",
    ))?;
    file.seek(SeekFrom::Start(target))?;
    io.before_write()?;
    file.write_all(buffer).map_err(NoteError::refresh(
        "moving current-note body during provenance refresh",
    ))
}

// A user may have reformatted the value as block YAML, so its indented lines go too.
fn upsert_provenance(prefix: &[u8], provenance: &TranscriptProvenance) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(prefix).map_err(NoteError::PrefixEncoding)?;
    let lines: Vec<(usize, usize, &str)> = text
        .split_inclusive('\n')
        .scan(0usize, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some((start, *offset, line))
        })
        .collect();
    if !lines
        .first()
        .is_some_and(|(_, _, line)| line.trim_end_matches(['\r', '\n']) == "---")
    {
        return Err(NoteError::NoLeadingFrontmatter);
    }
    let close = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, (_, _, line))| line.trim_end_matches(['\r', '\n']) == "---")
        .map(|(index, _)| index)
        .ok_or(NoteError::UnterminatedFrontmatter)?;
    // Sized before allocating, because a caller can supply an oversized configuration.
    serde_json::to_writer(&mut PrefixSizeLimit(8), provenance)
        .map_err(|error| NoteError::ProvenanceTooLarge(Some(error)))?;
    let replacement = provenance
        .frontmatter_line()
        .map_err(NoteError::Serialize)?;

    let existing = lines[..close]
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, (_, _, line))| line.starts_with("corti:"));
    let (start, end) = if let Some((index, (start, initial_end, _))) = existing {
        let mut end = *initial_end;
        for (_, line_end, line) in &lines[index + 1..close] {
            if line.starts_with(' ') || line.starts_with('\t') {
                end = *line_end;
            } else {
                break;
            }
        }
        (*start, end)
    } else {
        (lines[close].0, lines[close].0)
    };

    let output_len = prefix
        .len()
        .checked_sub(end - start)
        .and_then(|retained| retained.checked_add(replacement.len()))
        .ok_or(NoteError::Arithmetic("note prefix length overflow"))?;
    if output_len > MAX_PREFIX_BYTES {
        return Err(NoteError::ProvenanceTooLarge(None));
    }
    let mut out = Vec::with_capacity(output_len);
    out.extend_from_slice(&prefix[..start]);
    out.extend_from_slice(replacement.as_bytes());
    out.extend_from_slice(&prefix[end..]);
    Ok(out)
}

struct PrefixSizeLimit(usize);

impl Write for PrefixSizeLimit {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .filter(|total| *total <= MAX_PREFIX_BYTES)
            .ok_or_else(|| std::io::Error::other("note prefix limit exceeded"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn state_line_offset_in_file(path: &Path) -> Result<Option<u64>> {
    let file = std::fs::File::open(path).map_err(NoteError::file(
        "opening",
        path,
        " to find its state line",
    ))?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut offset = 0u64;
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).map_err(NoteError::file(
            "reading",
            path,
            " to find its state line",
        ))?;
        if bytes == 0 {
            return Ok(None);
        }
        let text = line.trim_end_matches('\n').trim_end_matches('\r');
        if text == STATE_TRANSCRIBING || text == STATE_TRANSCRIBED {
            return Ok(Some(offset));
        }
        offset = offset.saturating_add(bytes as u64);
    }
}

fn frontmatter_end_in_file(path: &Path) -> Result<u64> {
    let file = std::fs::File::open(path).map_err(NoteError::file(
        "opening",
        path,
        " to find its frontmatter",
    ))?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut offset = 0u64;
    if reader.read_line(&mut line)? == 0 || line.trim_end_matches(['\r', '\n']) != "---" {
        return Ok(0);
    }
    offset += line.len() as u64;
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Ok(0);
        }
        offset += bytes as u64;
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Ok(offset);
        }
    }
}

#[cfg(test)]
fn state_line_offset(content: &str) -> Option<usize> {
    let mut off = 0usize;
    for line in content.split_inclusive('\n') {
        let text = line.trim_end_matches('\n').trim_end_matches('\r');
        if text == STATE_TRANSCRIBING || text == STATE_TRANSCRIBED {
            return Some(off);
        }
        off += line.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::GenerationMode;
    use corti_core::ErrorChain;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    fn test_note(name: &str, content: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("corti-note-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("note.md");
        std::fs::write(&p, content).unwrap();
        p
    }

    fn live_note_content() -> String {
        format!(
            "---\ncreated: 2026-07-08T10:00\nstatus: inbox\nsource: Zoom · 2026-07-08 10:00\n---\n\n\
             # Zoom call — 2026-07-08 10:00\n\n\
             {STATE_TRANSCRIBING}\n\n\
             > Auto-captured by corti from Zoom.\n\n## Transcript\n\n"
        )
    }

    #[test]
    fn state_lines_have_equal_byte_width() {
        assert_eq!(STATE_TRANSCRIBING.len(), STATE_TRANSCRIBED.len());
        assert_eq!(STATE_TRANSCRIBED, "State: transcribed ");
    }

    #[test]
    fn append_adds_exactly_the_text() {
        let p = test_note("append", &live_note_content());
        append(&p, "**[00:00] Me:** hello\n\n").unwrap();
        append(&p, "**[00:03] Them:** hi\n\n").unwrap();
        let got = std::fs::read_to_string(&p).unwrap();
        assert!(got.ends_with("**[00:00] Me:** hello\n\n**[00:03] Them:** hi\n\n"));
        assert!(got.starts_with("---\n"));
    }

    #[test]
    fn flip_is_same_width_in_place_and_keeps_the_inode() {
        let p = test_note("flip", &live_note_content());
        append(&p, "**[00:00] Me:** hello\n\n").unwrap();
        let before = std::fs::read_to_string(&p).unwrap();
        let ino = std::fs::metadata(&p).unwrap().ino();

        flip_state(&p).unwrap();

        let after = std::fs::read_to_string(&p).unwrap();
        assert_eq!(
            before.len(),
            after.len(),
            "flip must not change the byte length"
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().ino(),
            ino,
            "flip must keep the inode"
        );
        assert!(after.contains(&format!("\n{STATE_TRANSCRIBED}\n")));
        assert!(!after.contains(STATE_TRANSCRIBING));
        assert_eq!(before.replace(STATE_TRANSCRIBING, STATE_TRANSCRIBED), after);
        flip_state(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), after);
    }

    #[test]
    fn state_operations_do_not_read_the_growing_transcript_tail() {
        let p = test_note("bounded-state-scan", &live_note_content());
        // Invalid UTF-8 after the state line proves that flip and rewrite never read the body.
        let mut append = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        append.write_all(&[0xff; 4096]).unwrap();
        flip_state(&p).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert!(
            bytes
                .windows(STATE_TRANSCRIBED.len())
                .any(|window| window == STATE_TRANSCRIBED.as_bytes())
        );

        rewrite_body(&p, "new bounded body\n").unwrap();
        assert!(
            std::fs::read_to_string(&p)
                .unwrap()
                .ends_with("new bounded body\n")
        );
    }

    #[test]
    fn flip_without_a_state_line_errors() {
        let p = test_note("flip-missing", "---\na: b\n---\n\n# T\n\nno state here\n");
        let err = flip_state(&p).unwrap_err().to_string();
        assert!(err.contains("no state line"), "got: {err}");
    }

    #[test]
    fn current_note_handle_rewrites_only_the_owned_note_and_redacts_its_path() {
        let p = test_note("current-handle", &live_note_content());
        let ino = std::fs::metadata(&p).unwrap().ino();
        let current = CurrentNote::from_returned_path(p.clone()).unwrap();
        let provenance =
            crate::provenance::TranscriptProvenance::legacy_unknown(GenerationMode::Batch);

        current
            .rewrite_transcript("State: transcribed \n\nsynthetic final body\n", &provenance)
            .unwrap();

        let got = std::fs::read_to_string(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), ino);
        assert!(got.ends_with("State: transcribed \n\nsynthetic final body\n"));
        let debug = format!("{current:?}");
        assert!(!debug.contains(p.to_string_lossy().as_ref()));
    }

    fn body_bytes(path: &Path) -> Vec<u8> {
        let bytes = std::fs::read(path).unwrap();
        let prefix = frontmatter_end_in_file(path).unwrap() as usize;
        bytes[prefix..].to_vec()
    }

    #[test]
    fn provenance_refresh_grows_shrinks_and_preserves_large_utf8_and_binary_body() {
        let path = test_note("refresh-moves", &live_note_content());
        let mut tail = "SYNTHETIC_BODY_SENTINEL — café 日本語\n"
            .repeat(8_000)
            .into_bytes();
        tail.extend_from_slice(&[0, 0xff, 0xfe, b'\n']);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&tail)
            .unwrap();
        let original_body = body_bytes(&path);
        assert!(original_body.len() > 3 * BODY_MOVE_BYTES);
        let original_len = std::fs::metadata(&path).unwrap().len();
        let inode = std::fs::metadata(&path).unwrap().ino();
        let current = CurrentNote::from_returned_path(path.clone()).unwrap();
        let mut large = TranscriptProvenance::legacy_unknown(GenerationMode::Live);
        large.configuration.insert(
            "fixture".into(),
            serde_json::json!("metadata".repeat(2_000)),
        );

        current.refresh_provenance(&large).unwrap();
        let grown = std::fs::read(&path).unwrap();
        assert!(grown.len() as u64 > original_len);
        assert_eq!(body_bytes(&path), original_body);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        current.refresh_provenance(&large).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), grown);

        let small = TranscriptProvenance::legacy_unknown(GenerationMode::Batch);
        current.refresh_provenance(&small).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() < grown.len() as u64);
        assert_eq!(body_bytes(&path), original_body);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        let mut file = std::fs::File::open(&path).unwrap();
        let prefix = bounded_frontmatter_prefix(&mut file).unwrap();
        let prefix = String::from_utf8(prefix).unwrap();
        assert!(prefix.contains("created: 2026-07-08T10:00"));
        assert!(prefix.contains("source: Zoom · 2026-07-08 10:00"));
        assert_eq!(prefix.matches("\ncorti:").count(), 1);
        assert!(prefix.contains(r#""mode":"batch""#));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn same_size_provenance_refresh_preserves_every_body_byte_and_inode() {
        let path = test_note("refresh-same-size", &live_note_content());
        let current = CurrentNote::from_returned_path(path.clone()).unwrap();
        let mut provenance = TranscriptProvenance::legacy_unknown(GenerationMode::Live);
        provenance
            .configuration
            .insert("fixture".into(), serde_json::json!("first"));
        current.refresh_provenance(&provenance).unwrap();
        let original = std::fs::read(&path).unwrap();
        let body = body_bytes(&path);
        let inode = std::fs::metadata(&path).unwrap().ino();
        provenance
            .configuration
            .insert("fixture".into(), serde_json::json!("other"));
        current.refresh_provenance(&provenance).unwrap();
        let updated = std::fs::read(&path).unwrap();
        assert_eq!(updated.len(), original.len());
        assert_ne!(updated, original);
        assert_eq!(body_bytes(&path), body);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn refresh_rejects_oversized_or_malformed_prefixes_without_mutation_or_text_exposure() {
        let provenance = TranscriptProvenance::legacy_unknown(GenerationMode::Live);
        for (index, bytes) in [
            b"SYNTHETIC_PREFIX_SENTINEL\nno frontmatter\n".to_vec(),
            b"---\nSYNTHETIC_PREFIX_SENTINEL\nunterminated\n".to_vec(),
            b"---\ninvalid: \xff\n---\nSYNTHETIC_BODY_SENTINEL".to_vec(),
            format!(
                "---\nSYNTHETIC_PREFIX_SENTINEL:{}\n---\nbody",
                "x".repeat(MAX_PREFIX_BYTES)
            )
            .into_bytes(),
            format!(
                "---\nnear_limit: {}\n---\nbody",
                "x".repeat(MAX_PREFIX_BYTES - 32)
            )
            .into_bytes(),
        ]
        .into_iter()
        .enumerate()
        {
            let path = test_note(&format!("refresh-invalid-{index}"), "");
            std::fs::write(&path, &bytes).unwrap();
            let inode = std::fs::metadata(&path).unwrap().ino();
            let current = CurrentNote::from_returned_path(path.clone()).unwrap();
            let error = current.refresh_provenance(&provenance).unwrap_err();
            for diagnostic in [format!("{error:#}"), format!("{current:?}")] {
                assert!(!diagnostic.contains("SYNTHETIC_PREFIX_SENTINEL"));
                assert!(!diagnostic.contains("SYNTHETIC_BODY_SENTINEL"));
            }
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
        let path = test_note("refresh-oversized-provenance", &live_note_content());
        let original = std::fs::read(&path).unwrap();
        let mut oversized = provenance;
        oversized.configuration.insert(
            "fixture".into(),
            serde_json::json!("SYNTHETIC_METADATA_SENTINEL".repeat(MAX_PREFIX_BYTES)),
        );
        let error = CurrentNote::from_returned_path(path.clone())
            .unwrap()
            .refresh_provenance(&oversized)
            .unwrap_err();
        assert!(!format!("{error:#}").contains("SYNTHETIC_METADATA_SENTINEL"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn interrupted_provenance_move_reports_io_failure_and_can_be_rewritten_from_authority() {
        let path = test_note("refresh-io-failure", &live_note_content());
        append(&path, &"SYNTHETIC_BODY_SENTINEL\n".repeat(12_000)).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        let authority = path.with_file_name("recording-quality.json");
        std::fs::write(&authority, b"synthetic durable quality authority").unwrap();
        let mut provenance = TranscriptProvenance::legacy_unknown(GenerationMode::Batch);
        provenance.configuration.insert(
            "fixture".into(),
            serde_json::json!("metadata".repeat(2_000)),
        );
        let mut io = RefreshIo {
            writes_before_failure: Some(1),
        };
        let error = refresh_provenance_with_io(&path, &provenance, &mut io).unwrap_err();
        let report = ErrorChain(&error).to_string();
        assert!(report.contains("injected current-note write failure"));
        assert!(!report.contains("SYNTHETIC_BODY_SENTINEL"));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(
            std::fs::read(&authority).unwrap(),
            b"synthetic durable quality authority"
        );
        let recovered = "State: transcribed \n\nSynthetic recovered transcript.\n";
        CurrentNote::from_returned_path(path.clone())
            .unwrap()
            .rewrite_transcript(recovered, &provenance)
            .unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().ends_with(recovered));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn maximum_width_quality_requires_a_bounded_same_record_projection() {
        let epochs = (0..64_u64)
            .map(|index| {
                serde_json::json!({
                    "id": index,
                    "source_start_ns": u64::MAX - 64_000_000_000 + index * 1_000_000_000,
                    "source_rate_hz": u32::MAX, "source_frame_base": u64::MAX - 1_000,
                    "retained_start_frame": u64::MAX - 1_000 + index * 10,
                    "retained_rate_hz": u32::MAX, "mic_channels": 1, "tap_channels": 1,
                    "reason": if index == 0 { "start" } else { "host_discontinuity" }
                })
            })
            .collect::<Vec<_>>();
        let spans =
            (0..64_u64)
                .flat_map(|epoch| {
                    (0..4_u64).map(move |index| serde_json::json!({
            "epoch": epoch, "start_frame": u64::MAX - 1_000 + index * 2,
            "end_frame": u64::MAX - 999 + index * 2, "track":"both",
            "cause":"mic_tap_mismatch", "class":"processing_loss", "stage":"capture",
            "resolution":"recovered_by_batch"
        }))
                })
                .collect::<Vec<_>>();
        let full: corti_core::QualityRecord = serde_json::from_value(serde_json::json!({
            "schema_version":1, "coverage":"observed", "epochs":epochs, "spans":spans,
            "overflow": corti_core::QualityOverflow::default()
        }))
        .unwrap();
        full.validate().unwrap();
        let full_bytes = serde_json::to_vec(&full).unwrap().len();
        assert!(full_bytes > MAX_PREFIX_BYTES);
        let path = test_note("maximum-quality-prefix", &live_note_content());
        let current = CurrentNote::from_returned_path(path.clone()).unwrap();
        let original = std::fs::read(&path).unwrap();
        let body = body_bytes(&path);
        let mut provenance = TranscriptProvenance::legacy_unknown(GenerationMode::Live);
        provenance
            .configuration
            .insert("quality".into(), serde_json::to_value(&full).unwrap());
        assert!(current.refresh_provenance(&provenance).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let mut projection = full.clone();
        while serde_json::to_vec(&projection).unwrap().len() > 48 * 1024 {
            let span = projection.spans.pop().unwrap();
            projection
                .record_omitted_spans(span.class, span.resolution, 1)
                .unwrap();
        }
        let projected_bytes = serde_json::to_vec(&projection).unwrap().len();
        assert_eq!(projection.epochs, full.epochs);
        assert_eq!(projection.overflow.outstanding_omitted_spans[1], 0);
        provenance
            .configuration
            .insert("quality".into(), serde_json::to_value(&projection).unwrap());
        provenance.configuration.insert(
            "quality_projection_truncated".into(),
            serde_json::json!(true),
        );
        provenance
            .configuration
            .insert("quality_full_span_count".into(), serde_json::json!(256));
        current.refresh_provenance(&provenance).unwrap();
        assert_eq!(body_bytes(&path), body);
        assert_eq!(full.spans.len(), 256);
        assert_eq!(full.epochs.len(), 64);
        let fresh = format!(
            "---\n{}---\nSynthetic fresh body.\n",
            provenance.frontmatter_line().unwrap()
        );
        let fresh_path = test_note("maximum-quality-fresh", &fresh);
        CurrentNote::from_returned_path(fresh_path.clone())
            .unwrap()
            .refresh_provenance(&provenance)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&fresh_path).unwrap(), fresh);
        println!(
            "quality prefix fixture: full_bytes={full_bytes} projected_bytes={projected_bytes} full_spans=256 epochs=64"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(fresh_path.parent().unwrap()).unwrap();
    }

    #[test]
    fn rewrite_replaces_from_the_state_line_and_keeps_the_inode() {
        let p = test_note("rewrite", &live_note_content());
        append(&p, "**[00:00] Me:** partial words\n\n").unwrap();
        let ino = std::fs::metadata(&p).unwrap().ino();

        let new_body = format!(
            "{STATE_TRANSCRIBED}\n\n> Auto-captured by corti from Zoom.\n\n## Transcript\n\n\
             **[00:00] Me:** the full batch transcript\n\n"
        );
        rewrite_body(&p, &new_body).unwrap();

        let got = std::fs::read_to_string(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), ino);
        assert!(got.starts_with("---\ncreated:"), "frontmatter kept");
        assert!(got.contains("# Zoom call — 2026-07-08 10:00"), "title kept");
        assert!(got.contains("the full batch transcript"));
        assert!(!got.contains("partial words"), "old body replaced");
        assert!(got.contains(&format!("\n{STATE_TRANSCRIBED}\n")));
    }

    #[test]
    fn fallback_rewrite_upserts_batch_provenance_without_reading_the_tail() {
        let live = crate::provenance::TranscriptProvenance::legacy_unknown(GenerationMode::Live);
        let mut content = live_note_content();
        content = content.replacen(
            "---\n\n#",
            &format!("{}---\n\n#", live.frontmatter_line().unwrap()),
            1,
        );
        let p = test_note("rewrite-provenance", &content);
        let mut append = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        append.write_all(&[0xff; 4096]).unwrap();
        let ino = std::fs::metadata(&p).unwrap().ino();
        let batch = crate::provenance::TranscriptProvenance::legacy_unknown(GenerationMode::Batch);

        rewrite_body_with_provenance(&p, "canonical batch body\n", &batch).unwrap();

        let got = std::fs::read_to_string(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), ino);
        assert_eq!(
            got.matches("\ncorti: ").count(),
            1,
            "old value was replaced"
        );
        assert!(got.contains(r#""mode":"batch""#), "got: {got}");
        assert!(!got.contains(r#""mode":"live""#), "got: {got}");
        assert!(got.ends_with("canonical batch body\n"));
    }

    #[test]
    fn fallback_rewrite_inserts_provenance_when_an_older_vagus_omitted_it() {
        let p = test_note("insert-provenance", &live_note_content());
        let batch = crate::provenance::TranscriptProvenance::legacy_unknown(GenerationMode::Batch);
        rewrite_body_with_provenance(&p, "canonical batch body\n", &batch).unwrap();
        let got = std::fs::read_to_string(&p).unwrap();
        assert!(got.contains("\ncorti: {"), "got: {got}");
        assert!(got.find("corti:").unwrap() < got.find("\n---\n\n#").unwrap());
    }

    #[test]
    fn rewrite_without_a_state_line_keeps_frontmatter_only() {
        let p = test_note("rewrite-fm", "---\na: b\n---\nold body\n");
        rewrite_body(&p, "new body\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "---\na: b\n---\nnew body\n"
        );
    }

    #[test]
    fn state_line_offset_finds_the_exact_line_only() {
        let content = live_note_content();
        let off = state_line_offset(&content).unwrap();
        assert!(content[off..].starts_with(STATE_TRANSCRIBING));
        assert!(state_line_offset("**[00:00] Me:** State: transcribing sounds odd\n").is_none());
    }
}

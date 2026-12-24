#[cfg(test)]
mod tests;

use super::read::{Budget, FileIdentity, STREAM_READ_BYTES, file_identity, listing};
use super::{ClaudeCollector, warn};
use crate::files::open_regular;
use crate::model::ProviderResult;
use serde::Deserialize;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The most of a transcript read for a first prompt per cycle.
const PROMPT_READ_BYTES: usize = STREAM_READ_BYTES;
/// The longest record kept while it is read across cycles, which bounds the
/// memory a scan holds. A longer one is passed over unread.
const MAX_PROMPT_RECORD: usize = 1024 * 1024;

/// How far a transcript was read for a record that only a turn writes.
pub(super) struct PromptScan {
    identity: FileIdentity,
    /// The bytes before it were read.
    offset: u64,
    /// The start of a record that the bytes read do not end.
    partial: Vec<u8>,
    /// The rest of a record too long to keep is passed over.
    skipping: bool,
    found: bool,
    /// The last cycle the transcript was looked at.
    pub(super) seen: u64,
}

impl PromptScan {
    fn new(identity: FileIdentity) -> Self {
        Self {
            identity,
            offset: 0,
            partial: Vec::new(),
            skipping: false,
            found: false,
            seen: 0,
        }
    }

    /// Take in the bytes that follow `offset`.
    fn advance(&mut self, bytes: &[u8]) {
        #[derive(Deserialize)]
        struct Kind {
            #[serde(rename = "type")]
            kind: String,
            message: Option<Message>,
            #[serde(rename = "isApiErrorMessage")]
            api_error: Option<bool>,
            #[serde(rename = "isSidechain")]
            sidechain: Option<bool>,
        }
        #[derive(Deserialize)]
        struct Message {
            model: Option<String>,
        }
        // Claude Code 2.1.330 writes a `user` record also for meta lines,
        // local commands, tool results and compaction summaries, so only a
        // request to the model, its reply or the error that came instead of
        // one shows a turn. An `api-request` is written as a main or
        // subagent request starts, where recording is on; another reply
        // whose model is a placeholder such as `<synthetic>` came from no
        // request.
        let turn = |record: Kind| match record.kind.as_str() {
            "api-request" => true,
            "assistant" if record.api_error == Some(true) => record.sidechain != Some(true),
            "assistant" => record
                .message
                .and_then(|m| m.model)
                .is_some_and(|model| !model.starts_with('<')),
            _ => false,
        };
        self.offset += bytes.len() as u64;
        let mut rest = bytes;
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            let line = &rest[..end];
            rest = &rest[end + 1..];
            if std::mem::take(&mut self.skipping)
                || self.partial.len() + line.len() > MAX_PROMPT_RECORD
            {
                self.partial = Vec::new();
                continue;
            }
            self.partial.extend_from_slice(line);
            let record = std::mem::take(&mut self.partial);
            if serde_json::from_slice::<Kind>(&record).is_ok_and(turn) {
                self.found = true;
                return;
            }
        }
        if self.skipping {
            return;
        }
        if self.partial.len() + rest.len() > MAX_PROMPT_RECORD {
            self.partial = Vec::new();
            self.skipping = true;
        } else {
            self.partial.extend_from_slice(rest);
        }
    }
}

impl ClaudeCollector {
    /// Whether a transcript of `session` shows a turn (docs/design.md):
    /// `transcript`, the one the row reads, first, then any other in the
    /// home's project folders. Otherwise a line per transcript on what it
    /// showed or why it was not read.
    pub(super) fn transcript_prompt(
        &mut self,
        home: &Path,
        session: &str,
        transcript: Option<&Path>,
        projects: &mut Option<Projects>,
        budget: &mut Budget,
        out: &mut ProviderResult,
    ) -> Result<(), Vec<String>> {
        let mut why = Vec::new();
        if let Some(path) = transcript {
            match self.prompt_in(path, budget) {
                Ok(()) => return Ok(()),
                Err(e) => why.push(format!("transcript: {e}")),
            }
        }
        let file = format!("{session}.jsonl");
        let (folders, complete) =
            projects.get_or_insert_with(|| listing(&home.join("projects"), budget, out));
        let complete = *complete;
        let others: Vec<PathBuf> = folders
            .iter()
            .map(|folder| folder.join(&file))
            .filter(|path| Some(path.as_path()) != transcript && path.is_file())
            .collect();
        for path in others {
            match self.prompt_in(&path, budget) {
                Ok(()) => return Ok(()),
                Err(e) => why.push(format!("another transcript: {e}")),
            }
        }
        if !complete {
            let which = if why.is_empty() {
                "transcript"
            } else {
                "another transcript"
            };
            why.push(format!(
                "{which}: not read (the home's project folders could not all be listed)"
            ));
        } else if why.is_empty() {
            why.push("transcript: none found".into());
        }
        Err(why)
    }

    /// Whether the transcript at `path` shows a turn. Each cycle
    /// reads on from where the last one stopped, so an unchanged transcript
    /// costs no read, and none once one was found. Claude Code appends to a
    /// transcript, so one that shrank or was replaced is read from its start.
    fn prompt_in(&mut self, path: &Path, budget: &mut Budget) -> Result<(), &'static str> {
        const UNREADABLE: &str = "not read (it could not be opened or read)";
        let mut file = open_regular(path).ok().flatten().ok_or(UNREADABLE)?;
        let meta = file.metadata().map_err(|_| UNREADABLE)?;
        let (identity, len) = (file_identity(&meta), meta.len());
        let scan = self
            .prompt_scans
            .entry(path.to_owned())
            .or_insert_with(|| PromptScan::new(identity));
        if scan.identity != identity || len < scan.offset {
            *scan = PromptScan::new(identity);
        }
        scan.seen = self.generation;
        let want = len
            .saturating_sub(scan.offset)
            .min(PROMPT_READ_BYTES.min(budget.remaining) as u64);
        if !scan.found && want > 0 {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(scan.offset))
                .and_then(|_| (&mut file).take(want).read_to_end(&mut bytes))
                .map_err(|_| UNREADABLE)?;
            budget.remaining -= bytes.len();
            scan.advance(&bytes);
        }
        if scan.found {
            Ok(())
        } else if scan.offset < len {
            Err("not read to its end yet (the rest is left for a later pass)")
        } else {
            Err("shows no request to the model or reply from it")
        }
    }
}

/// A root's transcript: in the project folder its working directory names,
/// else in the one of the home's project folders that holds it, which are
/// listed once per cycle into `projects`.
pub(super) fn locate_transcript(
    home: &Path,
    session: &str,
    cwd: Option<&Path>,
    projects: &mut Option<Projects>,
    budget: &mut Budget,
    out: &mut ProviderResult,
) -> Option<PathBuf> {
    if let Some(cwd) = cwd {
        let encoded: String = cwd
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let preferred = home
            .join("projects")
            .join(encoded)
            .join(format!("{session}.jsonl"));
        if preferred.is_file() {
            return Some(preferred);
        }
    }
    let mut found = None;
    let (folders, _) = projects.get_or_insert_with(|| listing(&home.join("projects"), budget, out));
    for path in folders.iter() {
        let candidate = path.join(format!("{session}.jsonl"));
        if candidate.is_file() {
            if found.is_some() {
                warn(
                    out,
                    "session transcript occurs in multiple projects; ambiguous fallback omitted",
                );
                return None;
            }
            found = Some(candidate);
        }
    }
    found
}

/// A home's project folders and whether the listing holds all of them.
pub(super) type Projects = (Vec<PathBuf>, bool);

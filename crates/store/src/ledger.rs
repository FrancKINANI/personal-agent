//! The independent deletion ledger.
//!
//! Deletion is the one mutation whose evidence must survive the store it
//! deletes from. The ledger is an append-only JSONL file, kept beside the
//! database by default and relocated to the backup target before real data.
//! Every record is flushed and `fsync`ed before the caller continues, so a
//! deletion either has a durable intent or does not happen.

use std::io::Write;
use std::path::{Path, PathBuf};

use pad_domain::KernelError;
use serde_json::{Value, json};

/// One durable deletion intent, with its completion when the purge committed.
#[derive(Debug, Clone)]
pub struct LedgerEntry {
    pub sequence: u64,
    pub workflow_id: String,
    pub command_id: String,
    pub fingerprint: String,
    pub expected_revision: i64,
    pub recorded_at: String,
    pub completion: Option<Completion>,
}

/// The record that closes an intent once the local purge committed.
#[derive(Debug, Clone)]
pub struct Completion {
    pub deleted_at: String,
    pub final_revision: i64,
}

/// An append-only, durable ledger of deletion intents and completions.
pub struct DeletionLedger {
    path: PathBuf,
    entries: Vec<LedgerEntry>,
    next_sequence: u64,
}

impl DeletionLedger {
    /// Read an existing ledger, or start an empty one at `path`.
    ///
    /// A ledger that cannot be read, or that contains a record the reader does
    /// not understand, is a hard failure: serving from a store whose deletion
    /// evidence is uncertain would risk resurrecting deleted data.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, KernelError> {
        let path = path.into();
        let bytes = if path.exists() {
            std::fs::read(&path).map_err(|error| {
                unavailable(format!(
                    "the deletion ledger {} cannot be read: {error}",
                    path.display()
                ))
            })?
        } else {
            Vec::new()
        };
        Self::from_bytes(path, &bytes)
    }

    /// Parse ledger bytes that came from somewhere other than `path`, such as
    /// the ledger embedded in a backup.
    pub(crate) fn from_bytes(path: PathBuf, bytes: &[u8]) -> Result<Self, KernelError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|error| corrupt(&path, 1, &format!("the ledger is not UTF-8: {error}")))?;
        // A record is always terminated by `\n`. Anything after the last
        // newline is an append that never completed (the writer failed or
        // crashed before returning), so it was never committed; ignore it
        // rather than refusing to open the store.
        let text = match text.rfind('\n') {
            Some(index) => &text[..=index],
            None => "",
        };
        let mut entries: Vec<LedgerEntry> = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let record: Value = serde_json::from_str(line)
                .map_err(|error| corrupt(&path, index + 1, &format!("not JSON: {error}")))?;
            match record["kind"].as_str() {
                Some("intent") => {
                    let entry = parse_intent(&path, index + 1, &record)?;
                    if entries
                        .iter()
                        .any(|existing| existing.command_id == entry.command_id)
                    {
                        return Err(corrupt(
                            &path,
                            index + 1,
                            "the command id is recorded twice",
                        ));
                    }
                    if entries
                        .iter()
                        .any(|existing| existing.sequence == entry.sequence)
                    {
                        return Err(corrupt(&path, index + 1, "the sequence is recorded twice"));
                    }
                    entries.push(entry);
                }
                Some("completion") => {
                    let sequence = record["sequence"].as_u64().ok_or_else(|| {
                        corrupt(&path, index + 1, "the completion has no sequence")
                    })?;
                    let command_id = record["command_id"]
                        .as_str()
                        .ok_or_else(|| {
                            corrupt(&path, index + 1, "the completion has no command id")
                        })?
                        .to_string();
                    let deleted_at = record["deleted_at"]
                        .as_str()
                        .ok_or_else(|| {
                            corrupt(&path, index + 1, "the completion has no timestamp")
                        })?
                        .to_string();
                    let final_revision = record["final_revision"].as_i64().ok_or_else(|| {
                        corrupt(&path, index + 1, "the completion has no revision")
                    })?;
                    let entry = entries
                        .iter_mut()
                        .find(|entry| entry.sequence == sequence && entry.command_id == command_id)
                        .ok_or_else(|| {
                            corrupt(&path, index + 1, "the completion names no recorded intent")
                        })?;
                    if entry.completion.is_some() {
                        return Err(corrupt(&path, index + 1, "the intent is completed twice"));
                    }
                    entry.completion = Some(Completion {
                        deleted_at,
                        final_revision,
                    });
                }
                _ => {
                    return Err(corrupt(&path, index + 1, "the record kind is unknown"));
                }
            }
        }
        let next_sequence = entries
            .iter()
            .map(|entry| entry.sequence)
            .max()
            .unwrap_or(0)
            + 1;
        Ok(Self {
            path,
            entries,
            next_sequence,
        })
    }

    /// The highest recorded sequence, or zero for an empty ledger.
    pub fn high_water(&self) -> u64 {
        self.entries
            .iter()
            .map(|entry| entry.sequence)
            .max()
            .unwrap_or(0)
    }

    pub fn entries(&self) -> &[LedgerEntry] {
        &self.entries
    }

    pub fn lookup(&self, command_id: &str) -> Option<&LedgerEntry> {
        self.entries
            .iter()
            .find(|entry| entry.command_id == command_id)
    }

    /// Append one intent and return it only after it is on stable storage.
    ///
    /// The append runs under an exclusive lock and reloads the file first, so
    /// two processes opened on the same ledger cannot reuse a sequence or
    /// overwrite each other's view. SQLite serializes its own writes; this lock
    /// is what protects the separate ledger file.
    pub fn append_intent(
        &mut self,
        workflow_id: &str,
        command_id: &str,
        fingerprint: &str,
        expected_revision: i64,
        recorded_at: &str,
    ) -> Result<LedgerEntry, KernelError> {
        self.with_lock(|ledger| {
            if ledger.lookup(command_id).is_some() {
                return Err(unavailable(format!(
                    "the deletion ledger already records command {command_id}"
                )));
            }
            let entry = LedgerEntry {
                sequence: ledger.next_sequence,
                workflow_id: workflow_id.to_string(),
                command_id: command_id.to_string(),
                fingerprint: fingerprint.to_string(),
                expected_revision,
                recorded_at: recorded_at.to_string(),
                completion: None,
            };
            Self::write(
                &ledger.path,
                &json!({
                    "kind": "intent",
                    "sequence": entry.sequence,
                    "workflow_id": entry.workflow_id,
                    "command_id": entry.command_id,
                    "fingerprint": entry.fingerprint,
                    "expected_revision": entry.expected_revision,
                    "recorded_at": entry.recorded_at,
                }),
            )?;
            ledger.entries.push(entry.clone());
            ledger.next_sequence += 1;
            Ok(entry)
        })
    }

    /// Append the completion of a recorded intent. Idempotent per intent.
    pub fn complete(
        &mut self,
        command_id: &str,
        deleted_at: &str,
        final_revision: i64,
    ) -> Result<(), KernelError> {
        self.with_lock(|ledger| {
            let entry = ledger
                .entries
                .iter_mut()
                .find(|entry| entry.command_id == command_id)
                .ok_or_else(|| {
                    unavailable(format!(
                        "the deletion ledger has no intent for command {command_id}"
                    ))
                })?;
            if entry.completion.is_some() {
                return Ok(());
            }
            Self::write(
                &ledger.path,
                &json!({
                    "kind": "completion",
                    "sequence": entry.sequence,
                    "command_id": entry.command_id,
                    "deleted_at": deleted_at,
                    "final_revision": final_revision,
                }),
            )?;
            entry.completion = Some(Completion {
                deleted_at: deleted_at.to_string(),
                final_revision,
            });
            Ok(())
        })
    }

    /// Run one read-modify-append cycle under an exclusive advisory lock,
    /// reloading the file so a concurrent writer's record is never overwritten.
    fn with_lock<T>(
        &mut self,
        mutate: impl FnOnce(&mut Self) -> Result<T, KernelError>,
    ) -> Result<T, KernelError> {
        let _lock = self.lock()?;
        // Drop any uncommitted trailing fragment before appending, so the new
        // record starts on a clean line.
        Self::repair_tail(&self.path)?;
        // The on-disk file is the authority; `self` may predate another
        // process's append.
        let mut fresh = Self::open(&self.path)?;
        let result = mutate(&mut fresh);
        self.entries = fresh.entries;
        self.next_sequence = fresh.next_sequence;
        result
    }

    /// Take the exclusive lock that guards read-modify-append cycles.
    fn lock(&self) -> Result<LedgerLock, KernelError> {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".lock");
        let path = PathBuf::from(name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| {
                unavailable(format!(
                    "the deletion ledger lock {} cannot be opened: {error}",
                    path.display()
                ))
            })?;
        file.lock().map_err(|error| {
            unavailable(format!(
                "the deletion ledger lock {} cannot be taken: {error}",
                path.display()
            ))
        })?;
        Ok(LedgerLock(file))
    }

    /// Truncate an uncommitted trailing fragment left by a failed append.
    fn repair_tail(path: &Path) -> Result<(), KernelError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(unavailable(format!(
                    "the deletion ledger {} cannot be read: {error}",
                    path.display()
                )));
            }
        };
        if bytes.is_empty() || bytes.last() == Some(&b'\n') {
            return Ok(());
        }
        let keep = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|error| {
                unavailable(format!(
                    "the deletion ledger {} cannot be repaired: {error}",
                    path.display()
                ))
            })?;
        file.set_len(keep as u64).map_err(|error| {
            unavailable(format!(
                "the deletion ledger {} cannot be truncated: {error}",
                path.display()
            ))
        })?;
        file.sync_all().map_err(|error| {
            unavailable(format!(
                "the deletion ledger {} cannot be flushed: {error}",
                path.display()
            ))
        })?;
        Ok(())
    }

    fn write(path: &Path, record: &Value) -> Result<(), KernelError> {
        let mut line = serde_json::to_vec(record)
            .map_err(|error| unavailable(format!("cannot encode a ledger record: {error}")))?;
        line.push(b'\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| {
                unavailable(format!(
                    "the deletion ledger {} cannot be written: {error}",
                    path.display()
                ))
            })?;
        file.write_all(&line).map_err(|error| {
            unavailable(format!(
                "the deletion ledger {} cannot be written: {error}",
                path.display()
            ))
        })?;
        file.sync_all().map_err(|error| {
            unavailable(format!(
                "the deletion ledger {} cannot be flushed: {error}",
                path.display()
            ))
        })?;
        Ok(())
    }
}

/// Holds the exclusive ledger lock until dropped.
struct LedgerLock(std::fs::File);

impl Drop for LedgerLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn parse_intent(path: &Path, line: usize, record: &Value) -> Result<LedgerEntry, KernelError> {
    let sequence = record["sequence"]
        .as_u64()
        .ok_or_else(|| corrupt(path, line, "the intent has no sequence"))?;
    let field = |name: &str| -> Result<String, KernelError> {
        record[name]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| corrupt(path, line, &format!("the intent has no {name}")))
    };
    Ok(LedgerEntry {
        sequence,
        workflow_id: field("workflow_id")?,
        command_id: field("command_id")?,
        fingerprint: field("fingerprint")?,
        expected_revision: record["expected_revision"]
            .as_i64()
            .ok_or_else(|| corrupt(path, line, "the intent has no expected revision"))?,
        recorded_at: field("recorded_at")?,
        completion: None,
    })
}

fn unavailable(message: String) -> KernelError {
    KernelError::DependencyUnavailable(message)
}

fn corrupt(path: &Path, line: usize, reason: &str) -> KernelError {
    unavailable(format!(
        "the deletion ledger {} is corrupt at line {line}: {reason}",
        path.display()
    ))
}

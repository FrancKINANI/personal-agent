//! Portable, versioned whole-instance archive (ADR 0005).
//!
//! A ZIP container with a manifest conforming to `ArchiveManifest`, plus one
//! JSON file per canonical record type. The archive is built in memory: this
//! module touches no file, and the adapter decides where the bytes land.
//!
//! The archive is a *read*: it writes no event and no command-log row, so a
//! repeated `command_id` produces a fresh archive rather than a stored result.

use std::io::{Cursor, Write};

use pad_domain::{DataClass, KernelError, Workflow, WorkflowEvent};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;

use crate::{WorkflowSnapshot, validation};

/// Layout version of the archive, independent from the contract version.
pub const ARCHIVE_VERSION: &str = "1.0";

const MANIFEST: &str = "manifest.json";
const WORKFLOWS: &str = "workflows.json";
const EVENTS: &str = "events.json";

/// One produced archive, held in memory until the adapter stores it.
///
/// `Debug` is hand-written: the derived form prints every byte, dumping a whole
/// instance of business text into any log or panic message.
#[derive(Clone)]
pub struct ArchiveDocument {
    /// Suggested file name: the creation instant plus a content digest.
    pub file_name: String,
    /// SHA-256 of the ZIP container, for the caller to record or compare.
    pub sha256: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for ArchiveDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveDocument")
            .field("file_name", &self.file_name)
            .field("sha256", &self.sha256)
            .field("bytes", &format_args!("{} bytes", self.bytes.len()))
            .finish()
    }
}

/// Wrap a consistent snapshot of one owner's history into an archive.
///
/// The manifest is validated against the canonical contract before anything is
/// written: an archive this kernel would refuse to import is never produced.
pub fn build(
    snapshots: &[WorkflowSnapshot],
    created_at: &str,
) -> Result<ArchiveDocument, KernelError> {
    let workflows: Vec<&Workflow> = snapshots.iter().map(|s| &s.workflow).collect();
    let events: Vec<&WorkflowEvent> = snapshots.iter().flat_map(|s| s.events.iter()).collect();

    let workflows_json = serde_json::to_vec_pretty(&workflows)
        .map_err(|e| KernelError::Internal(format!("archive workflows serialization: {e}")))?;
    let events_json = serde_json::to_vec_pretty(&events)
        .map_err(|e| KernelError::Internal(format!("archive events serialization: {e}")))?;

    let maximum_data_class = workflows
        .iter()
        .map(|w| w.maximum_data_class)
        .max_by_key(|c| c.rank())
        .unwrap_or(DataClass::D0);
    let manifest = serde_json::json!({
        "archive_version": ARCHIVE_VERSION,
        "created_at": created_at,
        "producer": concat!("pad-kernel/", env!("CARGO_PKG_VERSION")),
        "workflow_count": workflows.len(),
        "task_count": workflows.iter().map(|w| w.tasks.len()).sum::<usize>(),
        "decision_count": workflows.iter().map(|w| w.decisions.len()).sum::<usize>(),
        "event_count": events.len(),
        "maximum_data_class": maximum_data_class,
        "files": [
            file_entry(WORKFLOWS, &workflows_json),
            file_entry(EVENTS, &events_json),
        ],
    });
    validation::validate_instance(&manifest)?;

    let manifest_json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| KernelError::Internal(format!("archive manifest serialization: {e}")))?;

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, content) in [
            (MANIFEST, manifest_json.as_slice()),
            (WORKFLOWS, workflows_json.as_slice()),
            (EVENTS, events_json.as_slice()),
        ] {
            writer
                .start_file(name, options)
                .map_err(|e| archive_error(name, e))?;
            writer
                .write_all(content)
                .map_err(|e| archive_error(name, e))?;
        }
        writer.finish().map_err(|e| archive_error("container", e))?;
    }

    let bytes = cursor.into_inner();
    let sha256 = sha256_hex(&bytes);
    Ok(ArchiveDocument {
        // The instant alone is not unique: two archives of the same second
        // would share a name and the adapter would overwrite one. The suffix
        // comes from the content, so only identical archives share a name.
        file_name: format!(
            "pad-archive-{}-{}.zip",
            stamp(created_at),
            &sha256["sha256:".len()..][..8]
        ),
        sha256,
        bytes,
    })
}

fn file_entry(path: &str, content: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "path": path,
        "sha256": sha256_hex(content),
        "bytes": content.len(),
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// Compact file-name stamp: `2026-11-19T08:00:00.123Z` becomes `20261119T080000Z`.
fn stamp(created_at: &str) -> String {
    created_at
        .split('.')
        .next()
        .unwrap_or(created_at)
        .replace([':', '-'], "")
}

fn archive_error(entry: &str, error: impl std::fmt::Display) -> KernelError {
    KernelError::Internal(format!("archive {entry}: {error}"))
}

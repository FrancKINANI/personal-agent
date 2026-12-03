//! Portable, versioned whole-instance archive (ADR 0005).
//!
//! A ZIP container with a manifest conforming to `ArchiveManifest`, plus one
//! JSON file per canonical record type. The archive is built in memory: this
//! module touches no file, and the adapter decides where the bytes land.
//!
//! The archive is a *read*: it writes no event and no command-log row, so a
//! repeated `command_id` produces a fresh archive rather than a stored result.

use std::collections::HashSet;
use std::io::{Cursor, Read, Write};

use pad_domain::{DataClass, KernelError, Workflow, WorkflowEvent, validate_task_dependencies};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;

use crate::{WorkflowSnapshot, validation};

/// Layout version of the archive, independent from the contract version.
pub const ARCHIVE_VERSION: &str = "1.0";

/// The largest container the kernel will read or write.
///
/// The input of `inspect` is untrusted, so this ceiling is checked before the
/// container is opened. `build` enforces the same value on its output: the
/// kernel never hands out an archive its own reader would refuse.
pub const MAX_CONTAINER_BYTES: u64 = 32 * 1024 * 1024;

/// The most entries a container may hold. A produced archive holds the manifest
/// and two record files, so eight leaves room without inviting a name flood.
pub const MAX_ENTRIES: usize = 8;

/// The largest manifest the kernel will parse.
pub const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// The largest single record file the kernel will parse.
pub const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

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

/// What a verified archive contains.
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveInspection {
    /// Digest of the container file itself: the only value a sender can publish
    /// out of band, and the only one a rebuilt archive cannot forge.
    pub sha256: String,
    /// Size of the container file.
    pub bytes: u64,
    pub archive_version: String,
    pub created_at: String,
    pub producer: String,
    pub workflow_count: usize,
    pub task_count: usize,
    pub decision_count: usize,
    pub event_count: usize,
    pub maximum_data_class: DataClass,
    pub files: Vec<VerifiedFile>,
}

/// One archive entry whose declared size and digest both matched the bytes.
#[derive(Debug, Clone, Serialize)]
pub struct VerifiedFile {
    pub path: String,
    pub bytes: usize,
    pub sha256: String,
}

/// A verified container and the records it carries, ready to import.
///
/// The records only leave this type after the whole verification pass ran, so
/// an importer never writes a value the kernel did not first check.
#[derive(Debug, Clone)]
pub struct ArchiveContents {
    pub inspection: ArchiveInspection,
    pub workflows: Vec<Workflow>,
    pub events: Vec<WorkflowEvent>,
}

/// The preflight summary an `archive.import` returns, before or after writing.
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveImportReport {
    /// `false` for a preview, `true` once the transaction committed.
    pub applied: bool,
    pub inspection: ArchiveInspection,
}

/// The manifest as read, after the contract accepted it.
#[derive(Deserialize)]
struct ManifestView {
    archive_version: String,
    created_at: String,
    producer: String,
    workflow_count: usize,
    task_count: usize,
    decision_count: usize,
    event_count: usize,
    maximum_data_class: DataClass,
    files: Vec<ManifestFileView>,
}

#[derive(Deserialize)]
struct ManifestFileView {
    path: String,
    sha256: String,
    bytes: usize,
}

/// Verify a container and report what it holds.
///
/// The input is untrusted: every claim the manifest makes is checked against
/// the bytes, so a container cannot describe data it does not carry. Verification
/// happens before any caller writes or replays anything.
pub fn inspect(bytes: &[u8]) -> Result<ArchiveInspection, KernelError> {
    Ok(verify(bytes)?.inspection)
}

/// Run the whole verification pass and return the records it proved.
///
/// `inspect` and `import` both call this, so an importer cannot reach a record
/// through a weaker gate than the one a preview reports.
pub fn verify(bytes: &[u8]) -> Result<ArchiveContents, KernelError> {
    check_container_size(bytes.len())?;
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| reject(format!("not a readable ZIP container: {error}")))?;
    if zip.len() > MAX_ENTRIES {
        return Err(reject(format!(
            "the container holds {} entries, above the {MAX_ENTRIES}-entry limit",
            zip.len()
        )));
    }
    let mut entry_names: Vec<String> = Vec::new();
    for name in zip.file_names() {
        entry_names.push(
            name.map_err(|error| reject(format!("cannot read an entry name: {error}")))?
                .to_string(),
        );
    }

    let manifest_json = read_entry(&mut zip, MANIFEST, MAX_MANIFEST_BYTES)?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_json)
        .map_err(|error| reject(format!("{MANIFEST} is not JSON: {error}")))?;
    validation::validate_instance(&manifest)
        .map_err(|error| reject(format!("{MANIFEST} violates its contract: {error}")))?;
    let declared: ManifestView = serde_json::from_value(manifest)
        .map_err(|error| reject(format!("{MANIFEST} cannot be read: {error}")))?;

    check_entry_set(&entry_names, &declared.files)?;

    let mut files = Vec::with_capacity(declared.files.len());
    for entry in &declared.files {
        let content = read_entry(&mut zip, &entry.path, MAX_RECORD_BYTES)?;
        if content.len() != entry.bytes {
            return Err(reject(format!(
                "{} declares {} bytes, the container holds {}",
                entry.path,
                entry.bytes,
                content.len()
            )));
        }
        let digest = sha256_hex(&content);
        if digest != entry.sha256 {
            return Err(reject(format!(
                "{} digest is {digest}, the manifest declares {}",
                entry.path, entry.sha256
            )));
        }
        files.push(VerifiedFile {
            path: entry.path.clone(),
            bytes: content.len(),
            sha256: digest,
        });
    }

    let workflows: Vec<Workflow> =
        serde_json::from_slice(&read_entry(&mut zip, WORKFLOWS, MAX_RECORD_BYTES)?)
            .map_err(|error| reject(format!("{WORKFLOWS} is not a workflow array: {error}")))?;
    let events: Vec<WorkflowEvent> =
        serde_json::from_slice(&read_entry(&mut zip, EVENTS, MAX_RECORD_BYTES)?)
            .map_err(|error| reject(format!("{EVENTS} is not an event array: {error}")))?;

    check_records(&workflows, &events)?;
    check_counts(&declared, &workflows, &events)?;
    check_history(&workflows, &events)?;
    check_identifiers(&workflows, &events)?;
    check_dependencies(&workflows)?;
    check_persistable(&workflows)?;
    check_class(declared.maximum_data_class, &workflows)?;

    Ok(ArchiveContents {
        inspection: ArchiveInspection {
            sha256: sha256_hex(bytes),
            bytes: bytes.len() as u64,
            archive_version: declared.archive_version,
            created_at: declared.created_at,
            producer: declared.producer,
            workflow_count: workflows.len(),
            task_count: workflows.iter().map(|w| w.tasks.len()).sum(),
            decision_count: workflows.iter().map(|w| w.decisions.len()).sum(),
            event_count: events.len(),
            maximum_data_class: declared.maximum_data_class,
            files,
        },
        workflows,
        events,
    })
}

/// A class is a boundary, so it may be raised but never lowered: an archive that
/// calls D2 content D1 would let an importer file it where D2 is not allowed.
fn check_class(declared: DataClass, workflows: &[Workflow]) -> Result<(), KernelError> {
    let actual = workflows
        .iter()
        .map(|workflow| workflow.maximum_data_class)
        .max_by_key(|class| class.rank())
        .unwrap_or(DataClass::D0);
    if declared.rank() < actual.rank() {
        return Err(reject(format!(
            "maximum_data_class declares {declared:?}, the workflows hold {actual:?}"
        )));
    }
    Ok(())
}

/// Every record must satisfy the canonical contract: the file is JSON that this
/// kernel could re-read, and a value the schema rejects would poison the store
/// the moment an import wrote it.
fn check_records(workflows: &[Workflow], events: &[WorkflowEvent]) -> Result<(), KernelError> {
    for workflow in workflows {
        validate_record(WORKFLOWS, workflow)?;
    }
    for event in events {
        validate_record(EVENTS, event)?;
    }
    Ok(())
}

fn validate_record<T: Serialize>(file: &str, record: &T) -> Result<(), KernelError> {
    let value = serde_json::to_value(record)
        .map_err(|error| reject(format!("{file} holds an unreadable record: {error}")))?;
    validation::validate_instance(&value).map_err(|error| {
        reject(format!(
            "{file} holds a record the contract refuses: {error}"
        ))
    })
}

/// An archive must be restorable, which means its history stands on its own:
/// every event belongs to an archived workflow, and each workflow's events are
/// numbered 1..n with no hole and no repeat.
fn check_history(workflows: &[Workflow], events: &[WorkflowEvent]) -> Result<(), KernelError> {
    for event in events {
        if !workflows.iter().any(|w| w.workflow_id == event.workflow_id) {
            return Err(reject(format!(
                "event {} references workflow {}, which the archive does not hold",
                event.event_id, event.workflow_id
            )));
        }
    }
    for workflow in workflows {
        let mut sequences: Vec<i64> = events
            .iter()
            .filter(|event| event.workflow_id == workflow.workflow_id)
            .map(|event| event.sequence)
            .collect();
        sequences.sort_unstable();
        if sequences
            .iter()
            .enumerate()
            .any(|(index, sequence)| *sequence != index as i64 + 1)
        {
            return Err(reject(format!(
                "workflow {} has a gap or a repeat in its event sequence",
                workflow.workflow_id
            )));
        }
    }
    Ok(())
}

/// Identifiers are primary keys in the store. A container that reuses one would
/// either abort mid-write or silently lose a record, so it is refused before
/// the importer opens a transaction.
fn check_identifiers(workflows: &[Workflow], events: &[WorkflowEvent]) -> Result<(), KernelError> {
    let mut workflow_ids = HashSet::new();
    let mut task_ids = HashSet::new();
    let mut decision_ids = HashSet::new();
    for workflow in workflows {
        if !workflow_ids.insert(workflow.workflow_id.as_str()) {
            return Err(reject(format!(
                "workflow identifier {} appears more than once",
                workflow.workflow_id
            )));
        }
        for task in &workflow.tasks {
            if !task_ids.insert(task.task_id.as_str()) {
                return Err(reject(format!(
                    "task identifier {} appears more than once",
                    task.task_id
                )));
            }
        }
        for decision in &workflow.decisions {
            if !decision_ids.insert(decision.decision_id.as_str()) {
                return Err(reject(format!(
                    "decision identifier {} appears more than once",
                    decision.decision_id
                )));
            }
        }
    }
    let mut event_ids = HashSet::new();
    for event in events {
        if !event_ids.insert(event.event_id.as_str()) {
            return Err(reject(format!(
                "event identifier {} appears more than once",
                event.event_id
            )));
        }
    }
    Ok(())
}

/// A restored task must keep the workflow-local dependency graph the kernel
/// enforces: a dangling or cyclic edge would make a transition guard lie.
fn check_dependencies(workflows: &[Workflow]) -> Result<(), KernelError> {
    for workflow in workflows {
        for task in &workflow.tasks {
            validate_task_dependencies(&workflow.tasks, &task.task_id, &task.dependency_ids)
                .map_err(|error| {
                    reject(format!(
                        "workflow {} task {} has an invalid dependency: {error}",
                        workflow.workflow_id, task.task_id
                    ))
                })?;
        }
    }
    Ok(())
}

/// An import must not silently drop a field the local store cannot hold.
///
/// This slice never writes workflow-level `source_refs`, so an archive that
/// carries them is refused rather than restored incompletely.
fn check_persistable(workflows: &[Workflow]) -> Result<(), KernelError> {
    for workflow in workflows {
        if !workflow.source_refs.is_empty() {
            return Err(reject(format!(
                "workflow {} carries source_refs the local store cannot persist",
                workflow.workflow_id
            )));
        }
    }
    Ok(())
}

/// A count the manifest overstates or understates is a lie about the content:
/// an importer sizing its work from it would be misled before reading a record.
fn check_counts(
    declared: &ManifestView,
    workflows: &[Workflow],
    events: &[WorkflowEvent],
) -> Result<(), KernelError> {
    let actual = [
        ("workflow_count", declared.workflow_count, workflows.len()),
        (
            "task_count",
            declared.task_count,
            workflows.iter().map(|w| w.tasks.len()).sum(),
        ),
        (
            "decision_count",
            declared.decision_count,
            workflows.iter().map(|w| w.decisions.len()).sum(),
        ),
        ("event_count", declared.event_count, events.len()),
    ];
    for (name, declared_count, actual_count) in actual {
        if declared_count != actual_count {
            return Err(reject(format!(
                "{name} declares {declared_count}, the files hold {actual_count}"
            )));
        }
    }
    Ok(())
}

/// The manifest must describe the container exactly: an entry it omits is data
/// no sum covers, and a path declared twice hides one of the two.
///
/// Kept separate from the byte reader because the writer crate refuses to
/// produce a duplicate name, so only a synthetic list can exercise that case.
fn check_entry_set(
    entry_names: &[String],
    declared: &[ManifestFileView],
) -> Result<(), KernelError> {
    for name in entry_names {
        if entry_names.iter().filter(|other| *other == name).count() > 1 {
            return Err(reject(format!("entry {name} appears more than once")));
        }
        if name != MANIFEST && !declared.iter().any(|file| &file.path == name) {
            return Err(reject(format!(
                "the container holds {name}, which the manifest does not cover"
            )));
        }
    }
    for file in declared {
        if !entry_names.contains(&file.path) {
            return Err(reject(format!(
                "the manifest declares {}, which the container does not hold",
                file.path
            )));
        }
    }
    Ok(())
}

fn read_entry<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
    limit: usize,
) -> Result<Vec<u8>, KernelError> {
    let mut file = zip
        .by_name(name)
        .map_err(|error| reject(format!("cannot read {name}: {error}")))?;
    let mut content = Vec::new();
    (&mut file)
        .take(limit as u64 + 1)
        .read_to_end(&mut content)
        .map_err(|error| reject(format!("cannot read {name}: {error}")))?;
    if content.len() > limit {
        return Err(reject(format!(
            "{name} is larger than the {limit}-byte limit"
        )));
    }
    Ok(content)
}

/// Refuse a container whose size alone would make the reader allocate without
/// bound. Shared with `build` so the writer cannot produce a container its own
/// reader refuses.
fn check_container_size(len: usize) -> Result<(), KernelError> {
    if len as u64 > MAX_CONTAINER_BYTES {
        return Err(reject(format!(
            "the container is {len} bytes, above the {MAX_CONTAINER_BYTES}-byte limit"
        )));
    }
    Ok(())
}

/// Refuse a record or manifest larger than the reader will parse.
fn check_file_size(name: &str, len: usize, limit: usize) -> Result<(), KernelError> {
    if len > limit {
        return Err(reject(format!(
            "{name} is {len} bytes, above the {limit}-byte limit"
        )));
    }
    Ok(())
}

fn reject(reason: String) -> KernelError {
    KernelError::ArchiveRejected(reason)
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
    check_file_size(WORKFLOWS, workflows_json.len(), MAX_RECORD_BYTES)?;
    check_file_size(EVENTS, events_json.len(), MAX_RECORD_BYTES)?;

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
    check_file_size(MANIFEST, manifest_json.len(), MAX_MANIFEST_BYTES)?;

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
    check_container_size(bytes.len())?;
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

#[cfg(test)]
mod tests {
    use super::{ManifestFileView, check_entry_set};

    fn file(path: &str) -> ManifestFileView {
        ManifestFileView {
            path: path.to_string(),
            sha256: "sha256:0".into(),
            bytes: 0,
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_manifest_covering_the_container_exactly_is_accepted() {
        let declared = [file("events.json"), file("workflows.json")];
        check_entry_set(
            &names(&["manifest.json", "workflows.json", "events.json"]),
            &declared,
        )
        .expect("exact set");
    }

    #[test]
    fn a_declared_entry_written_twice_is_refused() {
        let declared = [file("events.json")];
        let outcome = check_entry_set(
            &names(&["manifest.json", "events.json", "events.json"]),
            &declared,
        );
        match outcome {
            Err(crate::domain::KernelError::ArchiveRejected(reason)) => {
                assert!(reason.contains("more than once"), "{reason}");
            }
            other => panic!("expected a duplicate refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_declared_entry_missing_from_the_container_is_refused() {
        let declared = [file("events.json"), file("workflows.json")];
        let outcome = check_entry_set(&names(&["manifest.json", "events.json"]), &declared);
        assert!(outcome.is_err(), "the manifest would describe absent data");
    }

    #[test]
    fn the_shared_container_guard_refuses_one_byte_over_the_limit() {
        assert!(
            super::check_container_size(super::MAX_CONTAINER_BYTES as usize).is_ok(),
            "the limit itself is accepted"
        );
        match super::check_container_size(super::MAX_CONTAINER_BYTES as usize + 1) {
            Err(crate::domain::KernelError::ArchiveRejected(reason)) => {
                assert!(
                    reason.contains(&super::MAX_CONTAINER_BYTES.to_string()),
                    "{reason}"
                );
            }
            other => panic!("expected a size refusal, got {other:?}"),
        }
    }

    #[test]
    fn the_file_guard_refuses_one_byte_over_the_limit() {
        let limit = super::MAX_RECORD_BYTES;
        assert!(super::check_file_size("events.json", limit, limit).is_ok());
        match super::check_file_size("events.json", limit + 1, limit) {
            Err(crate::domain::KernelError::ArchiveRejected(reason)) => {
                assert!(reason.contains(&limit.to_string()), "{reason}");
            }
            other => panic!("expected a size refusal, got {other:?}"),
        }
    }

    #[test]
    fn building_an_archive_above_the_record_limit_is_refused() {
        use pad_domain::{DataClass, ProjectStatus, Workflow};
        let snapshot = crate::WorkflowSnapshot {
            workflow: Workflow {
                workflow_id: "wf-wide".into(),
                owner_id: "owner-0001".into(),
                title: "Wide record".into(),
                objective: "x".repeat(super::MAX_RECORD_BYTES + 1),
                completion_criteria: vec!["done".into()],
                status: ProjectStatus::Draft,
                maximum_data_class: DataClass::D0,
                revision: 1,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                tasks: vec![],
                decisions: vec![],
                source_refs: vec![],
            },
            events: vec![],
        };
        match super::build(&[snapshot], "2026-01-01T00:00:00Z") {
            Err(crate::domain::KernelError::ArchiveRejected(reason)) => {
                assert!(reason.contains("workflows.json"), "{reason}");
                assert!(
                    reason.contains(&super::MAX_RECORD_BYTES.to_string()),
                    "{reason}"
                );
            }
            other => panic!("expected a writer refusal, got {other:?}"),
        }
    }
}

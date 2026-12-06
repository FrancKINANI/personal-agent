//! Encrypted local backups: a consistent database snapshot plus its deletion
//! ledger, sealed with a passphrase before it leaves the process.
//!
//! The format is deliberately small and self-contained: an eight-byte magic,
//! a random salt and nonce, then a ChaCha20-Poly1305 ciphertext. The key is
//! derived with Argon2id, so the backup can travel on a removable medium that
//! does not inherit the laptop's disk encryption. A restore refuses an existing
//! target and applies the newest ledger before the database is served.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::Aead;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use pad_domain::{KernelError, now_rfc3339};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::ledger::DeletionLedger;
use crate::sqlite::SqliteStore;

const MAGIC: &[u8; 8] = b"PADBAK01";
const FORMAT: &str = "pad-backup/1";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + SALT_LEN + NONCE_LEN;
/// The local profile seals the whole snapshot in memory. A ceiling keeps a
/// hostile or runaway file from exhausting memory before it is authenticated;
/// a production-size restore measures whether a streaming format is needed.
const MAX_BACKUP_BYTES: u64 = 1 << 30;

/// What a backup generation says about its contents. Kept inside the encrypted
/// payload, so the file itself exposes no names, counts or timestamps.
#[derive(Debug, Clone)]
pub struct BackupManifest {
    pub format: String,
    pub created_at: String,
    pub database_sha256: String,
    pub ledger_sha256: String,
    pub ledger_sequence: u64,
}

/// The result of a successful restore.
#[derive(Debug, Clone)]
pub struct RestoreOutcome {
    pub manifest: BackupManifest,
    /// Workflows still visible after the newest ledger was applied.
    pub workflows: i64,
}

/// Which daily generations a prune keeps and which it treats as expired.
#[derive(Debug, Clone)]
pub struct PruneOutcome {
    pub kept: Vec<PathBuf>,
    pub expired: Vec<PathBuf>,
    pub applied: bool,
}

/// Expire daily backup generations by the date in their file name.
///
/// Only regular files named exactly `YYYY-MM-DD.padbak` are candidates; a
/// directory, a symlink, a pre-upgrade copy or any other name is left alone.
/// The window is inclusive: a generation exactly `keep_days` old is kept. The
/// newest generation always survives, so a long pause cannot leave the owner
/// with no backup at all. `apply == false` is a preview.
pub fn prune_backups(dir: &Path, keep_days: u64, apply: bool) -> Result<PruneOutcome, KernelError> {
    if keep_days == 0 {
        return Err(unavailable(
            "the retention window must be at least one day".into(),
        ));
    }
    let metadata = std::fs::metadata(dir).map_err(|error| {
        unavailable(format!(
            "the backup directory {} cannot be read: {error}",
            dir.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(unavailable(format!(
            "the backup path {} is not a directory",
            dir.display()
        )));
    }
    let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day].padbak")
        .map_err(|error| unavailable(format!("the generation name format is invalid: {error}")))?;
    let today = time::OffsetDateTime::now_utc().date();
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|error| {
        unavailable(format!(
            "the backup directory {} cannot be listed: {error}",
            dir.display()
        ))
    })? {
        let entry = entry.map_err(|error| {
            unavailable(format!(
                "the backup directory {} cannot be listed: {error}",
                dir.display()
            ))
        })?;
        // `file_type` does not follow a symlink, so a link to a generation
        // elsewhere can never be expired through this directory.
        if !entry
            .file_type()
            .map_err(|error| {
                unavailable(format!(
                    "the backup entry {} cannot be inspected: {error}",
                    entry.path().display()
                ))
            })?
            .is_file()
        {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(date) = time::Date::parse(name, &format) else {
            continue;
        };
        candidates.push((date, entry.path()));
    }
    candidates.sort();
    let Some((newest, _)) = candidates.last() else {
        return Ok(PruneOutcome {
            kept: Vec::new(),
            expired: Vec::new(),
            applied: apply,
        });
    };
    let newest = *newest;
    let window = i64::try_from(keep_days).unwrap_or(i64::MAX);
    let mut kept = Vec::new();
    let mut expired = Vec::new();
    for (date, path) in candidates {
        if date == newest || (today - date).whole_days() <= window {
            kept.push(path);
        } else {
            expired.push(path);
        }
    }
    if apply {
        for path in &expired {
            std::fs::remove_file(path).map_err(|error| {
                unavailable(format!(
                    "the expired generation {} cannot be removed: {error}",
                    path.display()
                ))
            })?;
        }
    }
    Ok(PruneOutcome {
        kept,
        expired,
        applied: apply,
    })
}

/// Write an encrypted backup of `database` and `ledger` to `out`.
pub fn create_backup(
    database: &Path,
    ledger: &Path,
    out: &Path,
    passphrase: &str,
) -> Result<BackupManifest, KernelError> {
    if passphrase.chars().count() < 15 {
        return Err(unavailable(
            "the backup passphrase must be at least 15 characters".into(),
        ));
    }
    if out.exists() {
        return Err(unavailable(format!(
            "the backup target {} already exists",
            out.display()
        )));
    }

    // The snapshot is plaintext. Keep it in a private directory (0700) with a
    // 0600 file, and remove both even when the rest of the backup fails.
    let (snapshot_dir, snapshot) = private_snapshot()?;
    let result = (|| {
        snapshot_database(database, &snapshot)?;
        restrict(&snapshot)?;
        let database_len = std::fs::metadata(&snapshot)
            .map_err(|error| {
                unavailable(format!(
                    "the snapshot {} cannot be inspected: {error}",
                    snapshot.display()
                ))
            })?
            .len();
        if database_len > MAX_BACKUP_BYTES {
            return Err(unavailable(format!(
                "the database snapshot is {database_len} bytes, above the {MAX_BACKUP_BYTES}-byte local limit"
            )));
        }
        let database_bytes = std::fs::read(&snapshot).map_err(|error| {
            unavailable(format!(
                "the database snapshot {} cannot be read: {error}",
                snapshot.display()
            ))
        })?;
        // Read the ledger *after* the snapshot. A deletion records its durable
        // intent before it purges, so a ledger read at or after the snapshot
        // always contains the intent for any purge the snapshot already shows.
        // Reading it first could let a concurrent deletion commit between the
        // two reads and produce a backup with no workflow and no evidence of
        // why it is gone.
        let ledger_bytes = if ledger.exists() {
            std::fs::read(ledger).map_err(|error| {
                unavailable(format!(
                    "the deletion ledger {} cannot be read: {error}",
                    ledger.display()
                ))
            })?
        } else {
            Vec::new()
        };
        // Validate the same bytes that are sealed: a backup must never carry
        // evidence the restore path cannot read.
        let parsed = DeletionLedger::from_bytes(ledger.to_path_buf(), &ledger_bytes)?;
        let manifest = BackupManifest {
            format: FORMAT.to_string(),
            created_at: now_rfc3339(),
            database_sha256: digest(&database_bytes),
            ledger_sha256: digest(&ledger_bytes),
            ledger_sequence: parsed.high_water(),
        };
        let plaintext = encode(&manifest, &database_bytes, &ledger_bytes)?;
        let sealed = seal(passphrase, &plaintext)?;
        write_new(out, &sealed)?;
        Ok(manifest)
    })();
    let _ = std::fs::remove_file(&snapshot);
    let _ = std::fs::remove_dir(&snapshot_dir);
    result
}

/// Restore a backup into an empty location, applying the newest ledger first.
///
/// `newest_ledger` is the live ledger when the backup is older than the last
/// deletion; it must be at least as new as the backup's high-water mark and
/// contain every intent the backup records. The ledger embedded in the backup
/// is used only when `accept_embedded` is set, because it predates any deletion
/// after the backup.
pub fn restore_backup(
    backup: &Path,
    database: &Path,
    ledger: &Path,
    passphrase: &str,
    newest_ledger: Option<&Path>,
    accept_embedded: bool,
) -> Result<RestoreOutcome, KernelError> {
    if database.exists() || ledger.exists() {
        return Err(unavailable(format!(
            "the restore target {} already exists; restore into a clean location",
            database.display()
        )));
    }
    let sealed_len = std::fs::metadata(backup)
        .map_err(|error| {
            unavailable(format!(
                "the backup {} cannot be inspected: {error}",
                backup.display()
            ))
        })?
        .len();
    if sealed_len > MAX_BACKUP_BYTES {
        return Err(unavailable(format!(
            "the backup is {sealed_len} bytes, above the {MAX_BACKUP_BYTES}-byte local limit"
        )));
    }
    let sealed = std::fs::read(backup).map_err(|error| {
        unavailable(format!(
            "the backup {} cannot be read: {error}",
            backup.display()
        ))
    })?;
    let plaintext = open(passphrase, &sealed)?;
    let (manifest, database_bytes, embedded_bytes) = decode(&plaintext)?;
    if manifest.format != FORMAT {
        return Err(unavailable(format!(
            "the backup format {} is not supported",
            manifest.format
        )));
    }
    if digest(&database_bytes) != manifest.database_sha256 {
        return Err(unavailable(
            "the backup database digest does not match".into(),
        ));
    }
    if digest(&embedded_bytes) != manifest.ledger_sha256 {
        return Err(unavailable(
            "the backup ledger digest does not match".into(),
        ));
    }
    let embedded = DeletionLedger::from_bytes(ledger.to_path_buf(), &embedded_bytes)?;
    if embedded.high_water() != manifest.ledger_sequence {
        return Err(unavailable(
            "the backup ledger sequence does not match its manifest".into(),
        ));
    }

    let chosen = match newest_ledger {
        Some(path) => {
            let newer = DeletionLedger::open(path)?;
            if newer.high_water() < manifest.ledger_sequence {
                return Err(unavailable(format!(
                    "the ledger {} is older than the backup ({} < {})",
                    path.display(),
                    newer.high_water(),
                    manifest.ledger_sequence
                )));
            }
            if embedded
                .entries()
                .iter()
                .any(|entry| newer.lookup(&entry.command_id).is_none())
            {
                return Err(unavailable(format!(
                    "the ledger {} does not contain every deletion recorded in the backup",
                    path.display()
                )));
            }
            std::fs::read(path).map_err(|error| {
                unavailable(format!(
                    "the ledger {} cannot be read: {error}",
                    path.display()
                ))
            })?
        }
        None if !accept_embedded => {
            return Err(unavailable(
                "restoring with the embedded ledger can resurrect a workflow deleted after the backup; \
                 pass the newest ledger or explicitly accept the embedded one"
                    .into(),
            ));
        }
        None => embedded_bytes,
    };

    write_new(database, &database_bytes)?;
    if let Err(error) = write_new(ledger, &chosen) {
        let _ = std::fs::remove_file(database);
        return Err(error);
    }

    let restored = SqliteStore::open_for_restore(database, Some(ledger)).and_then(|store| {
        // A session or approval that exists in the snapshot was not issued for
        // this restored instance.
        store.invalidate_restored_authority()?;
        store.count_workflows()
    });
    match restored {
        Ok(workflows) => Ok(RestoreOutcome {
            manifest,
            workflows,
        }),
        Err(error) => {
            let _ = std::fs::remove_file(database);
            let _ = std::fs::remove_file(ledger);
            Err(error)
        }
    }
}

fn snapshot_database(database: &Path, snapshot: &Path) -> Result<(), KernelError> {
    let conn = Connection::open(database).map_err(|error| {
        unavailable(format!(
            "the database {} cannot be opened for backup: {error}",
            database.display()
        ))
    })?;
    // A backup taken during a write should wait for the transaction rather than
    // fail with "database is locked".
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| {
            unavailable(format!(
                "the database {} cannot set a busy timeout: {error}",
                database.display()
            ))
        })?;
    let path = snapshot
        .to_str()
        .ok_or_else(|| unavailable("the snapshot path is not UTF-8".into()))?;
    conn.execute("VACUUM INTO ?1", [path]).map_err(|error| {
        unavailable(format!(
            "the database {} cannot be snapshotted: {error}",
            database.display()
        ))
    })?;
    Ok(())
}

fn encode(
    manifest: &BackupManifest,
    database: &[u8],
    ledger: &[u8],
) -> Result<Vec<u8>, KernelError> {
    let manifest = serde_json::to_vec(&serde_json::json!({
        "format": manifest.format,
        "created_at": manifest.created_at,
        "database_sha256": manifest.database_sha256,
        "ledger_sha256": manifest.ledger_sha256,
        "ledger_sequence": manifest.ledger_sequence,
    }))
    .map_err(|error| unavailable(format!("cannot encode the backup manifest: {error}")))?;
    let mut plaintext =
        Vec::with_capacity(4 + manifest.len() + 8 + database.len() + 8 + ledger.len());
    plaintext.extend_from_slice(&(manifest.len() as u32).to_le_bytes());
    plaintext.extend_from_slice(&manifest);
    plaintext.extend_from_slice(&(database.len() as u64).to_le_bytes());
    plaintext.extend_from_slice(database);
    plaintext.extend_from_slice(&(ledger.len() as u64).to_le_bytes());
    plaintext.extend_from_slice(ledger);
    Ok(plaintext)
}

fn decode(plaintext: &[u8]) -> Result<(BackupManifest, Vec<u8>, Vec<u8>), KernelError> {
    let mut reader = Reader::new(plaintext);
    let manifest_len = reader.u32()? as usize;
    let manifest_bytes = reader.take(manifest_len)?;
    let manifest: serde_json::Value = serde_json::from_slice(manifest_bytes)
        .map_err(|error| unavailable(format!("the backup manifest is corrupt: {error}")))?;
    let field = |name: &str| {
        manifest[name]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| unavailable(format!("the backup manifest has no {name}")))
    };
    let manifest = BackupManifest {
        format: field("format")?,
        created_at: field("created_at")?,
        database_sha256: field("database_sha256")?,
        ledger_sha256: field("ledger_sha256")?,
        ledger_sequence: manifest["ledger_sequence"]
            .as_u64()
            .ok_or_else(|| unavailable("the backup manifest has no ledger sequence".into()))?,
    };
    let database_len = reader.u64()? as usize;
    let database = reader.take(database_len)?.to_vec();
    let ledger_len = reader.u64()? as usize;
    let ledger = reader.take(ledger_len)?.to_vec();
    if reader.remaining() != 0 {
        return Err(unavailable("the backup payload has trailing bytes".into()));
    }
    Ok((manifest, database, ledger))
}

fn seal(passphrase: &str, plaintext: &[u8]) -> Result<Vec<u8>, KernelError> {
    let salt = random::<SALT_LEN>()?;
    let nonce = random::<NONCE_LEN>()?;
    let key = derive_key(passphrase, &salt)?;
    let cipher = ChaCha20Poly1305::new_from_slice(&key)
        .map_err(|_| unavailable("cannot initialize the backup cipher".into()))?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext)
        .map_err(|_| unavailable("cannot encrypt the backup".into()))?;
    let mut sealed = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    sealed.extend_from_slice(MAGIC);
    sealed.extend_from_slice(&salt);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

fn open(passphrase: &str, sealed: &[u8]) -> Result<Vec<u8>, KernelError> {
    if sealed.len() < HEADER_LEN + TAG_LEN || &sealed[..MAGIC.len()] != MAGIC {
        return Err(unavailable(
            "the backup header is corrupt or unknown".into(),
        ));
    }
    let salt = &sealed[MAGIC.len()..MAGIC.len() + SALT_LEN];
    let nonce = &sealed[MAGIC.len() + SALT_LEN..HEADER_LEN];
    let ciphertext = &sealed[HEADER_LEN..];
    let key = derive_key(passphrase, salt)?;
    let cipher = ChaCha20Poly1305::new_from_slice(&key)
        .map_err(|_| unavailable("cannot initialize the backup cipher".into()))?;
    cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| unavailable("the backup passphrase is wrong or the file is corrupt".into()))
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<[u8; KEY_LEN], KernelError> {
    // 19 MiB, 2 passes, 1 lane: the OWASP Argon2id baseline for interactive use.
    let params = Params::new(19_456, 2, 1, Some(KEY_LEN))
        .map_err(|error| unavailable(format!("cannot configure the backup key: {error}")))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; KEY_LEN];
    argon
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|error| unavailable(format!("cannot derive the backup key: {error}")))?;
    Ok(key)
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn random<const N: usize>() -> Result<[u8; N], KernelError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| unavailable(format!("cannot read randomness: {error}")))?;
    Ok(bytes)
}

fn temp_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "pad-backup-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ))
}

fn private_snapshot() -> Result<(PathBuf, PathBuf), KernelError> {
    let dir = temp_path("snapshot");
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(|error| {
        unavailable(format!(
            "cannot create the private snapshot directory {}: {error}",
            dir.display()
        ))
    })?;
    let file = dir.join("snapshot.db");
    Ok((dir, file))
}

#[cfg(unix)]
fn restrict(path: &Path) -> Result<(), KernelError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|error| {
        unavailable(format!(
            "cannot restrict the snapshot {}: {error}",
            path.display()
        ))
    })
}

#[cfg(not(unix))]
fn restrict(_path: &Path) -> Result<(), KernelError> {
    Ok(())
}

/// Write a file without ever exposing a partial or overwritten final path.
///
/// The bytes go to a private temporary file in the same directory, are flushed,
/// then `hard_link` publishes them: the link fails atomically if the target
/// already exists, unlike `rename`, which would replace it. Some removable
/// filesystems (exFAT) have no hard links; there the code falls back to a
/// checked `rename` and the single-owner profile is assumed.
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), KernelError> {
    static PUBLISH_COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| unavailable(format!("invalid target path {}", path.display())))?
        .to_string_lossy();
    let temp = parent.join(format!(
        ".{name}.tmp-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos(),
        PUBLISH_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        write_private(&temp, bytes)?;
        match std::fs::hard_link(&temp, path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(unavailable(
                format!("the target {} already exists", path.display()),
            )),
            Err(error)
                if error.kind() == std::io::ErrorKind::Unsupported
                    || error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                if path.exists() {
                    return Err(unavailable(format!(
                        "the target {} already exists",
                        path.display()
                    )));
                }
                std::fs::rename(&temp, path).map_err(|error| {
                    unavailable(format!("cannot publish {}: {error}", path.display()))
                })
            }
            Err(error) => Err(unavailable(format!(
                "cannot publish {}: {error}",
                path.display()
            ))),
        }
    })();
    let _ = std::fs::remove_file(&temp);
    result
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), KernelError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| unavailable(format!("cannot create {}: {error}", path.display())))?;
    file.write_all(bytes)
        .map_err(|error| unavailable(format!("cannot write {}: {error}", path.display())))?;
    file.sync_all()
        .map_err(|error| unavailable(format!("cannot flush {}: {error}", path.display())))?;
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], KernelError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or_else(|| unavailable("the backup payload length overflows".into()))?;
        if end > self.bytes.len() {
            return Err(unavailable("the backup payload is truncated".into()));
        }
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32, KernelError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| unavailable("the backup payload is truncated".into()))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, KernelError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| unavailable("the backup payload is truncated".into()))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.position
    }
}

fn unavailable(message: String) -> KernelError {
    KernelError::DependencyUnavailable(message)
}

#[cfg(test)]
mod publish {
    use super::write_new;
    use std::sync::{Arc, Barrier};

    #[test]
    fn concurrent_publishes_never_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "pad-publish-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let target = dir.join("out.bin");
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (*b"ab")
            .into_iter()
            .map(|byte| {
                let target = target.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    write_new(&target, &vec![byte; 4096]).is_ok()
                })
            })
            .collect();
        let wins: Vec<bool> = handles
            .into_iter()
            .map(|handle| handle.join().expect("publisher"))
            .collect();
        assert_eq!(
            wins.iter().filter(|won| **won).count(),
            1,
            "exactly one concurrent publish wins"
        );
        let bytes = std::fs::read(&target).expect("read target");
        assert!(
            bytes == vec![b'a'; 4096] || bytes == vec![b'b'; 4096],
            "the target is one complete payload, never a mix"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

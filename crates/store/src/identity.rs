//! The local owner identity: one principal, an Argon2id passphrase hash and
//! opaque server-side sessions.
//!
//! The profile is deliberately narrow (ADR 0005): a single owner, a one-time
//! bootstrap, no account system, no OIDC and no MFA while the interface is
//! bound to loopback. What it does establish is that a command's `principal_id`
//! is only believed when a live session proves it.

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use pad_domain::{KernelError, now_rfc3339};
use pad_kernel::SessionAuthority;
use rusqlite::{ErrorCode, OptionalExtension, params};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::sqlite::SqliteStore;

/// A passphrase shorter than this is refused at bootstrap: the only defence
/// against offline guessing is the hash, and that starts with enough entropy.
/// NIST SP 800-63B-4 sets 15 characters as the floor for a single-factor
/// memorized secret. The local profile has no second factor, so it uses that
/// floor rather than the older 8-character minimum.
pub const MIN_PASSPHRASE_CHARS: usize = 15;

/// Upper bound on the passphrase, so a hostile stdin cannot make the setup path
/// hash an unbounded input.
pub const MAX_PASSPHRASE_CHARS: usize = 1024;

/// A session lives this long. Long enough for a working day of CLI calls,
/// short enough that a leaked token stops working without a revocation step.
pub const SESSION_LIFETIME_HOURS: i64 = 12;

/// 256 bits of randomness in the bearer token.
const TOKEN_BYTES: usize = 32;

/// A freshly opened session. The token is returned once and stored only as a
/// digest; the adapter can never reproduce it.
#[derive(Debug, Clone)]
pub struct Session {
    pub token: String,
    pub principal_id: String,
    pub expires_at: String,
}

/// Hash a passphrase into a PHC string (`$argon2id$...`), salted per call.
fn hash_passphrase(passphrase: &str) -> Result<String, KernelError> {
    let salt = SaltString::encode_b64(&random_bytes::<16>()?)
        .map_err(|error| KernelError::Internal(format!("cannot salt the passphrase: {error}")))?;
    Argon2::default()
        .hash_password(passphrase.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| KernelError::Internal(format!("cannot hash the passphrase: {error}")))
}

/// Random bytes from the operating system, with no libc or RNG dependency.
fn random_bytes<const N: usize>() -> Result<[u8; N], KernelError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| KernelError::Internal(format!("cannot read randomness: {error}")))?;
    Ok(bytes)
}

/// Verify against the stored PHC string. Argon2 compares in constant time.
fn verify_passphrase(passphrase: &str, stored: &str) -> Result<bool, KernelError> {
    let parsed = PasswordHash::new(stored).map_err(|error| {
        KernelError::Internal(format!("stored passphrase hash is unreadable: {error}"))
    })?;
    Ok(Argon2::default()
        .verify_password(passphrase.as_bytes(), &parsed)
        .is_ok())
}

/// A 256-bit opaque bearer token, hex encoded. Hex keeps the value trivially
/// copyable and needs no extra encoding dependency.
fn generate_token() -> Result<String, KernelError> {
    let bytes = random_bytes::<TOKEN_BYTES>()?;
    let mut token = String::with_capacity(5 + TOKEN_BYTES * 2);
    token.push_str("sess_");
    for byte in bytes {
        token.push_str(&format!("{byte:02x}"));
    }
    Ok(token)
}

/// The token is high-entropy, so a plain SHA-256 is enough: the digest exists
/// to keep the bearer value out of the database, not to slow down guessing.
fn token_digest(token: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(token.as_bytes()))
}

fn refused(reason: impl Into<String>) -> KernelError {
    KernelError::Unauthenticated(reason.into())
}

impl SqliteStore {
    /// Create the single owner from a passphrase. Refuses when one exists.
    ///
    /// Returns the stable principal identifier; the passphrase itself is never
    /// stored, logged or returned.
    pub fn bootstrap_owner(&self, passphrase: &str) -> Result<String, KernelError> {
        let length = passphrase.chars().count();
        if length < MIN_PASSPHRASE_CHARS {
            return Err(KernelError::Forbidden(format!(
                "the owner passphrase must be at least {MIN_PASSPHRASE_CHARS} characters"
            )));
        }
        if length > MAX_PASSPHRASE_CHARS {
            return Err(KernelError::Forbidden(format!(
                "the owner passphrase must be at most {MAX_PASSPHRASE_CHARS} characters"
            )));
        }
        let hash = hash_passphrase(passphrase)?;
        let principal_id = pad_domain::new_id("owner");

        let conn = self.lock()?;
        match conn.execute(
            "INSERT INTO principal (principal_id, passphrase_hash, created_at, singleton)
             VALUES (?1, ?2, ?3, 1)",
            params![principal_id, hash, now_rfc3339()],
        ) {
            Ok(_) => Ok(principal_id),
            // The `singleton` check makes a second owner a constraint failure.
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == ErrorCode::ConstraintViolation =>
            {
                Err(KernelError::Forbidden(
                    "an owner is already bootstrapped; refusing to replace it".into(),
                ))
            }
            Err(error) => Err(KernelError::StorageUnavailable(error.to_string())),
        }
    }

    /// Verify the passphrase and mint one opaque session token.
    pub fn open_session(&self, passphrase: &str) -> Result<Session, KernelError> {
        // Read the hash, release the lock, then do the expensive verification
        // outside it: Argon2id takes hundreds of milliseconds and must not
        // block every other database operation.
        let stored: Option<(String, String)> = {
            let conn = self.lock()?;
            conn.query_row(
                "SELECT principal_id, passphrase_hash FROM principal LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| KernelError::StorageUnavailable(error.to_string()))?
        };
        let Some((principal_id, hash)) = stored else {
            return Err(refused(
                "no owner is bootstrapped; run `owner.bootstrap` first",
            ));
        };
        if !verify_passphrase(passphrase, &hash)? {
            return Err(refused("the passphrase does not match"));
        }

        let token = generate_token()?;
        let expires_at = (OffsetDateTime::now_utc()
            + time::Duration::hours(SESSION_LIFETIME_HOURS))
        .format(&Rfc3339)
        .map_err(|error| KernelError::Internal(format!("cannot format expiry: {error}")))?;
        self.lock()?
            .execute(
                "INSERT INTO session (token_hash, principal_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    token_digest(&token),
                    principal_id,
                    now_rfc3339(),
                    expires_at
                ],
            )
            .map_err(|error| KernelError::StorageUnavailable(error.to_string()))?;

        Ok(Session {
            token,
            principal_id,
            expires_at,
        })
    }

    /// Revoke a session. Idempotent: an unknown or already-closed token is not
    /// an error, because revocation should never fail because it ran twice.
    pub fn close_session(&self, token: &str) -> Result<(), KernelError> {
        self.lock()?
            .execute(
                "UPDATE session SET revoked_at = ?2
                 WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![token_digest(token), now_rfc3339()],
            )
            .map_err(|error| KernelError::StorageUnavailable(error.to_string()))?;
        Ok(())
    }
}

impl SessionAuthority for SqliteStore {
    /// Resolve a bearer token to the one principal it proves.
    ///
    /// Each refusal names its cause so a legitimate caller can tell an expired
    /// session from a revoked one; a 256-bit token cannot be enumerated, so
    /// that distinction reveals nothing an attacker could not already guess.
    /// The lookup is by digest, so the database never holds a usable bearer
    /// value.
    fn authenticate(&self, token: &str) -> Result<String, KernelError> {
        if token.is_empty() {
            return Err(refused("no session token presented"));
        }
        let row: Option<(String, String, Option<String>)> = {
            let conn = self.lock()?;
            conn.query_row(
                "SELECT principal_id, expires_at, revoked_at FROM session WHERE token_hash = ?1",
                params![token_digest(token)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| KernelError::StorageUnavailable(error.to_string()))?
        };
        let Some((principal_id, expires_at, revoked_at)) = row else {
            return Err(refused("unknown session"));
        };
        if revoked_at.is_some() {
            return Err(refused("session revoked"));
        }
        let expires = OffsetDateTime::parse(&expires_at, &Rfc3339).map_err(|error| {
            KernelError::Internal(format!("stored expiry is unreadable: {error}"))
        })?;
        if expires <= OffsetDateTime::now_utc() {
            return Err(refused("session expired"));
        }
        Ok(principal_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "correct horse battery staple";

    #[test]
    fn a_token_is_stored_only_as_its_digest_and_expires() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.bootstrap_owner(PASS).expect("bootstrap");
        let session = store.open_session(PASS).expect("session");

        // Force the expiry into the past instead of waiting twelve hours.
        store
            .lock()
            .expect("lock")
            .execute(
                "UPDATE session SET expires_at = ?1 WHERE token_hash = ?2",
                params!["2000-01-01T00:00:00Z", token_digest(&session.token)],
            )
            .expect("age the session");

        match store.authenticate(&session.token) {
            Err(KernelError::Unauthenticated(reason)) => {
                assert!(reason.contains("expired"), "{reason}")
            }
            other => panic!("an expired session must be refused, got {other:?}"),
        }
    }

    #[test]
    fn a_passphrase_over_the_bound_is_refused() {
        let store = SqliteStore::open_in_memory().expect("store");
        let long = "a".repeat(MAX_PASSPHRASE_CHARS + 1);
        assert!(matches!(
            store.bootstrap_owner(&long),
            Err(KernelError::Forbidden(_))
        ));
    }
}

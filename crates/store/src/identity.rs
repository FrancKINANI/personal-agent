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
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};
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

/// The outcome of a passphrase rotation.
#[derive(Debug, Clone)]
pub struct Rotation {
    pub principal_id: String,
    /// Sessions other than the acting one that this rotation revoked.
    pub revoked_sessions: usize,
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
/// Enforce the one passphrase policy shared by bootstrap and rotation, so the
/// floor cannot drift between the two paths.
fn check_passphrase(passphrase: &str) -> Result<(), KernelError> {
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
    Ok(())
}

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

/// The CSRF token a browser form must echo for this session.
///
/// It is derived from the opaque session token instead of stored: the session
/// token is 256-bit random, lives only in an `HttpOnly` cookie, and never
/// appears in HTML, so anyone able to compute this value already holds the
/// session. Deriving it keeps the database free of a second per-session secret
/// and makes revocation cover it automatically. The prefix separates it from
/// any other digest in the system.
pub fn session_csrf_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"pad-csrf-v1\n");
    hasher.update(token.as_bytes());
    format!("csrf_{:x}", hasher.finalize())
}

fn refused(reason: impl Into<String>) -> KernelError {
    KernelError::Unauthenticated(reason.into())
}

fn storage(error: rusqlite::Error) -> KernelError {
    KernelError::StorageUnavailable(error.to_string())
}

impl SqliteStore {
    /// Create the single owner from a passphrase. Refuses when one exists.
    ///
    /// Returns the stable principal identifier; the passphrase itself is never
    /// stored, logged or returned.
    pub fn bootstrap_owner(&self, passphrase: &str) -> Result<String, KernelError> {
        check_passphrase(passphrase)?;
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

    /// Whether the single owner has been bootstrapped.
    ///
    /// The web adapter uses this only to route between the setup and login
    /// pages; it is not an authorization decision.
    pub fn has_owner(&self) -> Result<bool, KernelError> {
        self.lock()?
            .query_row("SELECT EXISTS(SELECT 1 FROM principal)", [], |row| {
                row.get::<_, bool>(0)
            })
            .map_err(storage)
    }

    /// Replace the owner passphrase after re-proving the old one.
    ///
    /// The acting session must be live. The new hash and the revocation of every
    /// other session commit together, so a failed attempt changes nothing. The
    /// verification and the re-hash deliberately run inside the immediate
    /// transaction: that keeps the check-and-swap atomic if another rotation
    /// starts at the same time. Rotation is rare, so the write pause is
    /// acceptable; `session.open` still verifies outside the lock.
    pub fn rotate_passphrase(
        &self,
        token: &str,
        old_passphrase: &str,
        new_passphrase: &str,
    ) -> Result<Rotation, KernelError> {
        check_passphrase(new_passphrase)?;

        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let principal_id = authenticate_on(&tx, token)?;
        let stored: String = tx
            .query_row(
                "SELECT passphrase_hash FROM principal WHERE principal_id = ?1",
                params![principal_id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !verify_passphrase(old_passphrase, &stored)? {
            return Err(refused("the old passphrase does not match"));
        }
        let hash = hash_passphrase(new_passphrase)?;
        tx.execute(
            "UPDATE principal SET passphrase_hash = ?2 WHERE principal_id = ?1",
            params![principal_id, hash],
        )
        .map_err(storage)?;
        let revoked = tx
            .execute(
                "UPDATE session SET revoked_at = ?3
                 WHERE principal_id = ?1 AND token_hash <> ?2 AND revoked_at IS NULL",
                params![principal_id, token_digest(token), now_rfc3339()],
            )
            .map_err(storage)?;
        tx.commit().map_err(storage)?;
        Ok(Rotation {
            principal_id,
            revoked_sessions: revoked,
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

/// Resolve a bearer token against one connection.
///
/// Extracted so a transaction can prove the acting session without taking the
/// store lock a second time.
fn authenticate_on(conn: &Connection, token: &str) -> Result<String, KernelError> {
    if token.is_empty() {
        return Err(refused("no session token presented"));
    }
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT principal_id, expires_at, revoked_at FROM session WHERE token_hash = ?1",
            params![token_digest(token)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(storage)?;
    let Some((principal_id, expires_at, revoked_at)) = row else {
        return Err(refused("unknown session"));
    };
    if revoked_at.is_some() {
        return Err(refused("session revoked"));
    }
    let expires = OffsetDateTime::parse(&expires_at, &Rfc3339)
        .map_err(|error| KernelError::Internal(format!("stored expiry is unreadable: {error}")))?;
    if expires <= OffsetDateTime::now_utc() {
        return Err(refused("session expired"));
    }
    Ok(principal_id)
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
        let conn = self.lock()?;
        authenticate_on(&conn, token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "correct horse battery staple";
    const NEW_PASS: &str = "a different correct horse battery staple";

    fn stored_hash(store: &SqliteStore) -> String {
        store
            .lock()
            .expect("lock")
            .query_row("SELECT passphrase_hash FROM principal", [], |row| {
                row.get(0)
            })
            .expect("stored hash")
    }

    #[test]
    fn rotation_rehashes_and_revokes_every_other_session() {
        let store = SqliteStore::open_in_memory().expect("store");
        let principal_id = store.bootstrap_owner(PASS).expect("bootstrap");
        let acting = store.open_session(PASS).expect("acting session");
        let other = store.open_session(PASS).expect("other session");

        let rotation = store
            .rotate_passphrase(&acting.token, PASS, NEW_PASS)
            .expect("rotate");

        assert_eq!(rotation.principal_id, principal_id);
        assert_eq!(rotation.revoked_sessions, 1);
        assert_eq!(
            store.authenticate(&acting.token).expect("acting session"),
            principal_id,
            "the session that performed the change stays usable"
        );
        match store.authenticate(&other.token) {
            Err(KernelError::Unauthenticated(reason)) => {
                assert!(reason.contains("revoked"), "{reason}")
            }
            other => panic!("another session must be revoked, got {other:?}"),
        }
        assert!(
            store.open_session(PASS).is_err(),
            "the old passphrase must stop working"
        );
        let fresh = store.open_session(NEW_PASS).expect("new session");
        assert_eq!(fresh.principal_id, principal_id);
    }

    #[test]
    fn a_wrong_old_passphrase_changes_nothing() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.bootstrap_owner(PASS).expect("bootstrap");
        let acting = store.open_session(PASS).expect("session");
        let before = stored_hash(&store);

        match store.rotate_passphrase(&acting.token, "not the old passphrase", NEW_PASS) {
            Err(KernelError::Unauthenticated(reason)) => {
                assert!(reason.contains("old passphrase"), "{reason}")
            }
            other => panic!("expected an old-passphrase refusal, got {other:?}"),
        }

        assert_eq!(stored_hash(&store), before, "the hash is untouched");
        assert!(
            store.authenticate(&acting.token).is_ok(),
            "the acting session survives a failed attempt"
        );
        assert!(
            store.open_session(PASS).is_ok(),
            "the old passphrase still works"
        );
    }

    #[test]
    fn a_weak_new_passphrase_changes_nothing() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.bootstrap_owner(PASS).expect("bootstrap");
        let acting = store.open_session(PASS).expect("session");
        let before = stored_hash(&store);

        match store.rotate_passphrase(&acting.token, PASS, "too short") {
            Err(KernelError::Forbidden(reason)) => {
                assert!(reason.contains("15 characters"), "{reason}")
            }
            other => panic!("expected a weak-passphrase refusal, got {other:?}"),
        }

        assert_eq!(stored_hash(&store), before);
        assert!(store.open_session(PASS).is_ok());
    }

    #[test]
    fn rotation_requires_a_live_acting_session() {
        let store = SqliteStore::open_in_memory().expect("store");
        store.bootstrap_owner(PASS).expect("bootstrap");

        match store.rotate_passphrase("sess_unknown", PASS, NEW_PASS) {
            Err(KernelError::Unauthenticated(reason)) => {
                assert!(reason.contains("unknown session"), "{reason}")
            }
            other => panic!("expected an unknown-session refusal, got {other:?}"),
        }

        let revoked = store.open_session(PASS).expect("session");
        store.close_session(&revoked.token).expect("close");
        match store.rotate_passphrase(&revoked.token, PASS, NEW_PASS) {
            Err(KernelError::Unauthenticated(reason)) => {
                assert!(reason.contains("revoked"), "{reason}")
            }
            other => panic!("expected a revoked-session refusal, got {other:?}"),
        }
    }

    #[test]
    fn the_csrf_token_is_derived_per_session_and_never_the_bearer_value() {
        let one = session_csrf_token("sess_one");
        let two = session_csrf_token("sess_two");
        assert_ne!(one, two, "two sessions must not share a CSRF token");
        assert_eq!(one, session_csrf_token("sess_one"), "derivation is stable");
        assert!(one.starts_with("csrf_"), "{one}");
        assert!(!one.contains("sess_one"), "the bearer value must not leak");
        assert_eq!(one.len(), 5 + 64);
    }

    #[test]
    fn has_owner_tracks_the_single_bootstrap() {
        let store = SqliteStore::open_in_memory().expect("store");
        assert!(!store.has_owner().expect("read"));
        store.bootstrap_owner(PASS).expect("bootstrap");
        assert!(store.has_owner().expect("read"));
    }

    #[test]
    fn the_documented_offline_recovery_rebootstraps_the_owner() {
        // The policy is "a database copy plus a new bootstrap", executed offline
        // by the owner. This pins the exact steps so the documented procedure
        // cannot drift from the schema: remove the sessions, remove the single
        // principal row, then bootstrap. Historical commands keep their old
        // `principal_id` strings, which is why recovery changes the owner id.
        let store = SqliteStore::open_in_memory().expect("store");
        store.bootstrap_owner(PASS).expect("bootstrap");
        store.open_session(PASS).expect("session");

        {
            let conn = store.lock().expect("lock");
            conn.execute("DELETE FROM session", [])
                .expect("clear sessions");
            conn.execute("DELETE FROM principal", [])
                .expect("clear the principal");
        }

        let recovered = store.bootstrap_owner(NEW_PASS).expect("re-bootstrap");
        let session = store.open_session(NEW_PASS).expect("new session");
        assert_eq!(session.principal_id, recovered);
        assert!(
            store.open_session(PASS).is_err(),
            "the lost passphrase stays unusable after recovery"
        );
    }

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

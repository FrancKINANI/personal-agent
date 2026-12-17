//! Trusted persistence adapters for the kernel.
//!
//! The crate implements the kernel's [`pad_kernel::Store`] trait. It owns
//! atomicity and idempotency, never policy. It is an infrastructure adapter,
//! not a capability plugin; the application composes it into the trusted
//! process, and agents/plugins do not access it directly.

pub mod backup;
pub mod identity;
mod ledger;
pub mod postgres;
pub mod sqlite;

pub use identity::{SESSION_LIFETIME_HOURS, Session, session_csrf_token};
pub use ledger::DeletionLedger;
pub use postgres::PostgresStore;
pub use sqlite::{SqliteStore, default_ledger_path};

//! Durable local-secret authorization identities and rule leases.

pub mod cards;
pub mod program_inputs;
pub mod rules;

use rusqlite::Connection;

// Only authorization metadata is durable. Per-card decryption keys and answers
// belong to the live approval broker, never to these tables.
const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS local_secret_pending_cards (
  elicitation_id TEXT NOT NULL PRIMARY KEY,
  scope_stamp TEXT NOT NULL,
  expires_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS local_secret_pending_program_inputs (
  start_id TEXT NOT NULL PRIMARY KEY,
  scope_stamp TEXT NOT NULL,
  expires_at_ms INTEGER NOT NULL,
  owner_pid INTEGER,
  owner_birth TEXT
);
CREATE TABLE IF NOT EXISTS local_secret_source_a_rules (
  scope_owner TEXT NOT NULL,
  scope_kind TEXT NOT NULL,
  scope_ref TEXT NOT NULL,
  scope_epoch TEXT NOT NULL,
  scope_stamp TEXT NOT NULL,
  program TEXT NOT NULL CHECK (program IN ('ssh', 'git')),
  use_name TEXT NOT NULL CHECK (use_name IN ('ssh_sign', 'fetch', 'push')),
  target TEXT NOT NULL,
  expires_at_ms INTEGER,
  PRIMARY KEY (scope_owner, scope_kind, scope_ref, scope_epoch, program, use_name, target),
  CHECK ((program = 'ssh' AND use_name = 'ssh_sign') OR
         (program = 'git' AND use_name IN ('fetch', 'push')))
);
"#;

/// Writable opens create these tables without a schema version bump, so the
/// database stays at schema 29 and older readers open it and ignore them.
/// Read paths must tolerate their absence: a read-only open of a database no
/// writable open has touched since then does not have them.
pub(crate) fn install(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(DDL)
}

//! All saved grant stores share one id namespace on the Permissions page.
use super::{door_grants, program_grants, remote_grant_rows};
use rusqlite::{Connection, Transaction, TransactionBehavior};

pub(super) fn writable(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(!conn.is_readonly("main")?
        && !conn.pragma_query_value(None, "query_only", |row| row.get::<_, bool>(0))?)
}

/// Keep the collision check and the write in the same SQLite transaction.
/// Some local grants are already being saved as part of a larger transaction.
pub(super) fn write<T>(
    conn: &Connection,
    save: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    if !conn.is_autocommit() {
        return save(conn);
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let result = save(&tx)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn local(conn: &Connection) -> rusqlite::Result<String> {
    fresh(conn, || draw::<12>("aftg_"))
}

pub(super) fn remote(conn: &Connection) -> rusqlite::Result<String> {
    fresh(conn, || draw::<16>("aftrg_"))
}

fn draw<const N: usize>(prefix: &str) -> String {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("operating system random source for grant ids");
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{prefix}{hex}")
}

fn fresh(conn: &Connection, draw: impl Fn() -> String) -> rusqlite::Result<String> {
    debug_assert!(!conn.is_autocommit());
    loop {
        #[cfg(test)]
        let id = NEXT_ID.with(|next| next.take()).unwrap_or_else(&draw);
        #[cfg(not(test))]
        let id = draw();
        let local: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM access_grants WHERE grant_id=?1)",
            [&id],
            |row| row.get(0),
        )?;
        if !local
            && !program_grants::exists(conn, &id)?
            && !door_grants::exists(conn, &id)?
            && !remote_grant_rows::exists(conn, &id)?
        {
            return Ok(id);
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static NEXT_ID: std::cell::Cell<Option<String>> = const { std::cell::Cell::new(None) };
}

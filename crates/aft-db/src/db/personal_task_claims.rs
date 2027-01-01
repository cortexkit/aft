//! Durable ownership of commands left by a retired AFT plugin.

use rusqlite::{params, Connection};

pub(super) fn install(conn: &Connection) -> rusqlite::Result<()> {
    // Old AFT versions can still open this database and write bash_tasks. Keep
    // ownership outside the metadata column those versions replace wholesale.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS personal_bash_task_claims (
            harness TEXT NOT NULL,
            session_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            principal TEXT NOT NULL,
            PRIMARY KEY (harness, session_id, task_id, started_at),
            FOREIGN KEY (harness, session_id, task_id)
                REFERENCES bash_tasks (harness, session_id, task_id) ON DELETE CASCADE
        ) WITHOUT ROWID;",
    )?;
    const LEFT_OVER: &str = "NOT EXISTS (
            SELECT 1 FROM bash_tasks AS task
             WHERE task.harness = claim.harness AND task.session_id = claim.session_id
               AND task.task_id = claim.task_id AND task.started_at = claim.started_at
        )";
    // A DELETE takes the write lock even when it deletes nothing, and every
    // opening would then wait for whoever is writing.
    let any: bool = conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM personal_bash_task_claims AS claim WHERE {LEFT_OVER})"
        ),
        [],
        |row| row.get(0),
    )?;
    if any {
        conn.execute(
            &format!("DELETE FROM personal_bash_task_claims AS claim WHERE {LEFT_OVER}"),
            [],
        )?;
    }
    Ok(())
}

pub fn claim(
    conn: &Connection,
    harness: &str,
    session: &str,
    principal: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT OR IGNORE INTO personal_bash_task_claims
            (harness, session_id, task_id, started_at, principal)
         SELECT harness, session_id, task_id, started_at, ?3 FROM bash_tasks
          WHERE harness = ?1 AND session_id = ?2
            AND CASE WHEN json_valid(metadata) THEN
                 json_extract(metadata, '$.scope') IS NULL
                 AND json_extract(metadata, '$.lifecycle_scope') IS NULL
                 AND (status NOT IN ('completed','failed','killed','timed_out','fate_unknown')
                      OR (completion_delivered = 0
                          AND COALESCE(json_extract(metadata, '$.completion_delivered'), 0) = 0))
                 AND (json_extract(metadata, '$.launching_identity') IS NULL
                      OR (json_extract(metadata, '$.launching_identity.principal') = 'direct'
                          AND json_extract(metadata, '$.launching_identity.harness') = ?1
                          AND json_extract(metadata, '$.launching_identity.session') = ?2))
                ELSE 0 END",
        params![harness, session, principal],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seed(
        conn: &Connection,
        harness: &str,
        session: &str,
        id: &str,
        status: &str,
        delivered: bool,
        metadata: serde_json::Value,
    ) {
        conn.execute(
            "INSERT INTO bash_tasks (harness, session_id, task_id, project_key, command, cwd,
                                    status, started_at, completion_delivered, metadata)
             VALUES (?1, ?2, ?3, 'project', 'echo done', 'project', ?4, 17, ?5, ?6)",
            params![
                harness,
                session,
                id,
                status,
                delivered,
                metadata.to_string()
            ],
        )
        .unwrap();
    }

    #[test]
    fn personal_task_claims_keep_the_first_owner_and_never_follow_a_reused_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = super::super::open(&path).unwrap();
        let old = Connection::open(&path).unwrap();
        old.pragma_update(None, "foreign_keys", false).unwrap();
        let direct = json!({"launching_identity":{"principal":"direct","harness":"opencode","session":"chat"}});
        seed(
            &conn,
            "opencode",
            "chat",
            "stdin",
            "completed",
            false,
            json!({}),
        );
        seed(
            &conn,
            "opencode",
            "chat",
            "direct",
            "running",
            false,
            direct.clone(),
        );
        seed(
            &conn,
            "opencode",
            "chat",
            "acknowledged",
            "completed",
            true,
            json!({}),
        );
        seed(
            &conn,
            "opencode",
            "chat",
            "other_principal",
            "running",
            false,
            json!({"launching_identity":{"principal":"reserved:broca","harness":"opencode","session":"chat"}}),
        );
        seed(
            &conn,
            "opencode",
            "chat",
            "managed_scope",
            "running",
            false,
            json!({"scope":{"owner":"reserved:prefrontal"}}),
        );
        seed(
            &conn,
            "pi",
            "chat",
            "other_app",
            "running",
            false,
            json!({}),
        );
        seed(
            &conn,
            "opencode",
            "another",
            "other_chat",
            "running",
            false,
            json!({}),
        );
        seed(
            &conn,
            "opencode",
            "chat",
            "foreign_identity",
            "running",
            false,
            json!({"launching_identity":{"principal":"direct","harness":"opencode","session":"different"}}),
        );
        assert_eq!(claim(&conn, "opencode", "chat", "first").unwrap(), 2);
        assert_eq!(claim(&old, "opencode", "chat", "second").unwrap(), 0);
        let claimed = owners(&conn, None).unwrap();
        let mut owners_by_task: Vec<_> = claimed
            .iter()
            .map(|row| (row.task.as_str(), row.principal.as_str()))
            .collect();
        owners_by_task.sort_unstable();
        assert_eq!(owners_by_task, [("direct", "first"), ("stdin", "first")]);

        // A 0.x task writer knows only the original metadata and may overwrite it.
        old.execute(
            "UPDATE bash_tasks SET metadata=?1, status='completed' WHERE task_id='direct'",
            [direct.to_string()],
        )
        .unwrap();
        assert_eq!(owners(&conn, None).unwrap().len(), 2);
        old.execute("DELETE FROM bash_tasks WHERE task_id='direct'", [])
            .unwrap();
        seed(&old, "opencode", "chat", "direct", "running", false, direct);
        old.execute(
            "UPDATE bash_tasks SET started_at=18 WHERE task_id='direct'",
            [],
        )
        .unwrap();
        assert_eq!(owners(&conn, None).unwrap().len(), 1);
        drop(conn);
        let reopened = super::super::open(&path).unwrap();
        assert_eq!(
            reopened
                .query_row(
                    "SELECT count(*) FROM personal_bash_task_claims",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the verified 0.86.0 executable in AFT_PREVIOUS_RELEASE"]
    fn published_aft_opens_a_database_with_personal_task_claims() {
        use std::{
            io::{BufRead, BufReader, Write},
            process::{Command, Stdio},
        };

        let binary = std::env::var_os("AFT_PREVIOUS_RELEASE").expect("set AFT_PREVIOUS_RELEASE");
        let work = tempfile::tempdir().unwrap();
        let project = work.path().join("project");
        let store = work.path().join("store");
        let path = store.join("aft.db");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir_all(project.join(".cortexkit")).unwrap();
        std::fs::write(project.join(".cortexkit/aft.jsonc"), "{}").unwrap();
        let user = work.path().join("aft.jsonc");
        std::fs::write(&user, r#"{"indexes":{"semantic":false,"callgraph":false,"trigram":false},"lsp":{"auto_install":false},"sandbox":{"profile":{"head":"off"}}}"#).unwrap();
        let conn = super::super::open(&path).unwrap();
        seed(
            &conn,
            "opencode",
            "moved-chat",
            "bash-0000000000000001",
            "completed",
            false,
            json!({}),
        );
        conn.execute(
            "UPDATE bash_tasks SET started_at = unixepoch() * 1000, completed_at = unixepoch() * 1000
             WHERE task_id = 'bash-0000000000000001'",
            [],
        ).unwrap();
        assert_eq!(
            claim(&conn, "opencode", "moved-chat", "reserved:thalamus-harness").unwrap(),
            1
        );
        drop(conn);

        let mut old = Command::new(binary)
            .current_dir(&project)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", work.path())
            .env("XDG_CONFIG_HOME", work.path().join("config"))
            .env("XDG_DATA_HOME", work.path().join("data"))
            .env("XDG_CACHE_HOME", work.path().join("cache"))
            .env("XDG_STATE_HOME", work.path().join("state"))
            .env("AFT_STORAGE_DIR", &store)
            .env("GIT_CEILING_DIRECTORIES", work.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut stdin = old.stdin.take().unwrap();
        let mut stdout = BufReader::new(old.stdout.take().unwrap());
        let mut replies = Vec::new();
        for request in [
            json!({"id":"bind", "command":"configure", "session_id":"old-chat",
                "harness":"opencode", "project_root":project, "cortexkit_user_config_path":user}),
            json!({"id":"status", "command":"status", "session_id":"old-chat"}),
            json!({"id":"bash", "command":"bash", "session_id":"old-chat", "params":{
                "command":"printf old-release", "background":true, "timeout":5000,
                "permissions_granted":["printf old-release"]}}),
        ] {
            writeln!(stdin, "{request}").unwrap();
            let mut line = String::new();
            loop {
                assert_ne!(
                    stdout.read_line(&mut line).unwrap(),
                    0,
                    "old process exited before replying to {request}"
                );
                let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
                if reply["id"] == request["id"] {
                    assert_eq!(reply["success"], true, "{reply}");
                    assert!(!reply.to_string().contains("downgrade"), "{reply}");
                    replies.push(reply);
                    break;
                }
                line.clear();
            }
        }
        drop(stdin);
        for line in stdout.lines() {
            assert!(serde_json::from_str::<serde_json::Value>(&line.unwrap()).is_ok());
        }
        assert!(old.wait().unwrap().success());
        assert_eq!(
            replies
                .iter()
                .find(|reply| reply["id"] == "status")
                .unwrap()["storage_dir"],
            json!(store)
        );

        let conn = super::super::open(&path).unwrap();
        let task = replies.iter().find(|reply| reply["id"] == "bash").unwrap()["task_id"]
            .as_str()
            .unwrap();
        assert!(
            super::super::bash_tasks::get_bash_task(&conn, "opencode", "old-chat", task)
                .unwrap()
                .is_some()
        );
        let claims = owners(&conn, None).unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].task, "bash-0000000000000001");
        assert_eq!(claims[0].principal, "reserved:thalamus-harness");
    }
}

pub struct Claim {
    pub harness: String,
    pub session: String,
    pub task: String,
    pub started_at: i64,
    pub principal: String,
}

pub fn owners(conn: &Connection, session: Option<(&str, &str)>) -> rusqlite::Result<Vec<Claim>> {
    let columns = "SELECT claim.harness, claim.session_id, claim.task_id, claim.started_at,
                          claim.principal FROM personal_bash_task_claims AS claim
                     JOIN bash_tasks AS task USING (harness, session_id, task_id, started_at)";
    let read = |row: &rusqlite::Row<'_>| {
        Ok(Claim {
            harness: row.get(0)?,
            session: row.get(1)?,
            task: row.get(2)?,
            started_at: row.get(3)?,
            principal: row.get(4)?,
        })
    };
    if let Some((harness, session)) = session {
        conn.prepare(&format!(
            "{columns} WHERE claim.harness = ?1 AND claim.session_id = ?2"
        ))?
        .query_map(params![harness, session], read)?
        .collect()
    } else {
        conn.prepare(columns)?.query_map([], read)?.collect()
    }
}

//! Which edit tool a session gets when one AFT process serves several open
//! projects.

use std::fs;

use serde_json::{json, Value};

use super::helpers::AftProcess;

/// Under the home folder, because AFT keeps no undo history for the system's
/// temporary folder.
fn project() -> tempfile::TempDir {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .expect("home directory");
    let scratch = std::path::PathBuf::from(home).join(".cache/aft-edit-registration");
    fs::create_dir_all(&scratch).unwrap();
    let project = tempfile::tempdir_in(scratch).unwrap();
    fs::write(project.path().join("Makefile"), "").unwrap();
    project
}

fn send_json(aft: &mut AftProcess, request: Value) -> Value {
    aft.send(&request.to_string())
}

/// One process per edit mode in the project's config: the open project's
/// registration decides, also when the config has changed since it was made and
/// the process was restarted with the new one.
#[test]
fn a_session_follows_the_edit_registration_its_requests_carry() {
    for configured in ["hashline", "default"] {
        let project = project();
        let root = std::fs::canonicalize(project.path()).expect("canonical project");
        let file = root.join("notes.txt");
        fs::write(&file, "alpha\nbeta\n").expect("write fixture");
        let mut aft = AftProcess::spawn();
        let hashline = json!({ "lease": "project-hashline", "format": "hashline" });
        let standard = json!({ "lease": "project-standard", "format": "standard" });

        let configure = send_json(
            &mut aft,
            json!({
                "id": "registration-configure",
                "command": "configure",
                "session_id": "starter",
                "project_root": root,
                "harness": "opencode",
                "edit_registration_per_request": true,
                "config": [{
                    "tier": "project",
                    "source": root.join(".cortexkit/aft.jsonc"),
                    "doc": json!({
                        "edit_mode": configured,
                        "indexes": { "trigram": false, "semantic": false }
                    }).to_string()
                }]
            }),
        );
        assert_eq!(configure["success"], true, "{configure:#}");
        assert!(
            !configure.to_string().contains("hashline_downgraded"),
            "configure cannot know a registration that arrives later: {configure:#}"
        );

        let tool_call = |aft: &mut AftProcess,
                         id: &str,
                         session: &str,
                         registration: Option<&Value>,
                         name: &str,
                         arguments: Value| {
            let mut request = json!({
                "id": id,
                "command": "tool_call",
                "session_id": session,
                "name": name,
                "arguments": arguments,
            });
            if let Some(registration) = registration {
                request["edit_registration"] = registration.clone();
            }
            send_json(aft, request)
        };

        let read = tool_call(
            &mut aft,
            "tagged-read",
            "hashline-session",
            Some(&hashline),
            "read",
            json!({ "path": file }),
        );
        let tag = read["hashline_tag"].as_str().expect("tagged read");
        let preflight = tool_call(
            &mut aft,
            "preflight",
            "hashline-session",
            Some(&hashline),
            "hashline_preflight",
            json!({ "patch": format!("[notes.txt#{tag}]\nPUT 1:\n+omega") }),
        );
        assert_eq!(preflight["success"], true, "{preflight:#}");

        let edit = tool_call(
            &mut aft,
            "standard-edit",
            "standard-session",
            Some(&standard),
            "edit",
            json!({ "path": file, "edits": [{ "oldString": "beta", "newString": "gamma" }] }),
        );
        assert_eq!(edit["success"], true, "{edit:#}");
        assert_eq!(fs::read(&file).unwrap(), b"alpha\ngamma\n");
        assert_eq!(
            edit.to_string().contains("hashline_downgraded"),
            configured == "hashline",
            "{edit:#}"
        );

        // The same live session through both registrations, as a tool call and
        // as a raw shell command.
        let conflicting_read = tool_call(
            &mut aft,
            "conflicting-read",
            "hashline-session",
            Some(&standard),
            "read",
            json!({ "path": file }),
        );
        let conflicting_shell = send_json(
            &mut aft,
            json!({
                "id": "conflicting-shell",
                "command": "bash",
                "session_id": "hashline-session",
                "edit_registration": standard,
                "params": { "command": "cat notes.txt" }
            }),
        );
        for refused in [&conflicting_read, &conflicting_shell] {
            assert_eq!(refused["success"], false, "{refused:#}");
            assert_eq!(refused["code"], "edit_registration_conflict");
            let message = refused["message"].as_str().unwrap_or_default();
            assert!(message.contains("hashline") && message.contains("standard"));
        }

        // Closing the first project frees the session for the other one.
        let released = send_json(
            &mut aft,
            json!({
                "id": "release",
                "command": "release_edit_registration",
                "lease": "project-hashline"
            }),
        );
        assert_eq!(released["released_sessions"], 1, "{released:#}");
        let standard_read = tool_call(
            &mut aft,
            "standard-read",
            "hashline-session",
            Some(&standard),
            "read",
            json!({ "path": file }),
        );
        assert_eq!(standard_read["success"], true, "{standard_read:#}");
        assert!(standard_read.get("hashline_tag").is_none());

        assert!(aft.shutdown().success());
    }
}

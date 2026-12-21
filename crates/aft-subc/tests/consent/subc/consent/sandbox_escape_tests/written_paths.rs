//! A head's Run once request refuses a protected path written anywhere in
//! the command (inside a code string, after `file:`, in a list, in an `env`
//! value) and a setting that points a program at a credential file. Anything
//! else it cannot read goes to the card as written. An approved card checks
//! the same paths again just before the command starts.

use super::*;

const REASON: &str = "Check the sandbox escape policy.";

fn routes_reply(f: &Fixture, arguments: &Value) -> Vec<(String, Response)> {
    let mut replies = Vec::new();
    for no_responder in [false, true] {
        for bash_permissions in [false, true] {
            f.ctx
                .update_config(|cfg| cfg.bash_permissions = bash_permissions);
            let mut arguments = arguments.clone();
            arguments["escape_sandbox"] = json!(REASON);
            arguments["permissions_granted"] = json!([arguments["command"].clone()]);
            let route = format!("no_responder={no_responder}, bash_permissions={bash_permissions}");
            replies.push((route, escape_preflight_reply(f, no_responder, arguments)));
        }
    }
    replies
}

#[track_caller]
fn expect_code(f: &Fixture, cases: &[Value], code: &str, mismatches: &mut Vec<String>) {
    for arguments in cases {
        for (route, reply) in routes_reply(f, arguments) {
            if reply.data["code"] != code || reply.data.get("sandbox_escape").is_some() {
                mismatches.push(format!(
                    "{route}, {arguments}: expected {code}, got {reply:?}"
                ));
            }
        }
    }
}

/// A protected file outside the project, so that `.` names no folder that
/// holds it.
fn outside_protected_fixture() -> (Fixture, std::path::PathBuf) {
    let f = fixture(FakeCingulate::up());
    let key = f.dir.path().join("secret/key");
    std::fs::create_dir_all(key.parent().unwrap()).unwrap();
    std::fs::write(&key, "fixture").unwrap();
    let denied = key.clone();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.sandbox.read_deny = vec![denied];
    });
    (f, key)
}

#[tokio::test]
async fn sandbox_escape_refuses_protected_paths_written_inside_words() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = f.ctx.config().project_root.clone().unwrap();
    let key = root.join("private/key");
    let key = key.display();
    let folder = root.join("private");
    let folder = folder.display();
    let command = |command: String| json!({ "command": command });
    let cases = [
        command(format!(r#"python3 -c 'print(open("{key}").read())'"#)),
        command(format!(
            r#"node -e 'console.log(require("fs").readFileSync("{key}","utf8"))'"#
        )),
        command(format!(
            r#"awk 'BEGIN{{while((getline l < "{key}")>0) print l}}'"#
        )),
        command(format!("pwsh -c 'Get-Content {key}'")),
        command(format!("curl -s file://{key}")),
        command(format!(
            r#"python3 -c 'import urllib.request as u; u.urlopen("file://localhost{folder}/%6bey")'"#
        )),
        command(format!("java -cp lib:{key} Main")),
        command(format!("rg --include=a,{key} pattern")),
        command(format!("MY_SETTINGS={key} printenv MY_SETTINGS")),
        command(format!("python3 - <<'EOF'\nopen('{key}')\nEOF")),
        command(format!("env MY_SETTINGS={key} printenv MY_SETTINGS")),
        json!({ "command": "printenv MY_SETTINGS", "env": { "MY_SETTINGS": key.to_string() } }),
        // The relative spelling, resolved in the working folder.
        command(r#"python3 -c 'open("private/key")'"#.into()),
        // A relative argument after a folder change.
        command("cd private; cat key".into()),
        command("cd private && head key".into()),
        command("(cd private; cat key)".into()),
        command("pushd private; cat key".into()),
        command(r#"cd private; python3 -c 'open("key")'"#.into()),
        // A computed program name after a folder change that may fail: the
        // relative operand is still checked in the folder the change names.
        json!({ "command": r#"true; cd private; "$PROGRAM" key"#, "env": { "PROGRAM": "head" } }),
        json!({ "command": r#"true; pushd private; "$PROGRAM" key"#, "env": { "PROGRAM": "head" } }),
    ];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "path_access_denied", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());
}

/// A function the line defines moves the shell to a folder the check cannot
/// follow, so a later relative operand has no folder to be checked in. The
/// command is refused before the Run once card rather than shown on it
/// unchecked.
#[tokio::test]
async fn sandbox_escape_refuses_relative_operands_after_an_unfollowed_folder_change() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let cases = [
        json!({ "command": r#"f() { cd "$DIR"; }; f; cat key"#, "env": { "DIR": "private" } }),
        json!({ "command": r#"f() { cd "$DIR"; }; f && head key"#, "env": { "DIR": "private" } }),
    ];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "sandbox_escape_unavailable", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn sandbox_escape_refuses_a_relative_attached_option_value_before_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let cases = [json!({
        "command": r#"f() { cd "$DIR"; }; f; rg -fkey /tmp/ordinary.txt"#,
        "env": { "DIR": "private" },
    })];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "sandbox_escape_unavailable", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn sandbox_escape_refuses_unplaced_function_operand_in_a_child_shell() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let cases =
        [json!({ "command": r#"f() { head key; }; (cd "$DIR"; f)"#, "env": { "DIR": "private" } })];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "sandbox_escape_unavailable", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn sandbox_escape_refuses_settings_that_point_at_credential_files() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let cases = [
        json!({ "command": "kubectl get pods", "env": { "KUBECONFIG": "kube.yaml" } }),
        json!({ "command": "pip config list", "env": { "PIP_CONFIG_FILE": "pip.ini" } }),
        json!({ "command": "KUBECONFIG=kube.yaml kubectl get pods" }),
        json!({ "command": "env NETRC=netrc curl -n https://example.com" }),
    ];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "blocked_env_var", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    let reply = escape_preflight_reply(
        &f,
        false,
        json!({
            "command": "kubectl get pods",
            "env": { "KUBECONFIG": "kube.yaml" },
            "escape_sandbox": REASON,
        }),
    );
    assert_eq!(
        reply.data["message"], "bash env contains blocked variable: KUBECONFIG",
        "{reply:?}"
    );
    assert!(f.fake.calls("consent.request").is_empty());
}

/// Commands the argument reader cannot follow (expansions, globs, inline
/// code, scripts, unknown programs) reach the card as written.
#[tokio::test]
async fn sandbox_escape_sends_commands_it_cannot_fully_read_to_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, _) = outside_protected_fixture();
    f.ctx.update_config(|cfg| cfg.bash_permissions = false);
    let mut mismatches = Vec::new();
    for command in [
        "git commit -m 'fix: x'",
        "git push origin HEAD:main",
        "curl -o out https://example.com/artifact",
        "cargo test mod::test",
        "docker build -t app:latest .",
        "ls *.rs",
        r#"cat "$HOME/notes.txt""#,
        "python3 -c 'print(1)'",
        "bash ./build.sh",
    ] {
        let reply = escape_preflight_reply(
            &f,
            false,
            json!({
                "command": command,
                "permissions_granted": [command],
                "escape_sandbox": REASON,
            }),
        );
        if reply.data["code"] != aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
            || reply.data["sandbox_escape"]["command"] != command
        {
            mismatches.push(format!("{command}: {reply:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn in_powershell_preflight_process(test: &str) -> bool {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    // The test only reaches preflight; it needs a discoverable pwsh, not a
    // PowerShell installation. Set PATH only in the isolated test process.
    const CHILD: &str = "AFT_TEST_POWERSHELL_CARD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let bin = tempfile::tempdir().unwrap();
        let pwsh = bin.path().join("pwsh");
        std::fs::write(&pwsh, "#!/bin/sh\nexit 91\n").unwrap();
        std::fs::set_permissions(&pwsh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .arg(test)
            .env(CHILD, "1")
            .env("PATH", path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return false;
    }
    true
}

#[tokio::test]
async fn sandbox_escape_refuses_powershell_function_operand_in_call_folder() {
    if !in_powershell_preflight_process(
        "sandbox_escape_refuses_powershell_function_operand_in_call_folder",
    ) {
        return;
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = f.ctx.config().project_root.clone().unwrap();
    std::fs::create_dir(root.join("public")).unwrap();
    let cases = [json!({
        "command": "function f { Get-Content ../private/key }; Set-Location public; f",
        "shell": "powershell",
    })];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "path_access_denied", &mut mismatches);
    let unplaced = [json!({
        "command": "function f { Get-Content README.md }; Set-Location $next; f",
        "shell": "powershell",
    })];
    expect_code(&f, &unplaced, "sandbox_escape_unavailable", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn sandbox_escape_refuses_powershell_switch_operand_with_unknown_folder() {
    if !in_powershell_preflight_process(
        "sandbox_escape_refuses_powershell_switch_operand_with_unknown_folder",
    ) {
        return;
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let cases = [json!({
        "command": "switch (1,2) { default { Get-Content key; $ExecutionContext.SessionState.Path.SetLocation($env:DIR) } }",
        "shell": "powershell",
        "env": { "DIR": "private" },
    })];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "sandbox_escape_unavailable", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn sandbox_escape_refuses_powershell_relative_folder_change_in_loop() {
    if !in_powershell_preflight_process(
        "sandbox_escape_refuses_powershell_relative_folder_change_in_loop",
    ) {
        return;
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    let root = f.ctx.config().project_root.clone().unwrap();
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::fs::write(root.join("key"), "fixture").unwrap();
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny = vec![root.join("key")]);
    let cases = [json!({
        "command": "foreach ($i in 1..3) { Get-Content key; Set-Location .. }",
        "shell": "powershell",
        "workdir": "a/b",
    })];
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "path_access_denied", &mut mismatches);
    // The known protected path wins over the unknown-folder refusal. Without
    // that match, the repeated relative change must still prevent a Run once offer.
    f.ctx.update_config(|cfg| cfg.sandbox.read_deny.clear());
    expect_code(&f, &cases, "sandbox_escape_unavailable", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());
}

#[tokio::test]
async fn sandbox_escape_distinguishes_powershell_environment_writes_from_location_effects() {
    if !in_powershell_preflight_process(
        "sandbox_escape_distinguishes_powershell_environment_writes_from_location_effects",
    ) {
        return;
    }
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = escape_argument_fixture();
    for command in [
        "Get-Content README.md; $env:MY_FLAG='1'",
        "$env:MY_FLAG='1'; Get-Content README.md",
    ] {
        let reply = escape_preflight_reply(
            &f,
            false,
            json!({
                "command": command,
                "shell": "powershell",
                "permissions_granted": [command],
                "escape_sandbox": REASON,
            }),
        );
        assert_eq!(
            reply.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
        );
        assert_eq!(reply.data["sandbox_escape"]["command"], command);
    }
    let cases = [
        "Get-Content README.md; Set-Location $x",
        "Get-Content README.md; $target.Location = 'public'",
        "$target.Location = 'public'; Get-Content README.md",
    ]
    .map(|command| json!({ "command": command, "shell": "powershell" }));
    let mut mismatches = Vec::new();
    expect_code(&f, &cases, "sandbox_escape_unavailable", &mut mismatches);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// The PowerShell reader marks a colon after the drive, a quote in a native
/// argument and every `dotnet` command as unreadable. They reach the card.
#[tokio::test]
async fn sandbox_escape_sends_unreadable_powershell_to_the_card() {
    if !in_powershell_preflight_process("sandbox_escape_sends_unreadable_powershell_to_the_card") {
        return;
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, key) = outside_protected_fixture();
    let mut mismatches = Vec::new();
    for command in [
        "git commit -m 'fix: x'",
        "git push origin HEAD:main",
        "curl.exe -o out https://example.com/artifact",
        "cargo test tests::bar",
        "docker build -t app:latest .",
        "dotnet build",
    ] {
        let reply = escape_preflight_reply(
            &f,
            false,
            json!({
                "command": command,
                "shell": "powershell",
                "permissions_granted": [command],
                "escape_sandbox": REASON,
            }),
        );
        if reply.data["code"] != aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
            || reply.data["sandbox_escape"]["command"] != command
        {
            mismatches.push(format!("{command}: {reply:?}"));
        }
    }
    // A relative argument after a location change names the file in the
    // folder the line moved to.
    let root = f.ctx.config().project_root.clone().unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/key"), "fixture").unwrap();
    let nested = root.join("sub/key");
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny.push(nested.clone()));
    for command in [
        "Set-Location sub; Get-Content key",
        "Push-Location sub; Get-Content key",
        "Set-Location sub; Set-Location $next; Get-Content key",
    ] {
        let reply = escape_preflight_reply(
            &f,
            false,
            json!({
                "command": command,
                "shell": "powershell",
                "permissions_granted": [command],
                "escape_sandbox": REASON,
            }),
        );
        if reply.data["code"] != "path_access_denied" {
            mismatches.push(format!("{command}: {reply:?}"));
        }
    }
    // A protected path written in plain text is still refused on PowerShell.
    for command in [
        format!("Get-Content '{}'", key.display()),
        format!("'{}' | Get-Content", key.display()),
        format!(r#"python.exe -c "open('{}')""#, key.display()),
    ] {
        let reply = escape_preflight_reply(
            &f,
            false,
            json!({
                "command": command,
                "shell": "powershell",
                "permissions_granted": [command],
                "escape_sandbox": REASON,
            }),
        );
        if reply.data["code"] != "path_access_denied" {
            mismatches.push(format!("{command}: {reply:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// The card was filed for an ordinary file. While it waited, the file became
/// a link to the protected file. The approved launch checks again and runs
/// nothing.
#[tokio::test]
async fn sandbox_escape_rechecks_written_paths_just_before_the_approved_launch() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for swap in [false, true] {
        let f = escape_argument_fixture();
        f.ctx.update_config(|config| {
            config.sandbox.profile.head = SandboxMode::Strict;
            config.experimental_bash_background = true;
        });
        f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
        let identity = head(&f);
        let root = identity.project_root.clone();
        let notes = root.join("notes.txt");
        let copied = root.join("copied.txt");
        std::fs::write(&notes, "ordinary").unwrap();
        let mut arguments = json!({
            "command": format!("cat notes.txt > {}", copied.display()),
            "escape_sandbox": "Copy the notes with the person's login.",
            "permissions_requested": true,
        });
        let mut first = actual_bash(
            bash_request(&identity, "recheck-escape", arguments.clone()),
            &identity,
            &f.ctx,
        );
        if first.data["code"] == crate::protocol::ERROR_PERMISSION_REQUIRED {
            let asks: Vec<crate::bash_permissions::PermissionAsk> =
                serde_json::from_value(first.data["asks"].clone()).unwrap();
            arguments["permissions_granted"] = json!(bash::permission_grants_for_retry(&asks));
            first = actual_bash(
                bash_request(&identity, "recheck-escape-scanned", arguments.clone()),
                &identity,
                &f.ctx,
            );
        }
        assert_eq!(
            first.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
            "{first:?}"
        );
        let scanner_grants: Vec<String> = arguments["permissions_granted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if swap {
            // Swap the file for a link at the point the approved launch
            // starts its recheck, after the card was checked and approved.
            let notes = notes.clone();
            let key = root.join("private/key");
            aft_tools::commands::bash::run_once_check::hooks::set_before_launch_recheck(
                move || {
                    std::fs::remove_file(&notes).unwrap();
                    std::os::unix::fs::symlink(&key, &notes).unwrap();
                },
            );
        }
        let call = held_call(&f, &identity, arguments.clone());
        let ctx = f.ctx.clone();
        let rerun_identity = identity.clone();
        let running = tokio::spawn(async move {
            run_with_consent(call, (first, String::new()), move |_route, grants| {
                let mut params = arguments.clone();
                let mut presented = grants;
                presented.extend(scanner_grants.iter().cloned());
                params["permissions_granted"] = json!(presented);
                let response = actual_bash(
                    bash_request(&rerun_identity, "recheck-escape-rerun", params),
                    &rerun_identity,
                    &ctx,
                );
                async move { Some((response, String::new())) }
            })
            .await
        });
        let card = wait_for_request(&f.fake).await;
        let call_key = card["sandbox_escape"]["call_key"].as_str().unwrap();
        f.fake
            .answer(call_key, answer(&card, "answered", Some("run_once")));
        let response = tokio::time::timeout(Duration::from_secs(30), running)
            .await
            .expect("approved escape settled")
            .unwrap()
            .expect("approved escape reply")
            .0;
        if swap {
            assert_eq!(response.data["code"], "path_access_denied", "{response:?}");
            assert!(!copied.exists(), "the swapped link was read: {response:?}");
        } else {
            assert!(response.success, "{response:?}");
            let terminal = wait_task(&f, &identity, &response).await;
            assert_eq!(terminal.exit_code, Some(0), "{terminal:?}");
            assert_eq!(std::fs::read_to_string(&copied).unwrap(), "ordinary");
        }
    }
}

//! A head without anyone to answer shell questions asks to run a command that
//! touches a folder outside the project. The one escape card stands for that
//! folder too. Protected files and `outside_project: refuse` still refuse
//! before any card, and the approval covers only the command it was given for.

use super::*;
use crate::config::OutsideProject;

pub(super) const REASON: &str = "Copy the notes to the person's folder.";

/// A project with `x`, and an existing `notes` folder outside it.
pub(super) fn notes_fixture() -> (Fixture, RouteIdentity, PathBuf) {
    let f = fixture(FakeCingulate::up());
    let identity = broca_head(&f);
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
        cfg.file_access.outside_project = OutsideProject::Ask;
    });
    std::fs::write(identity.project_root.join("x"), "notes").unwrap();
    let notes = policy_path(f.dir.path()).join("notes");
    std::fs::create_dir(&notes).unwrap();
    (f, identity, notes)
}

pub(super) fn submit(
    f: &Fixture,
    identity: &RouteIdentity,
    command: &str,
) -> mpsc::Receiver<bash::BashDeferredCompletion> {
    let arguments = json!({"command": command, "escape_sandbox": REASON});
    let id = CORR.fetch_add(1, Ordering::SeqCst);
    let _route = crate::access_policy::ask_route_guard(Some(access_grants::ask_route_for_call(
        identity, "bash", &arguments,
    )));
    submit_scoped_bash(f, identity, &format!("outside-folder-{id}"), arguments).0
}

/// Wait for the call's card, check what it shows, run `waiting` while it is
/// open, answer it and return the call's reply.
pub(super) async fn answer_card(
    f: &Fixture,
    index: usize,
    command: &str,
    choice: &str,
    mut completed: mpsc::Receiver<bash::BashDeferredCompletion>,
    waiting: impl FnOnce(),
) -> Response {
    let card = tokio::select! {
        card = wait_for_request_at(&f.fake, index) => card,
        done = completed.recv() => panic!("{command}: ended before its card: {:?}",
            done.as_ref().map(|done| done.response_for_test())),
    };
    assert_eq!(card["kind"], "sandbox_escape", "{card}");
    assert_eq!(card["sandbox_escape"]["command"], command);
    assert_eq!(card["sandbox_escape"]["escapes_level"], "credentials");
    waiting();
    f.fake.answer(
        card["sandbox_escape"]["call_key"].as_str().unwrap(),
        answer(&card, "answered", Some(choice)),
    );
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    let mut reply = Response::success(&response.id, response.data.clone());
    reply.success = response.success;
    reply
}

/// Neither a folder nor a program was saved.
fn assert_nothing_saved(f: &Fixture, identity: &RouteIdentity) {
    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    assert!(store::list(&conn, &access_grants::scope_key(identity))
        .unwrap()
        .is_empty());
    let programs: i64 = conn
        .query_row("SELECT count(*) FROM program_grants", [], |row| row.get(0))
        .unwrap();
    assert_eq!(programs, 0);
}

#[tokio::test]
async fn sandbox_escape_one_card_covers_a_folder_in_the_home_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    let folder = f.dir.path().file_name().unwrap().to_str().unwrap();
    let command = format!("cp x ~/{folder}/notes/");
    assert_eq!(test_home().join(folder).join("notes"), notes);
    let copy = notes.join("x");

    let done = submit(&f, &identity, &command);
    let declined = answer_card(&f, 0, &command, "decline", done, || {}).await;
    assert_eq!(declined.data["code"], "sandbox_escape_declined");
    assert!(!copy.exists());

    let done = submit(&f, &identity, &command);
    let approved = answer_card(&f, 1, &command, "run_once", done, || {
        assert!(!copy.exists(), "the command ran before the answer");
    })
    .await;
    assert!(approved.success, "{approved:?}");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "notes");
    assert_eq!(f.fake.calls("consent.request").len(), 2);
    assert_nothing_saved(&f, &identity);

    // The approval is spent: the same command needs another card.
    std::fs::remove_file(&copy).unwrap();
    let done = submit(&f, &identity, &command);
    let declined = answer_card(&f, 2, &command, "decline", done, || {}).await;
    assert_eq!(declined.data["code"], "sandbox_escape_declined");
    assert!(!copy.exists());
}

/// A command whose folder nobody knows after `source` runs once the person
/// approves it, also with a file outside the project. If that file has become
/// a link to a protected one meanwhile, nothing runs.
#[tokio::test]
async fn sandbox_escape_unknown_folder_runs_after_its_card_is_approved() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    let root = &identity.project_root;
    std::fs::write(root.join("setup.sh"), "cd sub\n").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    let key = f.dir.path().join("key");
    std::fs::write(&key, "denied").unwrap();
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny = vec![key.clone()]);
    let note = notes.join("n");
    std::fs::write(&note, "note").unwrap();
    let command = format!("source ./setup.sh; cat '{}' > out", note.display());
    let out = root.join("sub/out");

    let done = submit(&f, &identity, &command);
    let approved = answer_card(&f, 0, &command, "run_once", done, || {
        assert!(!out.exists(), "the command ran before the answer");
    })
    .await;
    assert!(approved.success, "{approved:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "note");

    std::fs::remove_file(&out).unwrap();
    let done = submit(&f, &identity, &command);
    let refused = answer_card(&f, 1, &command, "run_once", done, || {
        std::fs::remove_file(&note).unwrap();
        std::os::unix::fs::symlink(&key, &note).unwrap();
    })
    .await;
    assert_eq!(refused.data["code"], "path_access_denied", "{refused:?}");
    assert!(!out.exists());
}

#[tokio::test]
async fn sandbox_escape_outside_folder_keeps_every_floor_before_the_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    let dir = notes.parent().unwrap();
    let key = notes.join("key");
    std::fs::write(&key, "fixture").unwrap();
    let denied_folder = dir.join("denied");
    std::fs::create_dir(&denied_folder).unwrap();
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny = vec![key.clone(), denied_folder.clone()]);
    let database = f.ctx.config().storage_dir.clone().unwrap().join("aft.db");
    let ssh = test_home().join(".ssh/id_fixture");
    std::os::unix::fs::symlink(&denied_folder, dir.join("link")).unwrap();
    // An outside folder that holds nothing protected.
    let open = dir.join("open");
    std::fs::create_dir(&open).unwrap();
    let open = open.display();
    let folder = dir.file_name().unwrap().to_str().unwrap();
    let notes = notes.display();
    let plain = format!("cp x '{notes}/copy'");

    let ask = [
        // Protected files, though the command names an ordinary folder too.
        (
            format!("{plain}; cat '{}'", key.display()),
            "path_access_denied",
        ),
        (
            format!("{plain}; cat '{}'", ssh.display()),
            "path_access_denied",
        ),
        (
            format!("{plain}; cp '{}' .", database.display()),
            "path_access_denied",
        ),
        // A folder denied as a whole, and a folder that holds a denied file.
        (
            format!("cp x '{}/copy'", denied_folder.display()),
            "path_access_denied",
        ),
        (format!("cp -r '{notes}' ."), "path_access_denied"),
        // The same through `~/`, which is checked like the full path.
        ("cp -r ~/.ssh x".into(), "path_access_denied"),
        ("cp x ~/.ssh/config".into(), "path_access_denied"),
        ("rsync -a ~/.ssh/ x".into(), "path_access_denied"),
        ("rsync -a ~/ x".into(), "path_access_denied"),
        (
            "zip r.zip ~/.gnupg/pubring.kbx".into(),
            "path_access_denied",
        ),
        (format!("cp x ~/{folder}/link/copy"), "path_access_denied"),
        (
            format!("cp ~/{folder}/notes/key copy"),
            "path_access_denied",
        ),
        // Commands that AFT never runs.
        (format!("{plain}; pkill -f a"), "unsafe_kill_refused"),
    ];
    let refuse = [
        (plain.clone(), "path_outside_root"),
        (
            format!("cat '{}/elsewhere.txt'", dir.display()),
            "path_outside_root",
        ),
        (format!("cd '{open}' && touch copy"), "path_outside_root"),
        (format!("printf x > '{open}/copy'"), "path_outside_root"),
        (format!("cp x ~/{folder}/open/"), "path_outside_root"),
        (
            format!("sed -n 'e :' f; cat '{}/elsewhere.txt'", dir.display()),
            "path_outside_root",
        ),
    ];
    let mut mismatches = Vec::new();
    for (mode, cases) in [
        (OutsideProject::Ask, ask.as_slice()),
        (OutsideProject::Refuse, refuse.as_slice()),
    ] {
        f.ctx
            .update_config(|cfg| cfg.file_access.outside_project = mode);
        for (command, expected) in cases {
            // Fails if a card is filed.
            let reply = head_bash_reply(
                &f,
                &identity,
                command,
                json!({"command": command, "escape_sandbox": REASON}),
            )
            .await;
            let response = reply.response_for_test();
            if response.data["code"] != *expected {
                mismatches.push(format!(
                    "{mode:?} {command}: expected {expected}, got {response:?}"
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    assert!(f.fake.calls("consent.request").is_empty());

    // The command that only names the folder reaches the card, so something
    // else in each command above caused its refusal.
    f.ctx
        .update_config(|cfg| cfg.file_access.outside_project = OutsideProject::Ask);
    let done = submit(&f, &identity, &plain);
    let declined = answer_card(&f, 0, &plain, "decline", done, || {}).await;
    assert_eq!(declined.data["code"], "sandbox_escape_declined");

    // The card decides about a command that the scan can't read.
    f.ctx
        .update_config(|cfg| cfg.file_access.outside_project = OutsideProject::Ask);
    for command in [
        format!("HOME=/other; cp x ~/{folder}/open/"),
        format!("{plain}; echo '"),
        format!("{plain}; git log --ext-diff"),
    ] {
        let reply = escape_preflight_reply(
            &f,
            true,
            json!({ "command": command, "escape_sandbox": "Copy the notes." }),
        );
        assert_eq!(
            reply.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
            "{command}: {reply:?}"
        );
    }
}

/// The sandbox protects more login files than the file tools refuse. Their
/// folder question stays, so a command that raises one is refused when nobody
/// can answer it. Only programs whose file operands the scan knows (`cat`,
/// `cp`, `zip`) raise it; `head ~/.netrc` still gets the card.
#[tokio::test]
async fn sandbox_escape_card_does_not_cover_a_login_file() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    let dir = notes.parent().unwrap();
    let home = test_home();
    std::os::unix::fs::symlink(home.join(".netrc"), dir.join("login")).unwrap();
    std::os::unix::fs::symlink(&home, dir.join("home")).unwrap();
    let dir = dir.display();
    let home = home.display();
    let mut commands = vec![
        "zip r.zip ~/.config/gh/hosts.yml".to_owned(),
        "cp ~/.npmrc x".into(),
        "cp x ~/.netrc".into(),
        format!("printf x > '{home}/.git-credentials'"),
        format!("cat '{dir}/login'"),
        format!("cat '{dir}/home/.docker/config.json'"),
        // A folder that holds a login file. (Not `.config`: where it also holds
        // the Google Cloud login, file tools refuse the whole folder.)
        format!("cp -r '{home}/.cargo' copy"),
        format!("cp x '{home}/.docker'"),
        // An ordinary folder beside the login file changes nothing.
        format!("cp x '{}/copy'; cat '{home}/.netrc'", notes.display()),
    ];
    for name in [
        ".config/gh/hosts.yml",
        ".netrc",
        ".npmrc",
        ".docker/config.json",
        ".kube/config",
        ".git-credentials",
        ".cargo/credentials.toml",
    ] {
        commands.push(format!("cat '{home}/{name}'"));
        commands.push(format!("cp '{home}/{name}' copy"));
    }
    for command in commands {
        // Fails if a card is filed.
        let reply = head_bash_reply(
            &f,
            &identity,
            &command,
            json!({"command": command, "escape_sandbox": REASON}),
        )
        .await;
        let response = reply.response_for_test();
        assert_eq!(
            response.data["code"],
            crate::protocol::ERROR_PERMISSION_REQUIRED,
            "{command}: {response:?}"
        );
        assert!(!notes.join("copy").exists(), "{command}");
    }
    assert!(f.fake.calls("consent.request").is_empty());
}

/// The command stays the same, but a link in it leads somewhere else by the
/// time the person answers. The card never stood for that folder.
#[tokio::test]
async fn sandbox_escape_approval_does_not_follow_a_link_to_another_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    let other = notes.with_file_name("other");
    let inside = identity.project_root.join("inside");
    let denied = notes.with_file_name("denied");
    for folder in [&other, &inside, &denied] {
        std::fs::create_dir(folder).unwrap();
    }
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny = vec![denied.clone()]);
    let link = identity.project_root.join("link");
    let command = "cp x link/copy";
    let ask = crate::protocol::ERROR_PERMISSION_REQUIRED;
    for (index, (before, after, expected)) in [
        (&notes, &notes, None),
        (&notes, &other, Some(ask)),
        (&inside, &other, Some(ask)),
        (&notes, &denied, Some("path_access_denied")),
    ]
    .into_iter()
    .enumerate()
    {
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(before, &link).unwrap();
        let done = submit(&f, &identity, command);
        let response = answer_card(&f, index, command, "run_once", done, || {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(after, &link).unwrap();
        })
        .await;
        match expected {
            None => {
                assert!(response.success, "{response:?}");
                std::fs::remove_file(after.join("copy")).unwrap();
            }
            Some(code) => {
                assert_eq!(response.data["code"], code, "{after:?}: {response:?}");
                assert!(!after.join("copy").exists(), "{after:?}");
            }
        }
    }
}

/// A grant approved for one command and folder starts nothing else.
#[tokio::test]
async fn sandbox_escape_outside_approval_is_bound_to_its_command_and_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    f.ctx
        .update_config(|cfg| cfg.experimental_bash_background = true);
    f.ctx.bash_background().set_db_pool(f.ctx.db().unwrap());
    let other = notes.with_file_name("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::create_dir(identity.project_root.join("sub")).unwrap();
    std::fs::write(identity.project_root.join("sub/x"), "sub").unwrap();
    let command = format!("cp x '{}/copy'", notes.display());
    let arguments = json!({"command": command, "escape_sandbox": REASON});
    let grant = || {
        let first = escape_preflight_reply(&f, true, arguments.clone());
        assert_eq!(
            first.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
            "{first:?}"
        );
        first.data["sandbox_escape"]["grant_id"].clone()
    };
    for (field, value) in [
        ("command", json!(format!("cp x '{}/copy'", other.display()))),
        ("command", json!(format!("mv x '{}/copy'", notes.display()))),
        ("workdir", json!("sub")),
    ] {
        let mut changed = arguments.clone();
        changed[field] = value;
        changed["permissions_granted"] = json!([grant()]);
        let refused = escape_preflight_reply(&f, true, changed.clone());
        assert!(!refused.success, "{changed}: {refused:?}");
        assert!(!notes.join("copy").exists(), "{changed}");
        assert!(!other.join("copy").exists(), "{changed}");
    }
    let mut same = arguments.clone();
    same["permissions_granted"] = json!([grant()]);
    let ran = escape_preflight_reply(&f, true, same.clone());
    assert!(ran.success, "{ran:?}");
    let terminal = wait_task(&f, &identity, &ran).await;
    assert_eq!(terminal.exit_code, Some(0), "{terminal:?}");
    assert_eq!(
        std::fs::read_to_string(notes.join("copy")).unwrap(),
        "notes"
    );
    let replay = escape_preflight_reply(&f, true, same);
    assert!(!replay.success, "{replay:?}");
}

/// `sandbox.escape: allow` says that commands may leave the sandbox without a
/// card. It never approved other folders, so those still get the card, and so
/// does a command that AFT can't read, which may use one.
#[tokio::test]
async fn sandbox_escape_allow_setting_still_files_the_card_for_an_outside_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    publish_escape_setting(&f, SandboxEscape::Allow);
    let done = submit(&f, &identity, "cp x copy");
    let response = escape_reply(done).await;
    let response = response.response_for_test();
    assert!(response.success, "{response:?}");
    assert!(f.fake.calls("consent.request").is_empty());

    let command = format!("cp x '{}/copy'", notes.display());
    for (index, choice) in ["decline", "run_once"].into_iter().enumerate() {
        let done = submit(&f, &identity, &command);
        let response = answer_card(&f, index, &command, choice, done, || {
            assert!(!notes.join("copy").exists());
        })
        .await;
        assert_eq!(response.success, choice == "run_once", "{response:?}");
    }
    assert_eq!(f.fake.calls("consent.request").len(), 2);
    assert_eq!(
        std::fs::read_to_string(notes.join("copy")).unwrap(),
        "notes"
    );
    // Nobody knows which folder this one writes in.
    let command = "source ./setup.sh; cp x made";
    let done = submit(&f, &identity, command);
    let declined = answer_card(&f, 2, command, "decline", done, || {}).await;
    assert_eq!(declined.data["code"], "sandbox_escape_declined");
}

/// A worker's outside folder was never refused for want of an answer: its
/// shell questions go to the person like its escape. Both cards show the
/// exact command.
#[tokio::test]
async fn sandbox_escape_worker_outside_folder_is_asked_with_the_exact_command() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (bash_permissions, cards) in [(false, 1), (true, 2)] {
        let (f, _, notes) = notes_fixture();
        head(&f);
        let worker = escape_worker(&f);
        f.ctx.update_config(|cfg| {
            cfg.sandbox.profile.worker = SandboxMode::Strict;
            cfg.bash_permissions = bash_permissions;
        });
        let command = format!("cp x '{}/copy'", notes.display());
        let mut completed = submit(&f, &worker, &command);
        for index in 0..cards {
            let card = tokio::select! {
                card = wait_for_request_at(&f.fake, index) => card,
                done = completed.recv() => panic!("worker escape ended early: {:?}",
                    done.as_ref().map(|done| done.response_for_test())),
            };
            let escape = index + 1 == cards;
            let (key, reply) = if escape {
                assert_eq!(card["sandbox_escape"]["command"], command, "{card}");
                (
                    card["sandbox_escape"]["call_key"].clone(),
                    answer(&card, "answered", Some("run_once")),
                )
            } else {
                assert_eq!(card["operation"], "exec", "{card}");
                assert!(
                    card.to_string()
                        .contains(json!(command).to_string().trim_matches('"')),
                    "{card}"
                );
                (
                    card["call_key"].clone(),
                    json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
                )
            };
            f.fake.answer(key.as_str().unwrap(), reply);
        }
        let done = escape_reply(completed).await;
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(f.fake.calls("consent.request").len(), cards);
    }
}

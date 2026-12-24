//! Folder questions on Windows from the first ask to the revoke, with paths in
//! the spellings an agent may use.

use super::*;
use aft_engine::db::access_grants as grants;

/// `path` in other letter case, which names the same file.
fn other_case(path: &Path) -> PathBuf {
    let text = path.to_str().unwrap();
    let swapped = text
        .chars()
        .map(|letter| match letter {
            letter if letter.is_ascii_lowercase() => letter.to_ascii_uppercase(),
            letter => letter.to_ascii_lowercase(),
        })
        .collect::<String>();
    assert_ne!(swapped, text);
    PathBuf::from(swapped)
}

/// The short spelling that Windows keeps for `path` (such as `PROGRA~1`), or
/// `None` where the volume makes none.
fn short_name(path: &Path) -> Option<PathBuf> {
    use std::os::windows::process::CommandExt as _;
    let shown = std::process::Command::new("cmd")
        .args(["/D", "/C"])
        .raw_arg(format!("for %I in (\"{}\") do @echo %~sI", path.display()))
        .output()
        .unwrap();
    let short = PathBuf::from(String::from_utf8(shown.stdout).unwrap().trim());
    (short != path && short.exists()).then_some(short)
}

/// Read `path`, answer its card with "for this folder" and read it again.
async fn answer_scope(f: &Fixture, path: &Path, corr: u64) -> Value {
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let before = f.fake.calls("consent.request").len();
    let pending = f.read(&f.worker, path, corr).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let card = f.fake.calls("consent.request")[before].clone();
    f.fake.answer(
        card["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    let allowed = f.settled_read(&f.worker, path, corr + 1).await;
    assert!(text(&allowed).contains("contents"), "{allowed}");
    card
}

#[tokio::test]
async fn windows_folder_permission_is_saved_found_again_and_revoked() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let folder = f.head_root.clone();
    let file = folder.join("shared.txt");

    // The agent wrote the path in other letter case and with forward slashes.
    let written = other_case(&file).to_str().unwrap().replace('\\', "/");
    let card = answer_scope(&f, Path::new(&written), 1).await;
    assert_eq!(card["paths"], json!([file]));
    assert_eq!(card["pattern"], folder_pattern(&folder));
    assert!(file.to_str().unwrap().as_bytes()[0].is_ascii_uppercase());
    assert_read_tree_scope_label(card["reason"].as_str().unwrap(), &folder);
    assert!(
        card["reason"].as_str().unwrap().contains(r"~\"),
        "the home folder is shown as ~: {card}"
    );
    let saved = AccessGrant {
        path: folder.clone(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    assert_eq!(f.worker_grants(), [saved.clone()]);

    // After a restart the saved permission still answers, in every spelling.
    reopen_consent_database(&f);
    let asked = f.fake.calls("consent.request").len();
    let verbatim = PathBuf::from(format!(r"\\?\{}", file.display()));
    for (index, path) in [file.clone(), other_case(&file), verbatim]
        .iter()
        .enumerate()
    {
        let reply = f.read(&f.worker, path, 10 + index as u64).await;
        assert!(text(&reply).contains("head-owned contents"), "{reply}");
    }
    assert_eq!(f.fake.calls("consent.request").len(), asked);

    // A folder whose name only begins the same is another folder.
    let beside = folder.with_file_name("head2");
    std::fs::create_dir(&beside).unwrap();
    std::fs::write(beside.join("a.txt"), "beside contents").unwrap();
    let reply = f.read(&f.worker, &beside.join("a.txt"), 20).await;
    assert_eq!(code(&reply), "access_pending", "{reply}");

    // Saving it again in other letter case keeps the one row.
    let db = f.ctx.db().unwrap();
    let scope = access_grants::scope_key(&f.worker);
    let again = AccessGrant {
        path: other_case(&folder),
        ..saved.clone()
    };
    grants::insert_resolved_with_source(&db.lock().unwrap(), &scope, &again, None, None).unwrap();
    assert_eq!(f.worker_grants(), [saved]);

    let homes = permissions::home_folders();
    let listed = permissions::list(&db.lock().unwrap(), None, &homes).unwrap();
    let label = listed["grants"][0]["subject_label"].as_str().unwrap();
    assert!(label.starts_with(r"~\"), "{listed}");

    let revoked = grants::revoke(&db.lock().unwrap(), &scope, &other_case(&folder)).unwrap();
    assert_eq!(revoked, 1);
    let reply = f.read(&f.worker, &file, 30).await;
    assert_eq!(code(&reply), "access_pending", "{reply}");
}

/// A card saved before the pattern ended in `\**` offers the same folder.
#[tokio::test]
async fn windows_card_saved_with_a_slash_pattern_offers_the_same_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let pending = f.read(&f.worker, &f.head_root.join("shared.txt"), 1).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let (mut prep, _) = open_prepared(f.asks().pop().unwrap()).unwrap();
    let offered = advertised_scope(&prep).unwrap();
    assert_eq!(offered.path, f.head_root);
    prep.request["pattern"] = json!(format!("{}/**", f.head_root.display()));
    assert_eq!(advertised_scope(&prep), Some(offered));
    prep.request["pattern"] = json!(format!("{}2/**", f.head_root.display()));
    assert_eq!(advertised_scope(&prep), None);

    let whole_drive = AccessGrant {
        path: r"C:\".into(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    assert_eq!(pattern(&whole_drive), r"C:\**");
}

fn sample(name: &str) -> Value {
    let package = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo package directory");
    let file = Path::new(&package)
        .join("src/subc/fixtures/windows-paths-v1")
        .join(name);
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

/// What `hold` files for `permission`, asked by a head.
async fn filed(f: &Fixture, permission: Permission, corr: u64) -> Option<Value> {
    let before = f.fake.calls("consent.request").len();
    let mut call = scope_probe_call(
        f,
        permission.file().map_or(Path::new("."), |file| &file.path),
    );
    call.identity = f.head.clone();
    f.executor
        .register_actor(f.head.root.clone(), Arc::clone(&f.ctx));
    call.corr = corr;
    call.request_id = format!("sample-{corr}");
    call.arguments = json!({"sample": corr});
    let route = RouteHold::new(call.route);
    let owner = SettlementOwner::new(&call);
    let _ = hold(&call, permission, Instant::now(), &route, None, &owner.0).await;
    f.fake.calls("consent.request").get(before).cloned()
}

/// AFT's own requests, byte for byte in every path field, against the samples
/// recorded from Approvals.
#[tokio::test]
async fn windows_requests_match_the_samples_of_approvals() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let file = |path: &str, operation| {
        Permission::File(AccessGrant {
            path: path.into(),
            kind: GrantKind::File,
            operation,
        })
    };
    let read = sample("tool-read.json");
    let write = sample("tool-write.json");
    let exec = sample("tool-exec.json");
    let mut corr = 1;
    for app in ["phone", "local_desktop"] {
        let mut requests = vec![
            (
                &read[app]["file"],
                file(r"\\?\c:\Users\zoe\report.txt", AccessOperation::Read),
            ),
            (
                &exec[app]["file"],
                Permission::Shell {
                    command: "wc -l report.txt".into(),
                    cwd: "c:/Users/zoe/garden/".into(),
                    permissions: vec!["wc *".into()],
                },
            ),
        ];
        // The write sample names two files on one card. AFT files one card per
        // file, so it is compared with the first.
        requests.push((
            &write[app]["file"],
            file(r"\\?\UNC\server\share\folder\a.txt", AccessOperation::Write),
        ));
        for (sample, permission) in requests {
            corr += 1;
            let sent = filed(&f, permission, corr).await.expect("a card is filed");
            let wanted = &sample["params"];
            let fields = |value: &Value| {
                value
                    .as_object()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
            };
            assert_eq!(fields(&sent), fields(wanted), "{sent}");
            assert_eq!(sample["method"], "consent.request");
            assert_eq!(sent["kind"], wanted["kind"]);
            assert_eq!(sent["operation"], wanted["operation"]);
            assert_eq!(sent["command"], wanted["command"]);
            assert_eq!(sent["paths"], json!([wanted["paths"][0]]));
            if sent["operation"] != "exec" {
                assert_eq!(sent["pattern"], sent["paths"][0]);
            }
        }
        for answered in [&read, &write, &exec] {
            assert_eq!(
                decode_record(&answered[app]["requester_get"]["reply"]["result"]).unwrap(),
                Settlement::Allow {
                    scope: false,
                    by_user: true
                }
            );
        }
    }
}

/// The pattern of a folder permission is the one Approvals explains to the
/// person as "and everything in it". A saved card in the mixed form, which
/// Approvals shows as it is, still means the same folder to AFT.
#[test]
fn windows_folder_patterns_match_the_samples_of_approvals() {
    let samples = sample("covered-folders.json");
    let folder = |path: &str| AccessGrant {
        path: path.into(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Write,
    };
    for (name, path) in [("folder", r"c:\Users\zoe\garden"), ("whole_drive", r"C:\")] {
        let wanted = &samples[name]["file"]["params"]["pattern"];
        assert_eq!(pattern(&folder(path)), *wanted, "{name}");
    }
    let mut prep = open_prepared(asks::AskRecord {
        key: AskKey {
            scope: store::ScopeKey {
                owner: "owner".into(),
                scope_ref: "scope".into(),
                epoch: 1,
            },
            args_hash: "example-hash".into(),
        },
        call_key: Some("mixed_form".into()),
        elicitation_id: None,
        selector: json!(selector(&stamp("scope", "head", None))),
        request: Some(samples["mixed_form"]["file"]["params"].clone()),
        pending: Some(Permission::File(AccessGrant {
            path: r"C:\Users\zoe\garden\plan.txt".into(),
            kind: GrantKind::File,
            operation: AccessOperation::Write,
        })),
        approved: Vec::new(),
        holder: None,
    })
    .unwrap()
    .0;
    let garden = folder(r"C:\Users\zoe\garden");
    assert_eq!(advertised_scope(&prep), Some(garden.clone()));
    prep.request = samples["folder"]["file"]["params"].clone();
    assert_eq!(advertised_scope(&prep), Some(garden));
}

/// Every spelling Approvals refuses: AFT sends another spelling of the same
/// path, or asks nothing. The stand-in in these tests refuses it too.
#[tokio::test]
async fn windows_samples_of_refused_spellings_are_never_sent() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let samples = sample("refusals.json");
    let mut spelled_again = Vec::new();
    for (index, (name, sample)) in samples.as_object().unwrap().iter().enumerate() {
        let refused = FakeAccessRequest::decode(&sample["params"]).err();
        assert!(
            matches!(&refused, Some(ConsentError::Refused { code, .. })
                if *code == sample["reply"]["error"]["code"]),
            "{name}: {refused:?}"
        );
        let path = sample["params"]["paths"][0].as_str().unwrap();
        let permission = Permission::File(AccessGrant {
            path: path.into(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        });
        if let Some(sent) = filed(&f, permission, 100 + index as u64).await {
            FakeAccessRequest::decode(&sent).unwrap();
            assert_ne!(sent["paths"][0], path, "{name}");
            spelled_again.push(name.as_str());
        }
    }
    assert_eq!(
        spelled_again,
        [
            "backslash_at_the_end",
            "device_without_checks",
            "double_dot_part",
            "empty_part",
            "forward_slashes",
            "lowercase_drive_letter",
            "single_dot_part",
        ]
    );
}

/// A file that doesn't exist yet has no spelling on disk, so its permission is
/// found by name alone.
#[tokio::test]
async fn windows_permission_for_a_missing_file_ignores_letter_case() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let wanted = AccessGrant {
        path: f.head_root.join("New").join("File.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    };
    let db = f.ctx.db().unwrap();
    let scope = access_grants::scope_key(&f.worker);
    grants::insert(&db.lock().unwrap(), &scope, &wanted).unwrap();
    let covers = |name: &str| {
        let path = policy_path(&f.head_root.join(name));
        f.worker_grants()
            .iter()
            .any(|saved| saved.covers(AccessOperation::Write, &path))
    };
    assert!(covers(r"new\FILE.TXT"));
    assert!(!covers(r"new\file.txt2"));
    assert!(!covers("new"));
}

/// No spelling of a protected file gets a question, and a permission for the
/// folder around it doesn't open it.
#[tokio::test]
async fn windows_protected_files_are_refused_in_every_spelling() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let private = f.head_root.join("Private files");
    std::fs::create_dir(&private).unwrap();
    let secret = private.join("Login data.txt");
    std::fs::write(&secret, "credential").unwrap();
    let store = f.dir.path().join("store").join("aft.db");
    assert!(store.exists());
    let key = f.head_root.join("Private key.txt");
    std::fs::write(&key, "credential").unwrap();
    f.ctx.update_config(|config| {
        config
            .sandbox
            .read_deny
            .extend([private.clone(), key.clone()])
    });
    answer_scope(&f, &f.head_root.join("shared.txt"), 1).await;
    let asked = f.fake.calls("consent.request").len();

    let junction = f.head_root.join("junction");
    link_folder(&private, &junction);
    let mut spellings = vec![junction.join("Login data.txt")];
    // This computer's own share for a drive, which leads to the same file.
    let own_share = |host: &str| {
        let text = key.to_str().unwrap();
        PathBuf::from(format!(r"\\{host}\{}${}", &text[..1], &text[2..]))
    };
    spellings.extend(["localhost", "127.0.0.1", r"?\UNC\localhost"].map(own_share));
    for device in [r"\\?\GLOBALROOT\DosDevices\", r"\\.\"] {
        spellings.push(PathBuf::from(format!("{device}{}", key.display())));
    }
    for protected in [&secret, &key, &store] {
        let text = protected.to_str().unwrap();
        let folder = protected.parent().unwrap();
        spellings.extend([
            protected.clone(),
            other_case(protected),
            PathBuf::from(text.replace('\\', "/")),
            PathBuf::from(format!(r"\\?\{text}")),
            PathBuf::from(format!("{text}.")),
            PathBuf::from(format!("{text}::$DATA")),
            folder
                .join("..")
                .join(folder.file_name().unwrap())
                .join(protected.file_name().unwrap()),
        ]);
        match short_name(protected) {
            Some(short) => spellings.push(short),
            None => eprintln!("no short name for {}", protected.display()),
        }
    }
    let new_file = private.join("new.txt");
    spellings.extend([new_file.clone(), other_case(&new_file)]);
    let mut opened = Vec::new();
    for (index, path) in spellings.iter().enumerate() {
        let reply = f.read(&f.worker, path, 100 + index as u64).await;
        eprintln!("{} -> {}", path.display(), code(&reply));
        if reply["isError"] != true
            || matches!(code(&reply), "access_pending" | "access_not_placed")
            || text(&reply).contains("credential")
        {
            opened.push(format!("{}: {reply}", path.display()));
        }
    }
    assert!(opened.is_empty(), "{}", opened.join("\n"));
    assert_eq!(f.fake.calls("consent.request").len(), asked);
}

/// An Approvals version that knows no Windows paths refuses the card. The call
/// ends with that refusal at once, and nothing is left waiting.
#[tokio::test]
async fn windows_card_refused_by_an_older_approvals_ends_the_call() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.fake.state.lock().unwrap().unix_paths_only = true;
    set_hold_budget_for_test(None);
    let reply = f.read(&f.worker, &f.head_root.join("shared.txt"), 1).await;
    assert_eq!(code(&reply), "elicitation_invalid_request", "{reply}");
    assert!(!text(&reply).contains("head-owned contents"));
    assert_eq!(f.fake.calls("consent.request").len(), 1);
    assert!(f.fake.calls("consent.await").is_empty());
    assert!(f.asks().is_empty());
    assert!(f.worker_grants().is_empty());
}

#[test]
fn windows_card_reason_shortens_drive_and_network_paths() {
    let homes = [PathBuf::from(r"C:\Users\zoe")];
    for (path, budget, expected) in [
        (r"c:\users\ZOE\Work\site", 43, r"~\Work\site"),
        (r"C:\Users\zoe", 43, "~"),
        (r"C:\Users\zoe2\site", 43, r"C:\Users\zoe2\site"),
        (r"\\?\D:\Work\site", 43, r"D:\Work\site"),
        (r"D:\Work\one\two\three\site", 20, r"D:\…\two\three\site"),
        (
            r"\\server\share\one\two\three\site",
            28,
            r"\\server\share\…\three\site",
        ),
        (r"\\server\share\one\two\site", 12, r"…\two\site"),
        (r"\\server\share", 43, r"\\server\share"),
    ] {
        assert_eq!(
            scope_reason_path(Path::new(path), &homes, budget),
            expected,
            "{path}"
        );
    }
}

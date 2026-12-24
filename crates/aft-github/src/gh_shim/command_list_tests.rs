use std::cell::Cell;

use super::super::live_owners::{for_root, forget_for_test, FILE_NAME};
use super::super::speech_policy_tests::{Env, RunWithFixture};
use super::*;
use crate::gh_shim_speech::start_view::PROVISIONED_ENV;

const REPO: &str = "example/project";
const OTHER_REPO: &str = "example/other";
const BOT: &str = "agent-one";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn document() -> Value {
    serde_json::from_str(TEXT).unwrap()
}

fn built_in() -> Manifest {
    current().manifest.clone()
}

/// The shortest invocation of a listed command.
fn invocation(tuple: &str) -> Vec<OsString> {
    let mutation = |name: &str| {
        format!(
            "query=mutation($id:ID!){{{name}(input:{{threadId:$id}}){{thread{{id isResolved}}}}}}"
        )
    };
    match tuple {
        "pr enqueue" => os(&["pr", "merge", "7", "--match-head-commit", SHA]),
        "pr merge" => os(&["pr", "merge", "7", "--squash"]),
        "secret set" => os(&["secret", "set", "NAME", "--env", "live"]),
        "variable set" => os(&["variable", "set", "NAME", "--body", "x"]),
        "cache delete" => os(&["cache", "delete", "7"]),
        "graphql resolvereviewthread" | "graphql unresolvereviewthread" => {
            let name = if tuple.contains("unresolve") {
                "unresolveReviewThread"
            } else {
                "resolveReviewThread"
            };
            os(&["api", "graphql", "-f", &mutation(name), "-f", "id=T_1"])
        }
        _ => tuple.split(' ').map(OsString::from).collect(),
    }
}

/// An endpoint each rule matches, with the fields it is sent with.
fn api_invocation(rule: &ApiRule) -> Vec<OsString> {
    let path = match rule.path_glob.as_str() {
        "**" => "/repos/o/r/readme".to_string(),
        glob => glob
            .replacen("/repos/*/*", "/repos/o/r", 1)
            .replace('*', "7"),
    };
    let mut args = os(&["api", "--method", &rule.method, &path]);
    let without_fields = rule.path_glob == "**"
        || rule.method == "DELETE"
        || rule.path_glob == workflow_approval::PATH_GLOB;
    if !without_fields {
        args.extend(os(&["-f", "body=x"]));
    }
    args
}

fn class_of(args: &[OsString], platform: &str) -> Option<(Tier, String)> {
    match classify(args, &built_in(), platform) {
        Classification::Mechanical => Some((Tier::Mechanical, String::new())),
        Classification::Governed { tuple, .. } => Some((Tier::Governed, tuple)),
        Classification::Admin { tuple } => Some((Tier::Admin, tuple)),
        Classification::Unclassified | Classification::Destructive => None,
    }
}

#[test]
fn the_classifier_admits_every_listed_command_in_its_class() {
    let list = built_in();
    let count = |tier| list.tiers[&tier].len();
    assert_eq!(
        (
            count(Tier::Governed),
            count(Tier::Admin),
            count(Tier::Mechanical)
        ),
        (19, 19, 12)
    );
    assert_eq!(
        (
            list.api_rules.len(),
            list.canonicalization.len(),
            list.worker_reads.len()
        ),
        (23, 19, 18)
    );
    for platform in ["macos", "linux", "windows"] {
        for (tier, rows) in &list.tiers {
            for row in rows {
                let class = class_of(&invocation(row.tuple()), platform);
                let expected = match tier {
                    Tier::Mechanical => String::new(),
                    _ => row.tuple().to_string(),
                };
                assert_eq!(class, Some((*tier, expected)), "{}", row.tuple());
            }
        }
        for rule in &list.api_rules {
            let args = api_invocation(rule);
            let class = class_of(&args, platform).map(|(tier, tuple)| {
                let api = tier == Tier::Mechanical || tuple == api_tuple(rule);
                (tier, api)
            });
            assert_eq!(class, Some((rule.tier, true)), "{args:?}");
        }
    }
}

/// The list names its systems. On another one a command must be refused and not
/// become the person's own.
#[test]
fn on_other_systems_every_bot_and_administration_command_is_refused() {
    let list = built_in();
    for tier in [Tier::Governed, Tier::Admin] {
        for row in &list.tiers[&tier] {
            assert_eq!(class_of(&invocation(row.tuple()), "unsupported"), None);
        }
        for rule in list.api_rules.iter().filter(|rule| rule.tier == tier) {
            assert_eq!(class_of(&api_invocation(rule), "unsupported"), None);
        }
    }
}

/// A worker reads through a Unix socket. Windows has none, so the list offers
/// no such read there.
#[test]
fn no_read_of_a_worker_is_offered_on_windows() {
    let list = built_in();
    for row in &list.worker_reads {
        let args = invocation(row.tuple());
        for (platform, offered) in [("macos", true), ("linux", true), ("windows", false)] {
            let platforms = row.platform().iter().any(|name| name == platform);
            assert_eq!(platforms, offered, "{}", row.tuple());
            assert!(offered || !worker_reads::candidate(&args, &list, platform));
        }
    }
}

#[test]
fn without_a_daemon_a_write_is_refused_and_a_read_runs() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = empty_computer();
    owners(&fixture.paths, Some(&[(REPO, BOT)]));
    for provisioned in [None, Some(OsStr::new("1"))] {
        let _provisioned = Env::set(PROVISIONED_ENV, provisioned);
        for repository in [REPO, OTHER_REPO] {
            let (status, native, lines) = run_command(&comment_on(repository));
            assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false));
            assert_eq!(lines.len(), 1);
        }
        let read = os(&["issue", "list", "--repo", REPO]);
        assert_eq!(run_command(&read), (0, true, Vec::new()));
    }
}

/// Every command the classifier knows for bots or the person is in the list, in
/// the class that the newest signed lists gave it.
#[test]
fn no_command_the_classifier_knows_is_missing_from_the_list() {
    let list = built_in();
    let tier = |tuple: &str| list.tier_for_tuple(tuple, "linux");
    let governed = [
        V1_GOVERNED_TUPLES,
        V12_GOVERNED_TUPLES,
        V14_GOVERNED_TUPLES,
        V16_GOVERNED_TUPLES,
        V19_GOVERNED_TUPLES,
        V22_GOVERNED_TUPLES,
        V23_GOVERNED_TUPLES,
        actions_runs::TUPLES,
    ]
    .concat();
    let admin = [
        V1_ADMIN_TUPLES,
        V9_ADMIN_TUPLES,
        V10_ADMIN_TUPLES,
        V11_ADMIN_TUPLES,
        V13_ADMIN_TUPLES,
        V14_OPERATOR_ROW_ADMIN_TUPLES,
        V15_ADMIN_TUPLES,
        V19_ADMIN_TUPLES,
        V22_ADMIN_TUPLES,
        &[
            cache_delete::TUPLE,
            secret_list::TUPLE,
            environment_admin::SECRET_SET,
            "variable set",
        ],
    ]
    .concat();
    for tuple in &governed {
        assert_eq!(tier(tuple), Some(Tier::Governed), "{tuple}");
    }
    // The shim runs no extension, so rows for `gh stack` could never apply.
    let extension = |tuple: &str| tuple.starts_with("stack ");
    assert!(!super::super::native_commands::built_in("stack"));
    let admin = admin.iter().filter(|tuple| !extension(tuple));
    for tuple in admin.filter(|tuple| !governed.contains(tuple)) {
        assert_eq!(tier(tuple), Some(Tier::Admin), "{tuple}");
    }
    assert_eq!(
        list.worker_reads
            .iter()
            .map(TupleDecl::tuple)
            .collect::<Vec<_>>(),
        worker_reads::TUPLES
    );

    let newest = super::super::v23_tests::manifest();
    for (class, rows) in &newest.tiers {
        for row in rows.iter().filter(|row| !extension(row.tuple())) {
            // Later lists moved the commands on workflow runs to the bot.
            let moved = actions_runs::TUPLES.contains(&row.tuple());
            let class = if moved { Tier::Governed } else { *class };
            assert_eq!(tier(row.tuple()), Some(class), "{}", row.tuple());
        }
    }
    for (tuple, shape) in &newest.canonicalization {
        assert_eq!(json!(list.canonicalization[tuple]), json!(shape), "{tuple}");
    }
    for rule in &newest.api_rules {
        assert!(
            list.api_rules
                .iter()
                .any(|own| api_tuple(own) == api_tuple(rule) && own.tier == rule.tier),
            "{}",
            api_tuple(rule)
        );
    }
}

/// The file is public and the same on every computer.
#[test]
fn the_list_has_no_repository_no_login_no_name_and_no_date() {
    let list = document();
    let keys: Vec<_> = list
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut expected = [
        "detectors",
        "tiers",
        "api_rules",
        "canonicalization",
        "worker_reads",
    ];
    let mut keys = keys;
    keys.sort_unstable();
    expected.sort_unstable();
    assert_eq!(keys, expected, "no owners, number, date or signature");
    assert_eq!(
        list["detectors"],
        json!({
            "wrapper_config_dirs": [],
            "credential_env_names": ["GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN"],
        })
    );
    let forbidden = regex::Regex::new(
        r"(?i)cortexkit|alfonso|fonso|\bck|agent_|plexus|prefrontal|operator|ruled|approved by|signed|manifest|@|~|https?:|\d{4}|\bv\d",
    )
    .unwrap();
    assert_eq!(forbidden.find(TEXT).map(|found| found.as_str()), None);
    for rule in list["api_rules"].as_array().unwrap() {
        let glob = rule["path_glob"].as_str().unwrap();
        assert!(glob == "**" || glob.starts_with("/repos/*/*/"), "{glob}");
    }
    for rows in list["tiers"].as_object().unwrap().values() {
        for row in rows.as_array().unwrap() {
            assert!(!row["rationale"].as_str().unwrap().is_empty(), "{row}");
        }
    }
}

/// Write the owners as the daemon leaves them for a shell, and make the daemon
/// of this process read them, as after a start.
fn owners(paths: &StatePaths, rows: Option<&[(&str, &str)]>) {
    let mut file = json!({"format_version": 1});
    if let Some(rows) = rows {
        file["generation"] = json!(0);
        file["repositories"] = rows
            .iter()
            .copied()
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .map(|(repository, agent)| (repository.to_string(), json!(agent)))
            .collect::<Map<_, _>>()
            .into();
    }
    fs::write(paths.root.join(FILE_NAME), file.to_string()).unwrap();
    forget_for_test(&paths.root);
}

/// A computer that never had a signed list or a signing key.
fn empty_computer() -> RunWithFixture {
    let fixture = RunWithFixture::new(&super::super::tests::fixture_manifest());
    fs::remove_dir_all(&fixture.paths.root).unwrap();
    fs::create_dir_all(&fixture.paths.root).unwrap();
    forget_for_test(&fixture.paths.root);
    fixture
}

fn comment_on(repository: &str) -> Vec<OsString> {
    os(&["issue", "comment", "7", "--repo", repository, "--body", "x"])
}

/// Run a command as a shell does: its exit code, whether it reached the real
/// `gh`, and its refusals.
fn run_command(args: &[OsString]) -> (i32, bool, Vec<String>) {
    let (_capture, lines) = capture_refusals_for_test();
    let native = Cell::new(false);
    let status = run_with(
        args,
        |_| {
            native.set(true);
            0
        },
        |_, _, _, _| Ok(None),
    );
    let lines = lines.lock().unwrap().clone();
    (status, native.get(), lines)
}

/// The text with which the shim refuses to send this command as the bot.
fn bot_way(paths: &StatePaths, args: &[OsString]) -> String {
    captured_plan(
        args,
        paths,
        &TargetRepository::from_invocation(args),
        &paths.root,
        unix_seconds(),
    )
    .err()
    .expect("no daemon runs in this test")
    .refusal()
    .reason
}

#[test]
fn an_empty_computer_follows_the_built_in_list_with_the_live_owners() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = empty_computer();
    let paths = &fixture.paths;
    assert!(matches!(
        resolve_manifest(paths, unix_seconds()),
        ManifestResolution::Dormant
    ));
    assert!(capture_speech_policy().unwrap().is_none());

    owners(paths, Some(&[(REPO, BOT)]));
    // The bot's repository only lacks a running daemon here.
    assert_eq!(bot_way(paths, &comment_on(REPO)), "not_r3");
    let (status, native, lines) = run_command(&comment_on(OTHER_REPO));
    assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false));
    assert_eq!(lines, [format!("gh-shim: gh_shim_unbound_target: `issue comment` targets {OTHER_REPO}, which is not a bot-bound repository (no bot is connected to it in Service Connections); bot speech is not possible there, and upstream gh would run it under the operator's own login. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.")]);
    assert_eq!(
        run_command(&os(&["issue", "list", "--repo", OTHER_REPO])),
        (0, true, Vec::new())
    );
    let (policy, bindings, _) = capture_speech_policy().unwrap().unwrap();
    assert!(policy.is_built_in_now() && bindings.is_empty());

    // A list without rows is a full answer: nobody has a bot.
    owners(paths, Some(&[]));
    assert_eq!(bot_way(paths, &comment_on(REPO)), "repository_denied");
    // No list is no answer: any repository may have one.
    owners(paths, None);
    for repository in [REPO, OTHER_REPO] {
        assert_eq!(
            bot_way(paths, &comment_on(repository)),
            "binding_unverifiable"
        );
        let (status, native, lines) = run_command(&comment_on(repository));
        assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false));
        assert!(lines[0].contains(&format!(
            "AFT could not read from Service Connections which bot belongs to {repository}"
        )));
    }
    // Resolving a list never writes the traces of a signed one.
    for path in [
        &paths.manifest,
        &paths.last_valid_manifest,
        &paths.version_high_water,
    ] {
        assert!(!path.exists());
    }
}

/// Without a bot the commands on workflow runs stay the person's: refused as
/// they are, run and audited with the bypass.
#[test]
fn commands_on_workflow_runs_in_a_repository_without_a_bot_stay_the_persons() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = empty_computer();
    let paths = &fixture.paths;
    owners(paths, Some(&[(REPO, BOT)]));
    let cancel = format!("repos/{OTHER_REPO}/actions/runs/123/cancel");
    for (args, command) in [
        (
            os(&["run", "cancel", "123", "--repo", OTHER_REPO]),
            "run cancel",
        ),
        (
            os(&["run", "cancel", "123", "--force", "--repo", OTHER_REPO]),
            "run cancel",
        ),
        (
            os(&["workflow", "run", "ci.yml", "--repo", OTHER_REPO]),
            "workflow run",
        ),
        (os(&["api", "-X", "POST", &cancel]), "api:POST:"),
    ] {
        let (status, native, lines) = run_command(&args);
        assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false), "{args:?}");
        assert!(
            lines[0].starts_with(&format!("gh-shim: gh_shim_unbound_target: `{command}"))
                && lines[0].contains("re-run with GH_SHIM_BYPASS=operator"),
            "{lines:?}"
        );
        assert_eq!(read_bypass_audit(paths).0.unwrap_or_default().len(), 0);

        let _bypass = Env::set("GH_SHIM_BYPASS", Some(OsStr::new("operator")));
        assert_eq!(run_command(&args), (0, true, Vec::new()), "{args:?}");
        let audit = read_bypass_audit(paths).0.unwrap();
        assert_eq!(audit.len(), 1);
        assert!(audit[0]["tuple"].as_str().unwrap().starts_with(command));
        assert_eq!(audit[0]["repository"], OTHER_REPO);
        fs::remove_file(&paths.bypass_audit).unwrap();
    }
}

/// The daemon reads the saved command line again before it sends the request,
/// with the input that the command read. Both readings must agree.
#[test]
fn a_command_on_a_workflow_run_is_read_again_from_its_saved_input() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = empty_computer();
    owners(&fixture.paths, Some(&[(REPO, BOT)]));
    let url = format!("https://github.com/{REPO}/actions/runs/123");
    let dispatches = format!("repos/{REPO}/actions/workflows/ci.yml/dispatches");
    for (args, stdin) in [
        (os(&["run", "cancel", &url]), ""),
        (
            os(&[
                "workflow", "run", "ci.yml", "--ref", "main", "--json", "--repo", REPO,
            ]),
            "{\r\n  \"os\": \"linux\"\r\n}\r\n",
        ),
        (
            os(&["api", "-X", "POST", &dispatches, "--input", "-"]),
            "{\"ref\": \"main\"}",
        ),
    ] {
        let Classification::Governed { tuple, canonical } =
            classify(&args, &built_in(), current_platform())
        else {
            panic!("{args:?} belongs to the bot");
        };
        let version = built_in().manifest_version;
        let mut stdin = io::Cursor::new(stdin);
        let (request, inputs) = crate::gh_shim_speech::invocation::record(|| {
            if is_api_tuple(&tuple) {
                canonicalize_governed_api_from(&args, &tuple, &canonical, version, &mut stdin)
            } else {
                canonicalize_governed_from(&args, &tuple, &canonical, version, &mut stdin)
            }
        });
        let request = attach_invocation(&args, &tuple, request.unwrap(), inputs).unwrap();
        let invocation = request.invocation.clone().unwrap();
        let wire = governed_wire_request(&super::super::v22_tests::rung(), BOT, request);
        let own = snapshot();
        let checked = validate_speech_policy_for(&own, &own, &wire, &invocation, false);
        assert!(checked.is_ok(), "{args:?}: {checked:?}");
        let mut other = wire.clone();
        other["target"] = json!({"run_id": 124});
        assert!(validate_speech_policy_for(&own, &own, &other, &invocation, false).is_err());
    }
}

#[test]
fn a_command_that_only_the_signed_list_allows_is_refused_once_the_built_in_one_decides() {
    let _lock = crate::test_env::process_env_lock();
    let mut signed = super::super::tests::fixture_manifest();
    signed.bindings = BTreeMap::from([(REPO.to_string(), BOT.to_string())]);
    let fixture = RunWithFixture::new(&signed);
    let paths = &fixture.paths;
    let _older = OtherVersionForTest::with("issue comment", None);
    let write = comment_on(REPO);
    assert_eq!(
        bot_way(paths, &write),
        "not_r3",
        "the signed list allows it"
    );

    owners(paths, Some(&[(REPO, BOT)]));
    assert_eq!(bot_way(paths, &write), "not_governed");
    // Also for a shell that started under the signed list, whose start view
    // this fixture writes, and for one that carries no policy.
    for provisioned in [None, Some(OsStr::new("1"))] {
        let _provisioned = Env::set(PROVISIONED_ENV, provisioned);
        let (status, native, lines) = run_command(&write);
        assert_eq!((status, native), (REFUSAL_EXIT_STATUS, false));
        assert!(
            lines[0].contains("is not in AFT's list of GitHub commands for bots"),
            "{lines:?}"
        );
    }

    // A signed list that arrives or breaks meanwhile changes nothing.
    fs::write(&paths.manifest, "damaged").unwrap();
    let list = resolve_manifest(paths, unix_seconds());
    assert!(matches!(&list, ManifestResolution::Active(list) if list.is_built_in()));
    fs::remove_file(paths.root.join(FILE_NAME)).unwrap();
    forget_for_test(&paths.root);
    assert!(matches!(
        resolve_manifest(paths, unix_seconds()),
        ManifestResolution::Regressed { .. }
    ));
}

#[test]
fn a_signed_list_that_changes_during_a_command_stops_it_only_while_it_decides() {
    let _lock = crate::test_env::process_env_lock();
    let signed = super::super::tests::fixture_manifest();
    let fixture = RunWithFixture::new(&signed);
    let paths = &fixture.paths;
    let read = os(&["issue", "list", "--repo", REPO]);
    let run = || {
        let status = run_with(
            &read,
            |_| 0,
            |_, _, _, _| {
                let mut newer = signed.clone();
                newer.issued_at_unix_secs += 1;
                super::super::tests::write_signed_manifest(paths, newer, unix_seconds());
                Ok(None)
            },
        );
        super::super::tests::write_signed_manifest(paths, signed.clone(), unix_seconds());
        status
    };
    owners(paths, Some(&[(REPO, BOT)]));
    assert_eq!(run(), 0);
    fs::remove_file(paths.root.join(FILE_NAME)).unwrap();
    assert_eq!(run(), REFUSAL_EXIT_STATUS);
}

#[test]
fn nothing_a_person_or_agent_reads_names_a_signed_list_while_the_built_in_one_decides() {
    let _lock = crate::test_env::process_env_lock();
    let signed = super::super::tests::fixture_manifest();
    for with_signed_list in [false, true] {
        let fixture = if with_signed_list {
            RunWithFixture::new(&signed)
        } else {
            empty_computer()
        };
        let paths = &fixture.paths;
        owners(paths, Some(&[(REPO, BOT)]));
        let status: Value =
            serde_json::from_str(&render_self_report(paths, false).unwrap()).unwrap();
        assert_eq!(
            status["cached_manifest"],
            json!({
                "version": null,
                "issued_at_unix_secs": null,
                "verified_by_key_id": null,
                "pinned_trust_root_key_id": null,
                "version_error": null,
                "state": "built_in",
                "state_error": null,
                "diagnostics": [],
                "diagnostic_guidance": null,
            })
        );
        let AuthStatusAnswer::Report { text, .. } = answer_auth_status(
            &os(&["auth", "status"]),
            paths,
            unix_seconds(),
            Some(r#"{"github":{"shim":true}}"#),
            || Some(REPO.to_string()),
        ) else {
            panic!("the shim answers while the built-in list decides");
        };
        assert!(text.contains(&format!(
            "\n  - Command list: built into AFT {}\n",
            env!("CARGO_PKG_VERSION")
        )));
        assert!(!text.to_lowercase().contains("manifest"), "{text}");
        assert!(!text.to_lowercase().contains("signed"), "{text}");

        let commands: [&[&str]; 9] = [
            &["issue", "transfer", "7", OTHER_REPO, "--repo", REPO],
            &["label", "create", "x", "--repo", REPO],
            &[
                "api",
                "-X",
                "PATCH",
                "repos/example/project/issues/7",
                "-f",
                "title=x",
            ],
            &[
                "api",
                "-X",
                "PUT",
                "repos/example/project/environments/live/x",
                "-f",
                "a=b",
            ],
            &["secret", "delete", "NAME", "--env", "live", "--repo", REPO],
            &["variable", "delete", "NAME", "--repo", REPO],
            &["cache", "delete", "7", "--repo", REPO],
            &["secret", "list", "--repo", REPO],
            &["pr", "merge", "7", "--repo", REPO],
        ];
        for provisioned in [None, Some(OsStr::new("1"))] {
            let _provisioned = Env::set(PROVISIONED_ENV, provisioned);
            for command in commands {
                let (status, native, lines) = run_command(&os(command));
                assert_eq!(
                    (status, native),
                    (REFUSAL_EXIT_STATUS, false),
                    "{command:?}"
                );
                let line = lines.concat().to_lowercase();
                assert!(!line.is_empty(), "{command:?}");
                assert!(!line.contains("manifest"), "{command:?}: {line}");
                assert!(!line.contains("signed"), "{command:?}: {line}");
            }
        }
    }
}

#[test]
fn the_texts_of_both_lists_are_exact() {
    let mut signed = super::super::tests::fixture_manifest();
    signed.manifest_version = 41;
    let own = built_in();
    let args = os(&["issue", "transfer", "7"]);
    let place = "AFT's list of GitHub commands for bots";
    assert_eq!(texts::undeclared(&args, &signed), "verb \"issue transfer\" is not declared in manifest 41 (output flags such as --json/-q are not the reason); GH_SHIM_BYPASS does not apply to undeclared invocations - this verb needs a manifest declaration");
    assert_eq!(texts::undeclared(&args, &own), format!("verb \"issue transfer\" is not in {place} (output flags such as --json/-q are not the reason); GH_SHIM_BYPASS does not apply to commands that are not in the list"));
    assert_eq!(texts::undeclared_read("secret list", &signed), "read verb \"secret list\" is not declared in manifest 41; ask the operator to update the manifest.");
    assert_eq!(
        texts::undeclared_read("secret list", &own),
        format!("read verb \"secret list\" is not in {place}")
    );
    assert_eq!(
        texts::undeclared_operation("environment secret deletion", &signed),
        "environment secret deletion is not declared in the signed manifest"
    );
    assert_eq!(
        texts::undeclared_operation("environment secret deletion", &own),
        format!("environment secret deletion is not in {place}")
    );
    assert_eq!(texts::undeclared_bot_write(false), "this GitHub command is not declared in the signed manifest (not_governed); ask the operator to update the manifest and start the command again.");
    assert_eq!(
        texts::undeclared_bot_write(true),
        format!("this GitHub command is not in {place} (not_governed).")
    );
    assert_eq!(
        texts::no_bot_route("label create", "ROW", &signed),
        "verb \"label create\" has no bot-speech route in manifest 41; ROW"
    );
    assert_eq!(
        texts::no_bot_route("label create", "ROW", &own),
        "verb \"label create\" has no bot-speech route; ROW"
    );
}

/// Freeze a comment as the shim sends it to the daemon.
fn frozen_comment() -> (Value, crate::gh_shim_speech::invocation::Invocation) {
    let list = super::super::tests::fixture_manifest();
    let args = comment_on(REPO);
    let Classification::Governed { tuple, canonical } = classify(&args, &list, current_platform())
    else {
        panic!("a comment is bot speech");
    };
    let request = canonicalize_governed(&args, &tuple, &canonical, list.manifest_version).unwrap();
    let invocation = request.invocation.clone().unwrap();
    let provenance = RungRecordProvenance {
        image_path: "/aft".into(),
        version: "test".into(),
        repo_key: REPO.into(),
    };
    let rung = RungDetermination::r3(0, 1, &provenance).record;
    (governed_wire_request(&rung, BOT, request), invocation)
}

#[test]
fn a_saved_list_counts_by_its_commands_and_never_by_a_number() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = empty_computer();
    owners(&fixture.paths, Some(&[(REPO, BOT)]));
    let (request, invocation) = frozen_comment();
    let check = |start: &PolicySnapshot| {
        validate_speech_policy_for(start, &snapshot(), &request, &invocation, false)
            .map_err(|error| error.reason)
    };
    let saved = |command: &str, class: Option<&str>| {
        let _version = OtherVersionForTest::with(command, class);
        snapshot()
    };
    let own = snapshot();
    let unrelated = saved("release create", None);
    assert_ne!(own.digest, unrelated.digest);
    assert_eq!(check(&own), Ok(()));
    assert_eq!(
        check(&unrelated),
        Ok(()),
        "another list with the same class"
    );
    // The number means nothing, also in a record of a later version.
    for number in [1, 7, u64::MAX] {
        let mut numbered = unrelated.clone();
        numbered.version = number;
        assert_eq!(check(&numbered), Ok(()));
    }
    let changed = Err("classification_changed".to_string());
    for class in [Some("admin"), None] {
        let stricter = saved("issue comment", class);
        assert_eq!(check(&stricter), changed, "the start did not allow it");
        let _now = OtherVersionForTest::with("issue comment", class);
        assert_eq!(check(&own), changed, "the list in force does not allow it");
    }
    // A later version may name classes of fields and reads this one lacks.
    let mut later = document();
    later["notes"] = json!("x");
    later["worker_reads"] = json!([{"tuple": "issue shout", "platform": ["linux"]}]);
    let bytes = later.to_string().into_bytes();
    let mut later = PolicySnapshot {
        digest: Sha256::digest(&bytes).to_vec(),
        signed_envelope: bytes,
        ..own.clone()
    };
    assert_eq!(check(&later), Ok(()));
    later.signed_envelope.push(b' ');
    assert!(check(&later).is_err(), "changed bytes are no saved list");
}

#[cfg(unix)]
#[test]
fn a_worker_on_an_empty_computer_gets_the_reads_of_its_repositorys_bot() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = empty_computer();
    let source = &fixture.paths;
    let visible = |repository: &str| verified_worker_read_repository(Some(repository));
    assert_eq!(
        visible(REPO).unwrap_err(),
        "worker read relay requires a verified active manifest"
    );
    owners(source, Some(&[(REPO, BOT)]));
    assert_eq!(visible(REPO).unwrap(), REPO);
    assert_eq!(
        visible(OTHER_REPO).unwrap_err(),
        "no bot is connected in Service Connections to the repository this command started in"
    );
    // The daemon's memory counts, also when its directory is gone.
    assert!(for_root(&source.root).view().is_live());
    fs::remove_dir_all(&source.root).unwrap();
    let shell = source.root.parent().unwrap().join("worker");
    seed_worker_state(&shell).unwrap();
    let names: Vec<_> = fs::read_dir(&shell)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, [FILE_NAME], "a worker needs only the owners");
    let shell = StatePaths::from_root(shell);
    let list = resolve_manifest(&shell, unix_seconds())
        .into_manifest()
        .unwrap();
    for platform in ["macos", "linux"] {
        assert!(worker_reads::candidate(
            &os(&["issue", "view", "7"]),
            &list,
            platform
        ));
    }
    assert_eq!(list.bindings[REPO], BOT);
}

/// An older AFT found no signed list and recorded that for this repository. The
/// record is seconds old when the new version starts.
#[test]
fn a_missing_signed_list_recorded_by_an_older_version_does_not_hold() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = empty_computer();
    let paths = &fixture.paths;
    let target = TargetRepository::from_invocation(&comment_on(REPO));
    let provenance = RungRecordProvenance::for_target(&target, &paths.root);
    let now = unix_seconds();
    let record =
        RungDetermination::r2(now, R2Reason::ManifestUnavailable, None, &provenance).record;
    let holds = || live_owners::cached_rung_holds(paths, &record, &target, &paths.root, now);
    assert!(holds());
    owners(paths, Some(&[(REPO, BOT)]));
    assert!(!holds());
}

#[test]
fn a_shell_start_asks_for_the_first_answer_once_a_minute_until_one_comes() {
    use std::time::Instant;
    let temp = tempfile::tempdir().unwrap();
    let owners = for_root(temp.path());
    let now = Instant::now();
    let first = |seconds| owners.describe_first(now + Duration::from_secs(seconds));
    assert!(first(0));
    assert!(!first(59));
    assert!(first(60));
    owners.describe_failed(owners.describe_started());
    assert!(first(120), "a failure is no answer");
    owners.described(owners.describe_started(), false);
    assert!(!first(900), "an answer without the list is one");
    // An updated Service Connections says so itself, and that counts at once.
    owners.described(owners.describe_started(), true);
    assert!(owners.view().is_live());
}

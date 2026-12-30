use super::*;

#[test]
fn native_program_door_managed_gh_routes_before_asking() {
    skip_if_landlock_absent!();
    let fixture = Fixture::new();
    // Keep a door for another program when gh is switched to run inside.
    fixture.executable("added-cli", "exit 0");
    let _state = aft_base::test_env::gh_shim_state_guard();
    let state = PathBuf::from(std::env::var_os("AFT_GH_SHIM_STATE_DIR").unwrap());
    let owners = state.join("gh-live-owners.json");
    fixture
        .ctx
        .update_config(|config| config.sandbox.write_allow.push(state));
    let owner_list = r#"{"format_version":1,"generation":1,"repositories":{"example/bot":"owner"},"unusable":{"example/bot":"disabled"}}"#;
    fs::write(&owners, owner_list).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let decision: Decision = {
        let calls = calls.clone();
        let executable = fixture.path.join("gh");
        Arc::new(move |start, mut connection| {
            let calls = calls.clone();
            let executable = executable.clone();
            Box::pin(async move {
                assert_eq!(start.request.program(), "gh");
                assert_eq!(start.target.unwrap().executable, executable);
                assert!(start.gh_owners.is_some());
                calls.lock().unwrap().push(
                    start
                        .request
                        .arguments()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect::<Vec<_>>(),
                );
                door::send_reply(&mut connection, &Reply::RunInside).await
            })
        })
    };
    fixture.executable(
        "gh",
        r#"
        case "$1 $2" in
            'api repos/example/project') printf 'example/project\n';;
            'variable set')
                test -f "$GH_CONFIG_DIR/config.yml" || exit 80
                IFS= read -r line < "$GH_CONFIG_DIR/config.yml"
                test "$line" = 'aliases: {}' || exit 81
                printf 'snapshot used\n';;
            'secret set')
                test "$GH_PROMPT_DISABLED" = 1 || exit 82
                printf 'quiet upstream read\n' > quiet-ran
                printf 'private stdout\n'; printf 'private stderr\n' >&2;;
            *) printf 'upstream <%s>\n' "$*";;
        esac
    "#,
    );
    let run = |script: &str| {
        let (id, _) = fixture.launch(script, Some(decision.clone()));
        fixture.finish(&id)
    };
    let out = run(
        "command -v gh; gh --shim-version; gh --version; gh pr --help; gh help pr; \
        gh variable delete X -R example/project; printf 'refusal=%s\\n' \"$?\"; \
        gh variable list -R EXAMPLE/PROJECT --env prod",
    );
    assert!(out.contains("startup-image/shims/gh"), "{out}");
    assert!(out.contains("upstream <--version>"), "{out}");
    assert!(out.contains("upstream <pr --help>"), "{out}");
    assert!(out.contains("upstream <help pr>"), "{out}");
    assert!(out.contains("refusal=86"), "{out}");
    assert!(
        out.contains("upstream <variable list --repo github.com/example/project --env prod>"),
        "{out}"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [[
            "variable",
            "list",
            "--repo",
            "github.com/example/project",
            "--env",
            "prod"
        ]]
    );
    calls.lock().unwrap().clear();

    let out = run("GH_SHIM_BYPASS=operator gh variable set X -R example/project --body=test; \
        printf 'operator=%s\\n' \"$?\"; \
        unset AFT_GH_SHIM_ENABLED; export AFT_GH_SHIM_AUTOMATIC=1; \
        gh issue comment -R example/bot 1 --body=test; printf 'bot=%s\\n' \"$?\"; \
        printf dummy | GH_REPO=example/project gh secret set X --env prod -R example/project; printf 'quiet=%s\\n' \"$?\"");
    assert!(out.contains("snapshot used"), "{out}");
    assert!(out.contains("operator=0"), "{out}");
    assert!(out.contains("bot=86"), "{out}");
    assert!(out.contains("quiet=0"), "{out}");
    assert!(fixture.project.join("quiet-ran").is_file(), "{out}");
    assert!(
        !out.contains("private stdout") && !out.contains("private stderr"),
        "{out}"
    );
    assert!(calls.lock().unwrap().is_empty(), "{out}");

    fs::write(&owners, r#"{"format_version":999}"#).unwrap();
    let out = run("gh variable list -R example/project; printf 'unreadable=%s\\n' \"$?\"");
    assert!(out.contains("unreadable=126"), "{out}");
    assert!(
        out.contains("The list of GitHub bots changed before the command could run."),
        "{out}"
    );
    assert!(!out.contains("upstream"), "{out}");
    assert!(calls.lock().unwrap().is_empty(), "{out}");
    fs::write(&owners, owner_list).unwrap();

    fixture.ctx.update_config(|config| {
        config
            .sandbox
            .programs
            .insert("gh".into(), SandboxProgramPolicy::Inside);
    });
    let out = run("command -v gh; gh variable list -R example/project");
    assert!(out.contains("startup-image/shims/gh"), "{out}");
    assert!(
        out.contains("upstream <variable list --repo github.com/example/project>"),
        "{out}"
    );
    assert!(calls.lock().unwrap().is_empty(), "{out}");

    fixture.ctx.update_config(|config| {
        config.sandbox.programs.remove("gh");
        config.github.shim = false;
        config.github.shim_automatic = false;
    });
    let out = run("command -v gh; gh variable list -R example/project");
    assert!(
        out.contains("upstream <variable list -R example/project>"),
        "{out}"
    );
    assert!(!out.contains("startup-image/shims/gh"), "{out}");
    assert!(calls.lock().unwrap().is_empty(), "{out}");
}

use super::*;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

fn asks(name: &str, args: &[&str]) -> bool {
    lookup(name).unwrap().asks_for_call(args)
}

#[test]
fn census_rows_and_second_entries_are_separate() {
    use Group::*;
    assert_eq!(PROGRAMS.len(), 112);
    for (group, count) in [
        (CodeHosts, 3),
        (Clouds, 19),
        (Infrastructure, 13),
        (Hosting, 23),
        (PasswordManagers, 11),
        (Publishing, 12),
        (ContainersAndVms, 16),
        (Mac, 5),
        (Linux, 3),
        (Administrator, 3),
        (Agents, 4),
    ] {
        assert_eq!(
            PROGRAMS.iter().filter(|row| row.group == group).count(),
            count,
            "{group:?}"
        );
    }
    let aliases: Vec<_> = PROGRAMS
        .iter()
        .filter_map(|row| {
            row.alias
                .map(|invocation| (row.primary.name, invocation.name))
        })
        .collect();
    assert_eq!(aliases, [("notarytool", "xcrun")]);
    let mut names = BTreeSet::new();
    for row in PROGRAMS {
        for called in std::iter::once(row.primary.name).chain(row.alias.map(|alias| alias.name)) {
            assert!(names.insert(called), "duplicate invocation {called}");
            assert!(std::ptr::eq(row, lookup(called).unwrap().program));
        }
        let privileged = matches!(row.primary.name, "sudo" | "su" | "doas" | "pkexec");
        assert_eq!(row.privileged, privileged);
        assert_eq!(row.offers_always(), row.group != Publishing && !privileged);
        assert_eq!(
            row.broad.contains(&Broad::AnyFolder),
            row.group == ContainersAndVms || row.primary.name == "systemctl"
        );
        assert_eq!(
            row.broad.contains(&Broad::WholeLogin),
            matches!(row.group, Clouds | Infrastructure)
        );
        assert!(row.broad.len() <= 2);
        for (index, value) in row.broad.iter().enumerate() {
            assert!(!row.broad[..index].contains(value));
        }
        for referenced in row.uses_logins {
            let entry =
                lookup(referenced).unwrap_or_else(|| panic!("unknown login owner {referenced}"));
            assert_eq!(entry.invocation.name, entry.program.primary.name);
            assert_ne!(row.primary.name, *referenced);
            assert!(
                !entry.program.own_logins.is_empty(),
                "no login places for {referenced}"
            );
        }
    }
}

// Examples of execution documented by the programs themselves, including
// lifecycle scripts, external plugins and command dispatchers.
const RUNS_PROJECT_CODE: &[(&str, &str, &str)] = &[
    ("sam", "sam build", "https://docs.aws.amazon.com/serverless-application-model/latest/developerguide/serverless-sam-cli-using-build.html"),
    ("cdk", "cdk --app COMMAND synth", "https://docs.aws.amazon.com/cdk/v2/guide/cli.html#cli-app"),
    ("azd", "azd up (hooks)", "https://learn.microsoft.com/en-us/azure/developer/azure-developer-cli/manage-environment-variables#hooks"),
    ("helm", "Helm plugin platformCommand", "https://helm.sh/docs/topics/plugins/"),
    ("k9s", "K9s plugin command", "https://k9scli.io/topics/plugins/"),
    ("terraform", "local-exec provisioner", "https://developer.hashicorp.com/terraform/language/resources/provisioners/local-exec"),
    ("tofu", "local-exec provisioner", "https://opentofu.org/docs/language/resources/provisioners/local-exec/"),
    ("terragrunt", "before_hook execute", "https://terragrunt.gruntwork.io/docs/features/hooks/"),
    ("pulumi", "local command resource", "https://www.pulumi.com/registry/packages/command/api-docs/local/command/"),
    ("vercel", "vercel build", "https://vercel.com/docs/cli/build"),
    ("wrangler", "custom build command", "https://developers.cloudflare.com/workers/wrangler/custom-builds/"),
    ("netlify", "netlify build", "https://cli.netlify.com/commands/build/"),
    ("fly", "fly deploy --local-only", "https://fly.io/docs/flyctl/deploy/"),
    ("railway", "railway run COMMAND", "https://docs.railway.com/guides/cli"),
    ("firebase", "deployment hooks", "https://firebase.google.com/docs/cli#predeploy_and_postdeploy_hooks"),
    ("supabase", "supabase functions serve", "https://supabase.com/docs/reference/cli/supabase-functions-serve"),
    ("eas", "eas env:exec", "https://docs.expo.dev/eas/cli/#eas-envexec-environment-bash_command"),
    ("shopify", "shopify app dev", "https://shopify.dev/docs/api/shopify-cli/app/app-dev"),
    ("modal", "modal run (local entrypoint)", "https://modal.com/docs/reference/cli/run"),
    ("wandb", "wandb agent (sweep program)", "https://docs.wandb.ai/models/ref/cli/wandb-agent"),
    ("op", "op run -- COMMAND", "https://developer.1password.com/docs/cli/reference/commands/run/"),
    ("pass", "PASSWORD_STORE_ENABLE_EXTENSIONS", "https://www.passwordstore.org/"),
    ("doppler", "doppler run -- COMMAND", "https://docs.doppler.com/docs/cli"),
    ("infisical", "infisical run -- COMMAND", "https://infisical.com/docs/cli/commands/run"),
    ("sops", "sops exec-env and exec-file", "https://github.com/getsops/sops#passing-secrets-to-other-processes"),
    ("ansible-vault", "executable vault password client script", "https://docs.ansible.com/projects/ansible/latest/vault_guide/vault_managing_passwords.html"),
    ("npm", "prepublishOnly / prepare", "https://docs.npmjs.com/cli/v11/using-npm/scripts"),
    ("pnpm", "pnpm publish lifecycle scripts", "https://pnpm.io/cli/publish"),
    ("yarn", "yarn npm publish lifecycle scripts", "https://yarnpkg.com/advanced/lifecycle-scripts"),
    ("bun", "bun publish lifecycle scripts", "https://bun.sh/docs/pm/cli/publish"),
    ("cargo", "cargo publish compiles a package to verify it", "https://doc.rust-lang.org/cargo/commands/cargo-publish.html"),
    ("poetry", "poetry publish --build", "https://python-poetry.org/docs/cli/#publish"),
    ("vsce", "vscode:prepublish scripts", "https://code.visualstudio.com/api/working-with-extensions/publishing-extension"),
    ("ovsx", "ovsx publish packages using vsce", "https://github.com/eclipse/openvsx/tree/master/cli"),
    ("jf", "jf gradle or jf npm launches a build tool", "https://docs.jfrog.com/integrations/docs/jfrog-cli"),
    ("docker", "docker build executes a project's Dockerfile", "https://docs.docker.com/reference/dockerfile/#run"),
    ("docker-compose", "docker compose run COMMAND", "https://docs.docker.com/reference/cli/docker/compose/run/"),
    ("podman", "podman build executes a project's Containerfile", "https://docs.podman.io/en/latest/markdown/podman-build.1.html"),
    ("buildah", "buildah build (also bud) executes a project's Containerfile", "https://github.com/podman-container-tools/buildah/blob/main/docs/buildah-build.1.md"),
    ("buildah", "buildah run executes a command in the working container", "https://github.com/podman-container-tools/buildah/blob/main/docs/buildah-run.1.md"),
    ("nerdctl", "nerdctl build or run", "https://github.com/containerd/nerdctl/blob/main/docs/command-reference.md"),
    ("orb", "orb COMMAND", "https://docs.orbstack.dev/machines/commands"),
    ("limactl", "limactl shell NAME COMMAND", "https://lima-vm.io/docs/reference/limactl_shell/"),
    ("minikube", "minikube image build", "https://minikube.sigs.k8s.io/docs/commands/image/#minikube-image-build"),
    ("vagrant", "Vagrantfile shell provisioner", "https://developer.hashicorp.com/vagrant/docs/provisioning/shell"),
    ("prlctl", "prlctl exec", "https://docs.parallels.com/parallels-desktop-developers-guide/command-line-interface-utility/manage-virtual-machines/prlctl-exec"),
    ("VBoxManage", "VBoxManage guestcontrol run", "https://www.virtualbox.org/manual/ch08.html#vboxmanage-guestcontrol"),
    ("multipass", "multipass exec INSTANCE -- COMMAND", "https://documentation.ubuntu.com/multipass/latest/reference/command-line-interface/exec/"),
    ("fastlane", "Fastfile sh action", "https://docs.fastlane.tools/actions/sh/"),
    ("open", "open an application or open a file with its associated application", "https://www.unix.com/man-page/osx/1/open/"),
    ("claude", "Bash tool and command hooks", "https://code.claude.com/docs/en/hooks"),
    ("codex", "CLI runs project code", "https://developers.openai.com/codex/cli"),
    ("gemini", "run_shell_command tool", "https://geminicli.com/docs/tools/shell/"),
    ("opencode", "Shell tool", "https://opencode.ai/docs/tools/"),
];

#[test]
fn documented_project_code_runners_are_marked() {
    let documented: BTreeSet<_> = RUNS_PROJECT_CODE
        .iter()
        .map(|(name, example, url)| {
            assert!(!example.is_empty() && url.starts_with("https://"));
            *name
        })
        .collect();
    let marked = PROGRAMS
        .iter()
        .filter(|row| row.broad.contains(&Broad::RunsProjectCode))
        .map(|row| row.primary.name)
        .collect();
    assert_eq!(documented, marked);
}

#[test]
fn buildah_only_skips_the_linux_question_without_a_login_when_it_needs_no_namespace() {
    let entry = lookup("buildah").unwrap();
    let decide = |args: &[&str]| {
        entry.login_decision(
            args,
            [],
            Path::new("/repo"),
            cfg!(target_os = "macos"),
            |_| false,
            |_| false,
        )
    };
    // The persistent pre-run hook and its exceptions, including the sshfs names:
    // https://github.com/podman-container-tools/buildah/blob/main/cmd/buildah/main.go
    // https://github.com/podman-container-tools/buildah/blob/main/cmd/buildah/sftp.go
    for args in [
        &["build", "."][..],
        &["bud", "."],
        &["run", "working", "true"],
        &["images"],
        &["unshare", "true"],
        &["--storage-driver", "vfs", "build", "."],
    ] {
        assert!(entry.asks_for_call(args), "{args:?}");
        let expected = if cfg!(target_os = "linux") {
            LoginDecision::Ask
        } else {
            LoginDecision::InsideNoLogin
        };
        assert_eq!(decide(args), expected, "{args:?}");
    }
    for args in [
        &[][..],
        &["help"],
        &["version"],
        &["mount"],
        &["mount-sshfs"],
        &["umount-sshfs"],
        &["--storage-driver=vfs", "mount"],
        &["--debug"],
    ] {
        assert_eq!(decide(args), LoginDecision::InsideNoLogin, "{args:?}");
    }
    assert!(!entry.asks_for_call(&["--help"]));
    assert!(!entry.asks_for_call(&["--version"]));
    // https://github.com/podman-container-tools/buildah/blob/main/docs/buildah-login.1.md
    assert!(entry.is_sign_in(&["login", "example.test"]));
    assert_eq!(decide(&["login", "example.test"]), LoginDecision::Ask);
}

#[test]
fn buildah_uses_the_documented_registry_login_and_environment() {
    let program = lookup("buildah").unwrap().program;
    let names = |key: &str| match key {
        "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
        "XDG_CONFIG_HOME" => Some("/home/user/conf".into()),
        "REGISTRY_AUTH_FILE" => Some("auth.json".into()),
        _ => None,
    };
    let paths: BTreeSet<_> = program
        .login_places()
        .flat_map(|place| {
            place.locations().flat_map(|location| {
                location.paths(Path::new("/home/user"), Path::new("/repo"), names)
            })
        })
        .collect();
    // Login man page: default runtime path and REGISTRY_AUTH_FILE override.
    // https://github.com/podman-container-tools/buildah/blob/main/docs/buildah-login.1.md
    assert!(paths.contains(Path::new("/run/user/1000/containers/auth.json")));
    assert!(paths.contains(Path::new("/repo/auth.json")));
    assert_eq!(
        program.pointing_kind("REGISTRY_AUTH_FILE"),
        Some(PointingKind::Path)
    );
    let entry = lookup("buildah").unwrap();
    let pointed = |closed| {
        entry.login_decision(
            &["build", "."],
            [("REGISTRY_AUTH_FILE", Some(OsStr::new("auth.json")))],
            Path::new("/repo"),
            cfg!(target_os = "macos"),
            |path| closed && path == Path::new("/repo/auth.json"),
            |_| false,
        )
    };
    assert_eq!(pointed(true), LoginDecision::AskWithPointers);
    assert_eq!(pointed(false), LoginDecision::InsidePointing);
    // The credential lookup also checks containers/auth.json and Docker's auth file.
    // https://github.com/containers/image/blob/main/docs/containers-auth.json.5.md
    assert!(paths.contains(Path::new("/home/user/.config/containers/auth.json")));
    assert!(paths.contains(Path::new("/home/user/conf/containers/auth.json")));
    assert!(paths.contains(Path::new("/home/user/.docker/config.json")));
    // https://github.com/podman-container-tools/buildah/blob/main/docs/buildah-build.1.md (--isolation)
    assert!(program.env.is_choosing("BUILDAH_ISOLATION"));
    // https://github.com/podman-container-tools/buildah/blob/main/docs/buildah.1.md (--storage-driver)
    assert!(program.env.is_choosing("STORAGE_DRIVER"));
}

#[test]
fn harmless_calls_do_not_ask_even_with_a_login_or_socket() {
    for row in PROGRAMS {
        for args in [
            &["--version"][..],
            &["-V"],
            &["--help"],
            &["-h"],
            &["help"],
            &["completion"],
            &["completions", "zsh"],
        ] {
            assert!(
                !asks(row.primary.name, args),
                "{} {args:?}",
                row.primary.name
            );
        }
    }
    assert!(!asks("vercel", &["version"]));
    assert!(asks("docker", &["version"]));
    assert!(asks("podman", &["version"]));
    assert!(asks("vercel", &["login", "--help"]));
}

#[test]
fn publishing_uses_the_subcommand_not_its_arguments() {
    for (name, args) in [
        ("cargo", &["test", "--lib", "login"][..]),
        ("cargo", &["test", "-p", "auth", "token"]),
        ("cargo", &["--config", "name=foo", "test", "login"]),
        ("npm", &["test", "--", "-t", "login"]),
        ("npm", &["run", "login"]),
        ("npm", &["--prefix", "publish", "test"]),
        ("pnpm", &["run", "e2e", "--grep", "publish"]),
        ("pnpm", &["--filter=publish", "build"]),
        ("yarn", &["workspace", "publish", "run", "publish"]),
        ("bun", &["run", "publish"]),
        ("uv", &["--no-cache", "run", "publish"]),
        ("poetry", &["run", "publish"]),
        ("twine", &["check", "upload"]),
        ("gem", &["install", "owner"]),
    ] {
        assert!(!asks(name, args), "{name} {args:?}");
    }
    for (name, args) in [
        ("npm", &["--prefix", "web", "publish"][..]),
        ("npm", &["--prefix=web", "pub"]),
        ("npm", &["author", "add", "person", "package"]),
        ("npm", &["dist-tags", "add", "pkg", "stable"]),
        ("npm", &["-wweb", "unpublish"]),
        ("pnpm", &["--filter", "app", "publish"]),
        ("pnpm", &["-Cweb", "dist-tag"]),
        ("yarn", &["npm", "publish"]),
        ("yarn", &["workspace", "web", "npm", "login"]),
        ("yarn", &["workspace", "web", "publish"]),
        ("bun", &["pm", "whoami"]),
        ("bun", &["--cwd", "web", "publish"]),
        ("cargo", &["+nightly", "publish"]),
        ("cargo", &["-vv", "--config=name=foo", "login"]),
        ("uv", &["--directory", "web", "publish"]),
        ("poetry", &["-C", "web", "publish"]),
        ("gem", &["signin"]),
        ("gem", &["push", "pkg.gem"]),
        ("twine", &["upload", "dist/example.whl"]),
        ("vsce", &["package"]),
        ("ovsx", &["publish"]),
        ("jf", &["config", "add"]),
    ] {
        assert!(asks(name, args), "{name} {args:?}");
    }
}

#[test]
fn unknown_options_make_only_rules_look_for_asking_words() {
    assert!(!asks("npm", &["--unknown-option", "test"]));
    assert!(asks("npm", &["--unknown-option", "test", "login"]));
    assert!(asks("systemctl", &["--unknown-option", "status"]));
    assert!(asks("gcloud", &["--unknown-option", "auth", "login"]));
}

#[test]
fn codesign_and_xcrun_distinguish_what_the_command_starts() {
    for args in [
        &["-s", "-"][..],
        &["-s-"],
        &["-fs", "-"],
        &["--sign", "-"],
        &["--sign=-", "app"],
        &["--display", "app"],
        &["-iScript", "app"],
        &["--identifier", "-sign", "app"],
        &["--", "-sign"],
    ] {
        assert!(!asks("codesign", args), "{args:?}");
    }
    for args in [
        &["-fs", "ID", "app"][..],
        &["-fsID", "app"],
        &["--sign=ID", "app"],
        &["-s-", "--sign=ID", "app"],
    ] {
        assert!(asks("codesign", args), "{args:?}");
    }
    assert!(!asks("xcrun", &["--find", "clang"]));
    assert!(!asks("xcrun", &["--find", "notarytool"]));
    assert!(!asks("xcrun", &["clang", "notarytool"]));
    assert!(asks("xcrun", &["--sdk", "macosx", "notarytool", "submit"]));
    assert!(asks("xcrun", &["altool", "--upload-app"]));
    assert!(asks("notarytool", &["submit"]));
}

#[test]
fn systemctl_only_exempts_read_commands_and_sops_and_age_need_decryption() {
    for command in ["status", "show", "cat", "list-unit-files", "is-active"] {
        assert!(!asks(
            "systemctl",
            &["--user", "--type", "service", command, "start"]
        ));
    }
    assert!(asks("systemctl", &["-Hremote", "start", "status"]));
    assert!(!asks(
        "sops",
        &["--config", "rules.yml", "encrypt", "app.yml"]
    ));
    assert!(!asks("sops", &["-e", "app.yml"]));
    assert!(asks("sops", &["decrypt", "app.yml"]));
    assert!(asks("sops", &["-d", "app.yml"]));
    assert!(asks("sops", &["app.yml"]));
    assert!(asks("sops", &["edit", "app.yml"]));
    assert!(asks("sops", &["exec-env", "app.yml", "script"]));
    assert!(!asks("age", &["-r", "recipient", "app.yml"]));
    assert!(!asks("age", &["--", "-d"]));
    assert!(!asks("age", &["-o", "-d", "app.yml"]));
    assert!(asks("age", &["-i", "identity", "--decrypt", "app.age"]));
    assert!(asks(
        "age",
        &["-identity", "identity", "-decrypt", "app.age"]
    ));
    assert!(asks("age", &["-d=true", "app.age"]));
    assert!(!asks("age", &["-d", "--decrypt=false", "app.age"]));
}

#[test]
fn login_places_have_upstream_sources_and_only_name_account_locations() {
    let home = Path::new("/account");
    let project = Path::new("/project");
    for row in PROGRAMS {
        for place in row.own_logins {
            assert!(
                place.source.starts_with("https://"),
                "{}: {place:?}",
                row.primary.name
            );
            assert_eq!(place.default.base, LocationBase::Home);
            assert!(!place.default.path.is_empty());
            assert!(Path::new(place.default.path)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))));
            for loc in place.locations() {
                assert!(loc
                    .paths(home, project, |_| None)
                    .iter()
                    .all(|path| path.starts_with(home)));
            }
        }
    }
    let logins = PROGRAMS
        .iter()
        .flat_map(|row| row.own_logins)
        .map(|p| p.default.path)
        .collect::<BTreeSet<_>>();
    for open in [
        ".docker",
        ".docker/daemon.json",
        ".m2/settings.xml",
        ".gradle/gradle.properties",
        ".bundle/config",
        ".composer/config.json",
        ".nuget/NuGet/NuGet.Config",
    ] {
        assert!(
            !logins
                .iter()
                .any(|closed| Path::new(open).starts_with(closed)),
            "{open}"
        );
    }
    let docker = lookup("docker").unwrap().program;
    let path = docker.own_logins[0].overrides[0].paths(home, project, |key| {
        (key == "DOCKER_CONFIG").then(|| "docker-state".into())
    });
    assert_eq!(path, [project.join("docker-state/config.json")]);
    let vercel = lookup("vercel").unwrap().program;
    assert!(vercel
        .own_logins
        .iter()
        .any(|p| p.default.path == ".local/share/com.vercel.cli/auth.json"));
}

#[test]
fn credential_file_overrides_resolve_to_files_not_directories() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("credentials");
    std::fs::write(&file, "test fixture").unwrap();
    for (program, name) in [
        ("aws", "AWS_SHARED_CREDENTIALS_FILE"),
        ("kubectl", "KUBECONFIG"),
    ] {
        let paths: Vec<_> = lookup(program)
            .unwrap()
            .program
            .login_places()
            .flat_map(LoginPlace::locations)
            .flat_map(|loc| {
                loc.paths(temp.path(), temp.path(), |key| {
                    (key == name).then(|| "credentials".into())
                })
            })
            .filter(|path| path.is_file())
            .collect();
        assert_eq!(paths, [file.clone()], "{name}");
    }
}

#[test]
fn no_login_skips_only_when_a_listed_login_would_be_required() {
    let skipped = |name, args: &[&str], macos, existing: &[&str]| {
        lookup(name)
            .unwrap()
            .skip_without_login(args, macos, |place| existing.contains(&place.default.path))
    };
    assert!(skipped("netlify", &["deploy"], false, &[]));
    assert!(!skipped("netlify", &["login"], false, &[]));
    assert!(!skipped(
        "netlify",
        &["deploy"],
        false,
        &[".config/netlify/config.json"]
    ));
    assert!(!skipped("vercel", &["deploy"], false, &[]));
    assert!(skipped("terraform", &["plan"], false, &[]));
    assert!(!skipped(
        "terraform",
        &["plan"],
        false,
        &[".aws/credentials"]
    ));
    assert!(!skipped(
        "tofu",
        &["plan"],
        false,
        &[".config/gcloud/credentials.db"]
    ));
    assert!(!skipped(
        "pulumi",
        &["preview"],
        false,
        &[".azure/msal_token_cache.json"]
    ));
    for name in ["helm", "k9s", "flux", "argocd", "oc"] {
        assert!(skipped(name, &["get"], false, &[]), "{name}");
        assert!(!skipped(name, &["get"], false, &[".kube/config"]), "{name}");
    }
    assert!(skipped(
        "gcloud",
        &["--project", "auth", "compute", "login"],
        false,
        &[]
    ));
    assert!(!skipped(
        "gcloud",
        &["--project", "a", "auth", "application-default", "login"],
        false,
        &[]
    ));
    assert!(!skipped("docker", &["ps"], false, &[]));
    assert!(!skipped("colima", &["start"], false, &[]));
    assert!(!skipped("doas", &["id"], false, &[]));
    assert!(!skipped("claude", &["-p", "show"], true, &[]));
    assert!(skipped("claude", &["-p", "show"], false, &[]));
    assert!(!skipped("supabase", &["link"], false, &[]));
}

#[test]
fn carrying_names_precede_all_pointer_and_login_checks() {
    let entry = lookup("terraform").unwrap();
    let decision = entry.login_decision(
        &["apply"],
        [
            ("AWS_CONFIG_FILE", Some(OsStr::new("/closed/aws-config"))),
            ("TF_VAR_env", None),
        ],
        Path::new("/project"),
        false,
        |_| panic!("a carrying name makes all pointer checks unnecessary"),
        |_| panic!("a carrying name makes all login checks unnecessary"),
    );
    assert_eq!(decision, LoginDecision::InsideCarrying);
    let vercel = lookup("vercel").unwrap();
    let cwd = Path::new("/project");
    assert_eq!(
        vercel.login_decision(
            &["deploy"],
            [("VERCEL_TOKEN", Some(OsStr::new("")))],
            cwd,
            false,
            |_| false,
            |_| true
        ),
        LoginDecision::InsideCarrying
    );
    // The start had VERCEL_TOKEN, but a removal is not a set name.
    assert_eq!(
        vercel.login_decision(&["deploy"], [], cwd, false, |_| false, |_| true),
        LoginDecision::Ask
    );
    assert_eq!(
        lookup("netlify").unwrap().login_decision(
            &["deploy"],
            [],
            cwd,
            false,
            |_| false,
            |_| false
        ),
        LoginDecision::InsideNoLogin
    );
    assert!(entry.program.env.is_choosing("AWS_PROFILE"));
    assert!(entry.program.env.is_choosing("TF_WORKSPACE"));
    assert!(!entry.program.env.is_choosing("AWS_SECRET_ACCESS_KEY"));
}

#[test]
fn a_command_setting_an_xdg_directory_does_not_fall_back_to_the_default_login() {
    let vercel = lookup("vercel").unwrap();
    assert_eq!(
        vercel.program.pointing_kind("XDG_DATA_HOME"),
        Some(PointingKind::Path)
    );
    assert_eq!(
        lookup("codex").unwrap().program.pointing_kind("CODEX_HOME"),
        None
    );
    let decision = vercel.login_decision(
        &["deploy"],
        [("XDG_DATA_HOME", Some(OsStr::new("state")))],
        Path::new("/project"),
        false,
        |_| false,
        |_| panic!("the pointing name decides even when the default login exists"),
    );
    assert_eq!(decision, LoginDecision::InsidePointing);
}

#[test]
#[cfg(unix)]
fn every_pointing_value_must_name_a_closed_existing_target() {
    let entry = lookup("aws").unwrap();
    let cwd = Path::new("/project");
    let closed =
        |p: &Path| p == Path::new("/closed/config") || p == Path::new("/closed/credentials");
    for (config, credentials, expected) in [
        (
            "/closed/config",
            "/closed/credentials",
            LoginDecision::AskWithPointers,
        ),
        (
            "/closed/config",
            "credentials",
            LoginDecision::InsidePointing,
        ),
        (
            "config",
            "/closed/credentials",
            LoginDecision::InsidePointing,
        ),
        (
            "/closed/config",
            "/closed/missing",
            LoginDecision::InsidePointing,
        ),
        ("", "/closed/credentials", LoginDecision::InsidePointing),
    ] {
        let names = [
            ("AWS_CONFIG_FILE", Some(OsStr::new(config))),
            ("AWS_SHARED_CREDENTIALS_FILE", Some(OsStr::new(credentials))),
        ];
        assert_eq!(
            entry.login_decision(&["sts"], names, cwd, false, closed, |_| panic!(
                "L4 already decided this call"
            )),
            expected
        );
    }
    let kube = lookup("kubectl").unwrap().program.env;
    let check_kube = |value: &OsStr| kube.decide([("KUBECONFIG", Some(value))], cwd, closed);
    let list = |a, b| std::env::join_paths([a, b]).unwrap();
    assert_eq!(
        check_kube(&list("/closed/config", "/closed/credentials")),
        EnvironmentDecision::AskWithPointers
    );
    assert_eq!(
        check_kube(&list("/closed/config", "project-config")),
        EnvironmentDecision::InsidePointing
    );
    assert_eq!(
        check_kube(&list("/closed/config", "")),
        EnvironmentDecision::InsidePointing
    );
    assert_eq!(
        check_kube(OsStr::new("/closed/missing")),
        EnvironmentDecision::InsidePointing
    );
    assert_eq!(
        kube.decide([("KUBECONFIG", None)], cwd, closed),
        EnvironmentDecision::InsidePointing
    );
    assert_eq!(
        kube.decide([], cwd, closed),
        EnvironmentDecision::NoOverride
    );
    assert_eq!(
        kube.decide([("KUBECONFIG", Some(OsStr::new("relative")))], cwd, |p| p
            == cwd.join("relative")),
        EnvironmentDecision::AskWithPointers
    );
}

#[test]
#[cfg(unix)]
fn endpoint_pointers_distinguish_ssh_unix_and_network_addresses() {
    let env = lookup("docker").unwrap().program.env;
    for (endpoint, answer) in [
        ("ssh://build-host", EnvironmentDecision::AskWithPointers),
        (
            "ssh://deploy@build-host:22",
            EnvironmentDecision::AskWithPointers,
        ),
        ("ssh://", EnvironmentDecision::InsidePointing),
        ("ssh:///file", EnvironmentDecision::InsidePointing),
        ("tcp://build-host:2376", EnvironmentDecision::InsidePointing),
        ("https://build-host", EnvironmentDecision::InsidePointing),
        (
            "unix:///missing/docker.sock",
            EnvironmentDecision::InsidePointing,
        ),
        (
            "unix:///closed/docker.sock",
            EnvironmentDecision::AskWithPointers,
        ),
        ("/closed/docker.sock", EnvironmentDecision::AskWithPointers),
        ("", EnvironmentDecision::InsidePointing),
    ] {
        assert_eq!(
            env.decide(
                [("DOCKER_HOST", Some(OsStr::new(endpoint)))],
                Path::new("/project"),
                |p| p == Path::new("/closed/docker.sock")
            ),
            answer,
            "{endpoint}"
        );
    }
    assert!(lookup("docker").unwrap().program.service_places.iter().any(|place| {
        matches!(place, ServicePlace::Socket(loc) if loc.base == LocationBase::UnixEndpoint("DOCKER_HOST"))
    }));
}

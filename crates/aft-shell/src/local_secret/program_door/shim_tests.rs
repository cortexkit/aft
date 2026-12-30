use super::*;
use crate::config::SandboxMode;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn executable(path: &Path, contents: &[u8]) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn path_cache_refreshes_a_miss_and_a_hit_with_the_same_path() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    let target = bin.join("vercel");
    let lookup = || search_path::programs_on_path(bin.as_os_str(), root.path(), ["vercel"]);
    assert!(lookup().is_empty());
    fs::create_dir(&bin).unwrap();
    assert!(lookup().is_empty());
    // Tick the clock even on filesystems whose directory stamps are coarse.
    let tick = || std::thread::sleep(std::time::Duration::from_millis(20));
    tick();
    executable(&target, b"#!/bin/sh\nexit 0\n");
    assert_eq!(lookup().get("vercel"), Some(&target));
    tick();
    fs::remove_file(target).unwrap();
    assert!(lookup().is_empty());
}

#[test]
fn path_cache_refreshes_a_hit_that_loses_execute_permission() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let preferred = first.path().join("vercel");
    let fallback = second.path().join("vercel");
    for file in [&preferred, &fallback] {
        executable(file, b"#!/bin/sh\nexit 0\n");
    }
    let path = std::env::join_paths([first.path(), second.path()]).unwrap();
    let lookup = || search_path::programs_on_path(&path, first.path(), ["vercel"]);
    assert_eq!(lookup().get("vercel"), Some(&preferred));

    fs::set_permissions(&preferred, fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(lookup().get("vercel"), Some(&fallback));
}

#[test]
fn path_cache_discards_a_hit_with_a_removed_symlink_target() {
    let bin = tempfile::tempdir().unwrap();
    let outside_path = tempfile::tempdir().unwrap();
    let target = outside_path.path().join("real-vercel");
    let link = bin.path().join("vercel");
    executable(&target, b"#!/bin/sh\nexit 0\n");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let lookup = || search_path::programs_on_path(bin.path().as_os_str(), bin.path(), ["vercel"]);
    assert_eq!(lookup().get("vercel"), Some(&link));

    fs::remove_file(target).unwrap();

    assert!(lookup().is_empty());
}

#[test]
fn relative_and_blank_path_entries_use_the_launch_directory_without_caching() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for root in [&a, &b] {
        fs::create_dir(root.path().join("bin")).unwrap();
        executable(&root.path().join("bin/cargo"), b"#! /bin/sh\n");
        executable(&root.path().join("npm"), b"#! /bin/sh\n");
    }
    let lookup =
        |cwd: &Path| search_path::programs_on_path(OsStr::new("bin:"), cwd, ["cargo", "npm"]);
    for root in [&a, &b] {
        assert_eq!(lookup(root.path())["cargo"], root.path().join("bin/cargo"));
        assert_eq!(lookup(root.path())["npm"], root.path().join("npm"));
    }
}

#[test]
fn front_policy_only_removes_calls_to_its_primary_and_explicit_alias_wins() {
    let xcrun = asked_programs::lookup("xcrun").unwrap();
    let mut policies = BTreeMap::from([("notarytool".into(), Inside)]);
    let word = shim_policy::suppressed_word(xcrun, &policies);
    assert_eq!(word, Some("notarytool"));
    let asks = |args: &[&str], policies: &_| shim_policy::should_ask("xcrun", args, policies);
    assert!(!asks(
        &["--sdk", "macosx", "notarytool", "upload"],
        &policies
    ));
    assert!(asks(
        &["--sdk", "notarytool", "altool", "upload"],
        &policies
    ));
    assert!(!asks(&["--unknown", "notarytool"], &policies));
    assert!(asks(&["altool", "notarytool"], &policies));
    policies.insert("xcrun".into(), Ask);
    assert!(asks(&["notarytool", "upload"], &policies));
    assert!(asks(&["altool", "upload"], &policies));
    policies.insert("xcrun".into(), Inside);
    assert!(!asks(&["notarytool", "upload"], &policies));
    assert!(!asks(&["altool", "upload"], &policies));
}

#[test]
fn only_installed_invocations_get_shims_and_open_serves_only_sudo() {
    let root = tempfile::tempdir().unwrap();
    for name in ["xcrun", "gh", "vercel", "added-cli"] {
        executable(&root.path().join(name), b"#!/bin/sh\nexit 0\n");
    }
    let stamp = serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": "shim-test", "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap();
    let scope = crate::secret::SecretScope::from_stamp(&stamp);
    let _scope = crate::secret::call_context::SecretScopeGuard::install(Some(Ok((
        crate::secret::CallScopes {
            authorization: scope.clone(),
            lifetime: scope,
        },
        crate::secret::EligibilityForm::DirectHead,
    ))));
    let env = Environment::from([("PATH".into(), root.path().into())]);
    let mut policies = BTreeMap::from([("vercel".into(), Inside), ("added-cli".into(), Ask)]);
    let discover_with = |level, policies: &_| {
        discover(
            &EligibleDoor::for_call(level, false, false, false).unwrap(),
            "shim-inventory-test",
            policies,
            root.path(),
            &env,
        )
    };
    let mut programs = discover_with(SandboxMode::Standard, &policies);
    programs.remove("sudo");
    assert_eq!(
        programs.keys().map(String::as_str).collect::<Vec<_>>(),
        ["added-cli", "xcrun"]
    );
    assert!(shim_policy::should_ask("added-cli", &["deploy"], &policies));
    assert!(!shim_policy::should_ask(
        "added-cli",
        &["--help"],
        &policies
    ));
    assert!(discover_with(SandboxMode::Off, &policies)
        .keys()
        .all(|name| name == "sudo"));
    policies.insert("xcrun".into(), Inside);
    assert!(!discover_with(SandboxMode::Standard, &policies).contains_key("xcrun"));
}

#[test]
fn fast_scripts_only_start_the_client_for_possible_asking_words() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real with a 'quote");
    let client = root.path().join("client");
    let wrapper = root.path().join("wrapper");
    executable(&real, b"#!/bin/sh\nprintf '%s\\n' real \"$@\"\n");
    executable(&client, b"#!/bin/sh\nprintf '%s\\n' client \"$@\"\n");
    let check = |program, suppressed, args: &[&str], target| {
        let entry = asked_programs::lookup(program).unwrap();
        executable(
            &wrapper,
            &shim_script::script(entry, suppressed, &real, &shim_script::exec(&client, &[])),
        );
        let out = Command::new(&wrapper).args(args).output().unwrap();
        assert!(out.status.success(), "{program} {args:?}: {out:?}");
        let actual = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            std::iter::once(target)
                .chain(args.iter().copied())
                .collect::<Vec<_>>(),
            "{program} {args:?}"
        );
    };
    for (name, direct, maybe) in [
        ("npm", &["install"][..], &["--prefix", "web", "publish"][..]),
        ("pnpm", &["install"], &["publish"]),
        (
            "yarn",
            &["install"],
            &["workspace", "web", "npm", "publish"],
        ),
        ("bun", &["install"], &["publish"]),
        ("cargo", &["build"], &["+nightly", "publish"]),
        ("uv", &["sync"], &["publish"]),
        ("xcrun", &["clang"], &["notarytool", "submit"]),
    ] {
        check(name, None, direct, "real");
        check(name, None, maybe, "client");
    }
    check("npm", None, &["run", "login"], "client");
    check(
        "xcrun",
        Some("notarytool"),
        &["notarytool", "submit"],
        "real",
    );
    check("xcrun", Some("notarytool"), &["altool", "submit"], "client");
    for args in [
        &["-v", "file"][..],
        &["-s", "-"],
        &["-s-"],
        &["-fs", "-"],
        &["--sign", "-"],
        &["--sign=-"],
    ] {
        check("codesign", None, args, "real");
    }
    for args in [
        &["--sign", "developer"][..],
        &["-fsdeveloper"],
        &["-s"],
        &["-s-", "--sign=-"],
        &["-s-", "--sign", "developer"],
    ] {
        check("codesign", None, args, "client");
    }
}

#[test]
fn shims_keep_the_task_image_when_the_original_aft_is_replaced() {
    let root = tempfile::tempdir().unwrap();
    let task_io = root.path().join("io");
    let original = root.path().join("original");
    let update = root.path().join("update");
    executable(&original, b"#!/bin/sh\nprintf old\n");
    executable(&update, b"#!/bin/sh\nprintf new\n");
    #[cfg(target_os = "macos")]
    {
        // The normal launch retains the task executable before installing scripts.
        let image = task_executable(&task_io);
        fs::create_dir_all(image.parent().unwrap()).unwrap();
        executable(&image, b"#!/bin/sh\nprintf old\n");
    }
    let targets = ["cargo", "vercel"]
        .into_iter()
        .map(|name| (name.into(), PathBuf::from("/bin/true")))
        .collect();
    let mut env = Environment::new();
    prepend_to_path(&task_io, &mut env).unwrap();
    install(
        &task_io,
        &original,
        Path::new("/unavailable"),
        &targets,
        &BTreeMap::new(),
        root.path(),
        &env,
        &BTreeSet::new(),
        false,
    )
    .unwrap();
    fs::rename(update, &original).unwrap();
    assert_eq!(Command::new(original).output().unwrap().stdout, b"new");
    let shims = task_io.join(TASK_IMAGE_DIR).join(SHIMS);
    assert_eq!(
        Command::new(shims.join("vercel")).output().unwrap().stdout,
        b"old"
    );
    assert_eq!(
        Command::new(shims.join("cargo"))
            .arg("publish")
            .output()
            .unwrap()
            .stdout,
        b"old"
    );
}

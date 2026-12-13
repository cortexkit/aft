use super::*;

use super::git_policy_cache_fixture::*;
#[test]
fn git_policy_cache_is_bounded_and_evicts_least_recent_entries() {
    fn key(index: usize) -> GitPolicyCacheKey {
        GitPolicyCacheKey {
            worktree: PathBuf::from(format!("worktree-{index}")),
            git_dir: PathBuf::from(format!("git-{index}")),
            common_dir: PathBuf::from(format!("common-{index}")),
            environment: Vec::new(),
            worker: false,
        }
    }

    fn value() -> CachedGitPolicy {
        CachedGitPolicy {
            policy: GitPolicy {
                read_roots: Vec::new(),
                hooks: Vec::new(),
                linked: None,
                configured_paths: Vec::new(),
                metadata_allow: Vec::new(),
                answers: None,
            },
            inputs: GitPolicyInputs::filesystem_only(),
        }
    }

    let mut cache = GitPolicyCache::new();
    for index in 0..=256 {
        cache.insert(key(index), value());
    }
    assert_eq!(cache.entries.len(), 256);
    assert!(cache.entries.contains_key(&key(256)));
    assert!(!cache.entries.contains_key(&key(0)));

    assert!(cache.get(&key(1)).is_some());
    cache.insert(key(257), value());
    assert!(cache.entries.contains_key(&key(1)));
    assert!(!cache.entries.contains_key(&key(2)));
}

#[test]
fn git_policy_cache_second_spawn_uses_zero_git_queries() {
    let fixture = Fixture::new();
    let (first, cold) = fixture.resolve();
    assert!(cold > 0);
    let (second, warm) = fixture.resolve();
    assert_eq!(second.hooks, first.hooks);
    assert_eq!(warm, 0, "unchanged policy must not spawn git");
}

#[test]
fn git_policy_cache_cold_worker_batches_scope_queries() {
    let fixture = Fixture::new();
    let (_, cold) = fixture.resolve();
    assert!(cold <= 10, "cold worker policy used {cold} Git helpers");
    assert_eq!(fixture.resolve().1, 0);
    assert_eq!(
        fixture.state(|state| (state.hits, state.misses, state.uncached)),
        (1, 1, 0)
    );
    fixture.hooks("changed-hooks");
    let (policy, changed) = fixture.resolve();
    assert!(changed > 0);
    assert_eq!(policy.hooks, vec![fixture.root.join("changed-hooks")]);
    assert_eq!(
        fixture.state(|state| (state.hits, state.misses, state.uncached)),
        (1, 2, 0)
    );
}

#[test]
fn git_policy_cache_denies_reuse_validated_repository_reads() {
    let fixture = Fixture::new();
    let (policy, _) = fixture.resolve();
    let before = fixture.state(|state| state.calls);
    checkout_control_denies(&fixture.root, &policy).unwrap();
    assert_eq!(
        fixture.state(|state| state.calls),
        before,
        "an unset worker setting is answered from the validated resolution"
    );

    // An edit after resolution, consumed with the same policy and no new
    // resolution, must still reach the denies as a fresh Git read would.
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str("[mason]\noriginalHooksPath = new-original\n");
    std::fs::write(config, contents).unwrap();
    let before = fixture.state(|state| state.calls);
    let denies = checkout_control_denies(&fixture.root, &policy).unwrap();
    assert!(denies.contains(&fixture.root.join("new-original")));
    assert!(fixture.state(|state| state.calls) > before);

    let (changed, calls) = fixture.resolve();
    assert!(
        calls > 0,
        "creating an absent policy setting must invalidate the entry"
    );
    let before = fixture.state(|state| state.calls);
    let denies = checkout_control_denies(&fixture.root, &changed).unwrap();
    assert!(denies.contains(&fixture.root.join("new-original")));
    assert_eq!(fixture.state(|state| state.calls), before);

    for _ in 0..2 {
        let head = with_worker_jail(false, || resolve_git_policy(&fixture.root)).unwrap();
        let before = fixture.state(|state| state.calls);
        let denies = checkout_control_denies(&fixture.root, &head).unwrap();
        assert!(denies.contains(&fixture.root.join("new-original")));
        assert!(denies.contains(&fixture.root.join("first-hooks")));
        assert_eq!(
            fixture.state(|state| state.calls),
            before,
            "head-policy hook settings are answered from the validated resolution"
        );
    }
}

/// What `git worktree list` reports right now, read directly from Git.
fn fresh_worktrees(root: &Path) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let output = git_policy_output(root, &["worktree", "list", "--porcelain", "-z"]).unwrap();
    assert!(output.status.success(), "{output:?}");
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|field| field.strip_prefix(b"worktree "))
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .collect()
}

/// Every Git read a profile builder makes for one control root.
fn profile_reads(root: &Path, git: &GitPolicy) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let denies = checkout_control_denies(root, git).unwrap();
    resolve_missing_repository_hooks(root, git, &mut Vec::new()).unwrap();
    (denies, git_worktree_paths(root, git).unwrap())
}

#[test]
fn git_policy_cache_hit_profile_reads_start_no_git() {
    let fixture = Fixture::new();
    commit(&fixture.root);
    for worker in [true, false] {
        let resolve = || with_worker_jail(worker, || resolve_git_policy(&fixture.root));
        let policy = resolve().unwrap();
        profile_reads(&fixture.root, &policy);
        let before = fixture.state(|state| (state.calls, state.hits));
        let policy = resolve().unwrap();
        let (denies, worktrees) = profile_reads(&fixture.root, &policy);
        let after = fixture.state(|state| (state.calls, state.hits));
        assert_eq!(after.1, before.1 + 1, "worker={worker} must be a cache hit");
        assert_eq!(after.0, before.0, "worker={worker} hit started Git");
        assert!(denies.contains(&fixture.root.join("first-hooks")));
        assert_eq!(worktrees, vec![fixture.root.clone()]);
        assert_eq!(worktrees, fresh_worktrees(&fixture.root));
    }
}

#[test]
fn git_policy_cache_worktree_listing_follows_registrations() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    commit(&fixture.root);
    let root = fixture.root.clone();
    // Lists through the cached answers, checks the result against Git (and
    // `expected`, when given) and returns how many Git helpers the cached
    // listing started.
    let listed = |expected: Option<&[PathBuf]>| {
        let (policy, _) = fixture.resolve();
        let before = fixture.state(|state| state.calls);
        let worktrees = git_worktree_paths(&root, &policy).unwrap();
        let calls = fixture.state(|state| state.calls) - before;
        if let Some(expected) = expected {
            assert_eq!(worktrees, expected);
        }
        assert_eq!(worktrees, fresh_worktrees(&root));
        calls
    };
    let main = [root.clone()];
    listed(Some(&main));
    assert_eq!(listed(Some(&main)), 0);

    let first = root.join("first-linked");
    git_ok(
        &root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            first.to_str().unwrap(),
            "HEAD",
        ],
    );
    let expected = [root.clone(), first.clone()];
    assert_eq!(
        listed(Some(&expected)),
        1,
        "a new worktree must invalidate the listing"
    );
    assert_eq!(listed(Some(&expected)), 0);

    let moved = root.join("moved-linked-worktree");
    git_ok(
        &root,
        &[
            "worktree",
            "move",
            first.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );
    let expected = [root.clone(), moved.clone()];
    assert_eq!(
        listed(Some(&expected)),
        1,
        "a rewritten gitdir must invalidate the listing"
    );
    assert_eq!(listed(Some(&expected)), 0);

    // Git resolves a relative gitdir through realpath, so retargeting a
    // symlink on its path can change the listing without touching the file.
    // Older Git prints the relative text unresolved; either way the cached
    // listing must match what Git prints now.
    let registration = std::fs::read_dir(root.join(".git/worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for target in ["real-a", "real-b"] {
        std::fs::create_dir(root.join(target)).unwrap();
    }
    symlink("real-a", root.join("alias")).unwrap();
    std::fs::write(registration.join("gitdir"), "../../../alias/.git\n").unwrap();
    assert_eq!(listed(None), 1);
    assert_eq!(listed(None), 0);
    std::fs::remove_file(root.join("alias")).unwrap();
    symlink("real-b", root.join("alias")).unwrap();
    assert_eq!(
        listed(None),
        1,
        "a retargeted gitdir symlink must invalidate"
    );
    assert_eq!(listed(None), 0);

    std::fs::remove_dir_all(&registration).unwrap();
    assert_eq!(listed(Some(&main)), 1, "a removed worktree must invalidate");
    assert_eq!(listed(Some(&main)), 0);
}

#[test]
fn git_policy_cache_linked_listing_follows_replaced_git_pointer() {
    let fixture = Fixture::new();
    commit(&fixture.root);
    let linked = fixture.root.join("linked");
    git_ok(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            linked.to_str().unwrap(),
            "HEAD",
        ],
    );
    let (policy, _) = fixture.resolve_at(&linked);
    // Git helpers run for `linked` are counted in its own test state.
    let calls = || with_git_policy_test_state(&linked, |state| state.calls).unwrap();
    git_worktree_paths(&linked, &policy).unwrap();
    let before = calls();
    let worktrees = git_worktree_paths(&linked, &policy).unwrap();
    assert_eq!(calls(), before);
    assert_eq!(worktrees, fresh_worktrees(&linked));

    // A replaced `.git` pointer file may name another repository; the
    // stored answers must not be trusted until it is resolved again.
    let pointer = std::fs::read_to_string(linked.join(".git")).unwrap();
    std::fs::remove_file(linked.join(".git")).unwrap();
    // The same repository through a longer spelling: the length change
    // makes the replacement visible regardless of timestamp granularity.
    assert!(pointer.contains("/worktrees/"), "{pointer}");
    std::fs::write(
        linked.join(".git"),
        pointer.replacen("/worktrees/", "/./worktrees/", 1),
    )
    .unwrap();
    let before = calls();
    let missing = resolve_missing_repository_hooks(&linked, &policy, &mut Vec::new()).unwrap();
    assert!(
        calls() > before,
        "hook answers must not survive the pointer"
    );
    let before = calls();
    let worktrees = git_worktree_paths(&linked, &policy).unwrap();
    assert!(calls() > before, "the listing must not survive the pointer");
    assert_eq!(worktrees, fresh_worktrees(&linked));
    let fresh = configured_git_paths_with_inputs(
        &linked,
        &REPOSITORY_HOOK_KEYS
            .into_iter()
            .filter(|key| !policy.configured_paths.iter().any(|(set, _)| set == key))
            .collect::<Vec<_>>(),
        &mut Vec::new(),
        &mut None,
    )
    .unwrap()
    .into_iter()
    .map(|(_, _, path)| path)
    .collect::<Vec<_>>();
    assert_eq!(missing, fresh);
}

#[test]
fn git_policy_cache_hook_answers_follow_global_config_and_optional_targets() {
    let fixture = Fixture::new();
    let head = || with_worker_jail(false, || resolve_git_policy(&fixture.root)).unwrap();
    let missing = |policy: &GitPolicy| {
        let before = fixture.state(|state| state.calls);
        let paths =
            resolve_missing_repository_hooks(&fixture.root, policy, &mut Vec::new()).unwrap();
        (paths, fixture.state(|state| state.calls) - before)
    };
    let fresh = || {
        configured_git_paths_with_inputs(
            &fixture.root,
            &REPOSITORY_HOOK_KEYS,
            &mut Vec::new(),
            &mut None,
        )
        .unwrap()
        .into_iter()
        .map(|(_, _, path)| path)
        .collect::<Vec<_>>()
    };
    let policy = head();
    assert_eq!(missing(&policy), (fresh(), 0));

    let target = fixture.root.join("optional-original");
    std::fs::write(
        fixture.root.join("global"),
        format!(
            "[mason]\noriginalHooksPath = :(optional){}\n",
            target.display()
        ),
    )
    .unwrap();
    let (paths, calls) = missing(&policy);
    assert!(
        calls > 0,
        "a created global config must invalidate the answers"
    );
    assert_eq!(paths, fresh());
    let policy = head();
    assert_eq!(missing(&policy), (fresh(), 0));

    std::fs::create_dir(&target).unwrap();
    let (paths, calls) = missing(&policy);
    assert!(
        calls > 0,
        "a created optional target must invalidate the answers"
    );
    assert_eq!(paths, fresh());
    assert!(paths.contains(&target));
    let policy = head();
    assert_eq!(missing(&policy), (fresh(), 0));
}

#[test]
fn git_policy_cache_consumer_sees_created_optional_hooks_target() {
    let fixture = Fixture::new();
    let target = fixture.root.join("later-hooks");
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str(&format!(
        "[mason]\noriginalHooksPath = :(optional){}\n",
        target.display()
    ));
    std::fs::write(config, contents).unwrap();
    let (policy, _) = fixture.resolve();
    assert!(!policy
        .configured_paths
        .iter()
        .any(|(key, _)| key == "mason.originalHooksPath"));
    assert_eq!(fixture.resolve().1, 0);

    std::fs::create_dir(&target).unwrap();
    let fresh = configured_git_paths_with_inputs(
        &fixture.root,
        &["mason.originalHooksPath"],
        &mut Vec::new(),
        &mut None,
    )
    .unwrap();
    assert!(fresh.iter().any(|(_, _, path)| path == &target));
    let denies = checkout_control_denies(&fixture.root, &policy).unwrap();
    assert!(
        denies.contains(&target),
        "a policy resolved before the target appeared must not hide it"
    );
    let (resolved, calls) = fixture.resolve();
    assert!(
        calls > 0,
        "optional-target existence is a cached input: creating it must invalidate"
    );
    assert!(resolved
        .configured_paths
        .iter()
        .any(|(key, path)| key == "mason.originalHooksPath" && path == &target));
    let denies = checkout_control_denies(&fixture.root, &resolved).unwrap();
    assert!(denies.contains(&target));
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_consumer_sees_created_lf_global_candidate() {
    let fixture = Fixture::new();
    let parent = fixture.root.join("account\nfragment");
    std::fs::create_dir(&parent).unwrap();
    let global = parent.join("policy");
    fixture.state(|state| {
        state
            .environment
            .iter_mut()
            .find(|(key, _)| key == "GIT_CONFIG_GLOBAL")
            .unwrap()
            .1 = global.clone().into_os_string();
    });
    fixture.resolve();
    assert_eq!(fixture.resolve().1, 0);

    std::fs::write(&global, "[mason]\noriginalHooksPath = newline-protected\n").unwrap();
    let (cached, calls) = fixture.resolve();
    assert_eq!(
        calls, 0,
        "the existing LF candidate discovery gap must not bypass the late read"
    );
    let target = fixture.root.join("newline-protected");
    let fresh = configured_git_paths_with_inputs(
        &fixture.root,
        &["mason.originalHooksPath"],
        &mut Vec::new(),
        &mut None,
    )
    .unwrap();
    assert!(fresh.iter().any(|(_, _, path)| path == &target));
    let denies = checkout_control_denies(&fixture.root, &cached).unwrap();
    assert!(
        denies.contains(&target),
        "a late read must protect a newly created configuration source"
    );
}

#[test]
fn git_policy_cache_consumer_sees_config_edit_after_resolution() {
    let fixture = Fixture::new();
    let (policy, _) = fixture.resolve();
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str("[mason]\noriginalHooksPath = late-protected\n");
    std::fs::write(config, contents).unwrap();
    let denies = checkout_control_denies(&fixture.root, &policy).unwrap();
    assert!(denies.contains(&fixture.root.join("late-protected")));
}

#[test]
fn git_policy_cache_summary_is_changed_only_and_minute_limited() {
    let mut report = GitPolicyReport::default();
    let now = Instant::now();
    assert!(!report.changed(now, [0; 4]));
    assert!(report.changed(now, [1, 0, 0, 0]));
    assert!(!report.changed(now + Duration::from_secs(59), [1, 1, 0, 12]));
    assert!(report.changed(now + Duration::from_secs(60), [1, 1, 0, 12]));
    assert!(!report.changed(now + Duration::from_secs(120), [1, 1, 0, 12]));
    assert!(report.changed(now + Duration::from_secs(120), [1, 1, 1, 24]));
}

#[test]
fn git_policy_cache_batched_paths_preserve_scope_and_last_value_semantics() {
    let fixture = Fixture::new();
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str("[extensions]\nworktreeConfig = true\n[core]\nexcludesFile = discarded\nexcludesFile = local-excludes\n");
    std::fs::write(config, contents).unwrap();
    std::fs::write(
        fixture.root.join(".git/config.worktree"),
        "[core]\nhooksPath = worktree-hooks\nexcludesFile =\n[mason]\noriginalHooksPath =\n",
    )
    .unwrap();
    std::fs::write(fixture.root.join("global"), "[mason]\noriginalHooksPath = discarded\noriginalHooksPath = global-original\n[core]\nexcludesFile = global-excludes\n").unwrap();
    std::fs::write(
        fixture.root.join("system"),
        "[mason]\noriginalHooksPath = system-original\n",
    )
    .unwrap();
    fixture.state(|state| {
        state.environment.extend([
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "core.hooksPath".into()),
            ("GIT_CONFIG_VALUE_0".into(), "command-hooks".into()),
        ])
    });
    let (policy, cold) = fixture.resolve();
    assert!(cold <= 10, "batched scope resolution used {cold} helpers");
    assert_eq!(policy.hooks, vec![fixture.root.join("command-hooks")]);
    assert_eq!(
        policy.configured_paths,
        vec![
            ("core.hooksPath".into(), fixture.root.join("worktree-hooks")),
            (
                "mason.originalHooksPath".into(),
                fixture.root.join("global-original")
            ),
            (
                "core.excludesFile".into(),
                fixture.root.join("local-excludes")
            ),
        ]
    );
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_batched_paths_preserve_invalid_path_refusal() {
    let fixture = Fixture::new();
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str("[core]\nexcludesFile = ~aft-policy-missing-user/overridden\nexcludesFile = local-excludes\n");
    std::fs::write(config, contents).unwrap();
    let error = configured_git_paths_with_inputs(
        &fixture.root,
        &["core.excludesFile"],
        &mut Vec::new(),
        &mut None,
    )
    .unwrap_err();
    assert!(
        error.contains("failed to query core.excludesFile"),
        "{error}"
    );
    assert!(error.contains("failed to expand user dir"), "{error}");
}

#[test]
fn git_policy_cache_counts_redirected_roots_as_uncached_not_hits() {
    let fixture = Fixture::new();
    fixture.state(|state| {
        state
            .environment
            .push(("GIT_DIR".into(), fixture.root.join(".git").into_os_string()))
    });
    assert!(fixture.resolve().1 > 0);
    assert!(fixture.resolve().1 > 0);
    assert_eq!(
        fixture.state(|state| (state.hits, state.misses, state.uncached)),
        (0, 0, 2)
    );
}

#[test]
fn git_policy_cache_configured_symlink_paths_hit_and_retarget_safely() {
    use std::os::unix::fs::symlink;

    for key in [
        "core.hooksPath",
        "mason.originalHooksPath",
        "core.excludesFile",
    ] {
        let fixture = Fixture::new();
        let first = fixture.root.join("first");
        let second = fixture.root.join("second");
        for target in [&first, &second] {
            std::fs::create_dir(target).unwrap();
            std::fs::write(target.join("policy"), "policy contents").unwrap();
        }
        let alias = fixture.root.join("alias");
        symlink(&first, &alias).unwrap();
        assert!(
            git_policy_output(&fixture.root, &["config", key, "alias/policy"])
                .unwrap()
                .status
                .success()
        );
        let (original, cold) = fixture.resolve();
        assert!(cold > 0);
        assert!(original.metadata_allow.contains(&alias));
        assert!(original
            .configured_paths
            .contains(&(key.into(), first.join("policy"))));
        assert_eq!(fixture.resolve().1, 0, "{key} must cache symlink grants");

        std::fs::remove_file(&alias).unwrap();
        symlink(&second, &alias).unwrap();
        let (changed, calls) = fixture.resolve();
        assert!(calls > 0, "{key} retarget must invalidate");
        assert!(changed
            .configured_paths
            .contains(&(key.into(), second.join("policy"))));
        assert!(!changed
            .configured_paths
            .contains(&(key.into(), first.join("policy"))));
        assert_eq!(fixture.resolve().1, 0);
    }
}

#[test]
fn git_policy_cache_metadata_grant_identity_changes_with_same_target_invalidate() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join("real")).unwrap();
    std::fs::create_dir(fixture.root.join("real/hooks")).unwrap();
    let alias = fixture.root.join("alias");
    symlink(fixture.root.join("real"), &alias).unwrap();
    assert!(
        git_policy_output(&fixture.root, &["config", "core.hooksPath", "alias/hooks"])
            .unwrap()
            .status
            .success()
    );
    let (original, _) = fixture.resolve();
    assert_eq!(fixture.resolve().1, 0);
    assert!(original.metadata_allow.contains(&alias));

    // Keep the canonical hooks target, but move the metadata grant to a
    // different component. Reusing the old grant would widen the profile.
    std::fs::remove_file(&alias).unwrap();
    std::fs::create_dir(&alias).unwrap();
    symlink(fixture.root.join("real/hooks"), alias.join("hooks")).unwrap();
    let (changed, calls) = fixture.resolve();
    assert!(calls > 0);
    assert_eq!(changed.hooks, original.hooks);
    assert!(!changed.metadata_allow.contains(&alias));
    assert!(changed.metadata_allow.contains(&alias.join("hooks")));
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_review_branch_switch_refreshes_hooks() {
    let fixture = Fixture::new();
    let included = fixture.root.join("branch-config");
    std::fs::write(&included, "[core]\n hooksPath = branch-hooks\n").unwrap();
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str(&format!(
        "[includeIf \"onbranch:review-selected\"]\n path = {}\n",
        included.display()
    ));
    std::fs::write(config, contents).unwrap();
    // An unborn branch is enough: checkout updates HEAD without a commit.
    for worker in [false, true] {
        for (branch, hooks) in [
            ("review-other", "first-hooks"),
            ("review-selected", "branch-hooks"),
            ("review-other", "first-hooks"),
        ] {
            let output =
                git_policy_output(&fixture.root, &["checkout", "--quiet", "--orphan", branch])
                    .unwrap();
            assert!(output.status.success(), "{:?}", output);
            let policy = with_worker_jail(worker, || resolve_git_policy(&fixture.root)).unwrap();
            assert_eq!(policy.hooks, vec![fixture.root.join(hooks)]);
            let before = fixture.state(|state| state.calls);
            with_worker_jail(worker, || resolve_git_policy(&fixture.root)).unwrap();
            assert_eq!(fixture.state(|state| state.calls), before);
        }
    }
}

#[test]
fn git_policy_cache_review_include_discovery_race_is_not_published() {
    let fixture = Fixture::new();
    let included = fixture.root.join("included");
    let old = fixture.root.join("old-include");
    let new = fixture.root.join("new-include");
    std::fs::write(&old, "[core]\n hooksPath = old-hooks\n").unwrap();
    std::fs::write(&new, "[core]\n hooksPath = new-hooks\n").unwrap();
    std::fs::write(&included, format!("[include]\n path = {}\n", old.display())).unwrap();
    std::fs::write(
        fixture.root.join(".git/config"),
        format!("[include]\n path = {}\n", included.display()),
    )
    .unwrap();
    fixture.state(|state| {
        state.after_config_listing = Some(Box::new(move || {
            std::fs::write(included, format!("[include]\n path = {}\n", new.display())).unwrap();
        }))
    });
    assert_eq!(
        fixture.resolve().0.hooks,
        vec![fixture.root.join("new-hooks")]
    );
    assert!(
        fixture.resolve().1 > 0,
        "changed discovery must not publish a cache entry"
    );
    assert_eq!(
        fixture.resolve().1,
        0,
        "stable discovery should cache again"
    );
    std::fs::write(
        fixture.root.join("new-include"),
        "[core]\n hooksPath = changed-new-hooks\n",
    )
    .unwrap();
    assert_eq!(
        fixture.resolve().0.hooks,
        vec![fixture.root.join("changed-new-hooks")]
    );
}

#[test]
fn git_policy_cache_review_unrelated_roots_cannot_consume_injections() {
    let fixture = Fixture::new();
    let other = tempfile::tempdir().unwrap();
    let other_root = other.path().canonicalize().unwrap();
    assert!(git_policy_output(&other_root, &["init", "--quiet"])
        .unwrap()
        .status
        .success());
    fixture.state(|state| {
        state.environment.extend([
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            (
                "GIT_CONFIG_KEY_0".into(),
                "aftcachefixture.isolatedvalue".into(),
            ),
            ("GIT_CONFIG_VALUE_0".into(), "fixture-only-value".into()),
        ])
    });
    let before = fixture.state(|state| state.calls);
    let output = git_policy_output(
        &other_root,
        &["config", "--get", "aftcachefixture.isolatedvalue"],
    )
    .unwrap();
    let calls_unchanged = fixture.state(|state| state.calls) == before;
    let environment_isolated = !output.status.success();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (waiter_tx, waiter_rx) = std::sync::mpsc::channel();
    release_tx.send(true).unwrap();
    fixture.state(|state| {
        state.uncached_gate = Some(GitPolicyTestUncachedGate {
            entered: entered_tx,
            release: release_rx,
        });
        state.waiter_signal = Some(waiter_tx);
        state.delay_ms = 30;
    });
    signal_git_policy_waiter_for_test(&other_root);
    let result = std::panic::catch_unwind(|| resolve_git_policy(&other_root));
    let gate_isolated = entered_rx.try_recv().is_err();
    let waiter_isolated = waiter_rx.try_recv().is_err();
    let delay_isolated = with_git_policy_test_state(&other_root, |state| state.delay_ms).is_none();
    assert_eq!(
        (
            calls_unchanged,
            environment_isolated,
            result.is_ok(),
            gate_isolated,
            waiter_isolated,
            delay_isolated
        ),
        (true, true, true, true, true, true),
        "unrelated launches must not use another root's test state"
    );
    let alias = fixture.root.join("root-alias");
    std::os::unix::fs::symlink(&fixture.root, &alias).unwrap();
    assert_eq!(
        git_policy_environment(&alias),
        git_policy_environment(&fixture.root)
    );
    assert_eq!(
        with_git_policy_test_state(&alias, |state| state.delay_ms),
        Some(30)
    );
}

#[test]
fn git_policy_cache_include_identity_change_during_second_discovery_is_not_published() {
    let fixture = Fixture::new();
    let included = fixture.root.join("included");
    std::fs::write(&included, "[core]\n hooksPath = old-hooks\n").unwrap();
    std::fs::write(
        fixture.root.join(".git/config"),
        format!("[include]\n path = {}\n", included.display()),
    )
    .unwrap();
    let root = fixture.root.clone();
    fixture.state(|state| {
        state.after_config_listing = Some(Box::new(move || {
            with_git_policy_test_state(&root, |state| {
                state.after_config_listing = Some(Box::new(move || {
                    std::fs::write(included, "[core]\n hooksPath = changed-hooks\n").unwrap();
                }));
            })
            .unwrap();
        }))
    });
    assert_eq!(
        fixture.resolve().0.hooks,
        vec![fixture.root.join("changed-hooks")]
    );
    assert!(
        fixture.resolve().1 > 0,
        "changed include identity must not publish a cache entry"
    );
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_removed_include_during_discovery_is_not_published() {
    let fixture = Fixture::new();
    let included = fixture.root.join("included");
    let removed = fixture.root.join("removed");
    std::fs::write(&removed, "[core]\n hooksPath = old-hooks\n").unwrap();
    std::fs::write(
        &included,
        format!("[include]\n path = {}\n", removed.display()),
    )
    .unwrap();
    std::fs::write(
        fixture.root.join(".git/config"),
        format!("[include]\n path = {}\n", included.display()),
    )
    .unwrap();
    fixture.state(|state| {
        state.after_config_listing = Some(Box::new(move || {
            std::fs::write(included, "").unwrap();
        }))
    });
    assert_eq!(
        fixture.resolve().0.hooks,
        vec![fixture.root.join(".git/hooks")]
    );
    assert!(
        fixture.resolve().1 > 0,
        "removed discovery dependency must not publish a cache entry"
    );
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_review_valueless_boolean_is_cached() {
    let fixture = Fixture::new();
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str("[core]\n logAllRefUpdates\n");
    std::fs::write(config, contents).unwrap();
    let (policy, cold) = fixture.resolve();
    assert!(cold > 0);
    assert_eq!(policy.hooks, vec![fixture.root.join("first-hooks")]);
    assert_eq!(
        fixture.resolve().1,
        0,
        "valueless booleans must not disable caching"
    );
}

#[test]
fn git_policy_cache_gitdir_conditions_track_metadata_location() {
    for condition in ["gitdir", "gitdir/i"] {
        let fixture = Fixture::new();
        let included = fixture.root.join("location-config");
        std::fs::write(&included, "[core]\n hooksPath = location-hooks\n").unwrap();
        let config = fixture.root.join(".git/config");
        let mut contents = std::fs::read_to_string(&config).unwrap();
        let pattern = fixture.root.join(".git").to_str().unwrap().to_owned();
        let pattern = if condition == "gitdir/i" {
            pattern.to_uppercase()
        } else {
            pattern
        };
        contents.push_str(&format!(
            "[includeIf \"{condition}:{pattern}\"]\n path = {}\n",
            included.display()
        ));
        std::fs::write(config, contents).unwrap();
        assert_eq!(
            fixture.resolve().0.hooks,
            vec![fixture.root.join("location-hooks")]
        );
        assert_eq!(fixture.resolve().1, 0);
        std::fs::rename(fixture.root.join(".git"), fixture.root.join("moved-git")).unwrap();
        std::fs::write(fixture.root.join(".git"), "gitdir: moved-git\n").unwrap();
        let (policy, calls) = fixture.resolve();
        assert!(calls > 0);
        assert_eq!(policy.hooks, vec![fixture.root.join("first-hooks")]);
        assert_eq!(fixture.resolve().1, 0);
    }
}

#[test]
fn git_policy_cache_hasconfig_remote_urls_track_config_files() {
    for in_include in [false, true] {
        let fixture = Fixture::new();
        let included = fixture.root.join("remote-hooks-config");
        std::fs::write(&included, "[core]\n hooksPath = remote-hooks\n").unwrap();
        let config = fixture.root.join(".git/config");
        let mut contents = std::fs::read_to_string(&config).unwrap();
        contents.push_str(&format!(
            "[includeIf \"hasconfig:remote.*.url:https://example.invalid/**\"]\n path = {}\n",
            included.display()
        ));
        let remote_config = if in_include {
            let remote_config = fixture.root.join("remote-urls");
            std::fs::write(&remote_config, "").unwrap();
            contents.push_str(&format!("[include]\n path = {}\n", remote_config.display()));
            std::fs::write(&config, contents).unwrap();
            remote_config
        } else {
            std::fs::write(&config, &contents).unwrap();
            config
        };
        let baseline = std::fs::read_to_string(&remote_config).unwrap();
        for (url, expected) in [
            ("https://elsewhere.invalid/repo", "first-hooks"),
            ("https://example.invalid/repo", "remote-hooks"),
            ("https://elsewhere.invalid/repo", "first-hooks"),
        ] {
            std::fs::write(
                &remote_config,
                format!("{baseline}[remote \"origin\"]\n url = {url}\n"),
            )
            .unwrap();
            let (policy, calls) = fixture.resolve();
            assert!(calls > 0);
            assert_eq!(policy.hooks, vec![fixture.root.join(expected)]);
            assert_eq!(fixture.resolve().1, 0);
        }
    }
}

#[test]
fn git_policy_cache_unknown_include_conditions_are_not_cached() {
    let fixture = Fixture::new();
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str("[includeIf \"future-condition:untracked-state\"]\n path = future-config\n");
    std::fs::write(config, contents).unwrap();
    assert!(fixture.resolve().1 > 0);
    assert!(fixture.resolve().1 > 0);
}

#[test]
fn git_policy_cache_changed_config_reports_new_not_stale_hooks() {
    let fixture = Fixture::new();
    let (old, cold) = fixture.resolve();
    assert_eq!(fixture.resolve().1, 0);
    fixture.hooks("changed-longer-hooks");
    let (new, changed) = fixture.resolve();
    assert_eq!(
        new.hooks,
        vec![fixture.root.join("changed-longer-hooks")],
        "stale hooks path after common config change: {:?}",
        new.hooks
    );
    assert_ne!(new.hooks, old.hooks);
    assert_eq!(changed, cold, "one complete re-resolution is required");
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_include_file_changes_invalidate_cached_policy() {
    let fixture = Fixture::new();
    let included = fixture.root.join("included");
    std::fs::write(&included, "[core]\n hooksPath = included-hooks\n").unwrap();
    std::fs::create_dir(fixture.root.join("included-hooks")).unwrap();
    std::fs::write(
        fixture.root.join(".git/config"),
        format!("[include]\n path = {}\n", included.display()),
    )
    .unwrap();
    let (first, cold) = fixture.resolve();
    assert_eq!(first.hooks, vec![fixture.root.join("included-hooks")]);
    assert!(cold > 0);
    assert_eq!(
        fixture.resolve().1,
        0,
        "unchanged include config should be cached"
    );
    std::fs::write(
        &included,
        "[core]\n hooksPath = replacement-included-hooks\n",
    )
    .unwrap();
    let (changed, calls) = fixture.resolve();
    assert!(calls > 0);
    assert_eq!(
        changed.hooks,
        vec![fixture.root.join("replacement-included-hooks")]
    );
}

#[test]
fn git_policy_cache_global_system_worktree_and_environment_invalidate() {
    let fixture = Fixture::new();
    fixture.resolve();
    for name in ["global", "system"] {
        std::fs::write(
            fixture.root.join(name),
            "[mason]\n originalHooksPath = policy-hooks\n",
        )
        .unwrap();
        let (policy, calls) = fixture.resolve();
        assert!(calls > 0, "creating {name} config must invalidate");
        assert!(policy.configured_paths.contains(&(
            "mason.originalHooksPath".into(),
            fixture.root.join("policy-hooks")
        )));
        assert_eq!(fixture.resolve().1, 0);
    }
    let config = fixture.root.join(".git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("[extensions]\n worktreeConfig = true\n");
    std::fs::write(config, text).unwrap();
    fixture.resolve();
    std::fs::write(
        fixture.root.join(".git/config.worktree"),
        "[core]\n hooksPath = worktree-hooks\n",
    )
    .unwrap();
    let (policy, calls) = fixture.resolve();
    assert!(calls > 0);
    assert_eq!(policy.hooks, vec![fixture.root.join("worktree-hooks")]);
    assert_eq!(fixture.resolve().1, 0);
    fixture.state(|state| {
        state.environment.extend([
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "core.hooksPath".into()),
            ("GIT_CONFIG_VALUE_0".into(), "environment-hooks".into()),
        ])
    });
    let (policy, calls) = fixture.resolve();
    assert!(calls > 0);
    assert_eq!(policy.hooks, vec![fixture.root.join("environment-hooks")]);
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_keeps_linked_worktrees_separate() {
    let fixture = Fixture::new();
    fixture.hooks("main-hooks");
    let main_config = fixture.root.join(".git/config");
    let mut config = std::fs::read_to_string(&main_config).unwrap();
    config.push_str("[extensions]\n worktreeConfig = true\n");
    std::fs::write(main_config, config).unwrap();

    let commit = git_policy_output(
        &fixture.root,
        &[
            "-c",
            "user.name=Cache Test",
            "-c",
            "user.email=cache@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "cache fixture",
        ],
    )
    .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let linked = fixture.root.join("linked-worktree");
    let added = git_policy_output(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--detach",
            "--quiet",
            linked.to_str().unwrap(),
            "HEAD",
        ],
    )
    .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let pointer = std::fs::read_to_string(linked.join(".git")).unwrap();
    let git_dir = PathBuf::from(pointer.trim().strip_prefix("gitdir:").unwrap().trim());
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        linked.join(git_dir)
    };
    std::fs::write(
        git_dir.join("config.worktree"),
        format!(
            "[core]\n hooksPath = {}\n",
            linked.join("linked-hooks").display()
        ),
    )
    .unwrap();

    let (main_policy, main_cold) = fixture.resolve_at(&fixture.root);
    let (linked_policy, linked_cold) = fixture.resolve_at(&linked);
    assert!(main_cold > 0);
    assert!(linked_cold > 0);
    assert_eq!(main_policy.hooks, vec![fixture.root.join("main-hooks")]);
    assert_eq!(linked_policy.hooks, vec![linked.join("linked-hooks")]);
    assert_eq!(fixture.resolve_at(&fixture.root).1, 0);
    assert_eq!(fixture.resolve_at(&linked).1, 0);

    let branch_config = fixture.root.join("linked-branch-config");
    std::fs::write(
        &branch_config,
        format!(
            "[core]\n hooksPath = {}\n",
            linked.join("branch-hooks").display()
        ),
    )
    .unwrap();
    let worktree_config = git_dir.join("config.worktree");
    let mut contents = std::fs::read_to_string(&worktree_config).unwrap();
    contents.push_str(&format!(
        "[includeIf \"onbranch:linked-policy\"]\n path = {}\n",
        branch_config.display()
    ));
    std::fs::write(worktree_config, contents).unwrap();
    assert_eq!(fixture.resolve_at(&linked).0.hooks, linked_policy.hooks);
    assert_eq!(fixture.resolve_at(&linked).1, 0);
    let checkout =
        git_policy_output(&linked, &["checkout", "--quiet", "-b", "linked-policy"]).unwrap();
    assert!(checkout.status.success(), "{:?}", checkout);
    let (policy, calls) = fixture.resolve_at(&linked);
    assert!(calls > 0);
    assert_eq!(policy.hooks, vec![linked.join("branch-hooks")]);
    assert_eq!(fixture.resolve_at(&linked).1, 0);
    assert_eq!(
        fixture.resolve_at(&fixture.root).1,
        0,
        "linked HEAD must not invalidate the main worktree"
    );
}

#[test]
fn git_policy_cache_single_flights_concurrent_cold_misses() {
    let fixture = Fixture::new();
    let expected_queries = fixture.resolve().1;
    assert!(expected_queries > 0);
    let key =
        git_policy_cache_key(&fixture.root, &git_policy_environment(&fixture.root), true).unwrap();
    git_policy_cache().lock().unwrap().remove(&key);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (waiter_signal_tx, waiter_signal_rx) = std::sync::mpsc::channel();
    fixture.state(|state| {
        state.calls = 0;
        state.uncached_gate = Some(GitPolicyTestUncachedGate {
            entered: entered_tx,
            release: release_rx,
        });
        state.waiter_signal = Some(waiter_signal_tx);
    });
    let owner_root = fixture.root.clone();
    let owner =
        std::thread::spawn(move || with_worker_jail(true, || resolve_git_policy(&owner_root)));
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("miss owner did not enter uncached resolution");
    let waiter_root = fixture.root.clone();
    let waiter =
        std::thread::spawn(move || with_worker_jail(true, || resolve_git_policy(&waiter_root)));
    waiter_signal_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("same-key caller did not wait for the miss owner");

    // Model a waiter scheduled after its deadline, even though the owner
    // published a valid entry before the waiter reacquired the cache lock.
    fixture.state(|state| state.expire_wait_on_owner_release = true);
    release_tx.send(false).unwrap();
    let owner_policy = owner.join().unwrap().unwrap();
    let waiter_policy = waiter.join().unwrap().unwrap();
    fixture.state(|state| {
        state.expire_wait = false;
        state.expire_wait_on_owner_release = false;
    });

    assert_eq!(owner_policy.hooks, waiter_policy.hooks);
    assert_eq!(
        fixture.state(|state| state.calls),
        expected_queries,
        "concurrent cold misses should run one complete Git query batch"
    );
}

#[test]
fn git_policy_cache_owner_panic_releases_waiting_callers() {
    let fixture = Fixture::new();
    let key =
        git_policy_cache_key(&fixture.root, &git_policy_environment(&fixture.root), true).unwrap();
    git_policy_cache().lock().unwrap().remove(&key);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    fixture.state(|state| {
        state.uncached_gate = Some(GitPolicyTestUncachedGate {
            entered: entered_tx,
            release: release_rx,
        })
    });
    let owner_root = fixture.root.clone();
    let owner =
        std::thread::spawn(move || with_worker_jail(true, || resolve_git_policy(&owner_root)));
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("miss owner did not enter uncached resolution");

    let (waiter_signal_tx, waiter_signal_rx) = std::sync::mpsc::channel();
    fixture.state(|state| state.waiter_signal = Some(waiter_signal_tx));
    let (waiter_result_tx, waiter_result_rx) = std::sync::mpsc::channel();
    let waiter_root = fixture.root.clone();
    let waiter = std::thread::spawn(move || {
        let result =
            with_worker_jail(true, || resolve_git_policy(&waiter_root)).map(|policy| policy.hooks);
        let _ = waiter_result_tx.send(result);
    });
    waiter_signal_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("same-key caller did not wait for the miss owner");

    release_tx.send(true).unwrap();
    assert!(
        owner.join().is_err(),
        "test hook should panic the miss owner"
    );
    let completed_before_cleanup =
        waiter_result_rx.recv_timeout(GIT_POLICY_FLIGHT_WAIT_TIMEOUT + Duration::from_secs(3));
    let stranded = git_policy_cache().lock().unwrap().in_flight.contains(&key);
    if stranded {
        git_policy_cache().lock().unwrap().in_flight.remove(&key);
        git_policy_cache_changed().notify_all();
    }
    let waiter_result = completed_before_cleanup
        .or_else(|_| waiter_result_rx.recv_timeout(Duration::from_secs(30)))
        .expect("waiter did not finish after flight cleanup")
        .expect("waiter policy resolution failed");
    waiter.join().unwrap();

    assert!(!stranded, "panicked owner left a permanent in-flight key");
    assert!(!waiter_result.is_empty());
}

#[test]
fn git_policy_cache_waiter_resolves_uncached_after_owner_stalls() {
    let fixture = Fixture::new();
    let expected_queries = fixture.resolve().1;
    assert!(expected_queries > 0);
    let key =
        git_policy_cache_key(&fixture.root, &git_policy_environment(&fixture.root), true).unwrap();
    git_policy_cache().lock().unwrap().remove(&key);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    fixture.state(|state| {
        state.calls = 0;
        state.uncached_gate = Some(GitPolicyTestUncachedGate {
            entered: entered_tx,
            release: release_rx,
        })
    });
    let owner_root = fixture.root.clone();
    let owner =
        std::thread::spawn(move || with_worker_jail(true, || resolve_git_policy(&owner_root)));
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("miss owner did not enter uncached resolution");

    fixture.state(|state| state.expire_wait = true);
    let (waiter_result_tx, waiter_result_rx) = std::sync::mpsc::channel();
    let waiter_root = fixture.root.clone();
    let waiter = std::thread::spawn(move || {
        let result = with_worker_jail(true, || resolve_git_policy(&waiter_root));
        let _ = waiter_result_tx.send(result);
    });
    let completed_before_release = waiter_result_rx.recv_timeout(Duration::from_secs(30));
    let waiter_finished_without_owner = completed_before_release.is_ok();
    let waiter_queries = fixture.state(|state| state.calls);
    fixture.state(|state| state.expire_wait = false);
    release_tx.send(false).unwrap();
    let owner_policy = owner.join().unwrap().expect("miss owner resolution failed");
    let waiter_result = completed_before_release
        .or_else(|_| waiter_result_rx.recv_timeout(Duration::from_secs(30)))
        .expect("waiter did not finish after owner release");
    waiter.join().unwrap();

    assert!(
        waiter_finished_without_owner,
        "waiter must resolve uncached before a stalled owner is released"
    );
    let waiter_policy = waiter_result.expect("waiter policy resolution failed");
    assert_eq!(waiter_policy.hooks, owner_policy.hooks);
    assert_eq!(
        waiter_queries, expected_queries,
        "the waiter must complete its own query batch while the owner is held"
    );
    assert_eq!(fixture.resolve().1, 0, "the owner should still publish");
}

/// The simulated-expiry tests skip the condvar wait. This one keeps the
/// real deadline: a waiter behind a stalled owner must neither bypass it at
/// once nor wait past its own deadline.
#[test]
fn git_policy_cache_waiter_honours_its_real_wait_deadline() {
    let fixture = Fixture::new();
    let key =
        git_policy_cache_key(&fixture.root, &git_policy_environment(&fixture.root), true).unwrap();
    git_policy_cache().lock().unwrap().remove(&key);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    fixture.state(|state| {
        state.uncached_gate = Some(GitPolicyTestUncachedGate {
            entered: entered_tx,
            release: release_rx,
        })
    });
    let owner_root = fixture.root.clone();
    let owner =
        std::thread::spawn(move || with_worker_jail(true, || resolve_git_policy(&owner_root)));
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("miss owner did not enter uncached resolution");

    let (waiter_result_tx, waiter_result_rx) = std::sync::mpsc::channel();
    let waiter_root = fixture.root.clone();
    let waiter = std::thread::spawn(move || {
        let started = Instant::now();
        let result = with_worker_jail(true, || resolve_git_policy(&waiter_root));
        let _ = waiter_result_tx.send((result, started.elapsed()));
    });
    // Generous hang guard: a waiter that ignores its deadline never returns
    // while the owner is held.
    let waited = waiter_result_rx.recv_timeout(Duration::from_secs(60));
    release_tx.send(false).unwrap();
    owner.join().unwrap().expect("miss owner resolution failed");
    waiter.join().unwrap();

    let (result, elapsed) =
        waited.expect("waiter did not stop waiting at its deadline while the owner was held");
    result.expect("waiter policy resolution failed");
    // The deadline is taken inside the call, so on a monotonic clock a
    // waiter that really waited cannot return sooner than the budget.
    assert!(
        elapsed >= GIT_POLICY_FLIGHT_WAIT_TIMEOUT,
        "waiter bypassed the in-flight owner after {elapsed:?}, before its {GIT_POLICY_FLIGHT_WAIT_TIMEOUT:?} deadline"
    );
}

#[test]
fn git_policy_cache_uncached_owner_hands_off_to_next_flight() {
    let fixture = Fixture::new();
    let key =
        git_policy_cache_key(&fixture.root, &git_policy_environment(&fixture.root), true).unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (waiter_signal_tx, waiter_signal_rx) = std::sync::mpsc::channel();
    let config = fixture.root.join(".git/config");
    fixture.state(|state| {
        state.uncached_gate = Some(GitPolicyTestUncachedGate {
            entered: entered_tx,
            release: release_rx,
        });
        state.waiter_signal = Some(waiter_signal_tx);
        state.after_config_listing = Some(Box::new(move || {
            std::fs::write(config, "[core]\n hooksPath = changed-hooks\n").unwrap();
        }));
    });
    let owner_root = fixture.root.clone();
    let owner =
        std::thread::spawn(move || with_worker_jail(true, || resolve_git_policy(&owner_root)));
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("miss owner did not enter uncached resolution");
    let waiter_root = fixture.root.clone();
    let waiter =
        std::thread::spawn(move || with_worker_jail(true, || resolve_git_policy(&waiter_root)));
    waiter_signal_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("same-key caller did not wait for the miss owner");

    // The owner's config edit prevents publication. Even after its wait
    // budget expires, the next caller must acquire a flight before querying.
    let (next_entered_tx, next_entered_rx) = std::sync::mpsc::channel();
    let (next_release_tx, next_release_rx) = std::sync::mpsc::channel();
    fixture.state(|state| {
        state.expire_wait_on_owner_release = true;
        state.uncached_gate = Some(GitPolicyTestUncachedGate {
            entered: next_entered_tx,
            release: next_release_rx,
        });
    });
    release_tx.send(false).unwrap();
    let owner_policy = owner.join().unwrap().unwrap();
    next_entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("waiter did not take over after uncached resolution");
    let owns_flight = git_policy_cache().lock().unwrap().in_flight.contains(&key);
    next_release_tx.send(false).unwrap();
    let waiter_policy = waiter.join().unwrap().unwrap();
    fixture.state(|state| {
        state.expire_wait = false;
        state.expire_wait_on_owner_release = false;
    });

    assert!(owns_flight, "the next query batch must have a flight owner");
    assert_eq!(owner_policy.hooks, vec![fixture.root.join("changed-hooks")]);
    assert_eq!(owner_policy.hooks, waiter_policy.hooks);
    assert_eq!(fixture.resolve().1, 0, "the next owner should publish");
}

#[test]
fn git_policy_cache_detects_hooks_symlink_retargeting() {
    let fixture = Fixture::new();
    fixture.resolve();
    std::fs::create_dir(fixture.root.join("redirected-hooks")).unwrap();
    std::fs::remove_dir(fixture.root.join("first-hooks")).unwrap();
    std::os::unix::fs::symlink("redirected-hooks", fixture.root.join("first-hooks")).unwrap();
    let (policy, calls) = fixture.resolve();
    assert!(calls > 0);
    assert_eq!(policy.hooks, vec![fixture.root.join("redirected-hooks")]);
}

#[test]
fn git_policy_cache_pointer_and_commondir_invalidate() {
    let fixture = Fixture::new();
    let first = fixture.root.join("first-git");
    std::fs::rename(fixture.root.join(".git"), &first).unwrap();
    std::fs::write(fixture.root.join(".git"), "gitdir: first-git\n").unwrap();
    fixture.resolve();
    assert_eq!(fixture.resolve().1, 0);
    let other = fixture.root.join("other");
    std::fs::create_dir(&other).unwrap();
    assert!(git_policy_output(&other, &["init", "--quiet"])
        .unwrap()
        .status
        .success());
    std::fs::write(
        other.join(".git/config"),
        "[core]\n bare = false\n hooksPath = other-hooks\n",
    )
    .unwrap();
    std::fs::write(fixture.root.join(".git"), "gitdir: other/.git\n").unwrap();
    let (policy, calls) = fixture.resolve();
    assert!(calls > 0);
    assert_eq!(policy.hooks, vec![fixture.root.join("other-hooks")]);
    std::fs::write(fixture.root.join(".git"), "gitdir: first-git\n").unwrap();
    fixture.resolve();
    assert_eq!(fixture.resolve().1, 0);
    std::fs::write(first.join("commondir"), "../other/.git\n").unwrap();
    let (policy, calls) = fixture.resolve();
    assert!(calls > 0);
    assert_eq!(policy.hooks, vec![fixture.root.join("other-hooks")]);
    assert_eq!(fixture.resolve().1, 0);
}

#[test]
fn git_policy_cache_tracks_inactive_include_candidates() {
    let fixture = Fixture::new();
    let config = fixture.root.join(".git/config");
    let mut contents = std::fs::read_to_string(&config).unwrap();
    contents.push_str("[includeIf \"gitdir:/nonexistent-aft-repo/\"]\n path = absent-include\n");
    std::fs::write(config, contents).unwrap();
    assert!(fixture.resolve().1 > 0);
    assert_eq!(fixture.resolve().1, 0);
    std::fs::write(
        fixture.root.join(".git/absent-include"),
        "[core]\n hooksPath = never-active-hooks\n",
    )
    .unwrap();
    assert!(
        fixture.resolve().1 > 0,
        "creating include candidate must invalidate"
    );
}

#[test]
fn git_policy_cache_redirected_git_directory_is_never_cached() {
    let fixture = Fixture::new();
    fixture.state(|state| {
        state
            .environment
            .push(("GIT_DIR".into(), fixture.root.join(".git").into_os_string()))
    });
    assert!(fixture.resolve().1 > 0);
    assert!(
        fixture.resolve().1 > 0,
        "redirected Git config inputs are not tracked"
    );
}

fn set_system_config(fixture: &Fixture, path: &Path) {
    fixture.state(|state| {
        for (key, value) in &mut state.environment {
            if key == "GIT_CONFIG_SYSTEM" {
                *value = path.as_os_str().to_owned();
            }
        }
    });
}

fn has_original_hooks(policy: &GitPolicy, path: PathBuf) -> bool {
    policy
        .configured_paths
        .contains(&("mason.originalHooksPath".into(), path))
}

/// macOS Git reads `/etc/gitconfig` through the `/etc -> private/etc`
/// symlink, and that file is normally absent. Such an input must not stop
/// the policy from being cached, yet creating the file must still be seen.
#[test]
fn git_policy_cache_absent_config_behind_symlinked_directory_is_cached() {
    let fixture = Fixture::new();
    let real_etc = fixture.root.join("private-etc");
    std::fs::create_dir(&real_etc).unwrap();
    std::os::unix::fs::symlink("private-etc", fixture.root.join("etc")).unwrap();
    set_system_config(&fixture, &fixture.root.join("etc/gitconfig"));
    assert!(fixture.resolve().1 > 0);
    assert_eq!(
        fixture.resolve().1,
        0,
        "an absent config behind a symlinked directory must not defeat the cache"
    );

    // Created through the real directory: neither the symlink nor the
    // directory inode changes, only the configured path's own lstat.
    std::fs::write(
        real_etc.join("gitconfig"),
        "[mason]\n originalHooksPath = system-hooks\n",
    )
    .unwrap();
    let (policy, calls) = fixture.resolve();
    assert!(calls > 0, "creating the absent config must invalidate");
    assert!(has_original_hooks(
        &policy,
        fixture.root.join("system-hooks")
    ));
    assert_eq!(fixture.resolve().1, 0);

    std::fs::remove_file(real_etc.join("gitconfig")).unwrap();
    assert!(
        fixture.resolve().1 > 0,
        "removing the config must invalidate"
    );
    assert_eq!(fixture.resolve().1, 0);

    let other_etc = fixture.root.join("other-etc");
    std::fs::create_dir(&other_etc).unwrap();
    std::fs::write(
        other_etc.join("gitconfig"),
        "[mason]\n originalHooksPath = retargeted-hooks\n",
    )
    .unwrap();
    std::fs::remove_file(fixture.root.join("etc")).unwrap();
    std::os::unix::fs::symlink("other-etc", fixture.root.join("etc")).unwrap();
    let (policy, calls) = fixture.resolve();
    assert!(
        calls > 0,
        "retargeting the symlinked directory must invalidate"
    );
    assert!(has_original_hooks(
        &policy,
        fixture.root.join("retargeted-hooks")
    ));
}

/// Retarget the symlinked directory that holds an absent system config at
/// a directory where that config already exists. Git then reads the new
/// file, so the cached policy must be resolved again. Then retarget it at
/// a missing directory: a dangling link must never be cached.
#[test]
fn git_policy_cache_retargeted_config_directory_symlink_invalidates() {
    let fixture = Fixture::new();
    // Leave core.hooksPath unset locally so the system config decides it.
    std::fs::write(
        fixture.root.join(".git/config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
    )
    .unwrap();
    let dir_a = fixture.root.join("dir-a");
    let dir_b = fixture.root.join("dir-b");
    let b_hooks = fixture.root.join("b-hooks");
    std::fs::create_dir(&dir_a).unwrap();
    std::fs::create_dir(&dir_b).unwrap();
    std::fs::create_dir(&b_hooks).unwrap();
    std::fs::write(
        dir_b.join("gitconfig"),
        format!("[core]\n hooksPath = {}\n", b_hooks.display()),
    )
    .unwrap();
    let link = fixture.root.join("link");
    std::os::unix::fs::symlink("dir-a", &link).unwrap();
    set_system_config(&fixture, &link.join("gitconfig"));
    let retarget = |target: &str| {
        let staged = fixture.root.join("link.next");
        std::os::unix::fs::symlink(target, &staged).unwrap();
        std::fs::rename(&staged, &link).unwrap();
    };

    let (first, cold) = fixture.resolve();
    assert!(cold > 0);
    assert_ne!(first.hooks, vec![b_hooks.clone()]);
    assert_eq!(fixture.resolve().1, 0, "the absent config must be cached");

    retarget("dir-b");
    let (policy, calls) = fixture.resolve();
    assert!(
        calls > 0,
        "retargeting the config directory must invalidate"
    );
    assert_eq!(policy.hooks, vec![b_hooks.clone()]);
    assert_eq!(fixture.resolve().1, 0);

    retarget("dir-missing");
    let (policy, calls) = fixture.resolve();
    assert!(
        calls > 0,
        "retargeting to a dangling directory must invalidate"
    );
    assert_ne!(policy.hooks, vec![b_hooks.clone()]);
    assert!(
        fixture.resolve().1 > 0,
        "a config behind a dangling directory symlink must not be cached"
    );
}

/// A dangling symlink keeps its own identity when its target is created,
/// so a policy that depends on one is never reused.
#[test]
fn git_policy_cache_dangling_config_symlink_is_never_cached() {
    let fixture = Fixture::new();
    std::os::unix::fs::symlink("missing-system", fixture.root.join("system-link")).unwrap();
    set_system_config(&fixture, &fixture.root.join("system-link"));
    assert!(fixture.resolve().1 > 0);
    assert!(
        fixture.resolve().1 > 0,
        "a dangling config symlink must not be cached"
    );
    std::fs::write(
        fixture.root.join("missing-system"),
        "[mason]\n originalHooksPath = dangling-hooks\n",
    )
    .unwrap();
    assert!(has_original_hooks(
        &fixture.resolve().0,
        fixture.root.join("dangling-hooks")
    ));
}

#[test]
fn git_policy_cache_replaced_git_directory_invalidates() {
    let fixture = Fixture::new();
    fixture.resolve();
    assert_eq!(fixture.resolve().1, 0);
    let replacement = fixture.root.join("replacement");
    std::fs::create_dir(&replacement).unwrap();
    assert!(git_policy_output(&replacement, &["init", "--quiet"])
        .unwrap()
        .status
        .success());
    std::fs::write(
        replacement.join(".git/config"),
        "[core]\n bare = false\n hooksPath = replaced-hooks\n",
    )
    .unwrap();
    std::fs::rename(fixture.root.join(".git"), fixture.root.join("old-git")).unwrap();
    std::fs::rename(replacement.join(".git"), fixture.root.join(".git")).unwrap();
    let (policy, calls) = fixture.resolve();
    assert!(calls > 0, "a replaced .git directory must invalidate");
    assert_eq!(policy.hooks, vec![fixture.root.join("replaced-hooks")]);
    assert_eq!(fixture.resolve().1, 0);
}

/// Measure policy resolution on a real checkout named by
/// AFT_GIT_POLICY_BENCH_ROOT: cold (cache cleared) against warm (cached).
#[test]
#[ignore = "manual measurement against a real checkout; run alone with --nocapture"]
fn real_checkout_git_policy_cost() {
    crate::effective_path::initialize_process_path();
    let root = PathBuf::from(std::env::var_os("AFT_GIT_POLICY_BENCH_ROOT").unwrap());
    for worker in [true, false] {
        let environment = git_policy_environment(&root);
        let key = git_policy_cache_key(&root, &environment, worker);
        eprintln!("worker={worker} cacheable_key={}", key.is_some());
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        for _ in 0..10 {
            if let Some(key) = &key {
                git_policy_cache().lock().unwrap().remove(key);
            }
            let spawns = GIT_POLICY_SPAWNS.load(std::sync::atomic::Ordering::SeqCst);
            let started = Instant::now();
            with_worker_jail(worker, || resolve_git_policy(&root)).unwrap();
            cold.push((
                started.elapsed().as_secs_f64() * 1000.0,
                GIT_POLICY_SPAWNS.load(std::sync::atomic::Ordering::SeqCst) - spawns,
            ));
            let spawns = GIT_POLICY_SPAWNS.load(std::sync::atomic::Ordering::SeqCst);
            let started = Instant::now();
            with_worker_jail(worker, || resolve_git_policy(&root)).unwrap();
            warm.push((
                started.elapsed().as_secs_f64() * 1000.0,
                GIT_POLICY_SPAWNS.load(std::sync::atomic::Ordering::SeqCst) - spawns,
            ));
        }
        if let Some(cached) = key
            .as_ref()
            .and_then(|key| git_policy_cache().lock().unwrap().get(key))
        {
            eprintln!(
                "worker={worker} revalidation: lstat_inputs={} re_resolved_paths={}",
                cached.inputs.files.len(),
                cached.inputs.resolved_paths.len()
            );
        }
        for (label, samples) in [("cold", cold), ("warm", warm)] {
            let mut times = samples.iter().map(|(ms, _)| *ms).collect::<Vec<_>>();
            times.sort_by(f64::total_cmp);
            eprintln!(
                "worker={worker} {label}: median_ms={:.3} max_ms={:.3} git_spawns={:?}",
                times[5],
                times[9],
                samples
                    .iter()
                    .map(|(_, spawns)| *spawns)
                    .collect::<Vec<_>>()
            );
        }
    }
}

/// Count mandatory cold work across real linked worktrees, then revisit
/// every root to distinguish worktree churn from repeated-start misses.
#[test]
#[ignore = "manual measurement; AFT_GIT_POLICY_BENCH_ROOTS_DIR contains linked worktrees"]
fn real_checkout_many_worktrees_git_policy_cost() {
    crate::effective_path::initialize_process_path();
    let directory = PathBuf::from(std::env::var_os("AFT_GIT_POLICY_BENCH_ROOTS_DIR").unwrap());
    let mut roots = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|root| root.join(".git").is_file())
        .collect::<Vec<_>>();
    roots.sort();
    assert!(!roots.is_empty());
    for label in ["first", "second"] {
        let before = GIT_POLICY_SPAWNS.load(std::sync::atomic::Ordering::SeqCst);
        let started = Instant::now();
        for root in &roots {
            with_worker_jail(true, || resolve_git_policy(root)).unwrap();
        }
        let elapsed = started.elapsed();
        let spawns = GIT_POLICY_SPAWNS.load(std::sync::atomic::Ordering::SeqCst) - before;
        eprintln!(
            "worker=true {label}: roots={} total_ms={:.3} git_spawns={spawns}",
            roots.len(),
            elapsed.as_secs_f64() * 1000.0
        );
        if label == "second" {
            assert_eq!(spawns, 0, "revisiting unchanged roots must not spawn git");
        }
    }
}

/// Compare the old explicit-PATH fork with inherited-PATH helper launches.
/// This measures jail policy preparation without entering a nested sandbox.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "manual large-heap spawn measurement; run alone with --nocapture"]
fn large_heap_spawn_latency() {
    crate::effective_path::initialize_process_path();
    let fixture = Fixture::new();
    assert!(git_policy_inputs(
        &fixture.root,
        &fixture.root.join(".git"),
        &fixture.root.join(".git"),
        git_policy_environment(&fixture.root)
    )
    .is_some());
    let commit = git_policy_output(
        &fixture.root,
        &[
            "-c",
            "user.name=Bench",
            "-c",
            "user.email=bench@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "benchmark",
        ],
    )
    .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let mib: usize = std::env::var("AFT_SPAWN_BENCH_HEAP_MIB")
        .ok()
        .map(|value| value.parse().unwrap())
        .unwrap_or(2048);
    // Touch real allocations, and park threads rather than generating load.
    let heap: Vec<Vec<u8>> = (0..mib * 8).map(|_| vec![1u8; 128 * 1024]).collect();
    let barrier = Arc::new(std::sync::Barrier::new(65));
    let threads: Vec<_> = (0..64)
        .map(|_| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let allocation = vec![7u8; 128 * 1024];
                barrier.wait();
                barrier.wait();
                std::hint::black_box(allocation);
            })
        })
        .collect();
    barrier.wait();
    fn measure(name: &str, mut run: impl FnMut()) {
        let mut samples = Vec::new();
        for _ in 0..20 {
            let started = Instant::now();
            run();
            samples.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(f64::total_cmp);
        eprintln!(
            "{name}: n=20 mean_ms={:.3} median_ms={:.3} p95_ms={:.3}",
            samples.iter().sum::<f64>() / 20.0,
            samples[10],
            samples[18]
        );
    }
    eprintln!(
        "heap_mib={mib} parked_threads=64 git={}",
        String::from_utf8_lossy(
            &git_policy_output(&fixture.root, &["--version"])
                .unwrap()
                .stdout
        )
        .trim()
    );
    for old in [true, false] {
        GIT_POLICY_BENCH_OLD.with(|value| value.set(old));
        let label = if old {
            "before_fork"
        } else {
            "after_posix_spawn"
        };
        measure(&format!("worktree_probe/{label}"), || {
            assert!(git_policy_output(
                &fixture.root,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-dir",
                    "--git-common-dir"
                ]
            )
            .unwrap()
            .status
            .success());
        });
        measure(&format!("cache_key_resolve/{label}"), || {
            assert!(
                git_policy_output(&fixture.root, &["rev-list", "--max-parents=0", "HEAD"])
                    .unwrap()
                    .status
                    .success()
            );
        });
        measure(&format!("jail_policy_cold/{label}"), || {
            if let Some(key) =
                git_policy_cache_key(&fixture.root, &git_policy_environment(&fixture.root), true)
            {
                git_policy_cache().lock().unwrap().remove(&key);
            }
            fixture.resolve();
        });
        fixture.resolve();
        measure(&format!("jail_policy_warm/{label}"), || {
            fixture.resolve();
        });
        measure(&format!("shell_preexec/{label}"), || {
            use std::os::fd::AsRawFd;
            let marker = File::open("/dev/null").unwrap();
            let mut command = crate::effective_path::new_command("/bin/sh");
            if old {
                command.env("PATH", crate::effective_path::effective_path());
            }
            let mut command = command.build();
            command.args(["-c", "true"]);
            crate::bash_background::process::start_new_session(&mut command);
            apply_marker_fd_allowlist(&mut command, marker.as_raw_fd(), marker.as_raw_fd())
                .unwrap();
            crate::privacy_spawn::install(&mut command, true, false).unwrap();
            assert!(command.status().unwrap().success());
        });
    }
    GIT_POLICY_BENCH_OLD.with(|value| value.set(false));
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }
    std::hint::black_box(heap);
}

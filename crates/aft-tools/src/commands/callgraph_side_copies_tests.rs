use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::path_identity::canonicalize_normalized;
use crate::protocol::{RawRequest, Response};

pub(super) struct Fixture {
    _dir: tempfile::TempDir,
    pub(super) main: PathBuf,
    pub(super) side: PathBuf,
    storage: PathBuf,
}

pub(super) const SOURCE: &str = "src/main.rs";
const TARGET: &str = "src/util.rs";

impl Fixture {
    pub(super) fn new() -> Self {
        Self::in_dir(tempfile::tempdir().unwrap())
    }

    fn in_dir(dir: tempfile::TempDir) -> Self {
        let base = canonicalize_normalized(dir.path());
        let main = base.join("main");
        let side = base.join("side");
        init_repo(&main, "main_caller");
        git(
            &main,
            &["worktree", "add", "--quiet", "--detach", "../side"],
        );
        write_caller(&side, "side_caller");
        Self {
            _dir: dir,
            main,
            side,
            storage: base.join("store"),
        }
    }

    pub(super) fn context(&self) -> AppContext {
        self.context_of(&self.main)
    }

    /// A session at `root`, a checkout of the fixture's repository.
    pub(super) fn context_of(&self, root: &Path) -> AppContext {
        let config = Config {
            project_root: Some(root.to_path_buf()),
            storage_dir: Some(self.storage.clone()),
            ..Config::default()
        };
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_canonical_cache_root(root.to_path_buf());
        ctx
    }

    /// A repository beside the fixture's, with its own history.
    fn other_repository(&self, name: &str) -> PathBuf {
        let root = self.main.with_file_name(name);
        init_repo(&root, &format!("{name}_caller"));
        root
    }

    fn live_side(&self) -> Option<Arc<crate::data_layer::runtime::DataCheckout>> {
        live(&self.side)
    }
}

/// The checkout of `root` that a context holds in memory.
fn live(root: &Path) -> Option<Arc<crate::data_layer::runtime::DataCheckout>> {
    aft_engine::data_layer::bound_checkouts::bound_checkout_roots()
        .into_iter()
        .find_map(|(bound, checkout)| (bound == root).then_some(checkout))
}

pub(super) fn git(root: &Path, args: &[&str]) {
    let output = crate::git_probe::command()
        .current_dir(root)
        .args([
            "-c",
            "user.name=AFT Tests",
            "-c",
            "user.email=aft-tests@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn init_repo(root: &Path, caller: &str) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    std::fs::write(
        root.join(TARGET),
        "pub fn callee(value: u32) -> u32 { let copied = value; copied }\n",
    )
    .unwrap();
    write_caller(root, caller);
    git(root, &["init", "--quiet"]);
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "-m", caller]);
}

fn write_caller(root: &Path, caller: &str) {
    std::fs::write(
        root.join(SOURCE),
        format!("mod util;\nfn main() {{ {caller}(); }}\nfn {caller}() {{ util::callee(1); }}\n"),
    )
    .unwrap();
}

pub(super) fn request(op: &str, params: Value) -> RawRequest {
    RawRequest {
        id: "side-copy-callgraph".into(),
        command: op.into(),
        session_id: Some("side-copy-session".into()),
        lsp_hints: None,
        params,
    }
}

pub(super) fn callers(ctx: &AppContext, path: &Path) -> Response {
    super::callers::handle_callers(
        &request("callers", json!({"file":path,"symbol":"callee"})),
        ctx,
    )
}

/// The graph is being built, or the disk was slower than the time a tool call
/// allows for one file access, or the other tests of this process used all
/// filesystem helpers, so the call did not start.
fn must_ask_again(response: &Response) -> bool {
    [
        "callgraph_building",
        "read_blocked",
        "read_io_queue_timeout",
    ]
    .iter()
    .any(|code| response.data["code"] == *code)
}

pub(super) fn settled(ask: impl Fn() -> Response) -> Response {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let response = ask();
        if !must_ask_again(&response) {
            return response;
        }
        assert!(Instant::now() < deadline, "{response:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn assert_caller(response: &Response, name: &str) {
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["total_callers"], 1, "{response:?}");
    assert!(response.data.to_string().contains(name), "{response:?}");
}

fn assert_outside(response: &Response, path: &Path, project_root: &Path) {
    assert!(!response.success, "{response:?}");
    assert_eq!(
        response.data["code"], "path_outside_project_root",
        "{response:?}"
    );
    assert_eq!(
        response.data["message"],
        format!("Callgraph target is not indexed: path is outside project_root. Got: {} (project_root: {}); use grep or aft_search with pattern to find references", path.display(), project_root.display())
    );
}

#[test]
fn side_copies_same_family_answers_and_unrelated_keeps_refusal() {
    let f = Fixture::new();
    let ctx = f.context();
    // A folder without Git.
    let outside_file = f.side.with_file_name("unrelated").join(TARGET);
    std::fs::create_dir_all(outside_file.parent().unwrap()).unwrap();
    std::fs::write(&outside_file, "pub fn callee() {}\n").unwrap();
    assert_outside(
        &settled(|| callers(&ctx, &outside_file)),
        &outside_file,
        &f.main,
    );

    // Build the main checkout's call graph first, so the side copy can reuse it;
    // the timed call below then measures only the one file that differs.
    assert_caller(
        &settled(|| callers(&ctx, &f.main.join(TARGET))),
        "main_caller",
    );
    let target = f.side.join(TARGET);
    let started = Instant::now();
    let first = callers(&ctx, &target);
    eprintln!(
        "side-copy first call: {:?} (success: {})",
        started.elapsed(),
        first.success
    );
    let answer = if must_ask_again(&first) {
        settled(|| callers(&ctx, &target))
    } else {
        first
    };
    eprintln!("side-copy first answer: {:?}", started.elapsed());
    assert_caller(&answer, "side_caller");
    assert!(
        !answer.data.to_string().contains("main_caller"),
        "{answer:?}"
    );
}

#[test]
fn other_repository_answers_from_its_own_graph() {
    let f = Fixture::new();
    let ctx = f.context();
    let other = f.other_repository("other");
    let target = other.join(TARGET);
    assert_caller(&settled(|| callers(&ctx, &target)), "other_caller");
    write_caller(&other, "caller_after_edit");
    assert_caller(&settled(|| callers(&ctx, &target)), "caller_after_edit");
    // The session's own graph does not get the files of the other repository.
    assert_caller(
        &settled(|| callers(&ctx, &f.main.join(TARGET))),
        "main_caller",
    );
}

#[test]
fn other_repository_without_approval_asks_and_makes_no_store() {
    use crate::access_policy::{
        ask_route_guard, plugin, AccessGrant, AccessOperation, AskRoute, GrantKind,
    };

    let f = Fixture::in_dir(tempfile::tempdir_in(crate::test_support::manifest_dir()).unwrap());
    let ctx = f.context();
    let other = f.other_repository("other");
    let target = other.join(TARGET);
    let owner = Arc::new(());
    let grant = |path: &Path, kind| AccessGrant {
        path: path.to_path_buf(),
        kind,
        operation: AccessOperation::Read,
    };
    let ask = |once| {
        let _route = ask_route_guard(Some(AskRoute::Plugin {
            scope: plugin::Scope::new(&owner, "side-copy-session"),
            once,
        }));
        callers(&ctx, &target)
    };

    // Git looks for the root of the checkout before the question about it.
    // The kernel reports each open of a source file.
    #[cfg(target_os = "linux")]
    let mut opens = watch_opens(&[other.join(SOURCE), target.clone()]);
    // The approval of one file does not cover the folder that is indexed.
    for once in [vec![], vec![grant(&target, GrantKind::File)]] {
        let approved_file = !once.is_empty();
        let refused = settled(|| ask(once.clone()));
        assert!(!refused.success, "{refused:?}");
        assert_eq!(refused.data["code"], "permission_required", "{refused:?}");
        if approved_file {
            assert_eq!(
                refused.data["asks"][0]["patterns"],
                json!([other.join("*")]),
                "{refused:?}"
            );
        }
        assert!(live(&other).is_none());
        assert!(!f.storage.join("data").exists(), "a store was made");
        #[cfg(target_os = "linux")]
        assert!(!opened_any(&mut opens), "a source file was read");
    }

    let folder = || vec![grant(&other, GrantKind::Subtree)];
    assert_caller(&settled(|| ask(folder())), "other_caller");
    // The watch itself works: the build reads the files.
    #[cfg(target_os = "linux")]
    assert!(opened_any(&mut opens));
}

#[cfg(target_os = "linux")]
fn watch_opens(files: &[PathBuf]) -> std::fs::File {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: the new descriptor is owned by the returned file only, and each
    // path is a C string.
    unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        for file in files {
            let file = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
            let watch = libc::inotify_add_watch(fd, file.as_ptr(), libc::IN_OPEN);
            assert!(watch >= 0, "{}", std::io::Error::last_os_error());
        }
        std::fs::File::from_raw_fd(fd)
    }
}

#[cfg(target_os = "linux")]
fn opened_any(opens: &mut std::fs::File) -> bool {
    use std::io::Read;

    match opens.read(&mut [0_u8; 4096]) {
        Ok(read) => read > 0,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn other_repository_does_not_name_a_denied_file() {
    let f = Fixture::new();
    let ctx = f.context();
    let (public, private) = read_deny_graph(&f.other_repository("other"));
    ctx.update_config(|config| config.sandbox.read_deny.push(private.clone()));
    assert_eq!(
        settled(|| callers(&ctx, &private)).data["code"],
        "denied_floor"
    );
    for (op, response) in read_deny_queries(&ctx, &public) {
        assert!(!leaked_private(op, &response), "{op}: {response:?}");
        assert_eq!(response.data["skipped_denied"], 1, "{op}: {response:?}");
    }
}

const REPOSITORIES: [&str; 5] = ["first", "second", "third", "fourth", "fifth"];

/// Opens the graph of `root` as a call does, but starts no build. All tests of
/// this process share two build workers.
fn open_graph(
    f: &Fixture,
    ctx: &AppContext,
    root: &Path,
) -> std::sync::Weak<crate::data_layer::runtime::DataCheckout> {
    let family =
        aft_engine::data_layer::runtime::SideCopyFamily::probe(&f.main, root).expect("Git answers");
    let (side, _) = ctx.side_copy_callgraph(&family).expect("the graph opens");
    Arc::downgrade(&side.checkout)
}

/// Waits until the graph of `root` is released, not only forgotten.
fn assert_released(root: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while live(root).is_some() {
        assert!(Instant::now() < deadline, "{} is kept", root.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn other_repositories_keep_only_the_four_used_last() {
    let f = Fixture::new();
    let ctx = f.context();
    let roots = REPOSITORIES.map(|name| f.other_repository(name));
    let open = |root: &Path| open_graph(&f, &ctx, root);

    // A worktree of the session's repository does not count.
    let side = open(&f.side);
    let warm = [0, 1, 2, 3].map(|index| open(&roots[index]));
    assert_caller(
        &settled(|| callers(&ctx, &roots[4].join(TARGET))),
        "fifth_caller",
    );
    assert_released(&roots[0]);
    for (name, checkout) in REPOSITORIES.iter().zip(&warm).skip(1) {
        assert!(checkout.upgrade().is_some(), "{name} is cold");
    }

    // The next one replaces the repository that was used longest ago, not
    // the one that was opened first.
    open(&roots[1]);
    open(&roots[0]);
    assert_released(&roots[2]);
    for index in [0, 1, 3, 4] {
        assert!(live(&roots[index]).is_some(), "{}", REPOSITORIES[index]);
    }
    assert!(warm[1].upgrade().is_some(), "second was opened again");
    assert!(side.upgrade().is_some(), "the worktree was replaced");
}

#[test]
fn other_repositories_count_once_with_all_their_worktrees() {
    let f = Fixture::new();
    let ctx = f.context();
    let roots = REPOSITORIES.map(|name| f.other_repository(name));
    let open = |root: &Path| open_graph(&f, &ctx, root);
    let warm = [0, 1, 2, 3].map(|index| open(&roots[index]));

    // A second checkout of the fourth repository is not a fifth repository.
    let copy = f.main.with_file_name("fourth-copy");
    git(
        &roots[3],
        &["worktree", "add", "--quiet", "--detach", "../fourth-copy"],
    );
    let copied = open(&copy);
    for (name, checkout) in REPOSITORIES.iter().zip(&warm) {
        assert!(checkout.upgrade().is_some(), "{name} was replaced");
    }

    open(&roots[4]);
    assert_released(&roots[0]);
    for (name, checkout) in REPOSITORIES.iter().zip(&warm).skip(1) {
        assert!(checkout.upgrade().is_some(), "{name} was replaced");
    }
    assert!(copied.upgrade().is_some(), "the copy was replaced");

    // The fourth repository is now the oldest. It goes with both checkouts.
    for index in [1, 2, 0] {
        open(&roots[index]);
    }
    assert_released(&roots[3]);
    assert_released(&copy);
    for index in [0, 1, 2, 4] {
        assert!(live(&roots[index]).is_some(), "{}", REPOSITORIES[index]);
    }
}

#[test]
fn other_repository_that_builds_is_not_replaced() {
    let f = Fixture::new();
    let ctx = f.context();
    let roots = REPOSITORIES.map(|name| f.other_repository(name));
    let open = |root: &Path| open_graph(&f, &ctx, root);

    // The held build uses one of the shared workers. Nothing here waits for
    // another build before it is released.
    let hold =
        aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&roots[0]);
    let building = open(&roots[0]);
    building.upgrade().unwrap().request_refresh();
    for root in &roots[1..] {
        open(root);
    }
    // No request uses the first repository now, only its build.
    let kept = building.upgrade().is_some();
    drop(hold);
    assert!(kept, "the build was replaced");

    let deadline = Instant::now() + Duration::from_secs(60);
    while building
        .upgrade()
        .is_some_and(|checkout| checkout.has_running_work())
    {
        assert!(Instant::now() < deadline, "the build did not end");
        std::thread::sleep(Duration::from_millis(5));
    }
    open(&roots[4]);
    assert_released(&roots[0]);
    for root in &roots[1..] {
        assert!(live(root).is_some(), "{} was replaced", root.display());
    }
}

/// Git reports the disk's root for a repository with this setting.
#[cfg(unix)]
#[test]
fn other_repository_at_the_disk_root_keeps_refusal() {
    let f = Fixture::new();
    let ctx = f.context();
    let other = f.other_repository("other");
    git(&other, &["config", "core.worktree", "/"]);
    let target = other.join(TARGET);
    assert_outside(&settled(|| callers(&ctx, &target)), &target, &f.main);
    assert!(live(Path::new("/")).is_none());
}

/// Runs the test `name` again in a process with its own home folder, and gives
/// that folder there.
fn isolated_home(name: &str) -> Option<PathBuf> {
    let home_of = |dir: &Path| dir.join("home");
    let dir = crate::upper_test_context::isolated_test_fixture(name, |dir, command| {
        let home = home_of(dir);
        std::fs::create_dir(&home).unwrap();
        command.env("HOME", &home).env("USERPROFILE", &home);
    })?;
    Some(canonicalize_normalized(&home_of(&dir)))
}

/// The home folder is a checkout of the session's own repository.
#[test]
fn side_copies_at_the_home_folder_are_refused() {
    let Some(home) = isolated_home(concat!(
        module_path!(),
        "::side_copies_at_the_home_folder_are_refused"
    )) else {
        return;
    };
    let f = Fixture::new();
    init_repo(&home, "home_caller");
    let session = home.with_file_name("session");
    git(
        &home,
        &["worktree", "add", "--quiet", "--detach", "../session"],
    );
    let ctx = f.context_of(&session);
    let target = home.join(TARGET);
    assert_outside(&callers(&ctx, &target), &target, &session);
    assert!(live(&home).is_none());
}

#[test]
fn other_repository_at_the_home_folder_keeps_refusal() {
    let Some(home) = isolated_home(concat!(
        module_path!(),
        "::other_repository_at_the_home_folder_keeps_refusal"
    )) else {
        return;
    };
    let f = Fixture::new();
    let ctx = f.context();
    init_repo(&home, "home_caller");
    let target = home.join(TARGET);
    assert_outside(&callers(&ctx, &target), &target, &f.main);
    assert!(live(&home).is_none());

    // A repository below the home folder is an ordinary one.
    let project = home.join("project");
    init_repo(&project, "project_caller");
    assert_caller(
        &settled(|| callers(&ctx, &project.join(TARGET))),
        "project_caller",
    );
}

#[test]
fn side_copies_rescan_sees_edit_on_next_call() {
    let f = Fixture::new();
    let ctx = f.context();
    let target = f.side.join(TARGET);
    assert_caller(&settled(|| callers(&ctx, &target)), "side_caller");
    write_caller(&f.side, "different_caller_after_edit");
    assert_caller(&callers(&ctx, &target), "different_caller_after_edit");
}

#[test]
fn side_copies_session_root_is_unchanged() {
    let f = Fixture::new();
    let ctx = f.context();
    let absolute = settled(|| callers(&ctx, &f.main.join(TARGET)));
    assert_caller(&absolute, "main_caller");
    let relative = callers(&ctx, Path::new(TARGET));
    assert_eq!(relative.data, absolute.data);
    assert!(f.live_side().is_none());
}

#[test]
fn side_copies_exact_file_approval_does_not_authorize_checkout_root() {
    use crate::access_policy::{
        ask_route_guard, plugin, AccessGrant, AccessOperation, AskRoute, GrantKind,
    };

    let f = Fixture::in_dir(tempfile::tempdir_in(crate::test_support::manifest_dir()).unwrap());
    let ctx = f.context();
    let target = f.side.join(TARGET);
    let owner = Arc::new(());
    let _route = ask_route_guard(Some(AskRoute::Plugin {
        scope: plugin::Scope::new(&owner, "side-copy-session"),
        once: vec![AccessGrant {
            path: target.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        }],
    }));

    let refused = callers(&ctx, &target);
    assert!(!refused.success, "{refused:?}");
    assert_eq!(refused.data["code"], "permission_required", "{refused:?}");
    assert_eq!(refused.data["asks"][0]["kind"], "external_directory");
    assert_eq!(
        refused.data["asks"][0]["patterns"],
        json!([f.side.join("*")])
    );
    assert!(f.live_side().is_none());
}

#[test]
fn side_copies_held_cold_build_returns_building_then_answers() {
    let f = Fixture::new();
    let ctx = f.context();
    let target = f.side.join(TARGET);
    for i in 0..128 {
        std::fs::write(
            f.side.join(format!("src/new_{i}.rs")),
            format!("pub fn new_{i}() {{}}\n"),
        )
        .unwrap();
    }
    let hold =
        aft_engine::test_bridge::display_data::data_layer::checkout::hold_call_graph_for_test(
            &f.side,
        );
    // The held build can't finish during the first call, so that call always
    // waits its limit out.
    let short_wait =
        aft_engine::test_bridge::display_data::data_layer::runtime::set_callgraph_wait_for_test(
            &f.side,
            Duration::from_secs(1),
        );
    let first = callers(&ctx, &target);
    assert!(!first.success, "{first:?}");
    assert_eq!(first.data["code"], "callgraph_building", "{first:?}");
    drop((hold, short_wait));
    assert_caller(&settled(|| callers(&ctx, &target)), "side_caller");
}

#[test]
fn side_copies_no_indexing_between_calls_and_idle_releases_handle() {
    let f = Fixture::new();
    let ctx = f.context();
    let target = f.side.join(TARGET);
    assert!(f.live_side().is_none());
    assert_caller(&settled(|| callers(&ctx, &target)), "side_caller");
    let handle = f.live_side().expect("context holds the side copy");

    // Report the edit through write_intent. The checkout must not record a pending change.
    let file = f.side.join(SOURCE);
    let intent = crate::write_intent::record_paths([file.as_path()]);
    write_caller(&f.side, "caller_after_intent");
    drop(intent);
    assert_eq!(handle.checkout().changed_paths(), 0);
    assert_caller(&callers(&ctx, &target), "caller_after_intent");

    let weak = Arc::downgrade(&handle);
    drop(handle);
    assert!(ctx.try_evict_idle_artifacts());
    let deadline = Instant::now() + Duration::from_secs(15);
    while weak.upgrade().is_some() {
        assert!(
            Instant::now() < deadline,
            "idle teardown retained the side-copy handle"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.live_side().is_none());
}

fn trace_to_symbol(ctx: &AppContext, from: &Path, to: &Path) -> Response {
    let params = json!({"file":from,"symbol":"side_caller","toFile":to,"toSymbol":"callee"});
    super::trace_to_symbol::handle_trace_to_symbol(&request("trace_to_symbol", params), ctx)
}

#[test]
fn side_copies_trace_relative_target_is_resolved_in_source_checkout() {
    let f = Fixture::new();
    let ctx = f.context();
    // A name that exists only in the side copy makes session-relative resolution fail.
    std::fs::rename(f.side.join(TARGET), f.side.join("src/side_util.rs")).unwrap();
    std::fs::write(
        f.side.join(SOURCE),
        "mod side_util;\nfn main() { side_caller(); }\nfn side_caller() { side_util::callee(1); }\n",
    )
    .unwrap();
    let answer =
        settled(|| trace_to_symbol(&ctx, &f.side.join(SOURCE), Path::new("src/side_util.rs")));
    assert!(answer.success, "{answer:?}");
    let text = answer.data.to_string();
    assert!(
        text.contains("side_util.rs") && text.contains("callee"),
        "{text}"
    );
}

#[test]
fn side_copies_trace_refuses_cross_checkout_pairs() {
    let f = Fixture::new();
    let ctx = f.context();
    for (from, to) in [(&f.side, &f.main), (&f.main, &f.side)] {
        let target = to.join(TARGET);
        let refused = trace_to_symbol(&ctx, &from.join(SOURCE), &target);
        assert_outside(&refused, &target, &f.main);
    }
    assert!(f.live_side().is_none());
}

#[test]
fn side_copies_other_navigation_ops_read_the_side_graph() {
    let f = Fixture::new();
    let ctx = f.context();
    let source = f.side.join(SOURCE);
    let target = f.side.join(TARGET);
    let queries = [
        (
            "call_tree",
            super::call_tree::handle_call_tree as fn(&RawRequest, &AppContext) -> Response,
            json!({"file":source,"symbol":"side_caller"}),
            "callee",
        ),
        (
            "impact",
            super::impact::handle_impact,
            json!({"file":target,"symbol":"callee"}),
            "side_caller",
        ),
        (
            "trace_to",
            super::trace_to::handle_trace_to,
            json!({"file":target,"symbol":"callee"}),
            "side_caller",
        ),
        (
            "trace_data",
            super::trace_data::handle_trace_data,
            json!({"file":target,"symbol":"callee","expression":"value"}),
            "copied",
        ),
    ];
    for (op, handle, params, expected) in queries {
        let response = settled(|| handle(&request(op, params.clone()), &ctx));
        assert!(response.success, "{op}: {response:?}");
        assert!(
            response.data.to_string().contains(expected),
            "{op}: {response:?}"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn side_copies_stalled_family_probe_reports_read_blocked_then_retries() {
    use crate::bounded_io::{stall_running_helper, with_budget, Budget};

    let f = Fixture::new();
    let ctx = f.context();
    let target = f.side.join(TARGET);
    let marker = f.side.join(".git");
    let stall = stall_running_helper(&marker);
    let started = Instant::now();
    let budget = Budget::after(Duration::from_secs(10))
        .with_path_access_budget(&marker, Duration::from_secs(1));
    let refused = with_budget(Some(budget), || callers(&ctx, &target));
    assert!(!refused.success, "{refused:?}");
    assert_eq!(refused.data["code"], "read_blocked", "{refused:?}");
    stall
        .reached
        .try_recv()
        .expect("family probe entered the stalled lane");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(f.live_side().is_none());
    drop(stall);
    assert_caller(&settled(|| callers(&ctx, &target)), "side_caller");
}

#[test]
fn side_copies_report_unavailable_when_a_confirmed_family_cannot_open() {
    let f = Fixture::new();
    let ctx = f.context();
    let storage = ctx.storage_dir();
    std::fs::create_dir_all(&storage).unwrap();
    // The family directory cannot be created below a regular file.
    std::fs::write(storage.join("data"), b"not a directory").unwrap();
    let response = callers(&ctx, &f.side.join(TARGET));
    assert!(!response.success, "{response:?}");
    assert_eq!(
        response.data["code"], "callgraph_unavailable",
        "{response:?}"
    );
    assert!(
        !response.data["message"]
            .as_str()
            .unwrap()
            .contains(storage.to_string_lossy().as_ref()),
        "{response:?}"
    );
    assert!(f.live_side().is_none());
}

pub(super) fn read_deny_graph(root: &Path) -> (PathBuf, PathBuf) {
    let public = root.join("src/public.rs");
    let private = root.join("src/private.rs");
    std::fs::write(
        root.join(SOURCE),
        "mod private;\nmod public;\nfn main() { public::entry(1); public::visible_caller(2); }\n",
    )
    .unwrap();
    std::fs::write(
        &public,
        // The Rust signature includes the first source line. Keep the call
        // off that line so the fixture distinguishes permitted source text
        // from graph facts about the denied file.
        "pub fn callee(value: u32) -> u32 { let copied = value; copied }\n\
         pub fn entry(value: u32) -> u32 {\n\
         crate::private::denied_hop(value)\n}\n\
         pub fn visible_caller(value: u32) -> u32 { callee(value) }\n\
         pub fn goal(value: u32) -> u32 { value }\n",
    )
    .unwrap();
    std::fs::write(
        &private,
        "pub fn denied_hop(value: u32) -> u32 {\n\
         let copied = crate::public::callee(value);\n\
         crate::public::goal(copied)\n}\n",
    )
    .unwrap();
    (public, private)
}

pub(super) fn read_deny_queries(ctx: &AppContext, public: &Path) -> Vec<(&'static str, Response)> {
    let queries = [
        (
            "callers",
            super::callers::handle_callers as fn(&RawRequest, &AppContext) -> Response,
            json!({"file":public,"symbol":"callee","depth":4}),
        ),
        (
            "call_tree",
            super::call_tree::handle_call_tree,
            json!({"file":public,"symbol":"entry"}),
        ),
        (
            "impact",
            super::impact::handle_impact,
            json!({"file":public,"symbol":"callee"}),
        ),
        (
            "trace_to",
            super::trace_to::handle_trace_to,
            json!({"file":public,"symbol":"callee"}),
        ),
        (
            "trace_to_symbol",
            super::trace_to_symbol::handle_trace_to_symbol,
            json!({"file":public,"symbol":"entry","toSymbol":"goal"}),
        ),
        (
            "trace_data",
            super::trace_data::handle_trace_data,
            json!({"file":public,"symbol":"entry","expression":"value"}),
        ),
    ];
    queries
        .into_iter()
        .map(|(op, handle, params)| (op, settled(|| handle(&request(op, params.clone()), ctx))))
        .collect()
}

pub(super) fn leaked_private(op: &str, response: &Response) -> bool {
    assert!(response.success, "{op}: {response:?}");
    // The readable caller writes `crate::private::denied_hop`; showing that
    // call under its written name, unresolved, reveals nothing of the
    // denied file. Any other mention of the name came from that file.
    let output = response
        .data
        .to_string()
        .replace("crate::private::denied_hop", "<written call>");
    output.contains("private.rs") || output.contains("denied_hop")
}

pub(super) fn trace_to_named(ctx: &AppContext, public: &Path, symbol: &str) -> Response {
    settled(|| {
        super::trace_to::handle_trace_to(
            &request("trace_to", json!({"file":public,"symbol":symbol})),
            ctx,
        )
    })
}

pub(super) fn trace_between(ctx: &AppContext, public: &Path, target: &str) -> Response {
    settled(|| {
        super::trace_to_symbol::handle_trace_to_symbol(
            &request(
                "trace_to_symbol",
                json!({"file":public,"symbol":"entry","toSymbol":target}),
            ),
            ctx,
        )
    })
}

pub(super) fn deny_manifest(ctx: &AppContext, root: &Path) -> PathBuf {
    let manifest = root.join("Cargo.toml");
    ctx.update_config(|config| config.sandbox.read_deny.push(manifest.clone()));
    manifest
}

pub(super) fn disable_auto_binaries(manifest: &Path) {
    std::fs::write(manifest, "[package]\nname = \"demo\"\nautobins = false\n").unwrap();
}

#[test]
fn session_callgraph_read_deny_excludes_members_and_paths() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(private.clone()));
    assert_eq!(callers(&ctx, &private).data["code"], "denied_floor");

    // The shared index still parses the denied file, as a side copy's does;
    // the read policy belongs to each request, so replies are filtered
    // instead.
    // A successful trace_to_symbol keeps `complete` for its own depth and
    // readable parse gaps, as for side copies; the denial is reported by
    // `skipped_denied` and the text's "Incomplete" line. Every other
    // operation says `complete: false`.
    let mut leaks = Vec::new();
    let mut undisclosed = Vec::new();
    for (op, response) in read_deny_queries(&ctx, &public) {
        if leaked_private(op, &response) {
            eprintln!("{op}: {}", response.data);
            leaks.push(op);
        }
        if response.data["complete"] != (op == "trace_to_symbol")
            || response.data["skipped_denied"] != 1
        {
            undisclosed.push(op);
        }
        if op == "callers" {
            assert!(
                response.data.to_string().contains("visible_caller"),
                "{response:?}"
            );
            assert_eq!(response.data["total_callers"], 2, "{response:?}");
        }
    }
    let manifest = deny_manifest(&ctx, &f.main);
    let before = trace_to_named(&ctx, &public, "visible_caller");
    disable_auto_binaries(&manifest);
    let after = trace_to_named(&ctx, &public, "visible_caller");
    assert!(before.success && after.success, "{before:?} -> {after:?}");
    if before.data["root_counts"] != after.data["root_counts"] {
        eprintln!(
            "denied manifest changes root counts: {} -> {}",
            before.data["root_counts"], after.data["root_counts"]
        );
        leaks.push("denied Cargo.toml root classification");
    }
    assert!(
        leaks.is_empty() && undisclosed.is_empty(),
        "leaks: {leaks:?}; missing partial disclosure: {undisclosed:?}"
    );
}

#[test]
fn side_copy_callgraph_read_deny_filters_cached_results_and_marks_partial() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.side);
    let ctx = f.context();
    assert!(leaked_private(
        "callers",
        &settled(|| callers(&ctx, &public))
    ));
    ctx.update_config(|config| config.sandbox.read_deny.push(private.clone()));
    assert_eq!(callers(&ctx, &private).data["code"], "denied_floor");

    let mut leaks = Vec::new();
    let mut undisclosed = Vec::new();
    for (op, response) in read_deny_queries(&ctx, &public) {
        if leaked_private(op, &response) {
            eprintln!("{op}: {}", response.data);
            leaks.push(op);
        }
        if response.data["complete"] != (op == "trace_to_symbol")
            || response.data["skipped_denied"] != 1
        {
            undisclosed.push(op);
        }
        if op == "callers" {
            assert!(
                response.data.to_string().contains("visible_caller"),
                "{response:?}"
            );
            assert_eq!(response.data["total_callers"], 2, "{response:?}");
        }
    }
    assert!(
        leaks.is_empty() && undisclosed.is_empty(),
        "leaks: {leaks:?}; missing partial disclosure: {undisclosed:?}"
    );
}

#[test]
fn side_copy_callgraph_read_deny_omits_named_parse_gaps() {
    let f = Fixture::new();
    let broken = f.side.join("src/invalid_source.rs");
    std::fs::write(
        &broken,
        b"// invalid UTF-8: \xff\npub fn invalid_source() {}\n",
    )
    .unwrap();
    let ctx = f.context();
    let target = f.side.join(TARGET);
    let before = settled(|| callers(&ctx, &target));
    assert_caller(&before, "side_caller");
    assert!(
        before.data["gaps"]
            .to_string()
            .contains("invalid_source.rs"),
        "{before:?}"
    );

    ctx.update_config(|config| config.sandbox.read_deny.push(broken));
    let after = callers(&ctx, &target);
    assert_caller(&after, "side_caller");
    assert_eq!(after.data["complete"], false, "{after:?}");
    assert_eq!(after.data["skipped_denied"], 1, "{after:?}");
    assert!(
        !after.data.to_string().contains("invalid_source.rs"),
        "{after:?}"
    );
}

/// Gives `file` a second name outside every checkout, which makes it a
/// dynamic member: one whose read is checked live on every request.
#[cfg(unix)]
fn give_second_name(file: &Path) {
    let name = file.file_name().unwrap().to_string_lossy().into_owned();
    let base = file.ancestors().nth(3).unwrap();
    std::fs::hard_link(file, base.join(format!("second-name-{name}"))).unwrap();
}

/// Runs `ask` with reads of `path` stalled; reports whether a read of it
/// was attempted.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn with_stalled(path: &Path, ask: impl FnOnce() -> Response) -> (bool, Response) {
    use crate::bounded_io::{finish_response, stall_running_helper, with_budget, Budget};
    let stall = stall_running_helper(path);
    let budget = Budget::after(Duration::from_secs(10))
        .with_path_access_budget(path, Duration::from_secs(1));
    let response = with_budget(Some(budget), || finish_response(ask()));
    let reached = stall.reached.try_recv().is_ok();
    (reached, response)
}

// Side-copy answers used to count a stalled check as a denial, and to
// recount when a query saw a refusal its totals lacked. Counts are now
// checkout-wide and independent of the query: a regular file with one name is
// judged by its path, and a stalled live check of any other member (a link,
// or a file with a second name) hides it and marks the answer incomplete
// without counting it. (A side copy rescans its files on every call, so
// whether such a regular file is read again on a warm answer is tested on the
// session root.)
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn side_copy_callgraph_stalled_checks_hide_only_dynamic_members() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.side);
    give_second_name(&private);
    let ctx = f.context();
    assert!(leaked_private(
        "callers",
        &settled(|| callers(&ctx, &public))
    ));

    let (reached, after) = with_stalled(&private, || callers(&ctx, &public));
    assert!(reached, "the dynamic member was not checked live");
    assert_caller(&after, "visible_caller");
    assert_eq!(after.data["complete"], false, "{after:?}");
    assert!(after.data.get("skipped_denied").is_none(), "{after:?}");
    assert!(!leaked_private("callers", &after));
    let retried = callers(&ctx, &public);
    assert!(leaked_private("callers", &retried));
    assert!(retried.data.get("skipped_denied").is_none(), "{retried:?}");
}

#[test]
fn side_copy_callgraph_does_not_name_pending_session_paths() {
    use crate::context::CallgraphUnappliedChanges;
    use crate::response_finalize::{
        attach_callgraph_pending_gaps, attach_watcher_query_gap, WatcherQueryGap,
    };

    let f = Fixture::new();
    let ctx = f.context();
    let path = "src/session_pending.rs";
    let pending = CallgraphUnappliedChanges {
        store_paths: [path.to_string()].into_iter().collect(),
        ..Default::default()
    };
    let mut local = settled(|| callers(&ctx, &f.main.join(TARGET)));
    attach_watcher_query_gap(&mut local, Some(WatcherQueryGap::Pending));
    attach_callgraph_pending_gaps(&mut local, Some(&pending));
    assert!(local.data["gaps"].to_string().contains(path), "{local:?}");

    let mut side = settled(|| callers(&ctx, &f.side.join(TARGET)));
    assert_caller(&side, "side_caller");
    let before = side.data.clone();
    attach_watcher_query_gap(&mut side, Some(WatcherQueryGap::Pending));
    attach_callgraph_pending_gaps(&mut side, Some(&pending));
    assert_eq!(side.data, before);
}

#[test]
fn side_copy_callgraph_denied_count_does_not_reveal_symbol_presence() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.side);
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(private));

    let lookup = |guess| {
        let response = trace_between(&ctx, &public, guess);
        assert!(!response.success, "{response:?}");
        assert_eq!(
            response.data["code"], "target_symbol_not_found",
            "{response:?}"
        );
        let mut data = response.data;
        let message = data["message"].as_str().unwrap().replace(guess, "<guess>");
        data["message"] = message.into();
        data
    };
    let hidden = lookup("denied_hop");
    let absent = lookup("no_such_symbol_xyz");
    assert_eq!(hidden, absent, "only the caller's echoed symbol may differ");
    assert_eq!(hidden["complete"], false);
    assert_eq!(hidden["skipped_denied"], 1);
}

#[test]
fn side_copy_callgraph_ignores_a_denied_rust_manifest() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.side);
    let ctx = f.context();
    let manifest = deny_manifest(&ctx, &f.side);

    let before = trace_to_named(&ctx, &public, "visible_caller");
    disable_auto_binaries(&manifest);
    let after = trace_to_named(&ctx, &public, "visible_caller");
    assert!(before.success && after.success, "{before:?} -> {after:?}");
    assert_eq!(before.data["paths"], after.data["paths"]);
    assert_eq!(before.data["paths"][0]["root"], "no_caller_found");
    assert_eq!(before.data["root_counts"], after.data["root_counts"]);
    assert_eq!(before.data["skipped_denied"], 1);
    assert_eq!(after.data["skipped_denied"], 1);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn side_copy_callgraph_reuses_counts_until_policy_or_view_changes() {
    use crate::bounded_io::{stall_running_helper, with_budget, Budget};

    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.side);
    let docs = f.side.join("guide");
    std::fs::create_dir(&docs).unwrap();
    let first = docs.join("readme.md");
    std::fs::write(&first, "first guide\n").unwrap();
    let ctx = f.context();
    let query = || {
        settled(|| {
            super::call_tree::handle_call_tree(
                &request(
                    "call_tree",
                    json!({"file":public,"symbol":"visible_caller"}),
                ),
                &ctx,
            )
        })
    };
    assert!(query().data.get("skipped_denied").is_none());

    ctx.update_config(|config| config.sandbox.read_deny.push(docs.clone()));
    let denied = query();
    assert!(denied.success, "{denied:?}");
    assert_eq!(denied.data["skipped_denied"], 1, "{denied:?}");

    let stall = stall_running_helper(&first);
    let budget = Budget::after(Duration::from_secs(10))
        .with_path_access_budget(&first, Duration::from_secs(1));
    let cached = with_budget(Some(budget), query);
    assert_eq!(cached.data, denied.data);
    assert!(matches!(
        stall.reached.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    drop(stall);

    std::fs::write(docs.join("examples.md"), "another guide\n").unwrap();
    let changed = query();
    assert_eq!(changed.data["skipped_denied"], 2, "{changed:?}");
}

#[test]
fn side_copy_callgraph_checks_destination_policy_before_existence() {
    let f = Fixture::new();
    let ctx = f.context();
    let denied = f.side.join("src/secret");
    std::fs::create_dir(&denied).unwrap();
    std::fs::write(denied.join("present.rs"), "pub fn callee() {}\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("..", denied.join("dirlink")).unwrap();
    ctx.update_config(|config| config.sandbox.read_deny.push(denied));

    for path in ["src/secret/present.rs", "src/secret/absent.rs"] {
        let refused = trace_to_symbol(&ctx, &f.side.join(SOURCE), Path::new(path));
        assert!(!refused.success, "{refused:?}");
        assert_eq!(refused.data["code"], "denied_floor", "{refused:?}");
    }
    #[cfg(unix)]
    for path in ["src/secret/dirlink/util.rs", "src/secret/dirlink/absent.rs"] {
        for path in [Path::new(path), &f.side.join(path)] {
            let refused = trace_to_symbol(&ctx, &f.side.join(SOURCE), path);
            assert!(!refused.success, "{refused:?}");
            assert_eq!(refused.data["code"], "denied_floor", "{refused:?}");
        }
    }
}

#[test]
fn side_copy_callgraph_denial_does_not_change_trace_depth_completeness() {
    use crate::subc_format::{format_response_with_context, FormatContext};

    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.side);
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(private));
    let reply = trace_between(&ctx, &public, "visible_caller");
    assert!(reply.success, "{reply:?}");
    assert!(reply.data["path"].is_null(), "{reply:?}");
    assert_eq!(reply.data["complete"], true, "{reply:?}");
    assert_eq!(reply.data["skipped_denied"], 1, "{reply:?}");

    let format = FormatContext {
        callgraph_op: Some("trace_to_symbol".into()),
        ..FormatContext::default()
    };
    assert_eq!(
        format_response_with_context("callgraph", &reply, &format),
        "Incomplete: skipped 1 file(s)\n\nNo path (no_path_found)"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn side_copy_callgraph_counts_stay_checkout_wide_when_a_dynamic_member_stalls() {
    for already_denied in [0, 1] {
        let f = Fixture::new();
        let (public, caller) = read_deny_graph(&f.side);
        give_second_name(&caller);
        let ctx = f.context();
        if already_denied != 0 {
            let note = f.side.join("README.md");
            std::fs::write(&note, "not part of the call graph\n").unwrap();
            ctx.update_config(|config| config.sandbox.read_deny.push(note));
        }
        let before = settled(|| callers(&ctx, &public));
        assert!(leaked_private("callers", &before));
        assert_eq!(
            before.data["skipped_denied"].as_u64().unwrap_or(0),
            already_denied
        );

        // The stalled member is hidden and left out of the files scanned,
        // but not counted as denied: only settled refusals are counted.
        let (reached, after) = with_stalled(&caller, || callers(&ctx, &public));
        assert!(reached, "the dynamic member was not checked live");
        assert_caller(&after, "visible_caller");
        assert!(!leaked_private("callers", &after));
        assert_eq!(after.data["complete"], false, "{after:?}");
        assert_eq!(
            after.data["skipped_denied"], before.data["skipped_denied"],
            "{after:?}"
        );
        assert_eq!(
            after.data["scanned_files"],
            before.data["scanned_files"].as_u64().unwrap() - 1
        );

        let retried = callers(&ctx, &public);
        assert!(leaked_private("callers", &retried));
        assert_eq!(
            retried.data["skipped_denied"],
            before.data["skipped_denied"]
        );
        assert_eq!(retried.data["scanned_files"], before.data["scanned_files"]);
    }
}

#[test]
fn side_copy_callgraph_trace_stays_incomplete_for_readable_parse_gaps() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.side);
    let broken = f.side.join("src/invalid_trace_source.rs");
    std::fs::write(
        &broken,
        b"// invalid UTF-8: \xff\npub fn invalid_source() {}\n",
    )
    .unwrap();
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(private));

    let reply = trace_between(&ctx, &public, "visible_caller");
    assert!(reply.success, "{reply:?}");
    assert!(reply.data["path"].is_null(), "{reply:?}");
    assert_eq!(reply.data["reason"], "no_path_found");
    assert_eq!(reply.data["skipped_denied"], 1, "{reply:?}");
    assert_eq!(reply.data["skipped_parses"], 1, "{reply:?}");
    assert!(
        reply.data["gaps"]
            .to_string()
            .contains("invalid_trace_source.rs"),
        "{reply:?}"
    );
    assert_eq!(reply.data["complete"], false, "{reply:?}");
}

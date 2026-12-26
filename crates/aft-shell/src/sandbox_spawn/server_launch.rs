//! Starts a worker's language server, and the lookups that belong to it, under
//! the policy of the worker's own shell.
//!
//! Formatters and checkers use the same policy (see `ToolLaunchPolicy`), but
//! they end with the call. A server outlives it, so its private folders must
//! not lie among the shell tasks: the clean-up there moves every folder
//! without a task record away after a few minutes.

use super::*;
use aft_base::interrupted_storage::{
    exact_liveness, hex_name, old_enough, owned_metadata, storage_child_dir, ArtifactOwner,
    ChildState, ONE_HOUR,
};
use aft_base::process_identity::ProcessLiveness;

const DOMAIN: &str = "language-servers";
const PREFIX: &str = "server-";
/// Not `.aft-owner.json`: `private_storage` takes that name for the mark of a
/// cache namespace, and refuses to create folders below one it doesn't know.
const OWNER: &str = ".aft-server-owner.json";

/// One program that AFT runs for a worker's language server.
pub struct ServerProgram<'a> {
    pub program: &'a OsStr,
    pub args: &'a [String],
    pub env: &'a HashMap<String, String>,
    /// Folders that the program reads besides the project. `strict` opens
    /// them for reading; the other levels leave them open anyway.
    pub reads: &'a [PathBuf],
}

/// The private folders of one launch. They must outlive everything that the
/// launched program started.
pub struct ServerFolders {
    root: PathBuf,
    plan: Option<SpawnPlan>,
}

impl Drop for ServerFolders {
    fn drop(&mut self) {
        if let Some(plan) = &self.plan {
            plan.cleanup_unspawned();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl ServerFolders {
    fn create(storage: &Path) -> std::io::Result<Self> {
        let parent = storage.join(DOMAIN);
        aft_base::private_storage::create_dir_all(&parent)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|error| std::io::Error::other(error.to_string()))?;
        let root = parent.join(format!("{PREFIX}{:032x}", u128::from_le_bytes(random)));
        aft_base::private_storage::create_dir(&root)?;
        let folders = Self { root, plan: None };
        ArtifactOwner::current(ChildState::Pending).write(&folders.root.join(OWNER))?;
        Ok(folders)
    }
}

/// Build the command for `launch`, or say why it must not start. The result is
/// always inside the sandbox: a plan that enforces nothing is an error here.
/// Callers ask only when the worker's level is not `off`.
pub fn server_command(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    launch: &ServerProgram<'_>,
) -> Result<(Command, ServerFolders), String> {
    with_authenticated_principal(principal.clone(), || {
        with_worker_jail(true, || build(ctx, principal, launch))
    })
}

fn build(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    launch: &ServerProgram<'_>,
) -> Result<(Command, ServerFolders), String> {
    let mode = effective_sandbox_mode(ctx, principal);
    let mut environment = launch.env.clone();
    // Last, because the worker's limits win over a server's settings.
    apply_worker_jail_environment(&mut environment, mode);
    let private_folder = |error: std::io::Error| format!("no private folder: {error}");
    let mut folders = ServerFolders::create(&ctx.storage_dir()).map_err(private_folder)?;
    let task = crate::bash_background::persistence::allocate_task_layout(&folders.root, DOMAIN)
        .map_err(private_folder)?;
    let mut plan = resolve_sandbox_spawn(
        ctx,
        principal,
        RequestedSandboxTier::Native,
        SandboxTaskKind::ExternalTool,
        &task.paths.io_dir,
        None,
    );
    match plan.policy() {
        SpawnPlan::Launcher { .. } => {}
        SpawnPlan::Refused { message, .. } => return Err(message.clone()),
        _ => return Err("the sandbox on this computer can't hold a language server".into()),
    }
    allow_provider_path(&mut plan, crate::effective_path::effective_path().to_str());
    let program = Path::new(launch.program);
    for folder in launch.reads.iter().cloned().chain(program_folders(program)) {
        allow_strict_read(&mut plan, &folder);
    }
    folders.plan = Some(plan);
    let plan = folders.plan.as_ref().expect("the plan was just stored");
    let args: Vec<OsString> = launch.args.iter().map(OsString::from).collect();
    let (launcher, args, report) =
        command_argv_for_plan(plan, launch.program, &args, Path::new(""), None)?;
    if let Some(report) = report {
        report.log_later();
    }
    let mut command = crate::effective_path::new_command(launcher).build();
    command.args(args);
    apply_sandbox_environment(plan, &mut command, &environment);
    disclaim_command_for_plan(plan, &mut command, &environment)?;
    Ok((command, folders))
}

/// The folders a program is read from: its own, the installed packages around
/// the file that its links lead to, and its toolchains.
fn program_folders(program: &Path) -> Vec<PathBuf> {
    if !program.is_absolute() {
        return Vec::new();
    }
    let real = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    let packages = real
        .ancestors()
        .filter(|folder| folder.file_name() == Some(OsStr::new("node_modules")))
        .last();
    program
        .parent()
        .into_iter()
        .chain(packages.or_else(|| real.parent()))
        .map(Path::to_path_buf)
        .chain(toolchain_reads(program))
        .collect()
}

/// What rust-analyzer needs of rustup's home: which toolchain is the default,
/// and the toolchains. Installed with rustup, the program itself is a small
/// starter that looks both up, as are the `cargo` and `rustc` that it calls.
fn toolchain_reads(program: &Path) -> Vec<PathBuf> {
    if program.file_stem() != Some(OsStr::new("rust-analyzer")) {
        return Vec::new();
    }
    let home = absolute_env_path("RUSTUP_HOME")
        .or_else(|| Some(absolute_env_path("HOME")?.join(".rustup")));
    home.into_iter()
        .flat_map(|home| ["settings.toml", "toolchains"].map(|name| home.join(name)))
        .collect()
}

/// Remove the folders of servers whose AFT ended without its clean-up. Such a
/// server ends too, because its input closes with AFT.
pub fn sweep_server_folders(storage: &Path) {
    let Some(boundary) = storage_child_dir(storage, DOMAIN) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(storage.join(DOMAIN)) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX))
            .is_some_and(|id| hex_name(id, 32));
        let old = owned_metadata(&path).is_ok_and(|meta| {
            meta.is_dir()
                && meta
                    .modified()
                    .is_ok_and(|modified| old_enough(modified, now, ONE_HOUR))
        });
        let gone = || {
            ArtifactOwner::read(&path.join(OWNER))
                .and_then(|marker| marker.owner)
                .is_some_and(|owner| exact_liveness(&owner) == ProcessLiveness::Gone)
        };
        if ours && old && boundary.should_descend(&path).unwrap_or(false) && gone() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

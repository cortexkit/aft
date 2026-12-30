use super::super::{
    caller::{CallSession, ProcessIdentity},
    helper::Listener,
    refusal::Program,
};
use super::{
    queue, shims, CallDoor, EligibleDoor, Environment, EnvironmentOrigin, LaunchInventory,
};
use crate::bash_background::BgTaskRegistry;
use crate::config::{SandboxEscape, SandboxMode, SandboxProgramPolicy};
use crate::sandbox_spawn::SpawnPlan;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) struct DoorLaunch {
    pub eligible: EligibleDoor,
    pub call: CallDoor,
    pub policies: BTreeMap<String, SandboxProgramPolicy>,
    pub result_storage: PathBuf,
    pub escape: SandboxEscape,
    pub background: bool,
    pub description: Option<String>,
    #[cfg(feature = "test-support")]
    pub test_image: Option<std::path::PathBuf>,
}

pub(crate) struct TaskDoor {
    pub listener: Listener,
    pub path: OsString,
    pub hints: crate::bash_background::closed_login::DoorHints,
}

impl DoorLaunch {
    pub fn prepare(
        mut self,
        registry: &BgTaskRegistry,
        plan: &mut SpawnPlan,
        task: &crate::bash_background::persistence::ResolvedTask,
        session_id: &str,
        cwd: &Path,
        shell: &Path,
        env: &HashMap<String, String>,
    ) -> io::Result<Option<TaskDoor>> {
        let fallback = match plan.policy() {
            SpawnPlan::Launcher {
                profile,
                launcher_path,
                ..
            } => {
                self.eligible.level = profile.mode;
                launcher_path.clone()
            }
            SpawnPlan::Unsandboxed if self.eligible.is_open() => {
                #[cfg(feature = "test-support")]
                let test = self.test_image.clone();
                #[cfg(not(feature = "test-support"))]
                let test: Option<std::path::PathBuf> = None;
                test.map_or_else(crate::pinned_executable::path, Ok)?
            }
            _ => return Ok(None),
        };
        let cwd = std::env::current_dir()?.join(cwd);
        let mut initial = crate::sandbox_spawn::isolated_environment_for_plan(plan, env)
            .unwrap_or_else(|| open_environment(env));
        let open = self.eligible.is_open();
        let programs = shims::discover(&self.eligible, session_id, &self.policies, &cwd, &initial);
        if programs.is_empty() {
            return Ok(None);
        }
        let mut origin = EnvironmentOrigin::current().unwrap_or_default();
        origin.call.extend(
            crate::shell_env_provider::removals(env)
                .into_iter()
                .map(OsString::from),
        );
        let environment = super::EnvironmentSources::for_launch(&initial, origin);
        let command_names = Arc::new(environment.command_names());
        let path = shims::prepend_to_path(&task.paths.io_dir, &mut initial)?;
        let scopes = Arc::new(self.eligible.scopes().clone());
        let inventory = LaunchInventory {
            programs: programs.clone(),
            result_storage: Arc::new(self.result_storage.clone()),
            policies: self.policies.clone(),
            task_id: Arc::from(task.paths.task_id.as_str()),
            session_id: Arc::from(session_id),
            scopes,
            command_names: command_names.clone(),
            queue: Arc::new(super::queue::CommandQueue::default()),
        };
        let decision = match &self.call {
            CallDoor::Queued(approval) => queue::decision_with_sudo(
                registry,
                queue::Inputs {
                    environment,
                    policies: self.policies.clone(),
                    home: launch_home(&initial),
                    closed_to_escapes: closed_to_escapes(),
                    sandbox_closes: closed_reads(plan),
                    grants: Some(approval.grants.clone()),
                    escape: self.escape,
                    shell: shell.to_path_buf(),
                    level: self.eligible.level,
                    background: self.background,
                    description: self.description,
                    #[cfg(feature = "test-support")]
                    test_supervisor: None,
                },
                approval.ask.clone(),
                approval.sudo.clone(),
            ),
            #[cfg(feature = "test-support")]
            CallDoor::Test(decision) => decision.clone(),
        };
        let listener =
            self.eligible
                .bind_with_launch(initial.clone(), decision, Some(inventory))?;
        let endpoint = listener.endpoint().canonicalize()?;
        let files = shims::install(
            &task.paths.io_dir,
            &fallback,
            &endpoint,
            &programs,
            &self.policies,
            &cwd,
            &initial,
            &command_names,
            open,
        )?;
        plan.grant_program_door_image(
            &task
                .paths
                .io_dir
                .join(aft_base::pinned_executable::TASK_IMAGE_DIR),
            &files,
        )?;
        plan.enable_program_door(&listener)
            .map_err(|()| io::Error::other("program door profile setup failed"))?;
        Ok(Some(TaskDoor {
            listener,
            path,
            hints: crate::bash_background::closed_login::DoorHints {
                active: programs.into_keys().collect(),
                policies: self.policies,
                environment: initial,
            },
        }))
    }
}

fn launch_home(initial: &Environment) -> PathBuf {
    initial
        .get(OsStr::new("HOME"))
        .map_or_else(aft_base::read_deny::home_folder, PathBuf::from)
}

fn closed_to_escapes() -> Vec<PathBuf> {
    let mut homes = BTreeSet::from([aft_base::read_deny::home_folder()]);
    homes.extend(crate::production_storage::account_home().ok());
    homes
        .iter()
        .flat_map(|home| aft_db::login_files::closed_to_escapes(home, |key| std::env::var_os(key)))
        .collect()
}

fn closed_reads(plan: &SpawnPlan) -> Arc<dyn Fn(&Path) -> bool + Send + Sync> {
    let profile = plan
        .changed_files_read_profile()
        .filter(|profile| profile.mode != SandboxMode::Off);
    let mut denied = Vec::new();
    let mut prefixes = Vec::new();
    let mut data = crate::sandbox_profile::SandboxDataPolicy::default();
    if let Some(profile) = profile {
        denied.extend(
            profile
                .read_deny
                .iter()
                .chain(&profile.socket_deny)
                .chain(&profile.keychain_deny)
                .cloned(),
        );
        prefixes.clone_from(&profile.deny_prefixes);
        data.clone_from(&profile.data_policy);
        #[cfg(target_os = "linux")]
        if let Some(mounts) = &profile.linux_mounts {
            denied.extend(mounts.read_masks.iter().cloned());
        }
    }
    Arc::new(move |path| {
        let closed = |path: &Path| {
            denied.iter().any(|deny| path.starts_with(deny))
                || prefixes.iter().any(|prefix| {
                    path.as_os_str()
                        .as_encoded_bytes()
                        .starts_with(prefix.as_os_str().as_encoded_bytes())
                })
                || (data.deny.iter().any(|deny| path.starts_with(deny))
                    && !data.read_allow.iter().any(|allow| path.starts_with(allow))
                    && !data.read_files.iter().any(|allow| path == allow))
        };
        // A deny can name a symlink location or its resolved target.
        closed(path)
            || aft_base::policy_path::resolve_read_path(path).is_ok_and(|resolved| {
                closed(&resolved.target) || resolved.links.iter().any(|link| closed(link))
            })
    })
}

impl TaskDoor {
    pub fn arm(&self, pid: u32) -> Result<(), String> {
        let program = Program::Door;
        let setup = || {
            let leader = ProcessIdentity::of_pid(pid, program)?;
            self.listener.arm(CallSession::new(
                leader,
                unsafe { libc::geteuid() },
                program,
            )?)
        };
        setup().map_err(|error| error.render_for(program))
    }
}

fn open_environment(overrides: &HashMap<String, String>) -> Environment {
    let mut command = std::process::Command::new("/bin/sh");
    crate::agent_child_env::apply_to_command(&mut command, overrides);
    let mut env: Environment = std::env::vars_os().collect();
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            env.insert(name.to_owned(), value.to_owned());
        } else {
            env.remove(name);
        }
    }
    env.remove(OsStr::new(
        crate::bash_background::process::PAYLOAD_WRAPPER_ENV,
    ));
    env
}

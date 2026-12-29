use super::super::{
    caller::{CallSession, ProcessIdentity},
    helper::Listener,
    refusal::Program,
};
use super::{shims, Decision, EligibleDoor, Environment, LaunchInventory};
use crate::config::SandboxProgramPolicy;
use crate::sandbox_spawn::SpawnPlan;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::sync::Arc;

pub(crate) struct DoorLaunch {
    pub eligible: EligibleDoor,
    pub decision: Decision,
    pub policies: BTreeMap<String, SandboxProgramPolicy>,
    pub result_storage: std::path::PathBuf,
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
        self,
        plan: &mut SpawnPlan,
        task: &crate::bash_background::persistence::ResolvedTask,
        session_id: &str,
        cwd: &Path,
        env: &HashMap<String, String>,
    ) -> io::Result<Option<TaskDoor>> {
        let fallback = match plan.policy() {
            SpawnPlan::Launcher { launcher_path, .. } => launcher_path.clone(),
            SpawnPlan::Unsandboxed => {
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
        let open = self.eligible.level == crate::config::SandboxMode::Off;
        let programs = shims::discover(&self.eligible, session_id, &self.policies, &cwd, &initial);
        if programs.is_empty() {
            return Ok(None);
        }
        let path = shims::prepend_to_path(&task.paths.io_dir, &mut initial)?;
        let command_names = Arc::new(env.keys().map(OsString::from).collect::<BTreeSet<_>>());
        let scopes = Arc::new(self.eligible.scopes().clone());
        let inventory = LaunchInventory {
            programs: programs.clone(),
            result_storage: Arc::new(self.result_storage),
            policies: self.policies.clone(),
            task_id: Arc::from(task.paths.task_id.as_str()),
            session_id: Arc::from(session_id),
            scopes,
            command_names: command_names.clone(),
            queue: Arc::new(super::queue::CommandQueue::default()),
        };
        let listener =
            self.eligible
                .bind_with_launch(initial.clone(), self.decision, Some(inventory))?;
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

#[cfg(feature = "test-support")]
thread_local! {
    static TEST_DECISION: std::cell::RefCell<Option<Decision>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-support")]
pub(crate) fn test_decision() -> Option<Decision> {
    TEST_DECISION.with(|slot| slot.borrow().clone())
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn with_decision_for_test<T>(decision: Option<Decision>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Decision>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_DECISION.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(TEST_DECISION.with(|slot| slot.replace(decision)));
    run()
}

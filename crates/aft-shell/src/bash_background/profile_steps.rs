use std::cell::Cell;
use std::fmt::Write as _;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::{BashStartupStep, CURRENT_SPAWN_RECEIPT};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileStep {
    Plan,
    PinCheck,
    PinRepairWait,
    PinRepair,
    TaskImage,
    Paths,
    AccessPolicy,
    WorkerPool,
    CheckoutControls,
    Body,
    Credentials,
    Canonicalize,
    Backend,
    Launcher,
    Log,
    LaunchSetup,
}

const STEPS: &[(ProfileStep, &str)] = &[
    (ProfileStep::Plan, "profile_plan"),
    (ProfileStep::PinCheck, "profile_pin_check"),
    (ProfileStep::PinRepairWait, "profile_pin_repair_wait"),
    (ProfileStep::PinRepair, "profile_pin_repair"),
    (ProfileStep::TaskImage, "profile_task_image"),
    (ProfileStep::Paths, "profile_paths"),
    (ProfileStep::AccessPolicy, "profile_access_policy"),
    (ProfileStep::WorkerPool, "profile_worker_pool"),
    (ProfileStep::CheckoutControls, "profile_checkout_controls"),
    (ProfileStep::Body, "profile_body"),
    (ProfileStep::Credentials, "profile_credentials"),
    (ProfileStep::Canonicalize, "profile_canonicalize"),
    (ProfileStep::Backend, "profile_backend"),
    (ProfileStep::Launcher, "profile_launcher"),
    (ProfileStep::Log, "profile_log"),
    (ProfileStep::LaunchSetup, "profile_launch_setup"),
];

#[derive(Clone, Copy, Default)]
pub(super) struct ProfileSteps {
    elapsed: [Option<Duration>; STEPS.len()],
    selected: Option<ProfileStep>,
    running_since: Option<Instant>,
}

impl ProfileSteps {
    fn pause(&mut self, now: Instant) {
        if let Some((step, started)) = self.selected.zip(self.running_since.take()) {
            *self.elapsed[step as usize].get_or_insert(Duration::ZERO) +=
                now.saturating_duration_since(started);
        }
    }

    fn resume(&mut self, now: Instant) {
        self.running_since = self.selected.map(|_| now);
    }

    pub(super) fn select(&mut self, step: Option<ProfileStep>, now: Instant) {
        if self.selected != step {
            self.pause(now);
            self.selected = step;
            self.resume(now);
        }
    }

    pub(super) fn startup_step_changed(
        &mut self,
        previous: BashStartupStep,
        next: BashStartupStep,
        now: Instant,
    ) {
        if previous == BashStartupStep::Profile {
            self.pause(now);
        }
        match next {
            BashStartupStep::Profile => {
                self.selected.get_or_insert(ProfileStep::Plan);
                self.resume(now);
            }
            // Git policy has its own startup timer. Resume the same profile
            // phase after a Git call, without counting that time twice.
            BashStartupStep::GitPolicy => {}
            _ => self.selected = None,
        }
    }

    pub(super) fn snapshot(mut self, now: Instant) -> ProfileStepSnapshot {
        let running = self.running_since.and(self.selected);
        self.pause(now);
        ProfileStepSnapshot {
            elapsed: self.elapsed,
            running,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ProfileStepSnapshot {
    elapsed: [Option<Duration>; STEPS.len()],
    running: Option<ProfileStep>,
}

impl ProfileStepSnapshot {
    pub(super) fn format_into(self, formatted: &mut String) {
        for &(step, label) in STEPS {
            if let Some(elapsed) = self.elapsed[step as usize] {
                let _ = write!(formatted, ",{label}:{}ms", elapsed.as_millis());
                if self.running == Some(step) {
                    formatted.push_str("(running)");
                }
            }
        }
    }
}

fn select(step: Option<ProfileStep>) {
    #[cfg(all(test, target_os = "macos"))]
    MEASURED_STEPS.with_borrow_mut(|steps| {
        if let Some(steps) = steps {
            // The standalone profile benchmark stops when the builder returns.
            steps.select(
                step.filter(|step| *step != ProfileStep::LaunchSetup),
                Instant::now(),
            );
        }
    });
    CURRENT_SPAWN_RECEIPT.with(|slot| {
        if let Some(receipt) = slot.borrow().as_ref() {
            receipt.update_startup_steps(|steps, now| {
                if steps.current == BashStartupStep::Profile {
                    steps.profile.select(step, now);
                }
            });
        }
    });
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn measure_profile_steps<T>(
    run: impl FnOnce() -> T,
) -> (T, Vec<(&'static str, Duration)>) {
    MEASURED_STEPS.set(Some(ProfileSteps::default()));
    let result = run();
    let snapshot = MEASURED_STEPS.take().unwrap().snapshot(Instant::now());
    let steps = STEPS
        .iter()
        .filter_map(|&(step, name)| Some((name, snapshot.elapsed[step as usize]?)))
        .collect();
    (result, steps)
}

#[cfg(all(test, target_os = "macos"))]
thread_local! {
    static MEASURED_STEPS: std::cell::RefCell<Option<ProfileSteps>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn enter_profile_step(step: ProfileStep) {
    select(Some(step));
}

thread_local! {
    static BUILDING_NATIVE_PROFILE: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct ProfileStepScope(bool);

impl ProfileStepScope {
    pub(crate) fn enter() -> Self {
        Self(BUILDING_NATIVE_PROFILE.replace(true))
    }
}

impl Drop for ProfileStepScope {
    fn drop(&mut self) {
        BUILDING_NATIVE_PROFILE.set(self.0);
        // After building the native profile, shell startup can still block while
        // preparing the environment or granting access to worker helper programs.
        enter_profile_step(ProfileStep::LaunchSetup);
    }
}

pub(crate) fn note_git_helper_spawned() {
    if BUILDING_NATIVE_PROFILE.get() {
        CURRENT_SPAWN_RECEIPT.with_borrow(|slot| {
            if let Some(receipt) = slot {
                receipt.profile_git_helpers.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::StartupSteps;

    #[test]
    fn profile_substeps_attribute_waits_without_changing_the_reported_startup_step() {
        use BashStartupStep::{ControlFiles, GitPolicy, Profile};

        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut steps = StartupSteps::new(start);
        steps.enter(Profile, at(2));
        assert_eq!(
            steps.snapshot(at(3), 0).format_steps(),
            "admission:2ms,profile:1ms(running),profile_plan:1ms(running),profile_git_helpers:0"
        );
        steps.profile.select(Some(ProfileStep::PinCheck), at(3));
        steps
            .profile
            .select(Some(ProfileStep::PinRepairWait), at(8));
        let waiting = steps.snapshot(at(11), 0);
        assert_eq!(waiting.current(), Profile);
        assert_eq!(waiting.current().description(), "sandbox profile build");
        assert_eq!(
            waiting.format_steps(),
            concat!(
                "admission:2ms,profile:9ms(running),profile_plan:1ms,profile_pin_check:5ms",
                ",profile_pin_repair_wait:3ms(running),profile_git_helpers:0"
            )
        );

        steps.profile.select(Some(ProfileStep::PinRepair), at(11));
        steps.profile.select(Some(ProfileStep::TaskImage), at(15));
        steps.profile.select(Some(ProfileStep::Body), at(20));
        steps.enter(GitPolicy, at(24));
        let git = steps.snapshot(at(27), 1);
        assert_eq!(git.current(), GitPolicy);
        assert!(git
            .format_steps()
            .ends_with("profile_body:4ms,profile_git_helpers:1"));

        steps.enter(Profile, at(30));
        steps
            .profile
            .select(Some(ProfileStep::Canonicalize), at(36));
        let building = steps.snapshot(at(40), 2);
        assert_eq!(
            building.format_steps(),
            concat!(
                "admission:2ms,git_policy:6ms,profile:32ms(running)",
                ",profile_plan:1ms,profile_pin_check:5ms,profile_pin_repair_wait:3ms,profile_pin_repair:4ms",
                ",profile_task_image:5ms,profile_body:10ms,profile_canonicalize:4ms(running),profile_git_helpers:2"
            )
        );

        steps.profile.select(Some(ProfileStep::LaunchSetup), at(42));
        steps.enter(ControlFiles, at(45));
        assert!(steps.snapshot(at(47), 2).format_steps().ends_with(concat!(
            "profile_canonicalize:6ms,profile_launch_setup:3ms,",
            "profile_git_helpers:2,control_files:2ms(running)"
        )));
    }
}

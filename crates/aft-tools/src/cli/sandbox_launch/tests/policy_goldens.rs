//! Frozen policy goldens. Each AFT level and role is translated by AFT's
//! spawn policy and rendered by `cortexkit-sandbox`'s real launch renderers.

use aft::config::SandboxMode;
use aft::sandbox_profile::{SandboxProfile, WorkerGhFence, SANDBOX_PROFILE_VERSION};
use aft::sandbox_spawn::native_profile::{native_profile, NativeBackend};
use std::fmt::Write;
use std::path::Path;

#[cfg(target_os = "linux")]
#[path = "policy_goldens_linux.rs"]
mod linux;

#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    mode: SandboxMode,
    worker: bool,
    secret_proxy: bool,
}

const CASES: [Case; 10] = [
    case("off/head", SandboxMode::Off, false),
    case("off/worker", SandboxMode::Off, true),
    case("credentials/head", SandboxMode::Credentials, false),
    case("credentials/worker", SandboxMode::Credentials, true),
    case("standard/head", SandboxMode::Standard, false),
    case("standard/worker", SandboxMode::Standard, true),
    case("strict/head", SandboxMode::Strict, false),
    case("strict/worker", SandboxMode::Strict, true),
    Case {
        secret_proxy: true,
        ..case("strict/head+secret-proxy", SandboxMode::Strict, false)
    },
    Case {
        secret_proxy: true,
        ..case("strict/worker+secret-proxy", SandboxMode::Strict, true)
    },
];

const fn case(name: &'static str, mode: SandboxMode, worker: bool) -> Case {
    Case {
        name,
        mode,
        worker,
        secret_proxy: false,
    }
}

const NO_LAUNCHER: &str = "(no native launcher)\n";

impl Case {
    fn profile(self, root: &Path) -> SandboxProfile {
        let project = root.join("checkout");
        let temp = root.join("task-temp/0123456789ab");
        let credential = root.join("home/credential");
        let private = root.join("store");
        let canary = root.join("home/jail/canary");
        let strict = self.mode == SandboxMode::Strict;
        let governed = strict || self.mode == SandboxMode::Standard;
        let mut profile = SandboxProfile {
            v: SANDBOX_PROFILE_VERSION,
            mode: self.mode,
            secret_proxy: self.secret_proxy,
            local_secret: None,
            program_door: None,
            worker_jail: self.worker,
            writable_roots: vec![],
            writable_files: vec![],
            write_deny: vec![credential.clone()],
            write_deny_nested: vec![],
            read_allow: vec![],
            read_allow_listed: vec![],
            read_deny: vec![credential],
            socket_deny: vec![root.join("home/docker.sock")],
            loopback_tcp_connect_deny: vec![],
            cache_roots: vec![],
            temp_dir: temp.clone(),
            keychain_deny: vec![],
            deny_prefixes: vec![root.join("home/cargo/credentials")],
            data_policy: Default::default(),
            worker_gh_fence: self.worker.then_some(WorkerGhFence::Unenforced),
            linux_mounts: None,
            saved_grants: Vec::new(),
        };
        if governed {
            profile.writable_roots.push(project.clone());
            profile.cache_roots.push(root.join("cache"));
            profile.keychain_deny.push(root.join("home/Keychains"));
            profile.write_deny_nested.push(project.join(".mcp.json"));
            profile.data_policy.deny.push(private.clone());
            profile.data_policy.deny.push(root.join("task-temp"));
            profile.data_policy.read_allow.push(private.join("public"));
            profile.data_policy.session_task_read_dir = Some(private.join("session"));
            profile.data_policy.write_allow.push(temp.clone());
            if self.worker {
                profile.writable_files.push(root.join("git/worktree.lock"));
                profile.worker_gh_fence = Some(WorkerGhFence::Canary {
                    paths: vec![canary.clone()],
                });
                profile.read_deny.push(canary.parent().unwrap().into());
                profile.write_deny.push(canary.parent().unwrap().into());
                if strict {
                    profile.loopback_tcp_connect_deny.push(1776);
                }
            } else {
                profile.data_policy.read_allow.push(project);
            }
        }
        profile
    }
}

#[test]
fn seatbelt_policy_golden() {
    let mut output = String::new();
    for case in CASES {
        writeln!(output, "=== {} ===", case.name).unwrap();
        if case.mode == SandboxMode::Off {
            output.push_str(NO_LAUNCHER);
        } else {
            let mut profile = case.profile(Path::new("/fixture"));
            if case.mode == SandboxMode::Strict && !case.worker {
                let image =
                    Path::new("/fixture/store/session/bash-0000000000000001/io/startup-image");
                profile.data_policy.read_files.extend([
                    image.join("aft"),
                    image.join("shims/vercel"),
                    image.join("shims/npm"),
                    image.join("program-door.json"),
                ]);
                profile.write_deny.push(image.into());
            }
            let profile = native_profile(&profile, NativeBackend::Seatbelt).unwrap();
            let rendered = cortexkit_sandbox::test_support::render_seatbelt(&profile).unwrap();
            // This hard-coded root differs between Linux and macOS. Preserve
            // the rest of the rule, including the regex and the socket exception.
            let broker_root = aft::sandbox_spawn::managed_task_temp_root();
            let prefix = format!("^{}", regex::escape(broker_root.to_str().unwrap()));
            output.push_str(&rendered.replace(&prefix, "^/fixture/task-temp"));
        }
    }
    if let Some(path) = std::env::var_os("AFT_SEATBELT_GOLDEN_OUTPUT") {
        std::fs::write(path, output).expect("write rendered Seatbelt golden");
        return;
    }
    assert_eq!(output, include_str!("golden/seatbelt.golden"));
}

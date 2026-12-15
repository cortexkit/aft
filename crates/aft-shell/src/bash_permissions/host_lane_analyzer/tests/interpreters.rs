use super::*;

/// The kernel starts the interpreter on a script's `#!` line, a second
/// program on the host that the command never names. It must pass the same
/// program check as the script, or an approved script whose interpreter the
/// agent can replace runs the agent's code outside the sandbox.
fn script(f: &Fixture, rel: &str, line: &str) {
    let file = f.path(rel);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, format!("{line}\nfixture body\n")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A program policy that refuses one canonical path, as the write-bound
/// check refuses an interpreter inside the project.
fn refusing(f: &Fixture, rel: &str) -> impl FnMut(&Path, &Path) -> Result<(), ProgramRefusal> {
    let refused = f.canonical(rel);
    move |_, canonical| {
        if canonical == refused {
            Err(ProgramRefusal::AgentWritable)
        } else {
            Ok(())
        }
    }
}

#[test]
fn language_runtime_shebangs_are_refused_only_on_linux() {
    let f = Fixture::new();
    f.add_tools(&[
        "env",
        "python3.13",
        "nodejs",
        "bun",
        "deno",
        "ruby3.3",
        "perl",
        "php8.4",
        "lua5.4",
    ]);
    for runtime in [
        "python3.13",
        "nodejs",
        "bun",
        "deno",
        "ruby3.3",
        "perl",
        "php8.4",
        "lua5.4",
    ] {
        let direct = format!("#!{}", f.path(format!("bin/{runtime}")).display());
        let via_env = format!("#!{} {runtime}", f.path("bin/env").display());
        for line in [direct, via_env] {
            script(&f, "tools/tool", &line);
            if cfg!(target_os = "linux") {
                assert_eq!(
                    f.analyze("@/tools/tool"),
                    Err(NotProvable::Dispatcher),
                    "{runtime}: {line}"
                );
            } else {
                f.programs("@/tools/tool", &["tools/tool"]);
            }
        }
    }
}

#[test]
fn a_script_interpreter_must_pass_the_program_check() {
    let f = Fixture::new();
    f.exe("project/bin/bash");
    let project_shell = f.path("project/bin/bash");
    script(
        &f,
        "tools/project-shell-tool",
        &format!("#!{}", project_shell.display()),
    );
    script(
        &f,
        "tools/shell-tool",
        &format!("#! {} -u ", f.path("bin/bash").display()),
    );
    // The interpreter runs the checked script; it is checked but not granted.
    f.programs(
        "@/tools/shell-tool; @/tools/project-shell-tool",
        &["tools/shell-tool", "tools/project-shell-tool"],
    );
    assert_eq!(
        f.check(
            "@/tools/project-shell-tool",
            refusing(&f, "project/bin/bash")
        ),
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
    // An interpreter that is itself a script is followed to its own interpreter.
    script(
        &f,
        "tools/outer",
        &format!("#!{}", f.path("tools/project-shell-tool").display()),
    );
    assert_eq!(
        f.check("@/tools/outer", refusing(&f, "project/bin/bash")),
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
}

#[test]
fn an_env_interpreter_resolves_its_program_on_the_launch_path() {
    let f = Fixture::new();
    f.add_tools(&["env", "dash", "timeout"]);
    let env = f.path("bin/env");
    script(&f, "tools/shell-tool", &format!("#!{} dash", env.display()));
    f.programs("@/tools/shell-tool", &["tools/shell-tool"]);
    assert_eq!(
        f.check("@/tools/shell-tool", refusing(&f, "bin/dash")),
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
    for (name, line, reason) in [
        (
            "split",
            format!("#!{} -S node --x", env.display()),
            NotProvable::WrapperGrammar,
        ),
        (
            "bare",
            format!("#!{}", env.display()),
            NotProvable::WrapperGrammar,
        ),
        (
            "assign",
            format!("#!{} A=1", env.display()),
            NotProvable::WrapperGrammar,
        ),
        (
            "missing",
            format!("#!{} no-such-tool", env.display()),
            NotProvable::UnresolvedProgram,
        ),
        (
            "relative",
            format!("#!{} ./node", env.display()),
            NotProvable::RelativeProgram,
        ),
        (
            "wrapped",
            format!("#!{} timeout", env.display()),
            NotProvable::Dispatcher,
        ),
    ] {
        script(&f, &format!("tools/{name}"), &line);
        assert_eq!(f.analyze(&format!("@/tools/{name}")), Err(reason), "{name}");
    }
}

#[test]
fn wrapper_and_unreadable_interpreter_lines_are_refused() {
    let f = Fixture::new();
    f.add_tools(&["timeout", "xargs", "sudo", "busybox", "bash"]);
    for (name, line, reason) in [
        (
            "timeout",
            format!("#!{} 5", f.path("bin/timeout").display()),
            NotProvable::Dispatcher,
        ),
        (
            "xargs",
            format!("#!{}", f.path("bin/xargs").display()),
            NotProvable::Dispatcher,
        ),
        (
            "sudo",
            format!("#!{}", f.path("bin/sudo").display()),
            NotProvable::Dispatcher,
        ),
        (
            "busybox",
            format!("#!{} sh", f.path("bin/busybox").display()),
            NotProvable::Dispatcher,
        ),
        (
            "relative",
            "#!bin/bash".to_owned(),
            NotProvable::RelativeProgram,
        ),
        (
            "missing",
            format!("#!{}", f.path("bin/none").display()),
            NotProvable::UnresolvedProgram,
        ),
        (
            "long",
            format!("#!{}{}", f.path("bin/bash").display(), " ".repeat(600)),
            NotProvable::ProgramPath,
        ),
    ] {
        script(&f, &format!("tools/{name}"), &line);
        assert_eq!(f.analyze(&format!("@/tools/{name}")), Err(reason), "{name}");
    }
    // A shell is a language interpreter: the code it runs is the script.
    script(
        &f,
        "tools/shell-tool",
        &format!("#!{}", f.path("bin/bash").display()),
    );
    f.programs("@/tools/shell-tool", &["tools/shell-tool"]);
    // Interpreters that are scripts are followed only as deep as Linux goes.
    let mut previous = f.path("bin/bash");
    for depth in 0..6 {
        let rel = format!("chain/{depth}");
        script(&f, &rel, &format!("#!{}", previous.display()));
        previous = f.path(&rel);
    }
    assert_eq!(f.analyze("@/chain/5"), Err(NotProvable::UnresolvedProgram));
    f.programs("@/chain/2", &["chain/2"]);
}

/// On Linux an ELF program names its dynamic loader, which the kernel starts
/// first; it must pass the program check too.
#[cfg(target_os = "linux")]
#[test]
fn an_elf_program_loader_must_pass_the_program_check() {
    let f = Fixture::new();
    let program = Path::new("/bin/true").canonicalize().unwrap();
    let mut loaders = Vec::new();
    let result = analyze(
        &format!("'{}'", program.display()),
        BashShell::Bash,
        &f.path("bin/bash"),
        f.root.path(),
        &f.env,
        |_, canonical| {
            if canonical
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("ld-"))
            {
                loaders.push(canonical.to_path_buf());
                return Err(ProgramRefusal::AgentWritable);
            }
            Ok(())
        },
    );
    assert_eq!(
        result,
        Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
    );
    assert_eq!(loaders.len(), 1, "{loaders:?}");
}

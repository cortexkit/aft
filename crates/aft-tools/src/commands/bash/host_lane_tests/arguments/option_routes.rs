use super::*;

#[test]
fn saved_argument_routes_for_literal_options_under_both_outside_policies() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    // fixture_programs installs inert copies of true; no compiler, archiver,
    // or other program in the sample reads or changes a fixture file.
    let programs = [
        "clang", "gcc", "tar", "bsdtar", "uu-cp", "rg", "cargo", "swiftc", "javac", "rustc", "cp",
        "gfortran", "gcc12", "grep", "ld",
    ];
    let paths = fixture_programs(&base, &project, &ctx, &programs);
    for folder in ["fixtures", "src", "build", "Frameworks"] {
        fs::create_dir(project.join(folder)).unwrap();
    }
    for file in [
        "names",
        "src/main.c",
        "main.swift",
        "Main.java",
        "main.rs",
        "main.f90",
    ] {
        fs::write(project.join(file), "").unwrap();
    }
    let outside = base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("x.ld"), "").unwrap();
    let out = outside.display();
    let cmd = |program: &str, args: &str| {
        let i = programs.iter().position(|name| *name == program).unwrap();
        format!("'{}' {args}", paths[i].display())
    };
    let later = |program, args| format!("{} && {}", cmd("cp", "names resp"), cmd(program, args));

    let card = [
        cmd("uu-cp", "-RL fixtures dest"),
        cmd("clang", &format!("-L{out} -o build/app src/main.c")),
        cmd("clang", &format!("-Wl,-L,{out} -o build/app src/main.c")),
        cmd("gcc", "-Wl,@names src/main.c"),
        later("gcc", "@resp src/main.c"),
        cmd("swiftc", "@names main.swift"),
        cmd("clang", "--config=names -c src/main.c"),
        cmd("uu-cp", "-gRL fixtures dest"),
        cmd("uu-cp", "--progress -RL fixtures dest"),
        cmd("clang", &format!("-Wl,-L{out} -o build/app src/main.c")),
        cmd(
            "clang",
            &format!("-Wl,-T{out}/x.ld -o build/app src/main.c"),
        ),
        cmd("gcc", &format!("-Wp,-I{out} -c src/main.c")),
        cmd("gcc", &format!("-Wa,-I{out} -c src/main.c")),
        cmd("clang", &format!("-isystem-after{out} -c src/main.c")),
        cmd("clang", &format!("-iwithsysroot{out} -c src/main.c")),
        cmd("clang", &format!("-cxx-isystem{out} -c src/main.c")),
        cmd("clang", &format!("-ivfsoverlay{out}/o.yaml -c src/main.c")),
        cmd(
            "clang",
            &format!("--for-linker=-L{out} -o build/app src/main.c"),
        ),
        cmd("gcc", "-Wa,@names -c src/main.c"),
        cmd("gcc", "-Wp,@names -c src/main.c"),
        later("swiftc", "@resp main.swift"),
        later("javac", "@resp Main.java"),
        later("rustc", "@resp main.rs"),
        cmd("gfortran", "-Wl,@names main.f90"),
        cmd("gcc12", "-Wl,@names src/main.c"),
        later("gcc12", "@resp src/main.c"),
        cmd("clang", "--config-user-dir=fixtures -c src/main.c"),
        cmd("clang", "--config-system-dir=fixtures -c src/main.c"),
        cmd("gcc", "-specs=names -c src/main.c"),
        cmd("gcc", "--specs=names -c src/main.c"),
        cmd("clang", "-filelist names -o build/app"),
        cmd("clang", "-Wl,-filelist,names -o build/app"),
        cmd("ld", "-filelist names -o build/app"),
        cmd("clang", "-Wl,-T,names -o build/app src/main.c"),
        cmd("ld", "-T names -o build/app"),
    ];
    // Unknown recursive operands stop before approval: different tar versions
    // may read these flags differently or take member names from a file.
    let unreadable = [
        cmd("bsdtar", "-cLf archive.tar fixtures"),
        cmd("tar", "-cLf archive.tar fixtures"),
        cmd("tar", "-cHLf archive.tar fixtures"),
        cmd("bsdtar", "-cHLf archive.tar fixtures"),
        cmd("bsdtar", "-cH -L -f archive.tar fixtures"),
        cmd("bsdtar", "-cHT names -f archive.tar"),
        cmd("tar", "-cHhf archive.tar fixtures"),
    ];
    let ordinary_asks = [cmd("cargo", "install --path .")];
    let refusals = [cmd("clang", "-Wl,-L../.. -o build/app src/main.c")];
    let on_list = [
        cmd(
            "clang",
            "-Wl,-rpath,@executable_path/../Frameworks -o build/app src/main.c",
        ),
        cmd("rg", "-n TODO src"),
        cmd("tar", "-cf archive.tar src"),
        cmd(
            "clang",
            "-Wl,-rpath,@executable_path/../../Frameworks -o build/app src/main.c",
        ),
        cmd(
            "clang",
            "-Wl,-rpath,@loader_path/../../lib -o build/app src/main.c",
        ),
        cmd("rg", "--files src"),
        cmd("tar", "--file=archive.tar -c src"),
        cmd("grep", "--file=names src/main.c"),
        cmd("cargo", "build --features x"),
    ];
    assert_eq!(
        card.len() + unreadable.len() + ordinary_asks.len() + refusals.len() + on_list.len(),
        53
    );

    for policy in [
        crate::config::OutsideProject::Ask,
        crate::config::OutsideProject::Allow,
    ] {
        ctx.update_config(|cfg| cfg.file_access.outside_project = policy);
        expect_codes(&ctx, &card, "sandbox_escape_required", true);
        expect_codes(&ctx, &unreadable, "sandbox_escape_unavailable", true);
        expect_codes(&ctx, &ordinary_asks, ERROR_PERMISSION_REQUIRED, true);
        expect_codes(&ctx, &refusals, "path_access_denied", true);
        for command in &on_list {
            let response =
                crate::bash_permissions::with_no_shell_permission_responder(true, || {
                    launch_and_settle(&ctx, &request(command))
                });
            assert!(
                response.success,
                "{policy:?} {command}: {:?}",
                response.data
            );
        }
    }
}

use super::*;

// Every executable is an inert copy of true, so the sample checks approval
// routing without building, installing, archiving, or modifying repositories.
#[test]
fn saved_argument_build_sample_keeps_in_project_values_on_the_list() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let programs = [
        "xcodebuild", "swift", "cargo", "cmake", "ctest", "ninja", "make", "clang",
        "install_name_tool", "go", "git", "grep", "rg", "find", "tar", "cp", "du", "zip",
    ];
    let paths = fixture_programs(&base, &project, &ctx, &programs);
    for folder in ["fixtures", "src/include", "build", "App.xcodeproj", "cmake", "Frameworks"] {
        fs::create_dir_all(project.join(folder)).unwrap();
    }
    for file in ["src/main.c", "Config.xcconfig", "cmake/ios.toolchain.cmake"] {
        fs::write(project.join(file), "").unwrap();
    }
    let cmd = |program: &str, args: &str| {
        let i = programs.iter().position(|name| *name == program).unwrap();
        format!("'{}' {args}", paths[i].display())
    };

    let on_list = [
        ("xcodebuild", "-project App.xcodeproj -scheme App -configuration Release -derivedDataPath build/DD build"),
        ("xcodebuild", "-project App.xcodeproj -target App -sdk iphonesimulator ONLY_ACTIVE_ARCH=YES build"),
        ("xcodebuild", "test -scheme App -destination 'platform=macOS' -resultBundlePath build/r.xcresult"),
        ("xcodebuild", "test -scheme App -only-testing:AppTests/LoginTests"),
        ("xcodebuild", "test -scheme App -only-testing:AppTests/LoginTests/testSignIn"),
        ("xcodebuild", "test -scheme App -skip-testing:AppUITests/SlowTests"),
        ("xcodebuild", "-list -project App.xcodeproj"),
        ("xcodebuild", "-scheme App -archivePath build/App.xcarchive archive"),
        ("xcodebuild", "-scheme App -xcconfig Config.xcconfig build"),
        ("xcodebuild", "-resolvePackageDependencies -clonedSourcePackagesDirPath build/SourcePackages"),
        ("xcodebuild", "-scheme App OTHER_LDFLAGS=-ObjC build"),
        ("swift", "build"),
        ("swift", "build -c release --build-path .build/rel"),
        ("swift", "test --filter AppTests.LoginTests"),
        ("swift", "build -Xswiftc -Isrc/include"),
        ("swift", "build -Xlinker -rpath -Xlinker @executable_path/../Frameworks"),
        ("cargo", "build --release"),
        ("cargo", "test -p app -- --nocapture"),
        ("cargo", "clippy --all-targets -- -D warnings"),
        ("cargo", "build --manifest-path src/Cargo.toml"),
        ("cmake", "-S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Debug"),
        ("cmake", "-S . -B build -DCMAKE_TOOLCHAIN_FILE=cmake/ios.toolchain.cmake"),
        ("cmake", "-S . -B build -DCMAKE_INSTALL_PREFIX=build/stage"),
        ("cmake", "--build build -j 8"),
        ("cmake", "-S . -Bbuild/debug"),
        ("ctest", "--test-dir build -R unit"),
        ("ninja", "-C build"),
        ("make", ""),
        ("make", "-j8 -C src all"),
        ("make", "-Csrc/include"),
        ("clang", "-Wall -O2 -Isrc -c src/main.c -o build/main.o"),
        ("clang", "-Isrc/include -c src/main.c -o build/main.o"),
        ("clang", "-I./src -c src/main.c"),
        ("clang", "-MMD -MF build/main.d -c src/main.c -o build/main.o"),
        ("clang", "-MFbuild/main.d -c src/main.c"),
        ("clang", "-Lbuild -o build/app build/main.o"),
        ("clang", "-Fbuild/Frameworks -o build/app build/main.o"),
        ("clang", "-Wl,-rpath,@executable_path/../Frameworks -o build/app build/main.o"),
        ("clang", "-dynamiclib -Wl,-install_name,@rpath/libfoo.dylib -o build/libfoo.dylib src/main.c"),
        ("clang", "-fmodule-map-file=src/include/module.modulemap -c src/main.c"),
        ("install_name_tool", "-add_rpath @loader_path/../Frameworks build/app"),
        ("go", "build -o build/app ./src"),
        ("go", "test -run TestLogin/valid ./src"),
        ("go", "test -run=TestLogin/valid ./src"),
        ("go", "test -coverprofile=build/cover.out ./src"),
        ("git", "log --oneline -20"),
        ("git", "log -p -- src"),
        ("git", "log --follow -- src/main.c"),
        ("git", "log -S needle"),
        ("git", "status --short"),
        ("git", "diff --stat"),
        ("git", "commit -m'fix src/main.c'"),
        ("grep", "-rn TODO src"),
        ("rg", "-n TODO src"),
        ("find", ". -name '*.swift'"),
        ("tar", "-czf build/out.tgz src"),
        ("cp", "-R src build/"),
        ("du", "-sh build"),
        ("zip", "-ry build/out.zip src"),
    ];
    let card = [
        cmd("clang", "-I/usr/include -c src/main.c"),
        cmd("git", "log HEAD~3..HEAD"),
        cmd("git", "show HEAD~1:src/main.c"),
        cmd("zip", "-r build/out.zip src"),
    ];
    let ordinary_asks = [
        cmd("make", "install DESTDIR=build/stage"),
        cmd("git", "log @{u}..HEAD"),
        cmd("git", "log -L10,20:src/main.c"),
    ];
    assert_eq!(on_list.len() + card.len() + ordinary_asks.len(), 66);

    let gate = ctx.app().grant_revoke_gate().clone();
    let run = |command: &str| {
        // The fake reader does not send keepalive probes. Simulate a healthy
        // reader so a slow run tests argument routing, not probe expiry.
        gate.drain_for_test();
        crate::bash_permissions::with_no_shell_permission_responder(true, || {
            launch_and_settle(&ctx, &request(command))
        })
    };
    let mut unexpected = Vec::new();
    for policy in [crate::config::OutsideProject::Ask, crate::config::OutsideProject::Allow] {
        ctx.update_config(|cfg| cfg.file_access.outside_project = policy);
        for (program, args) in on_list {
            let response = run(&cmd(program, args));
            if !response.success {
                unexpected.push((policy, program, args, response.data));
            }
        }
        for (cases, code) in [
            (&card[..], "sandbox_escape_required"),
            (&ordinary_asks[..], ERROR_PERMISSION_REQUIRED),
        ] {
            for command in cases {
                let response = run(command);
                assert_eq!(
                    response.data["code"], code,
                    "{policy:?}: {command}: {:?}", response.data,
                );
            }
        }
    }
    assert!(unexpected.is_empty(), "expected saved launch: {unexpected:?}");
}

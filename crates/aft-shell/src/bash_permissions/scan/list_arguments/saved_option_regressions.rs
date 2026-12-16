use super::{unresolved, unresolved_words, Path};

fn assert_words(root: &Path, commands: &[&str], expected: bool) {
    let mismatches: Vec<_> = commands
        .iter()
        .filter(|command| unresolved_words(command, root) != expected)
        .collect();
    assert!(
        mismatches.is_empty(),
        "expected unresolved={expected}: {mismatches:?}"
    );
}

fn assert_wrapper_checks_compiler_config(wrapper: &str) {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::write(root.join("options.cfg"), "# Empty compiler configuration\n").unwrap();
    // Collecting arguments must not open even a project-local config. Its
    // contents are not part of the command the saved-program scanner checks.
    assert!(unresolved_words(
        &format!("{wrapper} /toolchain/bin/clang --config=options.cfg sample.c"),
        &root,
    ));
    assert!(!unresolved_words(
        &format!("{wrapper} /toolchain/bin/clang -c sample.c"),
        &root,
    ));
}

#[test]
fn wrapped_argument_scan_checks_gnu_nohup_child_options() {
    assert_wrapper_checks_compiler_config("gnohup --");
    assert_wrapper_checks_compiler_config("gnohup -- /toolchain/bin/uu-env");
}

#[test]
fn wrapped_argument_scan_checks_uutils_env_child_options() {
    assert_wrapper_checks_compiler_config("uu-env");
}

#[test]
fn list_arguments_parse_forwarded_options_as_target_arguments() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    assert_words(
        &root,
        &[
            "clang -Wl,-L/fixtures",
            "clang -Wl,-T/fixtures/link.ld",
            "gcc -Wp,-I/fixtures",
            "gcc -Wa,-I,/fixtures",
            "clang -Xlinker -L/fixtures",
            "gcc -Xpreprocessor -I/fixtures",
            "gcc -Xassembler -I/fixtures",
            "clang --for-linker=-L/fixtures",
            "clang -Wl,--,-L/fixtures",
        ],
        true,
    );
    assert_words(
        &root,
        &[
            "clang -Wl,-Lbuild/lib",
            "gcc -Wp,-Isrc/include",
            "gcc -Wa,-I,src/include",
        ],
        false,
    );
}

#[test]
fn list_arguments_check_paths_attached_to_driver_options() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    assert_words(
        &root,
        &[
            "clang -isystem-after/fixtures",
            "clang -iwithsysroot/fixtures",
            "clang -cxx-isystem/fixtures",
            "clang -ivfsoverlay/fixtures/overlay.yaml",
            "clang -test-option~/fixtures",
            "clang -test-option../fixtures",
            "clang -test-option./../fixtures",
            "clang --test-option=/fixtures",
            "clang --test-option=../fixtures",
        ],
        true,
    );
    assert_words(
        &root,
        &[
            "clang -Isrc/include",
            "clang -isystemsrc/include",
            "clang -fmodule-map-file=src/module.modulemap",
            "clang -test-option./src/include",
            "clang -DNAME=two/three",
            "clang -O2 -Wall -std=c++20",
        ],
        false,
    );
}

#[test]
fn list_arguments_check_response_files_across_driver_families() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::write(root.join("names"), "").unwrap();
    assert_words(
        &root,
        &[
            "swiftc @missing main.swift",
            "javac @missing Main.java",
            "rustc @missing main.rs",
            "gcc12 @missing",
            "aarch64-linux-gnu-g++13.2 @missing",
            "gfortran-12 -Wl,@missing",
            "cpp @missing",
            "gcc -Wa,@names",
            "gcc -Wp,@names",
            "clang -Xlinker @missing",
            "clang --for-linker=@missing",
            "ld @missing",
        ],
        true,
    );
    for program in ["swiftc", "javac", "rustc", "gcc12"] {
        let command = format!("cp names response && {program} @response");
        assert!(unresolved(&command, &root), "{command}");
    }
    assert_words(&root, &["tool @missing"], false);
}

#[test]
fn list_arguments_card_visible_driver_configs_and_input_lists() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    assert_words(
        &root,
        &[
            "clang --config-user-dir=fixtures",
            "clang --config-system-dir fixtures",
            "gcc -specs=names",
            "gcc --specs=names",
            "clang -filelist names",
            "clang -Wl,-filelist,names",
            "ld -filelist names",
            "clang -Wl,-T,names",
            "ld -Tnames",
            "ld --script=names",
            "ld -c names",
        ],
        true,
    );
    assert_words(
        &root,
        &["clang -c main.c", "clang -target aarch64-linux-gnu"],
        false,
    );
}

#[test]
fn list_arguments_read_bsd_tar_h_as_a_flag() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("fixtures")).unwrap();
    assert_words(
        &root,
        &[
            "bsdtar -cHLf archive.tar fixtures",
            "tar -cHLf archive.tar fixtures",
            "bsdtar -cH -L -f archive.tar fixtures",
            "bsdtar -cHT names -f archive.tar",
            "bsdtar -cHI names -f archive.tar",
            "tar -cHhf archive.tar fixtures",
        ],
        true,
    );
    assert_words(&root, &["bsdtar -cHf archive.tar fixtures"], false);
}

#[test]
fn list_arguments_read_uutils_cp_progress_as_a_flag() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("fixtures")).unwrap();
    assert_words(
        &root,
        &[
            "uu-cp -gRL fixtures dest",
            "uu-cp --progress -RL fixtures dest",
        ],
        true,
    );
    assert_words(&root, &["uu-cp -gR fixtures dest"], false);
}

#[test]
fn list_arguments_prefer_exact_options_and_scope_abbreviations_to_the_program() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    assert_words(
        &root,
        &[
            "rg --files src",
            "tar --file=archive.tar -c src",
            "grep --file=names src/main.c",
            "cargo install --path .",
            "git commit --file=names",
            "rg --fol pattern src",
            "cargo build --files0=names",
        ],
        false,
    );
    assert_words(
        &root,
        &[
            "tar --files-f=names -cf archive.tar",
            "git add --pathspec-from=names",
            "sort --files0=names",
        ],
        true,
    );
}

#[test]
fn list_arguments_preserve_macho_loader_tokens_as_linker_values() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    assert_words(
        &root,
        &[
            "clang -Wl,-rpath,@executable_path/../../Frameworks",
            "clang -Wl,-rpath,@loader_path/../../lib",
            "clang -Wl,-install_name=@rpath/../../libFixture.dylib",
            "clang -Xlinker -rpath -Xlinker @loader_path/../../lib",
            "ld -rpath @loader_path/../../lib",
        ],
        false,
    );
    assert_words(
        &root,
        &["gcc @rpath/names", "gcc -Wl,@loader_path/names"],
        true,
    );
}

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::Command;

fn enabled_features<'a>(features: &'a toml::Value, seeds: &[&'a str]) -> BTreeSet<&'a str> {
    let mut pending = seeds.to_vec();
    let mut enabled = BTreeSet::new();
    while let Some(feature) = pending.pop() {
        if enabled.insert(feature) {
            if let Some(dependencies) = features.get(feature).and_then(toml::Value::as_array) {
                pending.extend(dependencies.iter().map(|value| value.as_str().unwrap()));
            }
        }
    }
    enabled
}

#[test]
fn aft_pipe_is_not_selected_for_release_builds_or_cargo_install() {
    let manifest: toml::Value = include_str!("../../Cargo.toml").parse().unwrap();
    let pipe = manifest["bin"]
        .as_array()
        .unwrap()
        .iter()
        .find(|bin| bin["name"].as_str() == Some("aft-pipe"))
        .unwrap();
    let required = pipe["required-features"].as_array().unwrap();
    assert_eq!(required.len(), 1);
    assert_eq!(required[0].as_str(), Some("stdin-loop"));
    assert_eq!(pipe["test"].as_bool(), Some(false));

    let features = &manifest["features"];
    for selected in [
        &["default"][..],
        &["default", "wasm-grammars"],
        &["default", "wasm-grammars", "built-in-windows-launcher"],
    ] {
        let enabled = enabled_features(features, selected);
        assert!(!enabled.contains("stdin-loop"), "{selected:?}: {enabled:?}");
    }
    assert!(enabled_features(features, &["test-hooks"]).contains("stdin-loop"));
}

#[test]
#[cfg(target_os = "linux")]
fn aft_pipe_sources_are_not_in_the_crate_package() {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target = tempfile::tempdir().expect("isolated cargo package target");
    let output = Command::new(cargo)
        .args([
            "package",
            "--list",
            "--offline",
            "--allow-dirty",
            "-p",
            "agent-file-tools",
        ])
        .current_dir(crate::test_helpers::cargo_manifest_dir())
        .env("CARGO_TARGET_DIR", target.path())
        .output()
        .expect("list the crate's published files");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).unwrap().replace('\\', "/");
    let files: BTreeSet<_> = listing.lines().collect();
    for path in [
        "src/main.rs",
        "src/lib.rs",
        "src/start_modules.rs",
        "src/dispatch/commands.rs",
    ] {
        assert!(files.contains(path), "missing {path} in package listing");
    }
    assert!(!files.contains("src/aft_pipe.rs"));
    assert!(!files.iter().any(|name| name.starts_with("src/pipe/")));
}

fn assert_no_pipe_reference(path: &Path) {
    let source =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert!(
        !source.contains("aft-pipe"),
        "{} names the test-only binary",
        path.display()
    );
    assert!(
        !source.contains("stdin-loop"),
        "{} selects the test-only feature",
        path.display()
    );
    for line in source.lines() {
        if line.contains("cargo build")
            || line.contains("cargo rustc")
            || line.contains("cross build")
        {
            assert!(
                !line.contains("test-hooks") && !line.contains("--all-features"),
                "{} enables test-only features: {line}",
                path.display()
            );
        }
    }
}

#[test]
fn aft_pipe_is_not_named_by_release_or_packaging_sources() {
    let crate_root = crate::test_helpers::cargo_manifest_dir();
    let root = crate_root.parent().unwrap().parent().unwrap();
    for path in [
        ".github/workflows/release.yml",
        ".github/workflows/_release-macos.yml",
        ".github/workflows/crates-retry.yml",
        ".github/actions/release-darwin-arm64/action.yml",
        ".github/actions/release-darwin-x64/action.yml",
        "scripts/stage-card.sh",
        "scripts/dev-rebuild.sh",
        "scripts/ci-stage-aft.py",
    ] {
        assert_no_pipe_reference(&root.join(path));
    }
    for directory in ["scripts", "scripts/lib", ".github/workflows"] {
        for entry in fs::read_dir(root.join(directory)).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if entry.file_type().unwrap().is_file()
                && !name.starts_with("test_")
                && ["release", "package", "publish"]
                    .iter()
                    .any(|word| name.contains(word))
            {
                assert_no_pipe_reference(&entry.path());
            }
        }
    }
}

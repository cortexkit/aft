use super::*;
use crate::sandbox_spawn::policy_fixture::SandboxFixture;

fn fixture() -> (tempfile::TempDir, PathBuf, SandboxFixture) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let ctx = SandboxFixture::new(Default::default());
    (dir, home, ctx)
}

fn configure(ctx: &SandboxFixture, deny: Vec<PathBuf>, allow: Vec<PathBuf>) {
    ctx.update_config(|config| {
        config.sandbox.write_deny = deny;
        config.sandbox.write_allow = allow;
    });
}

#[test]
fn protected_folders_are_empty_without_the_setting() {
    let (_dir, home, ctx) = fixture();
    std::fs::create_dir(home.join("Work")).unwrap();
    configure(&ctx, vec![], vec![home.join("Work")]);
    let folders = ProtectedFolders::resolve(&ctx, &home).unwrap();
    assert!(folders.denies.is_empty());
    assert!(folders.write_allow.is_empty());
}

#[test]
fn protected_folders_expand_home_deduplicate_and_keep_missing_paths() {
    let (_dir, home, ctx) = fixture();
    std::fs::create_dir(home.join("code")).unwrap();
    configure(
        &ctx,
        vec!["~/code".into(), home.join("code"), home.join("later/on")],
        vec![],
    );
    let folders = ProtectedFolders::resolve(&ctx, &home).unwrap();
    assert_eq!(folders.denies, [home.join("code"), home.join("later/on")]);
    assert!(folders.cover(&home.join("code/project")));
    assert!(!folders.cover(&home.join("code-2")));
}

#[test]
fn protected_folders_refuse_relative_paths() {
    let (_dir, home, ctx) = fixture();
    configure(&ctx, vec!["code".into()], vec![]);
    let error = ProtectedFolders::resolve(&ctx, &home).unwrap_err();
    assert!(error.contains("sandbox.write_deny"), "{error}");
}

#[test]
fn protected_folders_give_way_only_to_write_allow_folders_inside_them() {
    let (_dir, home, ctx) = fixture();
    for path in ["code/allowed", "code/both", "elsewhere"] {
        std::fs::create_dir_all(home.join(path)).unwrap();
    }
    configure(
        &ctx,
        vec![home.join("code"), home.join("code/both")],
        vec![
            home.join("code/allowed"),
            home.join("code/both"),
            home.join("code/missing"),
            home.join("elsewhere"),
        ],
    );
    let folders = ProtectedFolders::resolve(&ctx, &home).unwrap();
    assert_eq!(folders.write_allow, [home.join("code/allowed")]);
    #[cfg(unix)]
    {
        assert_eq!(
            folders.write_allow_outside(&[&[home.join("other-checkout")]]),
            [home.join("code/allowed")]
        );
        assert!(folders
            .write_allow_outside(&[&[home.join("code/allowed")]])
            .is_empty());
    }
}

#[cfg(unix)]
#[test]
fn protected_folders_cover_a_link_and_its_target() {
    let (_dir, home, ctx) = fixture();
    std::fs::create_dir(home.join("real")).unwrap();
    std::os::unix::fs::symlink(home.join("real"), home.join("link")).unwrap();
    configure(&ctx, vec![home.join("link")], vec![home.join("link")]);
    let folders = ProtectedFolders::resolve(&ctx, &home).unwrap();
    assert_eq!(folders.denies, [home.join("link"), home.join("real")]);
    assert!(folders.write_allow.is_empty(), "both name the same folder");
}

#[test]
fn windows_protects_only_folders_inside_writable_ones() {
    let (_dir, home, ctx) = fixture();
    let project = home.join("code/project");
    for path in ["code/project/inner", "code/other", "temp"] {
        std::fs::create_dir_all(home.join(path)).unwrap();
    }
    let mut profile = SandboxProfile::build(
        vec![project.clone()],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        home.join("temp"),
    )
    .unwrap();
    configure(
        &ctx,
        vec![
            home.join("code"),
            home.join("code/other"),
            project.clone(),
            project.join("inner"),
            project.join("later"),
        ],
        vec![],
    );
    let folders = ProtectedFolders::resolve(&ctx, &home).unwrap();
    protect_inside_writable(&mut profile, &folders);
    assert_eq!(profile.read_allow, [project.join("inner")]);
    assert_eq!(profile.write_deny, [project.join("later")]);
    assert_eq!(profile.write_allow_roots()[0], project);
}

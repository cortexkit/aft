use super::*;

struct Folder {
    _dir: tempfile::TempDir,
    root: PathBuf,
    settings: PathBuf,
}

impl Folder {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let settings = root.join("config/cortexkit");
        std::fs::create_dir_all(settings.join("nested")).unwrap();
        Self {
            _dir: dir,
            root,
            settings,
        }
    }

    fn call(&self, approval: &Arc<FixedApproval>, tool: Tool) -> ToolCall {
        ToolCall::enter(approval.clone(), self.settings.clone(), tool)
    }
}

#[test]
fn settings_approval_admits_only_plain_jsonc_files_directly_in_the_folder() {
    let folder = Folder::new();
    let settings = &folder.settings;
    std::fs::write(settings.join("sample.jsonc"), "{}").unwrap();
    std::fs::create_dir(settings.join("folder.jsonc")).unwrap();
    std::fs::write(folder.root.join("elsewhere.jsonc"), "{}").unwrap();
    std::fs::write(settings.join("two-names.jsonc"), "{}").unwrap();
    std::fs::hard_link(
        settings.join("two-names.jsonc"),
        folder.root.join("other-name.jsonc"),
    )
    .unwrap();

    let approval = FixedApproval::new(true, true);
    assert!(!admit(&settings.join("sample.jsonc")), "no tool call runs");
    let _call = folder.call(&approval, Tool::Write);
    assert!(admit(&settings.join("sample.jsonc")));
    assert!(admit(&settings.join("new.jsonc")));
    for refused in [
        settings.join("notes.json"),
        settings.join("sample.jsonc.bak"),
        settings.join(".jsonc"),
        settings.join("nested/sample.jsonc"),
        settings.join("folder.jsonc"),
        settings.join("missing/sample.jsonc"),
        settings.join("two-names.jsonc"),
        folder.root.join("elsewhere.jsonc"),
        settings.clone(),
    ] {
        assert!(!admit(&refused), "{}", refused.display());
        assert!(!is_admitted(&refused), "{}", refused.display());
    }
}

#[cfg(unix)]
#[test]
fn settings_approval_admits_no_link_and_no_file_replaced_by_one() {
    use std::os::unix::fs::symlink;
    let folder = Folder::new();
    let target = folder.root.join("target.jsonc");
    std::fs::write(&target, "{}").unwrap();
    let link = folder.settings.join("link.jsonc");
    symlink(&target, &link).unwrap();
    let approval = FixedApproval::new(true, true);
    let _call = folder.call(&approval, Tool::Write);
    assert!(!admit(&link));
    assert!(!admit(&target));

    let file = folder.settings.join("sample.jsonc");
    std::fs::write(&file, "{}").unwrap();
    assert!(admit(&file));
    before_write(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    symlink(&target, &file).unwrap();
    assert!(before_write(&file).is_err(), "the file became a link");
    std::fs::remove_file(&file).unwrap();
    std::fs::hard_link(&target, &file).unwrap();
    assert!(before_write(&file).is_err(), "the file got a second name");

    // The settings folder itself may be a link, as for a dotfiles repository.
    std::fs::remove_file(&file).unwrap();
    before_write(&file).unwrap();
    std::fs::rename(&folder.settings, folder.root.join("moved")).unwrap();
    symlink(folder.root.join("moved/nested"), &folder.settings).unwrap();
    before_write(&file).unwrap();
    assert!(!admit(&folder.root.join("moved/sample.jsonc")));
}

#[test]
fn settings_approval_needs_the_announcement_and_the_answer() {
    let folder = Folder::new();
    let file = folder.settings.join("sample.jsonc");
    for (announced, answer) in [(false, true), (true, false), (false, false)] {
        let approval = FixedApproval::new(announced, answer);
        let _call = folder.call(&approval, Tool::Write);
        assert!(!admit(&file), "announced {announced}, answer {answer}");
        // A known "off" doesn't wait for the service.
        assert_eq!(
            approval.asked.load(Ordering::SeqCst),
            usize::from(announced)
        );
        before_write(&file).expect("a write with a permission isn't checked here");
    }
}

#[test]
fn settings_approval_admits_only_files_that_the_service_holds_back() {
    let folder = Folder::new();
    let approval = FixedApproval::holding(&[
        "sample.jsonc",
        "sample.module.jsonc",
        "aft.jsonc",
        "aft.module.jsonc",
        "magic-context.jsonc",
        "magic-context.module.jsonc",
    ]);
    let _call = folder.call(&approval, Tool::Write);
    assert!(admit(&folder.settings.join("sample.jsonc")));
    assert!(admit(&folder.settings.join("sample.module.jsonc")));
    assert!(!admit(&folder.settings.join("other.jsonc")));
    assert_eq!(approval.asked.load(Ordering::SeqCst), 3);

    // Files that plugins read past the service keep the permission, whatever
    // the service answers.
    for name in [
        "aft.jsonc",
        "AFT.jsonc",
        "aft.module.jsonc",
        "AFT.MODULE.jsonc",
        "magic-context.jsonc",
        "magic-context.module.jsonc",
    ] {
        assert!(!admit(&folder.settings.join(name)), "{name}");
    }
    assert_eq!(approval.asked.load(Ordering::SeqCst), 3);
}

#[test]
fn settings_approval_asks_about_the_name_that_the_file_has_on_disk() {
    let folder = Folder::new();
    let real = folder.settings.join("sample.jsonc");
    let other = folder.settings.join("Sample.jsonc");
    let lower = FixedApproval::holding(&["sample.jsonc"]);
    let upper = FixedApproval::holding(&["Sample.jsonc"]);
    {
        let _call = folder.call(&lower, Tool::Write);
        assert!(!admit(&other), "it would be created with this spelling");
    }
    std::fs::write(&real, "{}").unwrap();
    // Only where letter case doesn't count is this the same file.
    let same_file = other.exists();
    let _call = folder.call(&upper, Tool::Write);
    assert_eq!(admit(&other), !same_file);
    assert!(!admit(&real));
    drop(_call);
    let _call = folder.call(&lower, Tool::Write);
    assert_eq!(admit(&other), same_file);
}

#[test]
fn settings_approval_is_asked_again_before_each_write_on_any_thread() {
    let folder = Folder::new();
    let file = folder.settings.join("sample.jsonc");
    let approval = FixedApproval::new(true, true);
    let call = folder.call(&approval, Tool::Write);
    assert!(admit(&file));
    before_write(&file).unwrap();
    before_write(&folder.root.join("other.jsonc")).unwrap();
    assert_eq!(approval.asked.load(Ordering::SeqCst), 2);

    approval.answer.store(false, Ordering::SeqCst);
    let error = before_write(&file).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    let other = file.clone();
    assert!(std::thread::spawn(move || before_write(&other).is_err())
        .join()
        .unwrap());

    approval.answer.store(true, Ordering::SeqCst);
    before_write(&file).unwrap();
    approval.announced.store(false, Ordering::SeqCst);
    assert!(before_write(&file).is_err());
    drop(call);
    before_write(&file).expect("the next call has its own permission");
    assert!(!admit(&file));
}

#[test]
fn settings_approval_leaves_deleting_to_the_usual_permission() {
    let folder = Folder::new();
    let approval = FixedApproval::new(true, true);
    let old = folder.settings.join("old.jsonc");
    let new = folder.settings.join("new.jsonc");
    std::fs::write(&old, "{}").unwrap();
    {
        let _call = folder.call(&approval, Tool::Write);
        {
            let _usual = usual_permission();
            assert!(!admit(&old));
        }
        assert!(admit(&old) && admit(&new));
        before_write(&old).unwrap();
        before_write(&new).unwrap();
        std::fs::write(&new, "{}").unwrap();
        assert!(before_remove(&old).is_err());
        before_remove(&new).expect("the call created it");
        assert!(before_link(&new).is_err());
    }
    let _call = folder.call(&approval, Tool::Undo);
    assert!(admit(&new));
    before_remove(&new).unwrap();
    approval.answer.store(false, Ordering::SeqCst);
    assert!(before_remove(&new).is_err());
}

#[test]
fn settings_file_is_kept_until_the_service_says_that_approval_is_off() {
    let standalone = UserFile(AtomicU8::new(UserFile::NO_SERVICE));
    for on in [None, Some(true), Some(false)] {
        standalone.note(on);
        assert!(!standalone.keeps(), "{on:?}");
    }
    let module = UserFile(AtomicU8::new(UserFile::NO_SERVICE));
    module.expect_service();
    assert!(module.keeps(), "nothing is known yet");
    for (on, keeps) in [
        (Some(false), false),
        (Some(true), true),
        (Some(false), false),
        (None, true),
    ] {
        module.note(on);
        assert_eq!(module.keeps(), keeps, "{on:?}");
    }
}

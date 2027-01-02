use super::*;
use std::fs;

#[test]
fn windows_mxc_balanced_delete_and_write_bounds() {
    let Some(mut fixture) = Fixture::new() else {
        assert!(std::env::var_os("AFT_REQUIRE_MXC_BALANCED_TEST").is_none());
        return;
    };
    let home = fixture._root.path().join("Made-up Home");
    let documents = home.join("Documents and Photos");
    let dot = home.join(".tool");
    let app_data = home.join("AppData/Local/Test Tool");
    let allowed = home.join("Allowed Folder");
    for folder in [&fixture.project, &documents, &dot, &app_data, &allowed] {
        fs::create_dir_all(folder).unwrap();
        for name in ["overwrite.txt", "delete.txt", "move.txt"] {
            fs::write(folder.join(name), b"original").unwrap();
        }
    }
    fixture.home = Some(home);
    let mut aft = fixture.configure_profile(
        false,
        0,
        OsStr::new(""),
        None,
        "credentials",
        std::slice::from_ref(&allowed),
    );
    expect(&mut aft, r".\guest.exe temp-file-changes", "add OK", 0);
    for folder in [&fixture.project, &documents, &dot, &app_data, &allowed] {
        let command = format!(
            r".\guest.exe file-changes '{}'",
            folder.to_string_lossy().replace('\'', "''")
        );
        let response = run(&mut aft, &command, false);
        eprintln!("Balanced operations in {}: {response:#}", folder.display());
        if folder == &fixture.project || folder == &allowed {
            expect_response(&response, &command, "add OK", 0);
        }
    }
}

use super::*;
use std::fs;

const NOTICE: &str = "AFT's sandbox keeps commands from changing files outside the project:";

#[test]
fn windows_mxc_balanced_delete_and_write_bounds() {
    let Some(mut fixture) = Fixture::new() else {
        assert!(std::env::var_os("AFT_REQUIRE_MXC_BALANCED_TEST").is_none());
        return;
    };
    let root = fixture._root.path().canonicalize().unwrap();
    let home = aft::windows_path::normalize_windows_path(&root).join("Made-up Home");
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
    fixture.home = Some(home.clone());
    let mut aft = fixture.configure_profile(
        false,
        0,
        OsStr::new(""),
        None,
        "credentials",
        std::slice::from_ref(&allowed),
    );
    let temp_command = r".\guest.exe temp-file-changes";
    assert_allowed(&run(&mut aft, temp_command, false), temp_command);
    for (folder, writable) in [
        (&fixture.project, true),
        (&documents, false),
        (&dot, false),
        (&app_data, false),
        (&allowed, true),
    ] {
        let command = format!(
            r".\guest.exe file-changes '{}'",
            folder.to_string_lossy().replace('\'', "''")
        );
        let response = run(&mut aft, &command, false);
        if writable {
            assert_allowed(&response, &command);
            assert_eq!(fs::read(folder.join("overwrite.txt")).unwrap(), b"changed");
            for removed in ["delete.txt", "move.txt"] {
                assert!(!folder.join(removed).try_exists().unwrap());
            }
            assert_eq!(fs::read(folder.join("added.txt")).unwrap(), b"new");
            assert_eq!(fs::read(folder.join("moved.txt")).unwrap(), b"original");
        } else {
            expect_response(&response, &command, NOTICE, 4);
            let output = response["output"].as_str().unwrap();
            assert_eq!(output.matches(NOTICE).count(), 1, "{response}");
            assert_eq!(
                output.matches("Access is denied. (os error 5)").count(),
                4,
                "{response}"
            );
            let relative = folder
                .strip_prefix(&home)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            assert!(
                output.contains(&format!(
                    "{NOTICE} ~/{relative}/overwrite.txt (and 3 more)."
                )),
                "{response}"
            );
            for unchanged in ["overwrite.txt", "delete.txt", "move.txt"] {
                assert_eq!(fs::read(folder.join(unchanged)).unwrap(), b"original");
            }
            for absent in ["added.txt", "moved.txt"] {
                assert!(!folder.join(absent).try_exists().unwrap());
            }
        }
    }
}

fn assert_allowed(response: &Value, command: &str) {
    for operation in ["overwrite", "delete", "move", "add"] {
        expect_response(response, command, &format!("{operation} OK"), 0);
    }
    assert!(
        !response["output"].as_str().unwrap().contains(NOTICE),
        "{response}"
    );
}

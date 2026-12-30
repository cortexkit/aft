use super::*;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

fn recorded_output(section: &str) -> Output {
    let (_, body) = section.trim_start().split_once('\n').unwrap();
    let (streams, code) = body.split_once("--- exit ").unwrap();
    let (stdout, stderr) = streams.split_once("--- stderr\n").unwrap();
    let code: i32 = code.lines().next().unwrap().parse().unwrap();
    Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: stdout.as_bytes().into(),
        stderr: stderr.as_bytes().into(),
    }
}

#[test]
fn sudo_check_captured_listings_never_prove_no_password_when_sudo_required_one() {
    let crate_dir = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let fixture_dir = Path::new(&crate_dir).join("tests/fixtures/sudo-listings");
    let mut checked = 0;
    for file in std::fs::read_dir(fixture_dir).unwrap() {
        let file = file.unwrap().path();
        if file.extension() != Some(OsStr::new("txt")) {
            continue;
        }
        let host = file.file_stem().unwrap().to_str().unwrap();
        let bare = matches!(
            host,
            "macos-15" | "ubuntu-22.04" | "debian-12" | "ubuntu-26.04"
        );
        let contents = std::fs::read_to_string(&file).unwrap();
        for case in contents.split("### case ").skip(1) {
            let name = case.lines().next().unwrap();
            let (_, listings) = case.split_once("--- $ sudo ").unwrap();
            let (listings, truth) = listings.split_once("--- truth\n").unwrap();
            let listings: Vec<_> = listings.split("--- $ sudo ").map(recorded_output).collect();
            let truth: Vec<_> = truth
                .split("--- $ sudo ")
                .skip(1)
                .map(recorded_output)
                .collect();
            assert_eq!(listings.len(), 3, "{host}/{name}");
            assert_eq!(truth.len(), 2, "{host}/{name}");
            for (index, account) in ["root", "other"].into_iter().enumerate() {
                let mut args = Vec::<OsString>::new();
                if account == "other" {
                    args.extend(["-u".into(), "other".into()]);
                }
                args.extend(["/usr/bin/id".into(), "-u".into()]);
                let result = probe_with(&args, |opts, operands| {
                    assert_eq!(&opts[..2], ["-k", "-n"]);
                    if opts[2] == "-ll" {
                        assert_eq!(operands, ["/usr/bin/id", "-u"]);
                        if account == "other" {
                            assert_eq!(&opts[3..], ["-u", "other"]);
                        }
                        Some(listings[index].clone())
                    } else {
                        assert_eq!(opts, ["-k", "-n", "-l"]);
                        assert!(operands.is_empty());
                        Some(listings[2].clone())
                    }
                });
                if !truth[index].status.success() {
                    assert_ne!(result, Password::NotNeeded, "{host}/{name}/{account}");
                }
                // Older sudo and sudo-rs do not show a single-command rule.
                // Only the Open non-interactive attempt can honor these grants.
                if bare && name == "no_password" {
                    assert_eq!(result, Password::PlainListingWorked, "{host}/{account}");
                }
                if !bare && name == "no_password" || name == "all_no_password" {
                    assert_eq!(result, Password::NotNeeded, "{host}/{name}/{account}");
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 10 * 28 * 2);
}

#[test]
fn sudo_check_unknown_or_multiple_rules_cannot_prove_no_password() {
    let one = "Sudoers entry: /etc/sudoers\n    RunAsUsers: ALL\n    Options: !authenticate\n    Commands:\n\t/bin/true\n    Matched: /bin/true\n";
    let password = one.replace("!authenticate", "authenticate");
    for text in [
        format!("{one}{password}"),
        format!("{password}{one}"),
        "unknown\n    Options: !authenticate\n".to_owned(),
    ] {
        let result = probe_with(&["/bin/true".into()], |options, _| {
            assert_eq!(
                options,
                ["-k", "-n", "-ll"],
                "must not consult another listing"
            );
            Some(Output {
                status: ExitStatus::from_raw(0),
                stdout: text.clone().into_bytes(),
                stderr: vec![],
            })
        });
        assert_eq!(result, Password::Needed);
    }
}

#[test]
fn sudo_check_fingerprint_requires_an_active_auth_module() {
    assert!(!pam_tid_active(
        "# auth sufficient pam_tid.so\nauth include pam_tid.so\nauth sufficient pam_tid.so.other"
    ));
    assert!(pam_tid_active(
        "\t auth sufficient pam_tid.so # fingerprint"
    ));
}

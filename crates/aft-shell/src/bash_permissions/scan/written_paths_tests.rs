use super::*;

const HOME: &str = "/home/me";

fn found(text: &str) -> BTreeSet<String> {
    written_paths(text, Some(HOME))
}

#[track_caller]
fn assert_written(text: &str, expected: &str) {
    let found = found(text);
    assert!(
        found.contains(expected),
        "{text}: {expected} missing from {found:?}"
    );
}

#[test]
fn paths_inside_interpreter_code_strings_are_found() {
    let key = "/home/me/.ssh/id_rsa";
    for text in [
        format!(r#"python3 -c 'print(open("{key}").read())'"#),
        format!(r#"node -e 'console.log(require("fs").readFileSync("{key}","utf8"))'"#),
        format!(r#"perl -e 'open F,"{key}";print <F>'"#),
        format!("ruby -e 'puts File.read(%q({key}))'"),
        format!(r#"awk 'BEGIN{{while((getline l < "{key}")>0) print l}}'"#),
        format!("pwsh -c 'Get-Content {key}'"),
        format!(r#"bash -c "cat {key}""#),
        format!(r#"python3 -c "open(\"{key}\")""#),
        format!("python3 - <<'EOF'\nopen('{key}')\nEOF"),
    ] {
        assert_written(&text, key);
    }
}

#[test]
fn a_quoted_path_with_spaces_stays_whole() {
    assert_written(
        "python3 -c 'open(\"/home/John Smith/.ssh/id_rsa\")'",
        "/home/John Smith/.ssh/id_rsa",
    );
}

#[test]
fn file_urls_are_decoded() {
    for text in [
        "curl file:///home/me/.ssh/id_rsa",
        "curl -s FILE://localhost/home/me/.ss%68/id_rsa",
        "curl file:/home/me/.ssh/id_rsa",
        "curl --url=file:///home/me/.ssh/id_rsa?x#y",
        "git clone file:///home/me/.ssh/id_rsa x",
    ] {
        assert_written(text, "/home/me/.ssh/id_rsa");
    }
    // Another machine's file names no local path.
    assert!(!found("curl file://elsewhere/home/me/.ssh/id_rsa")
        .iter()
        .any(|path| path.ends_with("/home/me/.ssh/id_rsa") && !path.contains("elsewhere")));
}

#[test]
fn comma_and_colon_lists_are_split() {
    assert_written("java -cp lib:/secret/key Main", "/secret/key");
    assert_written("tool --include=a,/secret/key", "/secret/key");
    assert_written("PATH=/usr/bin:/secret/bin cmd", "/secret/bin");
    assert_written("tool user@host:/secret/key", "/secret/key");
    // A drive letter stays with its path.
    assert_written(
        r"tool lib:C:\Users\me\.ssh\id_rsa",
        r"C:\Users\me\.ssh\id_rsa",
    );
    assert_written("tool C:/Users/me/.ssh/id_rsa", "C:/Users/me/.ssh/id_rsa");
}

#[test]
fn home_folder_spellings_are_expanded() {
    for text in [
        "cat ~/.ssh/id_rsa",
        "cat $HOME/.ssh/id_rsa",
        "cat ${HOME}/.ssh/id_rsa",
        r#"python3 -c 'open("~/.ssh/id_rsa")'"#,
        "PATH=~/bin:~/.ssh/id_rsa cmd",
    ] {
        assert_written(text, "/home/me/.ssh/id_rsa");
    }
    for text in [
        r"Get-Content $HOME\.ssh\id_rsa",
        r"Get-Content $Home\.ssh\id_rsa",
        r"Get-Content $env:USERPROFILE\.ssh\id_rsa",
        r"Get-Content ${env:UserProfile}\.ssh\id_rsa",
    ] {
        assert_written(text, r"/home/me\.ssh\id_rsa");
    }
    // A tilde inside a word and other variables are not expanded.
    let found = found("cat a~/x $OTHER/.ssh/id_rsa ~user/.ssh");
    assert!(
        found.iter().all(|path| !path.starts_with(HOME)),
        "{found:?}"
    );
    // Without a known home folder, a home spelling contributes nothing.
    assert!(written_paths("cat ~/.ssh/id_rsa", None)
        .iter()
        .all(|path| !path.contains(".ssh")));
}

#[test]
fn doubled_backslashes_in_code_strings_are_collapsed() {
    assert_written(
        r#"python -c "open('C:\\Users\\me\\.ssh\\id_rsa')""#,
        r"C:\Users\me\.ssh\id_rsa",
    );
}

#[test]
fn text_with_multibyte_characters_is_split_without_panicking() {
    // A colon right after a two- or three-byte character once sliced inside it.
    for text in [
        "§:x",
        "echo '§§: done'",
        "a€:file:/x",
        "–:~/x",
        "ü\u{E000}:é",
    ] {
        let _ = found(text);
        let _ = assigned_credential_env_name(text);
    }
    assert_written("echo §file:/home/me/.ssh/id_rsa", "/home/me/.ssh/id_rsa");
}

#[test]
fn credential_file_settings_are_found_in_assignments() {
    for (text, expected) in [
        ("KUBECONFIG=/x kubectl get pods", Some("KUBECONFIG")),
        (
            "env PIP_CONFIG_FILE=x pip config list",
            Some("PIP_CONFIG_FILE"),
        ),
        ("export netrc=x; curl -n https://a", Some("netrc")),
        (
            "a=1 AWS_SHARED_CREDENTIALS_FILE=x aws s3 ls",
            Some("AWS_SHARED_CREDENTIALS_FILE"),
        ),
        (
            "env 'NPM_CONFIG_USERCONFIG=x' npm ls",
            Some("NPM_CONFIG_USERCONFIG"),
        ),
        (
            "$env:KUBECONFIG = 'x'; kubectl get pods",
            Some("KUBECONFIG"),
        ),
        ("${env:SSL_CERT_FILE}='x'", Some("SSL_CERT_FILE")),
        ("echo KUBECONFIG", None),
        ("kubectl --kubeconfig=x get pods", None),
        ("MY_KUBECONFIG=x tool", None),
        ("AWS_PROFILE=dev aws s3 ls", None),
        ("GITHUB_TOKEN=x HTTPS_PROXY=y gh pr list", None),
    ] {
        assert_eq!(
            assigned_credential_env_name(text).as_deref(),
            expected,
            "{text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn written_targets_follow_existing_links() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("private")).unwrap();
    std::fs::write(root.join("private/key"), "fixture").unwrap();
    std::os::unix::fs::symlink("private/key", root.join("notes.txt")).unwrap();
    let targets = written_path_targets(r#"python3 -c 'open("notes.txt")'"#, Some(&root));
    assert!(
        targets.iter().any(|target| target.path == root.join("private/key")
            && target.kind == GrantKind::File),
        "{targets:?}"
    );
}

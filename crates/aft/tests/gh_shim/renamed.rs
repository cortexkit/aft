//! The real program with a write that names a bot's repository by a former
//! name: the bot sends it, with today's name, and the person's `gh` only
//! answers which name that is.

use std::os::unix::fs::PermissionsExt as _;

use super::*;

/// Answers which name a repository has today: another one, the same, none, or
/// no answer at all. Writes down every question and every other start.
const FAKE_GH: &str = r#"#!/bin/sh
case "$*" in
"api repos/"*" --hostname github.com --jq .full_name")
  name="${2#repos/}"
  echo "$name" >> "$GH_TEST_DIR/asked"
  case "$name" in
    cortexkit/former|person/moved) echo CortexKit/aft ;;
    example/gone) echo '{"message":"Not Found"}'; echo 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;
    example/offline) echo 'error connecting to api.github.com' >&2; exit 1 ;;
    *) echo "$name" ;;
  esac
  exit 0 ;;
esac
echo "$*" >> "$GH_TEST_DIR/ran"
exit 73
"#;

struct Computer {
    root: tempfile::TempDir,
    holder: CapturingHolder,
}

impl Computer {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["home", "bin", "shims", "state", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let gh = root.path().join("bin/gh");
        fs::write(&gh, FAKE_GH).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(aft_binary(), root.path().join("shims/gh")).unwrap();
        fs::write(
            root.path().join("state/gh-live-owners.json"),
            json!({"format_version":1,"generation":3,"repositories":{REPOSITORY:"alfonso-aft"}})
                .to_string(),
        )
        .unwrap();
        let reply = goldens_dir().join("responses/success-result.response.json");
        let holder = CapturingHolder::spawn(Some(fs::read(reply).unwrap()));
        holder.write_connection_file(&root.path().join("subc-connection.json"));
        Self { root, holder }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }

    /// The exit code and what stands on stderr.
    fn gh(&self, cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> (Option<i32>, String) {
        let path = [
            self.at("shims"),
            self.at("bin"),
            "/usr/bin".into(),
            "/bin".into(),
        ];
        let output = Command::new(self.at("shims/gh"))
            .env_clear()
            .args(args)
            .current_dir(cwd)
            .env("HOME", self.at("home"))
            .env("XDG_CONFIG_HOME", self.at("config"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("GH_TEST_DIR", self.root.path())
            .env("AFT_GH_SHIMS_DIR", self.at("shims"))
            .env("AFT_GH_SHIM_STATE_DIR", self.at("state"))
            .env("AFT_STORAGE_DIR", self.at("storage"))
            .env("AFT_GH_SHIM_AUTOMATIC", "1")
            .env(
                "AFT_GH_SHIM_CONNECTION_FILE",
                self.at("subc-connection.json"),
            )
            .env("AFT_GH_SHIM_TICKET", TEST_GH_SHIM_TICKET)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code(), error)
    }

    /// The lines of a record of the fake `gh`, which starts anew.
    fn lines(&self, record: &str) -> Vec<String> {
        let text = fs::read_to_string(self.at(record)).unwrap_or_default();
        let _ = fs::remove_file(self.at(record));
        text.lines().map(str::to_string).collect()
    }

    /// The requests that arrived for the bot since the last call, each with the
    /// whole message in which the daemon gets it and the frozen arguments.
    fn posted(&self) -> Vec<(Value, String)> {
        let mut frames = self.holder.captured.lock().unwrap();
        frames
            .drain(..)
            .filter(|frame| frame.on_route)
            .map(|frame| {
                let message = String::from_utf8(frame.wire_body).unwrap();
                (serde_json::from_slice(&frame.body).unwrap(), message)
            })
            .collect()
    }
}

#[test]
fn the_bot_writes_to_a_renamed_or_transferred_repository() {
    let computer = Computer::new();
    let home = computer.at("home");
    let former = write_checkout(computer.root.path(), "cortexkit/former");
    let link = "https://github.com/cortexkit/former/issues/7";
    let resolve =
        "query=mutation{resolveReviewThread(input:{threadId:\"PRRT_kwDOabc123\"}){thread{id}}}";
    for (cwd, env, args) in [
        (
            &home,
            &[][..],
            &[
                "issue",
                "comment",
                "7",
                "-R",
                "cortexkit/former",
                "-b",
                link,
            ][..],
        ),
        (
            &home,
            &[],
            &["issue", "comment", "7", "-R", "Person/Moved", "-b", link],
        ),
        (&home, &[], &["issue", "comment", link, "-b", link]),
        (&former, &[], &["issue", "comment", "7", "-b", link]),
        (
            &home,
            &[("GH_REPO", "cortexkit/former")],
            &["issue", "comment", "7", "-b", link],
        ),
        (
            &home,
            &[("GH_REPO", "cortexkit/former")],
            &["api", "graphql", "-f", resolve],
        ),
    ] {
        let (code, error) = computer.gh(cwd, env, args);
        let posted = computer.posted();
        assert_eq!(posted.len(), 1, "{args:?}: {error}");
        let (request, message) = &posted[0];
        assert_eq!(request["repository"], json!(REPOSITORY), "{args:?}");
        if args[0] == "issue" {
            assert_eq!(code, Some(0), "{args:?}: {error}");
            assert_eq!(request["body"]["body"], json!(link), "the text stays");
        }
        for former in ["\"cortexkit/former\"", "\"Person/Moved\""] {
            assert!(!message.contains(former), "{message}");
        }
        assert_eq!(computer.lines("ran"), [""; 0], "{args:?}");
    }
    assert_eq!(
        computer.lines("asked"),
        ["cortexkit/former", "person/moved"],
        "one question for each name"
    );
}

#[test]
fn only_an_answer_from_github_lets_the_person_write() {
    let computer = Computer::new();
    let home = computer.at("home");
    let write = |repository: &str| {
        let args = ["issue", "comment", "7", "-R", repository, "-b", "x"];
        computer.gh(&home, &[], &args)
    };
    assert_eq!(write("example/other").0, Some(73));
    assert_eq!(write("example/gone").0, Some(73));
    assert_eq!(computer.lines("ran").len(), 2);
    let (code, error) = write("example/offline");
    assert_eq!(code, Some(86), "{error}");
    let text = "GitHub didn't answer whether example/offline has another name today";
    assert!(error.contains(text), "{error}");
    assert_eq!(computer.lines("ran"), [""; 0]);
    assert_eq!(
        computer.lines("asked"),
        ["example/other", "example/gone", "example/offline"]
    );
    // Neither a read nor a write with a bot asks.
    computer.gh(&home, &[], &["issue", "list", "-R", "cortexkit/former"]);
    write(REPOSITORY);
    assert_eq!(computer.lines("asked"), [""; 0]);
    assert_eq!(computer.posted().len(), 1);
}

//! Spellings and links that lead a command with an outside folder to a
//! protected file, or to a folder its card never stood for. The scan must
//! find where the command really goes, when the card is filed and again when
//! the approved command starts.

use super::outside_folder::{answer_card, notes_fixture, submit, REASON};
use super::*;
use std::os::unix::fs::symlink;

const DENIED: &str = "path_access_denied";
const ASK: &str = crate::protocol::ERROR_PERMISSION_REQUIRED;
const CARD: &str = aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE;

/// Files in the home folder that a wildcard can match. Only missing ones are
/// made, and those are removed again with the folders made for them.
struct HomeFiles {
    made: Vec<PathBuf>,
    /// The test runner starts tests in several processes, and they share the home
    /// folder: one would remove files that another still needs.
    _alone: std::fs::File,
}

impl HomeFiles {
    fn with(names: &[&str]) -> Self {
        let alone =
            std::fs::File::create(std::env::temp_dir().join("aft-home-files.lock")).unwrap();
        alone.lock().unwrap();
        let mut home = Self {
            made: Vec::new(),
            _alone: alone,
        };
        for name in names {
            let path = test_home().join(name);
            if path.symlink_metadata().is_ok() {
                continue;
            }
            let missing: Vec<_> = path
                .ancestors()
                .skip(1)
                .take_while(|folder| !folder.exists())
                .map(Path::to_owned)
                .collect();
            for folder in missing.into_iter().rev() {
                std::fs::create_dir(&folder).unwrap();
                home.made.push(folder);
            }
            std::fs::write(&path, "login fixture").unwrap();
            home.made.push(path);
        }
        home
    }
}

impl Drop for HomeFiles {
    fn drop(&mut self) {
        for path in self.made.iter().rev() {
            let _ = std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path));
        }
    }
}

const SSH_KEY: &str = ".ssh/aft_fixture_key";
const LOGINS: &[&str] = &[
    SSH_KEY,
    ".aws/aft_fixture_login",
    ".local/share/cortexkit/aft_fixture",
    ".netrc",
    ".npmrc",
    ".docker/config.json",
    ".kube/config",
    ".git-credentials",
    ".cargo/credentials.toml",
];

fn check(f: &Fixture, cases: &[(String, &str)]) {
    let mut mismatches = Vec::new();
    for (command, expected) in cases {
        let reply = escape_preflight_reply(
            f,
            true,
            json!({"command": command, "escape_sandbox": REASON}),
        );
        if reply.data["code"] != *expected {
            mismatches.push(format!("{command}: expected {expected}, got {reply:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[tokio::test]
async fn sandbox_escape_outside_wildcard_is_checked_against_every_match() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, _, notes) = notes_fixture();
    let _files = HomeFiles::with(LOGINS);
    let dir = notes.parent().unwrap();
    std::fs::write(notes.join("key"), "denied").unwrap();
    std::fs::create_dir_all(dir.join("hidden")).unwrap();
    std::fs::write(dir.join("hidden/f"), "denied").unwrap();
    f.ctx.update_config(|cfg| {
        cfg.sandbox.read_deny = vec![notes.join("key"), dir.join("hidden")];
    });
    let plain = notes.with_file_name("plain");
    let many = notes.with_file_name("many");
    for folder in [&plain, &many] {
        std::fs::create_dir(folder).unwrap();
    }
    for name in ["a.md", "b.md", "c.txt"] {
        std::fs::write(plain.join(name), "note").unwrap();
    }
    for index in 0..=2_000 {
        std::fs::write(many.join(index.to_string()), "").unwrap();
    }
    let (n, d) = (notes.display(), dir.display());
    let folder = dir.file_name().unwrap().to_str().unwrap();
    check(
        &f,
        &[
            (format!("cat ~/{folder}/plain/*.md"), CARD),
            (format!("cat {d}/plain/?.txt"), CARD),
            (format!("rm {d}/plain/*"), CARD),
            (format!("cat {d}/many/7"), CARD),
            (format!("cat {d}/many/7*"), CARD),
            // More matches than the scan reads.
            (format!("cat {d}/many/*"), ASK),
            ("cat ~/.s*/aft_fixture_*".into(), DENIED),
            ("cat ~/.aw*/aft_fix*".into(), DENIED),
            ("cat < ~/.ssh/aft_fixture_k*".into(), DENIED),
            ("rm -rf ~/.ss*".into(), DENIED),
            ("chmod -R 777 ~/.ss*".into(), DENIED),
            ("rm -rf ~/.local/share/cort*".into(), DENIED),
            (format!("rm -rf {d}/sto*"), DENIED),
            (format!("cat {n}/ke*"), DENIED),
            (format!("cat {n}/*"), DENIED),
            (format!("cat {d}/hidd*/f"), DENIED),
            (format!("printf x >> {n}/ke*"), DENIED),
            ("cat ~/.npmr*".into(), ASK),
            ("cat ~/.netr?".into(), ASK),
            ("cat ~/.docker/conf*".into(), ASK),
            ("cat ~/.kube/conf*".into(), ASK),
            ("cat ~/.git-cred*".into(), ASK),
            ("cat ~/.cargo/cred*".into(), ASK),
            ("rm ~/.netr*".into(), ASK),
        ],
    );
}

#[tokio::test]
async fn sandbox_escape_outside_home_with_two_slashes_is_the_home_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, _, notes) = notes_fixture();
    let _files = HomeFiles::with(LOGINS);
    let folder = f.dir.path().file_name().unwrap().to_str().unwrap();
    std::fs::write(notes.join("a"), "note").unwrap();
    check(
        &f,
        &[
            (format!("ls ~//{folder}/notes"), CARD),
            (format!("cat ~//{folder}/notes/a"), CARD),
            (format!("cp x ~//{folder}/notes/"), CARD),
            (format!("cd ~//{folder}/notes; cat a"), CARD),
            ("cat ~//.npmrc".into(), ASK),
            ("cat ~///.netrc".into(), ASK),
            ("rm ~//.netrc".into(), ASK),
            ("printf x > ~//.npmrc".into(), ASK),
            ("cd ~//.docker; cat config.json".into(), ASK),
            ("rm -rf ~//.docker".into(), ASK),
            (format!("cat ~//{SSH_KEY}"), DENIED),
        ],
    );
}

#[tokio::test]
async fn sandbox_escape_outside_copy_does_not_write_through_a_waiting_link() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    let _files = HomeFiles::with(LOGINS);
    let home = test_home();
    let root = &identity.project_root;
    std::fs::create_dir_all(root.join("d/e")).unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    for name in ["y", "d/y", "d/e/y"] {
        std::fs::write(root.join(name), "new").unwrap();
    }
    let dir = notes.parent().unwrap();
    let place = |link: &str, target: &str| {
        let link = dir.join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(home.join(target), link).unwrap();
    };
    place("ssh/y", SSH_KEY);
    place("ssh/d/e/y", SSH_KEY);
    place("folder/d/e", ".ssh");
    place("login/y", ".npmrc");
    place("login/d/y", ".npmrc");
    symlink(home.join(SSH_KEY), root.join("sub/y")).unwrap();
    // The copied names are links to login files only in the folders above.
    place("elsewhere/z", SSH_KEY);
    let (n, d) = (notes.display(), dir.display());
    let folder = dir.file_name().unwrap().to_str().unwrap();
    check(
        &f,
        &[
            (format!("cp x ~/{folder}/notes/"), CARD),
            (format!("cp y {n}/"), CARD),
            (format!("cp y {d}/elsewhere/"), CARD),
            (format!("cp -r d ~/{folder}/notes/"), CARD),
            (format!("cp -r d {d}/elsewhere/"), CARD),
            (format!("cp -r d/. {n}"), CARD),
            (format!("cp x {d}/ssh/"), CARD),
            // These replace a waiting link instead of writing through it.
            (format!("mv y {d}/ssh/"), CARD),
            (format!("install y {d}/ssh/"), CARD),
            (format!("cp y {d}/ssh/"), DENIED),
            (format!("cp y {d}/ssh"), DENIED),
            (format!("cp -t {d}/ssh y"), DENIED),
            (format!("cp x y {d}/ssh"), DENIED),
            (format!("cp -r d {d}/ssh/"), DENIED),
            (format!("cp -a d {d}/ssh"), DENIED),
            (format!("cp -r d/. {d}/ssh/d"), DENIED),
            (format!("cp -r d {d}/folder/"), DENIED),
            (format!("cp --parents d/e/y {d}/ssh/"), DENIED),
            (format!("cp -r --parents d/e {d}/ssh/"), DENIED),
            ("cp y sub/".into(), DENIED),
            (format!("cp y {d}/login/"), ASK),
            (format!("cp -r d {d}/login/"), ASK),
        ],
    );
}

#[tokio::test]
async fn sandbox_escape_outside_archive_of_a_login_link_is_refused() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, _, notes) = notes_fixture();
    let _files = HomeFiles::with(LOGINS);
    std::fs::write(notes.join("a"), "note").unwrap();
    let dir = notes.parent().unwrap();
    for (folder, target) in [("login", ".npmrc"), ("ssh", SSH_KEY)] {
        std::fs::create_dir_all(dir.join(folder).join("deeper")).unwrap();
        symlink(
            test_home().join(target),
            dir.join(folder).join("deeper/link"),
        )
        .unwrap();
    }
    let folder = dir.file_name().unwrap().to_str().unwrap();
    check(
        &f,
        &[
            (format!("zip -r r.zip ~/{folder}/notes"), CARD),
            (format!("zip -r r.zip ~/{folder}/login"), ASK),
            (format!("zip -r r.zip ~/{folder}/ssh"), DENIED),
        ],
    );
}

/// A link made while the card waits. The card stood for the notes folder.
#[tokio::test]
async fn sandbox_escape_outside_approval_does_not_follow_a_link_added_later() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, identity, notes) = notes_fixture();
    let _files = HomeFiles::with(LOGINS);
    let root = &identity.project_root;
    let other = notes.with_file_name("other");
    for folder in [&root.join("d"), &root.join("sub"), &notes.join("d"), &other] {
        std::fs::create_dir(folder).unwrap();
    }
    for name in ["y", "d/y"] {
        std::fs::write(root.join(name), "new").unwrap();
    }
    std::fs::write(notes.join("a.md"), "note").unwrap();
    let victim = other.join("file");
    let key = test_home().join(SSH_KEY);
    let n = notes.display();
    let mut index = 0;
    for (command, link, target, code) in [
        (format!("cp y {n}/"), notes.join("y"), &victim, ASK),
        (format!("cp y {n}/"), notes.join("y"), &key, DENIED),
        (format!("cp -r d {n}/"), notes.join("d/y"), &victim, ASK),
        (format!("cp -r d {n}/"), notes.join("d/y"), &key, DENIED),
        ("cp y sub/".into(), root.join("sub/y"), &victim, ASK),
        (format!("cat {n}/*.md"), notes.join("b.md"), &victim, ASK),
        (format!("zip -r r.zip {n}"), notes.join("l"), &victim, ASK),
    ] {
        std::fs::write(&victim, "before").unwrap();
        let done = submit(&f, &identity, &command);
        let response = answer_card(&f, index, &command, "run_once", done, || {
            symlink(target, &link).unwrap();
        })
        .await;
        index += 1;
        assert_eq!(response.data["code"], code, "{command}: {response:?}");
        let kept = std::fs::read_to_string(target).unwrap();
        assert!(
            matches!(kept.as_str(), "before" | "login fixture"),
            "{kept}"
        );
        std::fs::remove_file(&link).unwrap();
    }
    // An ordinary note that arrives in the folder changes nothing.
    let command = format!("cat {n}/*.md > got");
    let done = submit(&f, &identity, &command);
    let response = answer_card(&f, index, &command, "run_once", done, || {
        std::fs::write(notes.join("b.md"), "later").unwrap();
    })
    .await;
    assert!(response.success, "{response:?}");
    assert_eq!(
        std::fs::read_to_string(root.join("got")).unwrap(),
        "notelater"
    );
}

/// File the card of a first try whose connection then ended, and answer it.
/// Returns its call key.
fn answered_card_of_a_lost_call(
    f: &Fixture,
    identity: &RouteIdentity,
    arguments: &Value,
    restarted: bool,
    id_arrived: bool,
) -> String {
    let first = escape_preflight_reply(f, true, arguments.clone());
    let mut permission = escape::requested_permission(&first).expect("an escape card");
    if restarted {
        // A grant that the AFT process before the restart minted.
        let Permission::SandboxEscape { permissions, .. } = &mut permission else {
            unreachable!("the plan converts to an escape permission")
        };
        *permissions = vec!["esc_minted_before_restart".into()];
    }
    let db = f.ctx.db().unwrap();
    let Prep::Ask(prep) = escape::prepare(
        &db,
        identity,
        "bash",
        arguments,
        &permission,
        None,
        CardCheck::Tap,
        Some((&*f.ctx, false)),
    )
    .unwrap() else {
        panic!("the first card was not opened");
    };
    let filed = f
        .fake
        .reply("consent.request", &prep.request)
        .unwrap()
        .unwrap();
    if id_arrived {
        let id = filed["elicitation_id"].as_str().unwrap();
        crate::db::access_asks::set_elicitation(&db.lock().unwrap(), &prep.key, &prep.call_key, id)
            .unwrap();
    }
    f.fake.answer(
        &prep.call_key,
        answer(&prep.request, "answered", Some("run_once")),
    );
    prep.call_key
}

/// The person approved a card, but the call was gone. The same call comes
/// again, and its link now leads to another folder.
#[tokio::test]
async fn sandbox_escape_resent_call_reuses_its_card_only_for_the_same_folder() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let command = "cp x link/copy";
    for (moved, restarted, id_arrived) in [
        (false, false, true),
        (true, false, true),
        (true, false, false),
        (true, true, true),
        // After a restart, AFT no longer knows which folder the card stood for.
        (false, true, true),
    ] {
        let case = format!("moved {moved}, restarted {restarted}, id {id_arrived}");
        let (f, identity, notes) = notes_fixture();
        let other = notes.with_file_name("other");
        std::fs::create_dir(&other).unwrap();
        let link = identity.project_root.join("link");
        symlink(&notes, &link).unwrap();
        let arguments = json!({"command": command, "escape_sandbox": REASON});
        let old = answered_card_of_a_lost_call(&f, &identity, &arguments, restarted, id_arrived);
        let target = if moved {
            std::fs::remove_file(&link).unwrap();
            symlink(&other, &link).unwrap();
            &other
        } else {
            &notes
        };
        let requests = f.fake.calls("consent.request").len();
        let mut done = submit(&f, &identity, command);
        if !moved && !restarted {
            let done = escape_reply(done).await;
            let response = done.response_for_test();
            assert!(response.success, "{case}: {response:?}");
            assert!(target.join("copy").exists(), "{case}");
            let sent = f.fake.calls("consent.request");
            assert!(
                sent.iter()
                    .all(|card| card["sandbox_escape"]["call_key"] == old),
                "{case}: {sent:?}"
            );
            assert!(f.fake.calls("consent.withdraw").is_empty(), "{case}");
            continue;
        }
        // The lost id is fetched with the old request before the new card.
        let index = requests + usize::from(!id_arrived);
        let card = tokio::select! {
            card = wait_for_request_at(&f.fake, index) => card,
            done = done.recv() => panic!("{case}: ended before its card: {:?}",
                done.as_ref().map(|done| done.response_for_test())),
        };
        let new = card["sandbox_escape"]["call_key"].as_str().unwrap();
        assert_ne!(new, old, "{case}");
        assert_eq!(f.fake.calls("consent.withdraw").len(), 1, "{case}");
        assert!(!target.join("copy").exists(), "{case}: the old answer ran");
        f.fake
            .answer(new, answer(&card, "answered", Some("run_once")));
        let done = escape_reply(done).await;
        let response = done.response_for_test();
        assert!(response.success, "{case}: {response:?}");
        assert!(target.join("copy").exists(), "{case}");
        let db = f.ctx.db().unwrap();
        let old = records::get(&db.lock().unwrap(), &old).unwrap().unwrap();
        assert_eq!(old.decision, "withdrawn", "{case}");
    }
}

/// macOS has more names for one file: through the data volume's own folder,
/// and by its number.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn sandbox_escape_outside_mac_names_of_a_protected_file_are_refused() {
    use std::os::unix::fs::MetadataExt;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let (f, _, notes) = notes_fixture();
    let _files = HomeFiles::with(LOGINS);
    let key = notes.join("key");
    std::fs::write(&key, "denied").unwrap();
    // Not beside the key: a folder that holds a denied file is refused whole.
    let plain = notes.with_file_name("plain");
    std::fs::create_dir(&plain).unwrap();
    std::fs::write(plain.join("a"), "note").unwrap();
    f.ctx
        .update_config(|cfg| cfg.sandbox.read_deny = vec![key.clone()]);
    let file = key.metadata().unwrap();
    let numbered = format!("/.vol/{}/{}", file.dev(), file.ino());
    assert!(Path::new(&numbered).exists());
    symlink(&numbered, notes.join("by-number")).unwrap();
    let (n, p, h) = (notes.display(), plain.display(), test_home());
    let h = h.display();
    let mut cases = vec![
        (format!("cat {numbered}"), DENIED),
        (format!("head {numbered}"), DENIED),
        (format!("cp {numbered} copy"), DENIED),
        (format!("cat {}", numbered.replace(".vol", ".vo*")), DENIED),
        (format!("cat {n}/by-number"), DENIED),
        (format!("python3 -c 'open(\"{numbered}\")'"), DENIED),
    ];
    for alias in ["/System/Volumes/Data", "/system/volumes/data", "/.nofollow"] {
        // Older systems have no `/.nofollow`.
        if alias == "/.nofollow" && !Path::new(&format!("{alias}{n}")).exists() {
            continue;
        }
        cases.extend([
            (format!("cat {alias}{p}/a"), CARD),
            (format!("cp x {alias}{p}/"), CARD),
            (format!("cat {alias}{n}/key"), DENIED),
            (format!("head {alias}{n}/key"), DENIED),
            (format!("cat {alias}{h}/{SSH_KEY}"), DENIED),
            (format!("cat {alias}{h}/.npmrc"), ASK),
        ]);
    }
    check(&f, &cases);
}

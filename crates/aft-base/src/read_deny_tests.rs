use super::*;

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

/// A project with `denied/deep/d.txt`, `denied-not/n.txt`, `allowed/a.txt`
/// and `one.env`.
fn tree() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("project");
    for file in [
        "denied/deep/d.txt",
        "denied-not/n.txt",
        "allowed/a.txt",
        "one.env",
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "text").unwrap();
    }
    Tree { _dir: dir, root }
}

fn deny(paths: &[PathBuf]) -> ReadDeny {
    ReadDeny::new(paths, Path::new("/nowhere")).unwrap()
}

#[test]
fn an_empty_setting_makes_nothing() {
    assert!(ReadDeny::new(&[], Path::new("/nowhere")).is_none());
}

#[test]
fn a_denied_folder_and_file_hold_what_is_in_them_and_nothing_beside_them() {
    let tree = tree();
    let deny = deny(&[tree.root.join("denied"), tree.root.join("one.env")]);
    for held in [
        "denied",
        "denied/deep",
        "denied/deep/d.txt",
        "denied/new",
        "one.env",
    ] {
        assert!(deny.holds(&tree.root.join(held)), "{held}");
        assert!(deny.holds_target(&tree.root.join(held)), "{held}");
    }
    for free in ["", "allowed/a.txt", "denied-not/n.txt", "one.env.example"] {
        assert!(!deny.holds(&tree.root.join(free)), "{free}");
        assert!(!deny.holds_target(&tree.root.join(free)), "{free}");
    }
}

#[test]
fn an_index_member_is_judged_like_its_path() {
    let tree = tree();
    let deny = deny(&[tree.root.join("denied"), tree.root.join("one.env")]);
    let below = deny.below(&tree.root);
    for member in [
        "denied",
        "denied/deep/d.txt",
        "denied-not/n.txt",
        "one.env",
        "one.env.example",
        "allowed/a.txt",
        "dénied/x",
        "DENIED/deep/d.txt",
    ] {
        assert_eq!(
            below.entry_of_member(member.as_bytes()),
            below.entry_of(Path::new(member)),
            "{member}"
        );
        assert_eq!(
            below.entry_of_member(member.as_bytes()).is_some(),
            deny.holds(&tree.root.join(member)),
            "{member}"
        );
    }
    assert_eq!(
        below.members().collect::<Vec<_>>(),
        [(0, "denied"), (1, "one.env")]
    );
}

#[test]
fn a_root_inside_a_denied_folder_is_denied_whole() {
    let tree = tree();
    let deny = deny(&[tree.root.join("denied")]);
    let below = deny.below(&tree.root.join("denied/deep"));
    assert!(below.denies_root());
    assert_eq!(below.entry_of(Path::new("d.txt")), Some(0));
    assert_eq!(below.entry_of_member(b"d.txt"), Some(0));
    assert!(deny.below(&tree.root.join("allowed")).is_empty());
}

#[test]
fn each_configured_path_counts_once_and_only_when_met() {
    let tree = tree();
    let deny = deny(&[
        tree.root.join("denied"),
        tree.root.join("one.env"),
        tree.root.join("absent"),
    ]);
    assert_eq!(deny.count(), 0);
    assert!(deny.holds(&tree.root.join("denied/deep/d.txt")));
    assert_eq!(deny.count(), 0, "a plain check counts nothing");
    for path in ["denied/deep", "denied/deep/d.txt", "denied/other"] {
        assert!(deny.leaves_out(&tree.root.join(path)));
    }
    assert_eq!(deny.count(), 1);
    assert!(deny.uncounted().leaves_out(&tree.root.join("one.env")));
    assert_eq!(deny.count(), 1);
    assert!(deny.leaves_out(&tree.root.join("one.env")));
    assert_eq!(deny.count(), 2);
}

#[test]
fn a_home_path_and_a_path_with_dots_name_the_same_folder() {
    let tree = tree();
    let deny = ReadDeny::new(&[PathBuf::from("~/denied")], &tree.root).unwrap();
    assert!(deny.holds(&tree.root.join("denied/deep/d.txt")));
    assert!(deny.holds(&tree.root.join("allowed/../denied/deep/d.txt")));
    assert!(!deny.holds(&tree.root.join("denied/../allowed/a.txt")));
}

#[test]
fn names_that_only_differ_in_case_follow_the_access_policy() {
    let tree = tree();
    let deny = deny(&[tree.root.join("denied")]);
    let ignores_case = cfg!(any(windows, target_os = "macos"));
    assert_eq!(
        deny.holds(&tree.root.join("DENIED/deep/d.txt")),
        ignores_case
    );
    assert_eq!(
        crate::policy_path::contains_resolved(Path::new("DENIED/x"), Path::new("denied")),
        ignores_case
    );
}

/// Letters outside ASCII take the slow comparison; macOS also treats a
/// letter's two Unicode forms as one name.
#[test]
fn names_outside_ascii_follow_the_access_policy() {
    let composed = "geh\u{e9}im";
    let decomposed = "gehe\u{301}im";
    let tree = tree();
    let below = DeniedBelow {
        all: None,
        below: vec![Denied {
            entry: 0,
            parts: PathBuf::from(composed),
            member: Some(composed.to_string()),
        }],
    };
    assert_eq!(
        below.entry_of_member(format!("{composed}/x").as_bytes()),
        Some(0)
    );
    assert_eq!(
        below
            .entry_of_member(format!("{decomposed}/x").as_bytes())
            .is_some(),
        cfg!(target_os = "macos")
    );
    assert_eq!(below.entry_of_member(b"geheim/x"), None);
    drop(tree);
}

#[cfg(unix)]
#[test]
fn a_link_is_judged_by_where_it_leads_and_a_linked_root_by_its_place() {
    use std::os::unix::fs::symlink;

    let tree = tree();
    let link = tree.root.join("allowed/link.txt");
    symlink(tree.root.join("denied/deep/d.txt"), &link).unwrap();
    let linked_root = tree.root.parent().unwrap().join("linked");
    symlink(&tree.root, &linked_root).unwrap();
    let linked_folder = tree.root.join("way-in");
    symlink(tree.root.join("denied/deep"), &linked_folder).unwrap();

    let deny = deny(&[tree.root.join("denied")]);
    assert!(!deny.holds(&link), "the link's own place is allowed");
    assert!(deny.holds_target(&link));
    assert!(deny.holds(&linked_root.join("denied/deep/d.txt")));
    assert!(!deny.holds(&linked_root.join("allowed/a.txt")));
    // A walk that starts at a linked folder resolves it first.
    assert!(deny.below(&linked_folder).denies_root());
    assert!(deny.holds(&linked_folder.join("d.txt")));

    // The setting itself can name the folder through a link.
    let through = ReadDeny::new(&[linked_folder], Path::new("/nowhere")).unwrap();
    assert!(through.holds(&tree.root.join("denied/deep/d.txt")));
    assert!(!through.holds(&tree.root.join("denied/other.txt")));
}

#[cfg(unix)]
#[test]
fn read_rules_judge_a_link_by_its_absolute_target_and_keep_folder_exceptions() {
    use crate::read_rules::RuleList;
    use serde_json::value::RawValue;

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("project");
    let vault = root.join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    let outside = base.join("other.txt");
    std::fs::write(&outside, "outside note").unwrap();
    let alias = root.join("open.txt");
    std::os::unix::fs::symlink(&outside, &alias).unwrap();
    let encoded = RawValue::from_string(
        serde_json::json!({"version":1,"rules":[
            {"resource":outside,"effect":"deny"},
            {"resource":"vault*","effect":"deny"},
            {"resource":"vault/example.txt","effect":"allow"}
        ]})
        .to_string(),
    )
    .unwrap();
    let RuleList::Known(compiled) = RuleList::parse(&encoded).unwrap() else {
        unreachable!()
    };
    let rules = RuleFilter::new(compiled, &root, &root, false);
    let deny = ReadDeny::with_rule_filter(&[], &root, rules.clone());
    assert!(deny.holds(&vault));
    assert!(!deny.leaves_out_walk_entry(&vault, true));
    assert!(deny.leaves_out(&vault.join("closed.txt")));
    assert!(!deny.holds(&vault.join("example.txt")));
    assert!(!deny.holds(&alias));
    assert!(deny.leaves_out_target(&alias));
    assert_eq!(rules.counts(), (2, 0));
}

/// macOS reaches the same files through the data volume's own folder.
#[cfg(target_os = "macos")]
#[test]
fn a_walk_that_starts_on_the_data_volume_folder_leaves_denied_paths_out() {
    let tree = tree();
    let other = Path::new("/System/Volumes/Data").join(tree.root.strip_prefix("/").unwrap());
    assert!(other.exists());
    let deny = deny(&[tree.root.join("denied")]);
    deny.below(&other);
    assert!(deny.holds(&other.join("denied/deep/d.txt")));
    assert!(!deny.holds(&other.join("allowed/a.txt")));
}

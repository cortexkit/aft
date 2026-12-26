//! Settled entries answer as the ones they were made of.

use super::*;
use std::collections::BTreeMap;
use std::time::Duration;

const FILES: usize = 600;

fn content(symbols: usize) -> Arc<ContentSymbols> {
    let symbol = Symbol {
        name: "item".to_string(),
        kind: crate::symbols::SymbolKind::Function,
        range: crate::symbols::Range {
            start_line: 0,
            start_col: 0,
            end_line: 1,
            end_col: 1,
        },
        signature: None,
        scope_chain: Vec::new(),
        exported: true,
        parent: None,
    };
    ContentSymbols::shared(Arc::new(vec![symbol; symbols]), 1, blake3::hash(b"x"))
}

fn path(root: &Path, index: usize) -> PathBuf {
    root.join(format!("src/part_{}/file_{index:03}.rs", index % 7))
}

/// A cache of `contents` under `root`, whose files were written `age` seconds
/// after 1970, each a second after the one before.
fn filled(root: &Path, contents: &[Arc<ContentSymbols>], age: u64) -> SymbolEntries {
    let mut entries = SymbolEntries::default();
    entries.set_root(root.to_path_buf());
    for (index, content) in contents.iter().enumerate() {
        let time = UNIX_EPOCH + Duration::from_secs(age + index as u64);
        let entry = Entry::new(time.into(), None, Arc::clone(content), Extra::default());
        entries.insert(&path(root, index), entry);
    }
    entries
}

type Seen = (Option<bool>, usize, bool, *const ContentSymbols);

/// Everything the entries say, by file.
fn answers(entries: &SymbolEntries, root: &Path, age: u64) -> BTreeMap<usize, Seen> {
    (0..FILES + 2)
        .filter_map(|index| {
            let entry = entries.get(&path(root, index))?;
            let time = UNIX_EPOCH + Duration::from_secs(age + index as u64);
            let modules = entry.extra().is_some_and(|extra| extra.modules.is_some());
            let answer = (
                entry.has_error,
                entry.content.symbols.len() + usize::from(entry.mtime == time) * 1_000,
                modules,
                Arc::as_ptr(&entry.content),
            );
            Some((index, answer))
        })
        .collect()
}

#[test]
fn settling_changes_no_answer_and_leaves_changed_entries_alone() {
    let root = Path::new(if cfg!(windows) { r"C:\a" } else { "/a" });
    let contents = (0..FILES).map(|n| content(n % 5)).collect::<Vec<_>>();
    let mut entries = filled(root, &contents, 100);
    // Files that were parsed here hold something of their own.
    entries.update(&path(root, 3), |entry| entry.has_error = Some(true));
    entries.update(&path(root, 4), |entry| {
        entry.change_extra(|extra| extra.modules = Some(Arc::default()));
    });
    let private = ContentSymbols::private(Arc::default(), 1, blake3::hash(b"y"));
    let own = Entry::new(UNIX_EPOCH.into(), None, private, Extra::default());
    entries.insert(&path(root, FILES), own);

    let expected = answers(&entries, root, 100);
    let totals = entries.totals();
    let names = entries.names();
    let table = entries.table_bytes();
    entries.settle();
    assert_eq!((entries.settled.len(), entries.below.len()), (FILES - 2, 3));
    assert_eq!(answers(&entries, root, 100), expected);
    assert_eq!(entries.totals(), totals);
    assert_eq!(entries.totals(), entries.recounted_totals());
    assert_eq!(entries.names(), names);
    assert_eq!(entries.len(), FILES + 1);
    let own = entries.table_bytes();
    assert!(own < table / 3, "{own} of {table} bytes");

    // A change, a new content and a removal of settled files.
    entries.update(&path(root, 10), |entry| entry.has_error = Some(false));
    let new = Entry::new(UNIX_EPOCH.into(), None, content(9), Extra::default());
    entries.insert(&path(root, 11), new);
    assert!(entries.remove(&path(root, 12)));
    assert!(!entries.remove(&path(root, 12)));
    assert!(entries.get(&path(root, 12)).is_none());
    assert_eq!(entries.len(), FILES);
    assert_eq!(entries.totals(), entries.recounted_totals());
    let mut changed = expected;
    changed.get_mut(&10).unwrap().0 = Some(false);
    changed.remove(&12);
    let now = answers(&entries, root, 100);
    assert_eq!(now[&11].1, 9);
    changed.insert(11, now[&11]);
    assert_eq!(now, changed);

    // Settling again takes the new content in. Files 3, 4 and 10 were parsed
    // here, and 12 is gone.
    entries.settle();
    assert_eq!(entries.settled.len(), FILES - 4);
    assert_eq!(answers(&entries, root, 100), changed);
    assert_eq!(entries.totals(), entries.recounted_totals());
}

#[test]
fn caches_of_two_worktrees_keep_only_their_times_apart() {
    let roots = if cfg!(windows) {
        [r"C:\a", r"C:\b"]
    } else {
        ["/a", "/b"]
    };
    let contents = (0..FILES).map(|n| content(n % 5)).collect::<Vec<_>>();
    let [mut first, mut second] = [(roots[0], 100), (roots[1], 5_000)]
        .map(|(root, age)| filled(Path::new(root), &contents, age));
    first.settle();
    second.settle();
    let (shared, blocks) = first.settled.shared_with(&second.settled);
    assert_eq!(shared, blocks);
    let expected = answers(&second, Path::new(roots[1]), 5_000);
    assert!(expected.values().all(|(_, answer, ..)| *answer >= 1_000));
    first.remove(&path(Path::new(roots[0]), 5));
    assert_eq!(answers(&second, Path::new(roots[1]), 5_000), expected);
    assert_eq!(
        first.settled.own_bytes(),
        FILES * size_of::<Mtime>() + size_of::<(u32, Arc<()>)>() * blocks
    );
}

/// The list keeps the symbols of a file that is gone only until enough files
/// are, although no fill follows.
#[test]
fn removed_files_give_their_symbols_back() {
    let root = Path::new(if cfg!(windows) { r"C:\a" } else { "/a" });
    let contents = (0..FILES).map(|_| content(1)).collect::<Vec<_>>();
    let mut entries = filled(root, &contents, 100);
    entries.settle();
    assert_eq!(entries.settled.len(), FILES);
    let held = contents.iter().map(Arc::downgrade).collect::<Vec<_>>();
    // The cache is the last owner of every file's symbols.
    drop(contents);
    let kept = |held: &[std::sync::Weak<ContentSymbols>]| {
        held.iter()
            .filter(|content| content.strong_count() > 0)
            .count()
    };
    assert_eq!(kept(&held), FILES);

    let mut left = answers(&entries, root, 100);
    for index in 0..FILES {
        assert!(entries.remove(&path(root, index)));
        left.remove(&index);
        let unused = kept(&held[..=index]);
        assert!(
            unused * 7 <= FILES - 1 - index,
            "{unused} removed files hold symbols after {} removals",
            index + 1
        );
        if index % 50 == 0 {
            assert_eq!(answers(&entries, root, 100), left);
            assert_eq!(entries.totals(), entries.recounted_totals());
        }
    }
    assert_eq!(kept(&held), 0);
    assert_eq!(entries.settled.own_bytes(), 0);
}

#[test]
fn settling_gives_back_the_symbols_of_removed_files_without_new_ones() {
    let root = Path::new(if cfg!(windows) { r"C:\a" } else { "/a" });
    let contents = (0..FILES).map(|_| content(1)).collect::<Vec<_>>();
    let mut entries = filled(root, &contents, 100);
    entries.settle();
    let removed = Arc::downgrade(&contents[7]);
    drop(contents);
    assert!(entries.remove(&path(root, 7)));
    assert_eq!(removed.strong_count(), 1, "one file in {FILES} is too few");
    let expected = answers(&entries, root, 100);
    entries.settle();
    assert_eq!(removed.strong_count(), 0);
    assert_eq!(answers(&entries, root, 100), expected);
    assert_eq!(entries.len(), FILES - 1);
}

use super::*;
use crate::call_places::{replace_current, CallPlaces};
use std::fs;

/// Judges `content` for writing content and `entry` for replacing the entry,
/// and admits whatever lies below `root`.
struct Places {
    root: PathBuf,
    content: Option<(PathBuf, PathBuf)>,
    entry: Option<(PathBuf, PathBuf)>,
}

impl CallPlaces for Places {
    fn content_target(&self, path: &Path) -> Option<PathBuf> {
        target(&self.content, path)
    }
    fn entry_target(&self, path: &Path) -> Option<PathBuf> {
        target(&self.entry, path)
    }
    fn admits_write(&self, location: &Path) -> bool {
        location.starts_with(&self.root)
    }
    fn admits_read(&self, _named: &Path, opened: &Path) -> bool {
        opened.starts_with(&self.root)
    }
}

fn target(judged: &Option<(PathBuf, PathBuf)>, path: &Path) -> Option<PathBuf> {
    judged
        .as_ref()
        .filter(|(name, _)| name == path)
        .map(|(_, target)| target.clone())
}

/// Replace the content of the existing file `path` in place.
fn overwrite(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = HeldEntry::for_content(path)?.open(false, true)?;
    file.set_len(0)?;
    file.write_all(content)
}

struct InCall;

impl InCall {
    fn enter(places: Places) -> Self {
        replace_current(Some(Arc::new(places)));
        Self
    }
}

impl Drop for InCall {
    fn drop(&mut self) {
        replace_current(None);
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    #[cfg(unix)]
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = plain(&fs::canonicalize(temp.path()).unwrap());
        let (root, outside) = (base.join("root"), base.join("outside"));
        fs::create_dir_all(root.join("folder")).unwrap();
        fs::create_dir(&outside).unwrap();
        Self {
            _temp: temp,
            root,
            #[cfg(unix)]
            outside,
        }
    }

    fn call(&self) -> InCall {
        InCall::enter(Places {
            root: self.root.clone(),
            content: None,
            entry: None,
        })
    }
}

#[test]
fn the_steps_of_a_write_work_in_one_folder() {
    use std::io::Write;
    let f = Fixture::new();
    let path = f.root.join("folder/file");
    let entry = HeldEntry::of(&path).unwrap();
    assert_eq!(entry.kind().unwrap(), None);
    let temporary = entry.sibling("temporary");
    temporary
        .create_new(None)
        .unwrap()
        .write_all(b"first")
        .unwrap();
    assert!(temporary.create_new(None).is_err());
    temporary.publish_new(&entry).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"first");
    assert_eq!(entry.kind().unwrap(), Some(EntryKind::File));

    fs::write(temporary.location(), "second").unwrap();
    assert!(temporary.rename_new(&entry).is_err());
    temporary.rename_over(&entry).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"second");
    let copy = entry.sibling("copy");
    entry.copy_to(&copy).unwrap();
    assert_eq!(fs::read(copy.location()).unwrap(), b"second");
    overwrite(&path, b"3").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"3");
    entry
        .open_append(true, false)
        .unwrap()
        .write_all(b"4")
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"34");
    entry.remove_file().unwrap();
    copy.remove_file().unwrap();
    assert!(entry.sibling_names().is_empty());

    let folder = entry.sibling("new");
    folder.create_folder(None).unwrap();
    drop(folder.child("inner").unwrap());
    folder.remove_folder().unwrap();
}

#[test]
fn missing_folders_are_created_and_reported() {
    let f = Fixture::new();
    let _call = f.call();
    let mut created = Vec::new();
    let path = f.root.join("a/b/file");
    assert_eq!(
        HeldEntry::of(&path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    HeldEntry::with_folders(&path, &mut created).unwrap();
    assert_eq!(created, [f.root.join("a"), f.root.join("a/b")]);
    assert!(f.root.join("a/b").is_dir());
}

#[test]
fn a_location_gets_the_exact_form_only_when_asked() {
    for (location, expected) in [
        (r"C:\folder\file ", r"\\?\C:\folder\file "),
        (r"\\server\share\file", r"\\?\UNC\server\share\file"),
        (r"\\?\C:\folder", r"\\?\C:\folder"),
    ] {
        assert_eq!(exact(Path::new(location), true), Path::new(expected));
        assert_eq!(exact(Path::new(location), false), Path::new(location));
    }
}

/// Windows removes the space from a name that is not given in the exact form,
/// and then every step would work on the other file.
#[cfg(windows)]
#[test]
fn a_name_that_ends_with_a_space_keeps_it_in_the_exact_form() {
    let f = Fixture::new();
    let folder = fs::canonicalize(f.root.join("folder")).unwrap();
    let (spaced, neighbor) = (folder.join("file "), folder.join("file"));
    for path in [&spaced, &neighbor] {
        fs::write(path, "before").unwrap();
    }
    let places = |path: &PathBuf| Some((path.clone(), plain(path)));
    for _call in [
        None,
        Some(InCall::enter(Places {
            root: f.root.clone(),
            content: places(&spaced),
            entry: places(&spaced),
        })),
    ] {
        overwrite(&spaced, b"after").unwrap();
        assert_eq!(fs::read(&spaced).unwrap(), b"after");
        let entry = HeldEntry::of(&spaced).unwrap();
        entry.remove_file().unwrap();
        assert_eq!(fs::read(&neighbor).unwrap(), b"before");
        entry.create_new(None).unwrap();
        let below = folder.join("new ").join("file");
        HeldEntry::with_folders(&below, &mut Vec::new()).unwrap();
        assert!(folder.join("new ").is_dir());
        fs::remove_dir(folder.join("new ")).unwrap();
    }
}

/// Judged before either exists, the second folder is the first one.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_new_folder_named_in_another_case_is_the_one_that_was_just_created() {
    let f = Fixture::new();
    let (first, second) = (f.root.join("Docs/a.md"), f.root.join("docs/b.md"));
    let _call = InCall::enter(Places {
        root: f.root.clone(),
        content: None,
        entry: Some((second.clone(), second.clone())),
    });
    HeldEntry::with_folders(&first, &mut Vec::new()).unwrap();
    if !f.root.join("docs").exists() {
        return; // This volume distinguishes case.
    }
    let mut created = Vec::new();
    let entry = HeldEntry::with_folders(&second, &mut created).unwrap();
    assert!(created.is_empty());
    assert_eq!(entry.compared_location(), f.root.join("Docs/b.md"));
    entry.create_new(None).unwrap();
    assert!(f.root.join("Docs/b.md").exists());
}

#[cfg(windows)]
#[path = "held_entry_windows_tests.rs"]
mod windows_folders;

/// Resolving the path keeps `/System/Volumes/Data`, which the checks don't.
#[cfg(target_os = "macos")]
#[test]
fn a_mac_file_with_two_names_is_judged_by_its_usual_place() {
    let f = Fixture::new();
    let path = f.root.join("folder/file");
    fs::write(&path, "content").unwrap();
    fs::hard_link(&path, f.outside.join("second")).unwrap();
    let through = Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap());
    assert_eq!(fs::canonicalize(&through).unwrap(), through);
    let _call = f.call();
    assert_eq!(crate::call_places::read(&through).unwrap(), b"content");
}

#[cfg(unix)]
mod replaced {
    use super::*;
    use crate::opened_floor::protected_alias;
    use std::os::unix::fs::symlink;

    fn refused(result: io::Result<HeldEntry>) {
        let error = result.unwrap_err();
        assert!(protected_alias(&error).is_some(), "{error}");
    }

    #[test]
    fn a_folder_replaced_by_a_link_is_refused_and_nothing_is_created_behind_it() {
        let f = Fixture::new();
        let path = f.root.join("folder/new/file");
        fs::remove_dir(f.root.join("folder")).unwrap();
        symlink(&f.outside, f.root.join("folder")).unwrap();
        {
            let _call = f.call();
            refused(HeldEntry::with_folders(&path, &mut Vec::new()));
        }
        // The same when the check judged this name while the folder was real.
        // Writing content creates no folders, so that needs a file directly in
        // the replaced one.
        for judge_content in [false, true] {
            let path = if judge_content {
                f.root.join("folder/file")
            } else {
                path.clone()
            };
            let judged = Some((path.clone(), path.clone()));
            let _call = InCall::enter(Places {
                root: f.root.clone(),
                content: judged.clone().filter(|_| judge_content),
                entry: judged.filter(|_| !judge_content),
            });
            refused(if judge_content {
                HeldEntry::for_content(&path)
            } else {
                HeldEntry::with_folders(&path, &mut Vec::new())
            });
        }
        assert_eq!(fs::read_dir(&f.outside).unwrap().count(), 0);
    }

    /// The folder of the file is a real one here; the link is further up.
    #[test]
    fn a_link_further_up_is_refused_too() {
        let f = Fixture::new();
        let path = f.root.join("folder/inner/file");
        fs::create_dir(f.outside.join("inner")).unwrap();
        fs::remove_dir(f.root.join("folder")).unwrap();
        symlink(&f.outside, f.root.join("folder")).unwrap();
        let _call = InCall::enter(Places {
            root: f.root.clone(),
            content: Some((path.clone(), path.clone())),
            entry: Some((path.clone(), path.clone())),
        });
        refused(HeldEntry::of(&path));
        refused(HeldEntry::for_content(&path));
        refused(HeldEntry::with_folders(&path, &mut Vec::new()));
    }

    /// A lookup error other than an unavailable `/proc` mount still refuses the read.
    #[test]
    fn a_system_that_names_no_open_file_gets_its_own_refusal() {
        use crate::opened_floor::LOCATION_UNKNOWN;
        use crate::opened_location::unnamed_for_test::{below, Question};
        let f = Fixture::new();
        let path = f.root.join("folder/file");
        fs::write(&path, "content").unwrap();
        let _call = f.call();
        crate::call_places::read(&path).unwrap();
        let _unnamed = below(&f.root, Question::Usual);
        for error in [
            crate::call_places::read(&path).unwrap_err(),
            HeldEntry::of(&path).unwrap_err(),
        ] {
            assert!(protected_alias(&error).is_some());
            assert_eq!(error.to_string(), LOCATION_UNKNOWN);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_proc_reads_only_the_file_at_the_judged_path() {
        use crate::opened_floor::protected_alias;
        use crate::opened_location::unnamed_for_test::without_proc_below;
        let f = Fixture::new();
        let path = f.root.join("folder/file");
        fs::write(&path, "original").unwrap();
        let _call = f.call();
        let _without_proc = without_proc_below(&f.root);

        assert_eq!(crate::bounded_io::read(&path, None).unwrap(), b"original");
        assert_eq!(crate::call_places::read(&path).unwrap(), b"original");

        let opened = fs::File::open(&path).unwrap();
        let moved = path.with_file_name("moved");
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, "replacement").unwrap();
        let error = crate::call_places::check_opened(&path, &opened).unwrap_err();
        assert!(protected_alias(&error).unwrap().is_location_unknown());

        fs::remove_file(&path).unwrap();
        symlink(&moved, &path).unwrap();
        let error = crate::call_places::read(&path).unwrap_err();
        assert!(protected_alias(&error).unwrap().is_location_unknown());

        let alias = f.root.join("alias");
        symlink(path.parent().unwrap(), &alias).unwrap();
        let error = crate::call_places::read(alias.join("moved")).unwrap_err();
        assert!(protected_alias(&error).unwrap().is_location_unknown());

        let protected = f.outside.join("protected");
        fs::write(&protected, "protected").unwrap();
        crate::opened_floor::register([protected.clone()], []);
        let hard_link = f.root.join("hard-link");
        fs::hard_link(&protected, &hard_link).unwrap();
        let error = crate::bounded_io::read(&hard_link, None).unwrap_err();
        assert_eq!(
            protected_alias(&error).unwrap().protected(),
            Some(protected.as_path())
        );
    }

    /// The system reports another location than the judged one, as it does for
    /// a name in another case. What counts is whether the call may write there.
    #[test]
    fn a_folder_reported_elsewhere_is_used_only_where_the_call_may_write() {
        let f = Fixture::new();
        fs::create_dir(f.root.join("folder/inner")).unwrap();
        symlink(f.root.join("folder"), f.root.join("way")).unwrap();
        let path = f.root.join("way/inner/file");
        for may_write in [true, false] {
            let _call = InCall::enter(Places {
                root: if may_write {
                    f.root.clone()
                } else {
                    f.root.join("way")
                },
                content: None,
                entry: Some((path.clone(), path.clone())),
            });
            let entry = HeldEntry::of(&path);
            if may_write {
                let real = f.root.join("folder/inner/file");
                assert_eq!(entry.unwrap().compared_location(), real);
            } else {
                refused(entry);
            }
        }
    }

    #[test]
    fn an_open_folder_keeps_the_write_when_its_name_is_replaced() {
        use std::io::Write;
        let f = Fixture::new();
        let _call = f.call();
        let entry = HeldEntry::of(&f.root.join("folder/file")).unwrap();
        fs::rename(f.root.join("folder"), f.root.join("moved")).unwrap();
        symlink(&f.outside, f.root.join("folder")).unwrap();
        entry
            .create_new(None)
            .unwrap()
            .write_all(b"content")
            .unwrap();
        assert_eq!(fs::read(f.root.join("moved/file")).unwrap(), b"content");
        assert_eq!(fs::read_dir(&f.outside).unwrap().count(), 0);
    }

    #[test]
    fn a_link_at_the_name_is_only_followed_where_the_check_followed_it() {
        let f = Fixture::new();
        let (link, file) = (f.root.join("link"), f.root.join("folder/file"));
        fs::write(&file, "before").unwrap();
        symlink(&file, &link).unwrap();
        overwrite(&link, b"no call").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"no call");
        {
            let _call = InCall::enter(Places {
                root: f.root.clone(),
                content: Some((link.clone(), file.clone())),
                entry: Some((link.clone(), link.clone())),
            });
            overwrite(&link, b"judged").unwrap();
            // Removing the entry means the link, not the file it leads to.
            let entry = HeldEntry::of(&link).unwrap();
            assert_eq!(entry.kind().unwrap(), Some(EntryKind::Link));
            assert_eq!(entry.read_link().unwrap(), file);
        }
        let _call = f.call();
        let error = overwrite(&link, b"new link").unwrap_err();
        assert!(protected_alias(&error).is_some(), "{error}");
        assert_eq!(fs::read(&file).unwrap(), b"judged");
    }

    #[test]
    fn a_read_is_judged_by_the_opened_file() {
        let f = Fixture::new();
        fs::write(f.outside.join("file"), "outside").unwrap();
        let path = f.root.join("folder/file");
        fs::write(&path, "inside").unwrap();
        let _call = f.call();
        assert_eq!(crate::call_places::read(&path).unwrap(), b"inside");
        let mut reader = crate::bounded_io::reader(&path, None).unwrap();
        assert_eq!(reader.chunk(Vec::new(), 10).unwrap(), b"inside");

        let (folder, outside) = (f.root.join("folder"), f.outside.clone());
        use crate::call_places::test_hook::{before, Step};
        before(Step::Open, &path, move || {
            fs::rename(&folder, folder.with_file_name("moved")).unwrap();
            symlink(&outside, &folder).unwrap();
        });
        for result in [
            crate::call_places::read(&path),
            crate::bounded_io::read(&path, None),
            crate::project_content::read(&path),
        ] {
            let error = result.unwrap_err();
            assert!(protected_alias(&error).is_some(), "{error}");
        }
    }

    #[test]
    fn a_file_replaced_while_it_is_open_can_still_be_read() {
        let f = Fixture::new();
        let path = f.root.join("folder/file");
        fs::write(&path, "inside").unwrap();
        let _call = f.call();
        let file = File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        crate::call_places::check_opened(&path, &file).unwrap();
        // Hard links do not matter outside the temporary folder.
        fs::write(&path, "inside").unwrap();
        fs::hard_link(&path, f.root.join("second")).unwrap();
        assert_eq!(crate::call_places::read(&path).unwrap(), b"inside");
    }

    /// Linux reports a removed file with this ending.
    #[test]
    fn a_file_whose_name_ends_like_a_removed_one_is_judged_by_its_name() {
        let f = Fixture::new();
        let path = f.root.join("folder/notes (deleted)");
        fs::write(&path, "content").unwrap();
        // Nothing but this one file may be read.
        let _call = InCall::enter(Places {
            root: path.clone(),
            content: None,
            entry: None,
        });
        assert_eq!(crate::call_places::read(&path).unwrap(), b"content");
        let file = File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        crate::call_places::check_opened(&path, &file).unwrap();
    }

    /// Reading for an index. That a call may read elsewhere changes nothing,
    /// because other calls are answered from the index too.
    #[test]
    fn project_work_reads_a_member_only_where_its_name_says() {
        let f = Fixture::new();
        for folder in [&f.outside, &f.root.join("folder"), &f.root.join("other")] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("file"), "content").unwrap();
        }
        let linked_root = f.root.with_file_name("linked");
        symlink(&f.root, &linked_root).unwrap();
        for (root, in_call) in [
            (&f.root, false),
            (&linked_root, false),
            (&f.root, true),
            (&linked_root, true),
        ] {
            let _call = in_call.then(|| {
                InCall::enter(Places {
                    root: PathBuf::from("/"),
                    content: None,
                    entry: None,
                })
            });
            let path = root.join("folder/file");
            let _work = crate::call_places::project_work(root).enter();
            assert_eq!(crate::project_content::read(&path).unwrap(), b"content");
            for target in [&f.outside, &f.root.join("other")] {
                fs::rename(f.root.join("folder"), f.root.join("kept")).unwrap();
                symlink(target, f.root.join("folder")).unwrap();
                let error = crate::project_content::read(&path).unwrap_err();
                assert!(protected_alias(&error).is_some(), "{error}");
                assert!(crate::bounded_io::read(&path, None).is_err());
                crate::call_places::for_itself(|| crate::project_content::read(&path)).unwrap();
                fs::remove_file(f.root.join("folder")).unwrap();
                fs::rename(f.root.join("kept"), f.root.join("folder")).unwrap();
            }
        }
        assert!(crate::call_places::current().is_none());
    }
}

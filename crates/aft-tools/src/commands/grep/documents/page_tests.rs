use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aft_documents::{read, DocumentReader, Format, Limits};
use aft_store::ContentKey;
use serde_json::json;

use crate::context::AppContext;
use crate::protocol::Response;

const COUNT: usize = 32;
const MAIL: &[u8] = b"Subject: Invoice\n\nInvoice issued backlogitem.\n";

struct Folder {
    _root: tempfile::TempDir,
    _storage: tempfile::TempDir,
    root: PathBuf,
    context: AppContext,
    files: Vec<PathBuf>,
}

impl Folder {
    fn new() -> Self {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(project.path());
        let context = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                ..Default::default()
            },
        );
        let files = (0..COUNT)
            .map(|index| {
                use std::io::Write;
                let path = root.join(format!("mail-{index:02}.eml"));
                let mut file = std::fs::File::create(&path).unwrap();
                file.write_all(MAIL).unwrap();
                file.set_modified(
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index as u64),
                )
                .unwrap();
                path
            })
            .collect();
        DocumentReader::global().keep_for_test(
            &context.cache_dir(),
            ContentKey::of(MAIL),
            read(Format::Email, MAIL, &Limits::default()).unwrap(),
        );
        let folder = Self {
            _root: project,
            _storage: storage,
            root,
            context,
            files,
        };
        let cold = folder.grep(0);
        assert_eq!(cold.data["total_matches"], COUNT, "{cold:?}");
        folder
    }

    fn grep(&self, offset: usize) -> Response {
        let request = serde_json::from_value(json!({
            "id": "cached-document-page", "command": "grep", "path": self.root,
            "include": "*.eml", "pattern": "backlogitem", "max_results": 2, "offset": offset,
        }))
        .unwrap();
        let reply = super::super::handle_grep(&request, &self.context);
        assert!(reply.success, "{reply:?}");
        reply
    }
}

fn page_files(reply: &Response) -> Vec<&Path> {
    reply.data["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| Path::new(row["file"].as_str().unwrap()))
        .collect()
}

#[test]
fn document_grep_counts_all_matches_and_opens_only_named_files_on_pages_one_and_three() {
    let folder = Folder::new();
    for offset in [0, 4] {
        let opens = crate::project_content::Probe::new(&folder.root);
        let reply = folder.grep(offset);
        assert_eq!(reply.data["total_matches"], COUNT, "{reply:?}");
        assert_eq!(reply.data["files_with_matches"], COUNT, "{reply:?}");
        let rows = page_files(&reply);
        assert_eq!(
            rows,
            [
                folder.files[COUNT - 1 - offset].as_path(),
                folder.files[COUNT - 2 - offset].as_path()
            ]
        );
        let named = reply.data["text"].as_str().unwrap();
        let expected_opens: Vec<_> = folder
            .files
            .iter()
            .filter(|path| {
                rows.contains(&path.as_path())
                    || named.contains(path.file_name().unwrap().to_str().unwrap())
            })
            .collect();
        let opened = opens.paths();
        assert!(expected_opens.len() < COUNT);
        assert_eq!(opened.len(), expected_opens.len(), "{opened:?}");
        assert!(
            expected_opens.into_iter().all(|path| opened.contains(path)),
            "{opened:?}"
        );
    }
}

#[test]
fn document_grep_rechecks_rows_and_summary_names_before_disclosure() {
    use std::{cell::RefCell, os::unix::fs::symlink, rc::Rc};

    let folder = Folder::new();
    let changed = folder.files[COUNT - 1].clone();
    let linked = folder.files[COUNT - 2].clone();
    let closed = folder.files[COUNT - 3].clone();
    let target = folder.files[0].clone();
    let denied = Rc::new(RefCell::new(None));
    super::super::AFTER_SEARCH.with(|hook| {
        let paths = [changed.clone(), linked.clone(), closed.clone()];
        let root = folder.root.clone();
        let denied = Rc::clone(&denied);
        *hook.borrow_mut() = Some(Box::new(move || {
            let [changed, linked, closed] = paths;
            std::fs::write(
                changed,
                b"Subject: New invoice\n\nNo match in the revised mail.\n",
            )
            .unwrap();
            std::fs::remove_file(&linked).unwrap();
            symlink(target, linked).unwrap();
            *denied.borrow_mut() = aft_db::read_fence::read_deny_guard(&[closed], &root);
        }));
    });
    let reply = folder.grep(0);
    drop(denied);
    assert_eq!(reply.data["total_matches"], COUNT - 3, "{reply:?}");
    assert_eq!(reply.data["files_with_matches"], COUNT - 3, "{reply:?}");
    assert_eq!(
        page_files(&reply),
        [
            folder.files[COUNT - 4].as_path(),
            folder.files[COUNT - 5].as_path()
        ]
    );
    let body = reply.data.to_string();
    for path in [changed, linked, closed] {
        assert!(
            !body.contains(path.file_name().unwrap().to_str().unwrap()),
            "{body}"
        );
    }
}

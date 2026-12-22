//! A real call graph of a few files, for tests of whole answers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::data_layer::checkout::{CheckoutView, Planes};
use crate::data_layer::runtime::{DataCheckout, Fresh};

pub(super) struct Answers {
    _temp: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) view: CheckoutView,
}

impl Answers {
    /// Rust and Go files get the manifest their resolver needs.
    pub(super) fn of(files: &[(&str, &str)]) -> Self {
        Self::prepared(files, |_| {})
    }

    pub(super) fn prepared(files: &[(&str, &str)], prepare: impl FnOnce(&Path)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let manifests = [
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("go.mod", "module example.org/demo\n\ngo 1.22\n"),
        ];
        for (file, source) in manifests.iter().chain(files) {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, source).unwrap();
        }
        prepare(&root);
        let checkout = DataCheckout::open_planes(
            &root,
            &temp.path().join("store"),
            None,
            Planes {
                text: false,
                callgraph: true,
            },
        )
        .unwrap();
        let view = match checkout.fresh_view(Duration::from_secs(60)) {
            Fresh::Ready(view) => view,
            Fresh::Building => panic!("the call graph did not publish"),
            Fresh::Failed(reason) => panic!("the call graph failed: {reason}"),
        };
        Self {
            _temp: temp,
            root,
            view,
        }
    }
}

use std::cell::Cell;

use aft_documents::process::ScanUnavailable;

use super::*;

#[test]
fn scan_runtime_starts_once_and_stays_pending_until_published() {
    let route = tempfile::tempdir().unwrap();
    let module = tempfile::tempdir().unwrap();
    for (module, install_root) in [(None, route.path()), (Some(module.path()), module.path())] {
        let roots = RuntimeStorage {
            route: route.path(),
            module,
        };
        let pin = fixture_pin();
        let installed = install_root
            .join("onnxruntime")
            .join(pin.version)
            .join(pin.lib());
        let find = |root: &Path| {
            managed::find_compatible(root, |path| {
                fs::read(path).is_ok_and(|bytes| bytes == LIBRARY)
            })
        };
        let mut worker = Worker {
            started: false,
            active: false,
        };
        let launches = Cell::new(0);
        let mut resolve = || {
            pinned_scan_runtime_with(
                roots,
                None,
                |_| unreachable!(),
                find,
                |path| {
                    assert_eq!(path, install_root);
                    worker.ensure_started(|| {
                        launches.set(launches.get() + 1);
                        true
                    })
                },
            )
        };
        assert!(matches!(resolve(), Ok(None)));
        assert!(matches!(resolve(), Ok(None)));
        assert_eq!(launches.get(), 1);
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        fs::write(&installed, LIBRARY).unwrap();
        assert!(matches!(resolve(), Ok(Some(path)) if path == installed));
        assert_eq!(launches.get(), 1);
        fs::remove_file(installed).unwrap();
    }
}

#[test]
fn scan_runtime_download_failure_is_distinct_from_waiting_for_the_bridge() {
    let root = tempfile::tempdir().unwrap();
    let roots = RuntimeStorage {
        route: root.path(),
        module: None,
    };
    let base = root.path().join("onnxruntime");
    fs::create_dir(&base).unwrap();
    let guard = lock::InstallLock::try_claim(&base.join(LOCK_NAME))
        .unwrap()
        .unwrap();
    let resolve = || pinned_scan_runtime_with(roots, None, |_| unreachable!(), |_| None, |_| false);
    assert!(
        matches!(resolve(), Ok(None)),
        "the bridge can still publish a runtime"
    );
    drop(guard);
    assert!(matches!(resolve(), Err(ScanUnavailable::Network)));
}

#[test]
fn scan_runtime_foreign_override_does_not_discover_or_install() {
    let roots = RuntimeStorage {
        route: Path::new("unused"),
        module: None,
    };
    let foreign = Path::new("other-onnxruntime");
    let result = pinned_scan_runtime_with(
        roots,
        Some(foreign),
        |path| {
            assert_eq!(path, foreign);
            false
        },
        |_| panic!("an explicit override must not look for a managed runtime"),
        |_| panic!("an explicit override must not start a download"),
    );
    assert!(matches!(result, Err(ScanUnavailable::ForeignRuntime)));
}

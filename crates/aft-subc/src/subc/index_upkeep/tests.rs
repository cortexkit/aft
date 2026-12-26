use super::*;
use crate::subc::test_support::test_root;
use std::time::SystemTime;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Fixture {
    _dirs: [tempfile::TempDir; 2],
    root: ProjectRootId,
    storage: PathBuf,
}

impl Fixture {
    /// A project whose index nobody used for a month.
    fn unused(name: &str) -> Self {
        let (dir, root) = test_root(name);
        std::fs::write(root.as_path().join("lib.rs"), "pub fn fixture() {}\n").unwrap();
        let store = tempfile::tempdir().unwrap();
        let storage = store.path().join("storage");
        let checkout = aft_engine::test_bridge::display_data::bind_foreground(
            root.as_path(),
            &storage,
            crate::data_layer::checkout::Planes::ALL,
        )
        .unwrap();
        checkout.build().unwrap();
        assert!(checkout.view().is_some(), "a query marks it as used");
        drop(checkout);
        let fixture = Self {
            _dirs: [dir, store],
            root,
            storage,
        };
        // Clean-ups have run here before. In a new storage folder, the first
        // one waits a day before it removes an index.
        let hour_ago = SystemTime::now() - Duration::from_secs(60 * 60);
        let hour_ago = hour_ago.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        std::fs::write(
            fixture.storage.join(".aft-index_storage-clock"),
            format!("{} 0\n", hour_ago.as_millis()),
        )
        .unwrap();
        let mut folders = vec![fixture.storage.join("data")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let file = std::fs::File::options().write(true).open(path).unwrap();
                    file.set_modified(SystemTime::now() - 30 * DAY).unwrap();
                }
            }
        }
        fixture
    }

    fn pass(&self, open: &[ProjectRootId], standing: Option<Vec<PathBuf>>) {
        run_pass(
            &mut StorageUpkeep::default(),
            &self.storage,
            open,
            standing,
            &Executor::new(),
            168,
        );
    }

    fn kept(&self) -> bool {
        std::fs::read_dir(self.storage.join("data"))
            .unwrap()
            .next()
            .is_some()
    }
}

#[test]
fn a_pass_keeps_open_sessions_and_standing_roots() {
    let open = Fixture::unused("upkeep-open-session");
    open.pass(std::slice::from_ref(&open.root), Some(Vec::new()));
    assert!(open.kept());

    let standing = Fixture::unused("upkeep-standing-root");
    standing.pass(&[], None);
    assert!(standing.kept(), "which roots are standing is not known yet");
    standing.pass(&[], Some(vec![standing.root.as_path().to_path_buf()]));
    assert!(standing.kept());

    let unused = Fixture::unused("upkeep-unused");
    unused.pass(&[], Some(Vec::new()));
    assert!(!unused.kept());
}

#[test]
fn the_projects_own_checkout_hours_are_read_from_its_config() {
    let fixture = Fixture::unused("upkeep-project-hours");
    let root = fixture.root.as_path();
    assert_eq!(project_checkout_hours(root, 48), None);
    std::fs::create_dir_all(root.join(".cortexkit")).unwrap();
    let config = root.join(".cortexkit/aft.jsonc");
    std::fs::write(&config, "{ \"tool_surface\": \"all\" }").unwrap();
    assert_eq!(project_checkout_hours(root, 48), Some(48));
    std::fs::write(
        &config,
        "{\n  // two months\n  \"idle\": { \"checkout_hours\": 1440 }\n}",
    )
    .unwrap();
    assert_eq!(project_checkout_hours(root, 48), Some(1440));
    fixture.pass(&[], Some(Vec::new()));
    assert!(fixture.kept(), "a month is less than its project allows");
}

#[test]
fn a_pass_is_requested_once_an_hour_with_every_connected_root() {
    let root = |name: &str| test_root(name).1;
    let (connected, idle) = (root("upkeep-connected"), root("upkeep-idle"));
    let route = RouteChannel {
        channel: 1,
        epoch: 1,
    };
    let channels = HashMap::from([
        (connected.clone(), HashSet::from([route])),
        (idle.clone(), HashSet::new()),
    ]);
    let start = Instant::now();
    let live = HashMap::from([
        (connected.clone(), RootMeta::new(start)),
        (idle, RootMeta::new(start)),
    ]);
    let open_roots = Arc::new(StdMutex::new(Vec::new()));
    let requested = Arc::clone(&open_roots);
    let (passed, passes) = std::sync::mpsc::channel();
    let mut upkeep = IndexUpkeep {
        next_at: start + FIRST_PASS_AFTER,
        open_roots,
        worker: standing::StandingWorker::start(move || {
            let open = std::mem::take(&mut *requested.lock().unwrap());
            passed.send(open).unwrap();
        }),
    };
    let mut request = |at| upkeep.request_if_due(at, &live, &HashMap::new(), &channels);
    let wait = Duration::from_secs(30);
    request(start);
    request(start + FIRST_PASS_AFTER);
    assert_eq!(passes.recv_timeout(wait).unwrap(), [connected.clone()]);
    request(start + FIRST_PASS_AFTER + PASS_EVERY / 2);
    request(start + FIRST_PASS_AFTER + PASS_EVERY);
    assert_eq!(passes.recv_timeout(wait).unwrap(), [connected]);
    drop(upkeep);
    assert!(passes.recv().is_err(), "no other pass was requested");
}

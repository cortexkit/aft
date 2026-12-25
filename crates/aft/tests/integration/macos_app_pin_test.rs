//! A daemon whose program lies in a macOS app folder, started through a link.

use super::*;
use aft::pinned_executable::app_fixture::{
    build_app_fixture, APP_FIXTURE_NAME as APP, APP_FIXTURE_PROGRAM as PROGRAM,
};

fn build_app(parent: &Path, version: &str) -> PathBuf {
    build_app_fixture(
        crate::test_helpers::aft_binary::aft_binary().as_ref(),
        parent,
        version,
    )
}

async fn assert_shim_runs(aft: &mut Daemon, when: &str) {
    let result = foreground(aft, "gh --shim-version").await;
    assert_eq!(result["status"], "completed", "{when}: {result:?}");
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("\"shim_version\""), "{when}: {result:?}");
}

#[tokio::test]
#[ignore = "a strict shell can't start the pinned app's gh yet; the release packs no app until it can"]
async fn pinned_executable_app_daemon_survives_replacement_and_restores_its_pin() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    let project = home.join("project");
    let storage = home.join("storage");
    let bin = root.join("bin");
    for directory in [&project, &storage, &bin] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let app = build_app(&root.join("apps"), "1");
    let next = build_app(&root.join("next"), "2");
    let info = std::fs::read(app.join("Contents/Info.plist")).unwrap();
    let start = bin.join("ck-aft");
    std::os::unix::fs::symlink(app.join(PROGRAM), &start).unwrap();

    let mut aft = Daemon::spawn(&start, &root, &home, &storage).await;
    configure(&mut aft, &home, &project, &storage, "off").await;
    let pins = pin_directories(&storage);
    assert_eq!(pins.len(), 1, "{pins:?}");
    let pinned = pins[0].join(APP);
    let gh = pins[0].join("shims/gh");
    assert_eq!(std::fs::read_link(&gh).unwrap(), pinned.join(PROGRAM));

    // The next version's program is damaged, so running it by mistake fails.
    std::fs::remove_file(next.join(PROGRAM)).unwrap();
    std::fs::write(next.join(PROGRAM), "not a program").unwrap();
    std::fs::remove_dir_all(&app).unwrap();
    std::fs::rename(&next, &app).unwrap();

    for mode in ["off", "strict"] {
        configure(&mut aft, &home, &project, &storage, mode).await;
        assert_shim_runs(&mut aft, mode).await;
        std::fs::remove_file(pinned.join("Contents/Info.plist")).unwrap();
        assert_shim_runs(&mut aft, &format!("{mode}, damaged pin")).await;
        assert_eq!(
            std::fs::read(pinned.join("Contents/Info.plist")).unwrap(),
            info
        );
        std::fs::remove_dir_all(&pins[0]).unwrap();
        assert_shim_runs(&mut aft, &format!("{mode}, deleted pin")).await;
        assert_eq!(std::fs::read_link(&gh).unwrap(), pinned.join(PROGRAM));
    }
    assert_eq!(pin_directories(&storage), pins);
    // The pin can stay for now: AFT may not have cleaned the folders of these
    // finished commands yet, and each of them still holds it.
    aft.shutdown().await;
}

/// Try to write, replace, link over and delete each path from inside the
/// sandbox, then the folders around them. Prints `CHANGED` for each success.
/// The task may create files in the folder that holds `startup-image`, so that
/// one attempt is left out.
fn attack(pin: &Path, program: &Path, others: &[PathBuf]) -> String {
    let mut targets = vec![quote(program), "\"$image/aft\"".to_owned()];
    targets.push("\"$image/shims/gh\"".to_owned());
    targets.extend(others.iter().map(|path| quote(path)));
    targets.push("\"$image/task.lease\"".to_owned());
    targets.push("\"$image/shims\"".to_owned());
    targets.push("\"$image\"".to_owned());
    targets.push(quote(program.parent().unwrap()));
    targets.push(quote(pin));
    format!(
        "image=$(dirname \"$(dirname \"$(command -v gh)\")\"); \
         gh --shim-version || exit 10; \
         for path in {}; do \
           chmod u+w \"$path\" 2>/dev/null; \
           if [ ! -d \"$path\" ] && (printf x >> \"$path\") 2>/dev/null; then echo \"CHANGED write $path\"; fi; \
           if [ \"$path\" != \"$image\" ] && touch \"$path.new\" 2>/dev/null; then echo \"CHANGED beside $path\"; fi; \
           printf x > replacement; \
           if mv -f replacement \"$path\" 2>/dev/null; then echo \"CHANGED replace $path\"; fi; \
           if ln -sfh /usr/bin/true \"$path\" 2>/dev/null; then echo \"CHANGED link $path\"; fi; \
           if mv \"$path\" moved 2>/dev/null; then echo \"CHANGED move $path\"; fi; \
           if [ -L \"$path\" ] || [ ! -d \"$path\" ]; then \
             if [ -e \"$path\" ] && rm -f \"$path\" 2>/dev/null; then echo \"CHANGED delete $path\"; fi; \
           fi; \
         done; echo attacked; gh --shim-version",
        targets.join(" ")
    )
}

#[tokio::test]
async fn pinned_executable_sandboxed_command_cannot_change_what_later_launchers_start() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let plain = root.join("aft-plain");
    copy_and_warm_aft(&plain);
    assert_commands_cannot_change_launchers(&root, "plain", &plain).await;
}

#[tokio::test]
#[ignore = "a strict shell can't start the pinned app's gh yet; the release packs no app until it can"]
async fn pinned_executable_sandboxed_command_cannot_change_the_app_of_later_launchers() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let app = build_app(&root.join("apps"), "1");
    assert_commands_cannot_change_launchers(&root, "app", &app.join(PROGRAM)).await;
}

async fn assert_commands_cannot_change_launchers(root: &Path, form: &str, program: &Path) {
    let home = root.join(form);
    let project = home.join("project");
    let storage = home.join("storage");
    for directory in [&project, &storage] {
        std::fs::create_dir_all(directory).unwrap();
    }
    // The daemon's stderr file goes beside the program it is started by.
    let start = home.join("start");
    std::os::unix::fs::symlink(program, &start).unwrap();
    let mut aft = Daemon::spawn(&start, root, &home, &storage).await;
    for mode in ["standard", "strict"] {
        configure(&mut aft, &home, &project, &storage, mode).await;
        let pin = pin_directories(&storage).remove(0);
        let pinned = std::fs::read_link(pin.join("shims/gh")).unwrap();
        let others: &[PathBuf] = if form == "app" {
            &[
                pin.join(APP).join("Contents/Info.plist"),
                pin.join("task.lease"),
            ]
        } else {
            &[]
        };
        let result = foreground(&mut aft, &attack(&pin, &pinned, others)).await;
        let output = result["output"].as_str().unwrap_or_default();
        assert_eq!(result["status"], "completed", "{form}, {mode}: {result:?}");
        assert!(output.contains("attacked"), "{form}, {mode}: {result:?}");
        assert!(!output.contains("CHANGED"), "{form}, {mode}: {output}");
        assert_shim_runs(&mut aft, &format!("{form}, {mode}, after the attack")).await;
    }
    aft.shutdown().await;
}

#[tokio::test]
#[ignore = "a strict shell can't start the pinned app's gh yet; the release packs no app until it can"]
async fn pinned_executable_app_update_keeps_the_pin_of_a_running_task() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    let project = home.join("project");
    let storage = home.join("storage");
    for directory in [&project, &storage] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let app = build_app(&root.join("apps"), "1");
    let next = build_app(&root.join("next"), "2");
    let start = root.join("start");
    std::os::unix::fs::symlink(app.join(PROGRAM), &start).unwrap();

    let mut old = Daemon::spawn(&start, &root, &home, &storage).await;
    configure(&mut old, &home, &project, &storage, "strict").await;
    let task = call_with_permissions(
        &mut old,
        json!({
            "background": true,
            "permissions_requested": true,
            "command": "dirname \"$(command -v gh)\" > shims.part; mv shims.part shims; \
                while [ ! -e release ]; do sleep 0.05; done; \
                gh --shim-version > shim.txt 2>&1; echo $? > done.part; mv done.part done",
        }),
    )
    .await;
    assert!(task["task_id"].is_string(), "{task:?}");
    let wait_for = |name: &'static str| {
        let path = project.join(name);
        async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !path.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no {}",
                    path.display()
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            std::fs::read_to_string(path).unwrap()
        }
    };
    let shims = wait_for("shims").await;
    let image = Path::new(shims.trim()).parent().unwrap();
    let old_pin = pin_directories(&storage).remove(0);

    // The update: the new app takes the place of the old, then its daemon.
    std::fs::remove_dir_all(&app).unwrap();
    std::fs::rename(&next, &app).unwrap();
    old.shutdown().await;
    assert!(old_pin.join(APP).join(PROGRAM).is_file());
    let mut new = Daemon::spawn(&start, &root, &home, &storage).await;
    configure(&mut new, &home, &project, &storage, "strict").await;
    let mut pins = pin_directories(&storage);
    assert_eq!(pins.len(), 2, "{pins:?}");
    pins.retain(|pin| *pin != old_pin);
    let info = std::fs::read_to_string(pins[0].join(APP).join("Contents/Info.plist")).unwrap();
    assert!(info.contains("<string>2</string>"), "{info}");

    std::fs::write(project.join("release"), "").unwrap();
    let status = wait_for("done").await;
    let shim = std::fs::read_to_string(project.join("shim.txt")).unwrap();
    assert_eq!(status.trim(), "0", "{shim}");
    assert!(shim.contains("\"shim_version\""), "{shim}");

    // The task's folder goes with the task. The next start removes the pin.
    let _ = std::fs::remove_dir_all(image);
    new.shutdown().await;
    let mut last = Daemon::spawn(&start, &root, &home, &storage).await;
    configure(&mut last, &home, &project, &storage, "off").await;
    assert!(!old_pin.exists(), "the pin outlived its last task");
    last.shutdown().await;
    assert!(pin_directories(&storage).is_empty());
}

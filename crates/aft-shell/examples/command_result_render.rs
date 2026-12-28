use aft_shell::bash_background::{registry::BgTaskRegistry, BashShell, HardKill, TaskSlot};
use aft_shell::sandbox_spawn::SpawnPlan;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let root = PathBuf::from(&args[0]);
    let len: usize = args[1].parse().unwrap();
    let key = args[2] == "key";
    let repeats: usize = args[3].parse().unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let mut line = [b'.'; 128];
    line[127] = b'\n';
    let mut file = std::io::BufWriter::new(std::fs::File::create(root.join("input")).unwrap());
    for i in 0..len / 128 {
        if key && i == 63 {
            let mut secret = line;
            let value = b"ghp_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX";
            secret[50..50 + value.len()].copy_from_slice(value);
            file.write_all(&secret).unwrap();
        } else {
            file.write_all(&line).unwrap();
        }
    }
    drop(file);
    let registry = BgTaskRegistry::default();
    let storage = root.join("storage");
    let mut times = Vec::new();
    for _ in 0..=repeats {
        let task = registry.spawn_with_shell_in_slot(
            SpawnPlan::Unsandboxed, "cat input", BashShell::Bash, "/bin/bash".into(), "render-probe".into(),
            root.clone(), Default::default(), HardKill::Default, None,
            storage.clone(), TaskSlot::Foreground, false, true, Some(root.clone()),
        ).unwrap();
        while !registry.wait_target_finished(&task, "render-probe") {
            std::thread::sleep(Duration::from_millis(1));
        }
        let started = Instant::now();
        let snapshot = registry.status(&task, "render-probe", Some(&root), Some(&storage), 8192).unwrap();
        let elapsed = started.elapsed().as_micros();
        assert_eq!(snapshot.exit_code, Some(0), "{}", snapshot.output_preview);
        times.push(elapsed);
    }
    times.remove(0);
    times.sort_unstable();
    println!("bytes={len} key={key} render_median_us={} render_range_us={}..{}", times[times.len()/2], times[0], times[times.len()-1]);
}

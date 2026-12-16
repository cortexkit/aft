use super::*;
use std::io::Read;

pub(in crate::cli::sandbox_launch) fn mount_argv(
    profile: &SandboxProfile,
    executable: &Path,
    root: &Path,
) -> String {
    let mut command = bwrap_command(Path::new(BWRAP));
    let mut snapshot = Snapshot::take(profile, executable).unwrap();
    // The test directory lives under a machine-specific scratch path. Drop
    // only guards above the fixture; keep the fixture root guard itself.
    snapshot
        .mounts
        .retain(|path, mount| !(*mount == Mount::Guard && path != root && root.starts_with(path)));
    let (mut arg_file, mask_files) = append_mounts(&mut command, snapshot).unwrap();
    let mut mount_bytes = Vec::new();
    arg_file.read_to_end(&mut mount_bytes).unwrap();
    let mount_args = mount_bytes.strip_suffix(b"\0").unwrap().split(|&b| b == 0);

    let args = LaunchArgs {
        command: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
        ..Default::default()
    };
    let profile_fd = memfd(c"aft-golden-profile").unwrap();
    append_target(&mut command, &args, executable, profile_fd.as_raw_fd());

    let normalize = |arg: &str| arg.replace(root.to_str().unwrap(), "/fixture");
    let mut output = String::new();
    let mut previous = "";
    for arg in std::iter::once(command.get_program()).chain(command.get_args()) {
        use std::fmt::Write;
        let arg = arg.to_str().unwrap();
        match previous {
            "--args" => {
                assert_eq!(arg, arg_file.as_raw_fd().to_string());
                writeln!(output, "argv \"<mount-args-fd>\"").unwrap();
                let mut previous_mount_arg = "";
                let mut mask_files = mask_files.iter();
                for mount_arg in mount_args.clone() {
                    let mount_arg = std::str::from_utf8(mount_arg).unwrap();
                    if previous_mount_arg == "--ro-bind-data" {
                        assert_eq!(
                            mount_arg,
                            mask_files.next().unwrap().as_raw_fd().to_string()
                        );
                        writeln!(output, "  \"<mask-fd>\"").unwrap();
                    } else {
                        writeln!(output, "  {:?}", normalize(mount_arg)).unwrap();
                    }
                    previous_mount_arg = mount_arg;
                }
                assert!(mask_files.next().is_none());
            }
            "--profile-fd" => {
                assert_eq!(arg, profile_fd.as_raw_fd().to_string());
                writeln!(output, "argv \"<profile-fd>\"").unwrap();
            }
            _ => writeln!(output, "argv {:?}", normalize(arg)).unwrap(),
        }
        previous = arg;
    }
    output
}

pub(in crate::cli::sandbox_launch) fn apply_landlock(
    profile: SandboxProfile,
    executable: &Path,
    fallback: bool,
) -> Result<(), String> {
    if fallback {
        let (profile, listing_dirs) =
            fallback_profile(profile, Fallback::Missing).map_err(|error| error.to_string())?;
        landlock_backend::apply(
            &profile,
            &listing_dirs,
            fallback_exact_write_denies(&profile),
        )?;
    } else {
        let snapshot = Snapshot::take(&profile, executable)?;
        let inner = prepare_inner(profile, &snapshot);
        landlock_backend::apply_inside_bubblewrap(&inner.profile, &inner.listing_dirs)?;
    }
    Ok(())
}

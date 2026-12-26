use super::super::unnamed_for_test::{below as unnamed, Question};
use super::super::{opened_location, opened_location_as};
use super::*;
use std::fs;
use std::process::Command;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::path_identity::normalize_path(&fs::canonicalize(temp.path()).unwrap());
        let (root, outside) = (base.join("root"), base.join("outside"));
        for folder in [&root.join("folder"), &outside] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("file.txt"), "text").unwrap();
        }
        Self {
            _temp: temp,
            root,
            outside,
        }
    }
}

fn junction(at: &Path, target: &Path) {
    use std::os::windows::process::CommandExt;
    let output = Command::new("cmd")
        .raw_arg(format!(
            "/D /C mklink /J \"{}\" \"{}\"",
            at.display(),
            target.display()
        ))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// The answers that are left are tried one after the other.
const MISSING: [Question; 3] = [Question::Usual, Question::Device, Question::AsOpened];

#[test]
fn a_file_without_the_usual_name_is_found_where_it_is() {
    let f = Fixture::new();
    let path = f.root.join("folder").join("file.txt");
    for last in MISSING {
        let _unnamed = unnamed(&f.root, last);
        let file = File::open(&path).unwrap();
        assert!(opened_location(&file).is_err());
        assert_eq!(opened_location_as(&file, &path).unwrap(), path, "{last:?}");
        // The spelling that was checked stays the answer.
        let spelled = f.root.join("FOLDER").join("File.TXT");
        let file = File::open(&spelled).unwrap();
        assert_eq!(opened_location_as(&file, &spelled).unwrap(), spelled);
        let folder = open_root(&f.root).unwrap();
        assert_eq!(opened_location_as(&folder, &f.root).unwrap(), f.root);
    }
    let _unnamed = unnamed(&f.root, Question::DeviceAsOpened);
    let file = File::open(&path).unwrap();
    assert!(opened_location_as(&file, &path).is_err());
}

#[test]
fn a_file_behind_a_junction_is_never_at_the_path_that_was_named() {
    let f = Fixture::new();
    let way = f.root.join("way");
    junction(&way, &f.outside);
    for last in MISSING {
        let _unnamed = unnamed(&f.outside, last);
        let named = way.join("file.txt");
        let file = File::open(&named).unwrap();
        let found = opened_location_as(&file, &named).unwrap();
        let found = crate::path_identity::normalize_path(&found);
        assert_eq!(found, f.outside.join("file.txt"), "{last:?}");
    }
}

/// A drive letter that stands for a folder: the path says nothing about where
/// that folder is, so the device name must not be read as if it did.
#[test]
fn a_drive_made_for_a_folder_is_no_volume_of_its_own() {
    struct Drive(String);
    impl Drop for Drive {
        fn drop(&mut self) {
            let _ = Command::new("subst").args([&self.0, "/D"]).output();
        }
    }
    let f = Fixture::new();
    let drive = ('H'..='Y')
        .rev()
        .map(|letter| format!("{letter}:"))
        .filter(|drive| !Path::new(&format!("{drive}\\")).exists())
        .find(|drive| {
            Command::new("subst")
                .arg(drive)
                .arg(&f.outside)
                .output()
                .is_ok_and(|done| done.status.success())
        })
        .map(Drive)
        .expect("a free drive letter");
    let named = PathBuf::from(format!("{}\\file.txt", drive.0));
    let real = f.outside.join("file.txt");
    for last in [Question::Usual, Question::Device] {
        let _unnamed = unnamed(&f.outside, last);
        let file = File::open(&named).unwrap();
        // The name that was used shows the folder behind the letter, or it
        // proves that the file is below the root of the drive.
        let found = opened_location_as(&file, &named).unwrap();
        let found = crate::path_identity::normalize_path(&found);
        assert!(found == real || found == named, "{found:?}");
    }
    let _unnamed = unnamed(&f.outside, Question::AsOpened);
    let file = File::open(&named).unwrap();
    assert!(opened_location_as(&file, &named).is_err());
}

#[test]
fn a_short_name_is_only_accepted_where_it_was_checked() {
    assert!(without_short_names(PathBuf::from(r"C:\closed\file.txt")).is_ok());
    assert!(without_short_names(PathBuf::from(r"C:\a~b\notes~2026-12-25.txt")).is_ok());
    for path in [r"C:\CLOSED~1\file.txt", r"C:\closed\FILE~12.TXT"] {
        assert!(without_short_names(PathBuf::from(path)).is_err(), "{path}");
    }
}

#[test]
fn only_a_whole_volume_or_the_named_share_counts_as_the_start_of_a_path() {
    for (device, root, is_whole) in [
        (r"\Device\HarddiskVolume3\", r"C:\", true),
        (r"\\?\GLOBALROOT\Device\ImDisk0", r"R:\", true),
        (r"\Device\HarddiskVolume3\closed", r"R:\", false),
        (r"\Device\Mup\server\share\", r"\\Server\Share\", true),
        (r"\Device\Mup\server\other\", r"\\server\share\", false),
        (r"\Device\Mup\server\share\", r"Z:\", false),
        (r"\\server\share\", r"\\server\share\", false),
    ] {
        assert_eq!(
            is_whole_volume(Path::new(device), Path::new(root)),
            is_whole,
            "{device} {root}"
        );
    }
}

/// The share that Windows makes for each drive, if this account may use it.
/// Below a folder that may not be listed, a network folder gives no long name.
#[test]
fn a_file_in_a_network_folder_is_found_below_a_folder_that_may_not_be_listed() {
    let f = Fixture::new();
    let text = f.root.to_str().unwrap();
    let (drive, rest) = text.split_once(r":\").unwrap();
    let share = PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"));
    let path = share.join("folder").join("file.txt");
    let Ok(file) = File::open(&path) else {
        eprintln!("skipped: no network folder here");
        return;
    };
    let found = opened_location_as(&file, &path).unwrap();
    assert_eq!(crate::path_identity::normalize_path(&found), path);
    let icacls = |arguments: &[&str]| {
        let done = Command::new("icacls").arg(&f.root).args(arguments).output();
        assert!(done.unwrap().status.success());
    };
    icacls(&["/deny", "*S-1-1-0:(RD)"]);
    let answers = File::open(&path).map(|file| {
        let usual = opened_location(&file);
        (usual, opened_location_as(&file, &path))
    });
    icacls(&["/remove:d", "*S-1-1-0"]);
    let (usual, found) = answers.unwrap();
    eprintln!("network folder: usual {usual:?}, found {found:?}");
    assert_eq!(crate::path_identity::normalize_path(&found.unwrap()), path);
}

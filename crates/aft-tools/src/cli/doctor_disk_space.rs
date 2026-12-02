use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use aft_base::disk_full::{is_low_disk_space, volume_space, VolumeSpace};
use aft_base::volume::filesystem_device_id;
use serde::Serialize;

#[derive(Serialize)]
struct Disk {
    roots: Vec<PathBuf>,
    space: Option<Space>,
}

#[derive(Serialize)]
struct Space {
    free_bytes: u64,
    total_bytes: u64,
    low: bool,
}

impl From<VolumeSpace> for Space {
    fn from(space: VolumeSpace) -> Self {
        Self {
            free_bytes: space.available,
            total_bytes: space.capacity,
            low: is_low_disk_space(space),
        }
    }
}

/// Print a read-only snapshot for the roots already resolved by doctor.
pub fn run(roots: impl IntoIterator<Item = PathBuf>) -> serde_json::Result<()> {
    let disks = read_disks(
        roots,
        |root| {
            let path = existing_path(root)?;
            let device = filesystem_device_id(&path);
            Some((path, device))
        },
        volume_space,
    );
    serde_json::to_writer(io::stdout().lock(), &disks)
}

fn existing_path(root: &Path) -> Option<PathBuf> {
    // AFT creates its roots lazily. Probe where the directory would be
    // created, but do not mistake a permission error for a missing directory.
    let absolute = std::path::absolute(root).ok()?;
    for candidate in absolute.ancestors() {
        match std::fs::canonicalize(candidate) {
            Ok(path) => return Some(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

fn read_disks(
    roots: impl IntoIterator<Item = PathBuf>,
    locate: impl Fn(&Path) -> Option<(PathBuf, Option<u64>)>,
    sample: impl Fn(&Path) -> Option<VolumeSpace>,
) -> Vec<Disk> {
    let mut disks: Vec<Disk> = Vec::new();
    let mut by_device: HashMap<u64, usize> = HashMap::new();
    for root in roots {
        if let Some((path, device)) = locate(&root) {
            if let Some(device) = device {
                let index = *by_device.entry(device).or_insert(disks.len());
                if let Some(disk) = disks.get_mut(index) {
                    disk.roots.push(root);
                    if disk.space.is_none() {
                        disk.space = sample(&path).map(Space::from);
                    }
                    continue;
                }
            }
            disks.push(Disk {
                roots: vec![root],
                space: sample(&path).map(Space::from),
            });
        } else {
            disks.push(Disk {
                roots: vec![root],
                space: None,
            });
        }
    }
    disks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn doctor_disk_space_groups_device_ids_not_path_prefixes() {
        let roots = [
            "durable",
            "elsewhere/cache",
            "durable/mounted",
            "unidentified",
        ];
        let sampled = RefCell::new(Vec::new());
        let disks = read_disks(
            roots.map(PathBuf::from),
            |root| {
                let device = match root.to_str().unwrap() {
                    "durable" | "elsewhere/cache" => Some(1),
                    "durable/mounted" => Some(2),
                    _ => None,
                };
                Some((root.to_path_buf(), device))
            },
            |path| {
                sampled.borrow_mut().push(path.to_path_buf());
                Some(VolumeSpace {
                    available: 1 << 30,
                    capacity: 100 << 30,
                })
            },
        );
        assert_eq!(disks.len(), 3);
        assert_eq!(
            disks[0].roots,
            roots[..2].iter().map(PathBuf::from).collect::<Vec<_>>()
        );
        assert_eq!(disks[1].roots, [PathBuf::from(roots[2])]);
        assert_eq!(disks[2].roots, [PathBuf::from(roots[3])]);
        assert!(disks[0].space.as_ref().unwrap().low);
        assert_eq!(
            *sampled.borrow(),
            [roots[0], roots[2], roots[3]].map(PathBuf::from)
        );
    }

    #[test]
    fn doctor_disk_space_probes_missing_roots_without_creating_them() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("not-created").join("aft");
        let path = existing_path(&root).unwrap();
        assert_eq!(path, parent.path().canonicalize().unwrap());
        assert!(volume_space(&path).unwrap().capacity > 0);
        assert!(filesystem_device_id(&path).is_some());
        assert!(!root.exists());
    }
}

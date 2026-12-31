//! Measure repeated budgeted cleanings on a standalone copy of a family:
//! `cargo run --release -p aft-index --example clean_index_copy -- /path/to/copies/<family-id>`.
//! Copy the entire family directory, keeping its name, but not its enclosing
//! `data` directory. Run `store_census` on the same copy before and after.

use std::io;
use std::path::{Path, PathBuf};

use aft_base::config_resolve::{resolve_config_for_maintenance, ConfigTier};
use aft_base::storage_path::storage_dir;
use aft_index::data_layer::checkout::StorageUpkeep;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let arg = PathBuf::from(
        args.next()
            .ok_or("expected exactly one standalone family copy")?,
    );
    if args.next().is_some() {
        return Err("expected exactly one standalone family copy".into());
    }
    let copy = arg.canonicalize()?;
    refuse_live_storage(&arg, &copy)?;
    check_tree(&copy)?;
    let done = StorageUpkeep::measure_cleaning_on_copy(&copy, |line| println!("{line}"))?;
    println!("{done}");
    Ok(())
}

fn refuse_live_storage(arg: &Path, copy: &Path) -> Result<(), Box<dyn std::error::Error>> {
    // Every live family, including one on a custom cache volume, is a
    // direct child of `data`. Check both spellings in case `data` is a link.
    if [arg, copy].iter().any(|path| {
        path.parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "data")
    }) {
        return Err("refusing a family in a data directory; copy just the family folder".into());
    }
    let mut roots = vec![storage_dir(None)];
    if let Some(path) = aft_base::subc_config::cortexkit_user_config_path() {
        match std::fs::read_to_string(&path) {
            Ok(doc) => {
                let resolved = resolve_config_for_maintenance(
                    &[ConfigTier {
                        tier: "user".into(),
                        source: path.display().to_string(),
                        doc,
                    }],
                    None,
                );
                roots.push(storage_dir(resolved.config.storage_dir.as_deref()));
                roots.extend(resolved.config.cache_storage_dir());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    for root in roots {
        for path in [root.clone(), root.join("data")] {
            match path.canonicalize() {
                Ok(live) if copy.starts_with(&live) => {
                    return Err("refusing AFT's live storage".into())
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn check_tree(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            check_tree(&entry.path())?;
        } else if !kind.is_file() || linked(&entry)? {
            return Err(io::Error::other(
                "the family copy contains a link or special file",
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn linked(entry: &std::fs::DirEntry) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(entry.metadata()?.nlink() != 1)
}

#[cfg(not(unix))]
fn linked(_entry: &std::fs::DirEntry) -> io::Result<bool> {
    Ok(false)
}

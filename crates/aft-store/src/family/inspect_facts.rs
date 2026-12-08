//! Best-effort facts are not part of a publication. Losing an entry means a
//! cache miss, so readers do not need a lease and writers do not take the
//! family writer lock.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::checkout::CheckoutState;
use crate::ids::{CheckoutId, ContentKey, Digest128};

use super::{Family, Layout, record};

const ROOT: &str = "inspect-facts";
static NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct InspectFacts(PathBuf);

impl Family {
    /// There is a sibling publication to try, not necessarily one that the
    /// builder will find close enough to seed this checkout.
    pub fn has_sibling_publication(&self, checkout: CheckoutId) -> bool {
        self.newest_manifest().is_ok_and(|(manifest, _)| {
            manifest.checkout(checkout).is_none() && !manifest.checkouts().is_empty()
        })
    }

    pub fn inspect_facts(&self) -> InspectFacts {
        InspectFacts(self.dir().join(ROOT))
    }
}

impl InspectFacts {
    pub fn exists(&self) -> bool {
        self.0.is_dir()
    }

    fn path(&self, content: ContentKey, variant: Digest128) -> PathBuf {
        let content = content.to_string();
        self.0
            .join(&content[..2])
            .join(format!("{content}-{variant}"))
    }

    /// A missing, unreadable or damaged record is a miss. The checksum also
    /// binds the bytes to the key, in case a file was copied to the wrong name.
    pub fn get(&self, content: ContentKey, variant: Digest128) -> Option<Vec<u8>> {
        let mut bytes = fs::read(self.path(content, variant)).ok()?;
        let end = bytes.len().checked_sub(Digest128::LEN)?;
        if bytes[end..] != *checksum(content, variant, &bytes[..end]).as_bytes() {
            return None;
        }
        bytes.truncate(end);
        Some(bytes)
    }

    /// Publish only complete records. If reclamation wins a race, the next
    /// reader scans again; no checkout snapshot depends on these files.
    pub fn put(&self, content: ContentKey, variant: Digest128, bytes: &[u8]) -> io::Result<()> {
        let path = self.path(content, variant);
        let parent = path.parent().expect("fact path has a bucket");
        fs::create_dir_all(parent)?;
        let (temp, mut file) = loop {
            let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
            let temp = parent.join(format!(".{}-{nonce}.tmp", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(file) => break (temp, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let written = file
            .write_all(bytes)
            .and_then(|()| file.write_all(checksum(content, variant, bytes).as_bytes()));
        drop(file);
        let result = written.and_then(|()| fs::rename(&temp, &path));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

fn checksum(content: ContentKey, variant: Digest128, bytes: &[u8]) -> Digest128 {
    let mut hash = blake3::Hasher::new_derive_key("aft inspect fact record v1");
    hash.update(content.digest().as_bytes());
    hash.update(variant.as_bytes());
    hash.update(bytes);
    Digest128::from_hash(&hash.finalize())
}

/// Keep content from all states protected by the same horizon as segments.
/// Failure to read any of them leaves the optional cache alone.
pub(super) fn reclaim(family: &Family, layout: &Layout, states: &BTreeSet<(CheckoutId, u64)>) {
    let root = family.dir().join(ROOT);
    let Ok(buckets) = fs::read_dir(root) else {
        return;
    };
    let mut live = HashSet::new();
    for (checkout, generation) in states {
        let path = layout.state(*checkout, *generation);
        let Ok(state) = record::read(&path, record::Kind::State, family.id, *generation)
            .and_then(|payload| CheckoutState::decode(&payload))
        else {
            return;
        };
        live.extend(
            state
                .paths()
                .iter()
                .filter(|path| path.kind.has_content())
                .map(|path| path.content.to_string()),
        );
    }
    for bucket in buckets.flatten() {
        let Ok(entries) = fs::read_dir(bucket.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some((content, _)) = name.to_str().and_then(|name| name.split_once('-')) {
                if content.len() == 2 * Digest128::LEN && !live.contains(content) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkout::{PathKind, PathRecord};
    use crate::family::Publication;
    use crate::ids::FamilyId;

    #[test]
    fn reclaim_removes_only_abandoned_inspect_fact_temps() {
        #[cfg(unix)]
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "true"])
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        assert!(child.wait().unwrap().success());

        let temp = tempfile::tempdir().unwrap();
        let family =
            Family::open(temp.path(), FamilyId::from_digest(Digest128::of(b"family"))).unwrap();
        let bucket = family.inspect_facts().0.join("ab");
        fs::create_dir_all(&bucket).unwrap();
        let abandoned = bucket.join(format!(".{dead_pid}-0.tmp"));
        let active = bucket.join(format!(".{}-0.tmp", std::process::id()));
        fs::write(&abandoned, b"partial record").unwrap();
        fs::write(&active, b"partial record").unwrap();

        let mut writer = family.try_write().unwrap().unwrap();
        writer.reclaim().unwrap();
        assert!(!abandoned.exists(), "dead writer's temporary file survived");
        assert_eq!(fs::read(active).unwrap(), b"partial record");
    }

    #[test]
    fn inspect_facts_follow_the_checkout_reclamation_horizon_and_tolerate_damage() {
        let temp = tempfile::tempdir().unwrap();
        let family =
            Family::open(temp.path(), FamilyId::from_digest(Digest128::of(b"family"))).unwrap();
        let checkout = CheckoutId::from_digest(Digest128::of(b"a"));
        let content = ContentKey::of(b"source bytes");
        let variant = Digest128::of(b"facts version and parser mode");
        let facts = family.inspect_facts();
        let payload = b"source facts";
        facts.put(content, variant, payload).unwrap();
        assert_eq!(
            facts.get(content, variant).as_deref(),
            Some(payload.as_slice())
        );
        fs::write(facts.path(content, variant), b"corrupt inspect fact").unwrap();
        assert_eq!(facts.get(content, variant), None);
        facts.put(content, variant, payload).unwrap();

        let state = CheckoutState::new(
            Vec::new(),
            Digest128::of(b""),
            vec![PathRecord {
                path: b"src/file.ts".to_vec(),
                content,
                kind: PathKind::Text,
                mode: 0,
                link: Vec::new(),
                stat: Default::default(),
                language: "typescript".into(),
            }],
        )
        .unwrap();
        let mut writer = family.try_write().unwrap().unwrap();
        let state_ref = writer.write_checkout_state(checkout, &state).unwrap();
        let _ = writer
            .publish(&Publication {
                states: vec![state_ref],
                ..Default::default()
            })
            .unwrap();
        let reader = family.snapshot().unwrap();
        let _ = writer
            .publish(&Publication {
                retire_checkouts: vec![checkout],
                ..Default::default()
            })
            .unwrap();
        writer.reclaim().unwrap();
        assert_eq!(
            facts.get(content, variant).as_deref(),
            Some(payload.as_slice())
        );
        drop(reader);
        writer.reclaim().unwrap();
        assert_eq!(facts.get(content, variant), None);
    }
}

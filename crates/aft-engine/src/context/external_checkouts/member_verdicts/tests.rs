//! The packed verdicts against the form they replaced: one map from every
//! path to its record's fingerprint and one from every settled path to its
//! verdict, kept for each policy.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use aft_base::config::{Config, OutsideProject};
use aft_store::checkout::{CheckoutState, StatEvidence};
use aft_store::heap::heap_bytes_of;
use aft_store::ids::{ContentKey, Digest128};

use super::super::{ReadCountCache, ViewAdmission};
use super::*;
use crate::context::AppContext;

/// The previous form's state for one policy, updated in place by each view.
#[derive(Default)]
struct PathMaps {
    /// Per member path: a fingerprint of its record, and whether it was a
    /// regular file with one name when that record was seen.
    identities: HashMap<Vec<u8>, (u64, bool)>,
    /// Static members' verdicts by path.
    statics: HashMap<Vec<u8>, bool>,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct Answer {
    /// The verdict of every member that its path settles.
    statics: BTreeMap<Vec<u8>, bool>,
    dynamic: Vec<Vec<u8>>,
    denied: usize,
    uncheckable: usize,
}

fn path_free_fingerprint(record: &PathRecord) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(&record.kind).hash(&mut hasher);
    record.link.hash(&mut hasher);
    record.content.hash(&mut hasher);
    record.stat.file_id.hash(&mut hasher);
    record.stat.device.hash(&mut hasher);
    record.stat.ctime_ns.hash(&mut hasher);
    hasher.finish()
}

impl PathMaps {
    /// The replaced algorithm, statement for statement.
    fn examine(
        &mut self,
        state: &CheckoutState,
        regular_with_one_name: impl Fn(&[&PathRecord]) -> HashSet<Vec<u8>>,
        decide: impl Fn(&str) -> Option<bool>,
    ) -> Answer {
        let Self {
            identities,
            statics,
        } = self;
        let records = state.paths();
        let links = records
            .iter()
            .filter(|record| record.kind == PathKind::Symlink)
            .map(|record| record.path.as_slice())
            .collect::<HashSet<_>>();
        let prints = records
            .iter()
            .map(path_free_fingerprint)
            .collect::<Vec<_>>();
        let unclassified = records
            .iter()
            .zip(&prints)
            .filter(|(record, print)| {
                identities
                    .get(record.path.as_slice())
                    .is_none_or(|(earlier, _)| earlier != *print)
            })
            .map(|(record, _)| record)
            .collect::<Vec<_>>();
        let classified = regular_with_one_name(&unclassified);
        for record in &unclassified {
            statics.remove(record.path.as_slice());
        }
        let mut dynamic = Vec::new();
        let mut denied = 0;
        let mut uncheckable = 0;
        let mut members = 0;
        for (record, &print) in records.iter().zip(&prints) {
            let Ok(path) = std::str::from_utf8(&record.path) else {
                uncheckable += 1;
                continue;
            };
            members += 1;
            let single = match identities.get(record.path.as_slice()) {
                Some(&(earlier, single)) if earlier == print => single,
                _ => {
                    let single = classified.contains(record.path.as_slice());
                    identities.insert(record.path.to_vec(), (print, single));
                    single
                }
            };
            let known = statics.get(record.path.as_slice()).copied();
            let verdict = (single && !under_link(&record.path, &links))
                .then(|| known.or_else(|| decide(path)))
                .flatten();
            match verdict {
                Some(admitted) => {
                    if known.is_none() {
                        statics.insert(record.path.to_vec(), admitted);
                    }
                    denied += usize::from(!admitted);
                }
                None => {
                    if known.is_some() {
                        statics.remove(record.path.as_slice());
                    }
                    dynamic.push(record.path.to_vec());
                }
            }
        }
        if identities.len() > members || statics.len() + dynamic.len() > members {
            identities.retain(|path, _| state.get(path).is_some());
            statics.retain(|path, _| state.get(path).is_some());
        }
        Answer {
            statics: statics.clone().into_iter().collect(),
            dynamic,
            denied,
            uncheckable,
        }
    }
}

/// The deny rules, the setting for paths outside the project, and the session.
type Policy = (BTreeSet<PathBuf>, bool, usize);

/// The previous cache: four policies, least recent first, each with the view
/// it last examined.
#[derive(Default)]
struct PathMapCache(VecDeque<(Policy, PathMaps, Option<(String, Answer)>)>);

impl PathMapCache {
    fn answer(
        &mut self,
        policy: &Policy,
        view: &str,
        compute: impl FnOnce(&mut PathMaps) -> Answer,
    ) -> Answer {
        let mut slot = match self.0.iter().position(|(known, ..)| known == policy) {
            Some(index) => self.0.remove(index).unwrap(),
            None => {
                if self.0.len() == 4 {
                    self.0.pop_front();
                }
                (policy.clone(), PathMaps::default(), None)
            }
        };
        let answer = match slot.2.take() {
            Some((cached, answer)) if cached == view => answer,
            _ => compute(&mut slot.1),
        };
        slot.2 = Some((view.to_owned(), answer.clone()));
        self.0.push_back(slot);
        answer
    }
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % bound as u64).unwrap()
    }

    fn one_in(&mut self, chances: usize) -> bool {
        self.below(chances) == 0
    }
}

fn record(path: &[u8], kind: PathKind, content: u64, ctime_ns: i64) -> PathRecord {
    PathRecord {
        path: path.into(),
        mode: 0,
        kind,
        content: ContentKey::of(&content.to_le_bytes()),
        link: if kind == PathKind::Symlink {
            content.to_le_bytes().to_vec()
        } else {
            Vec::new()
        }
        .into(),
        stat: StatEvidence {
            ctime_ns,
            file_id: content % 7,
            device: 1,
            ..StatEvidence::default()
        }
        .into(),
        language: "".into(),
    }
}

/// Paths two and three folders deep, folders that can turn into links, and
/// names that are not UTF-8.
fn universe() -> Vec<Vec<u8>> {
    let mut paths = Vec::new();
    for folder in ["", "src/", "src/deep/", "docs/", "linked/", "src/linked/"] {
        for file in 0..8 {
            paths.push(format!("{folder}file_{file}.rs").into_bytes());
        }
    }
    for folder in ["src/deep", "linked", "src/linked"] {
        paths.push(folder.into());
    }
    paths.push(b"src/bad_\xff.rs".to_vec());
    paths.push(b"docs/bad_\xfe.md".to_vec());
    paths
}

fn random_record(random: &mut Random, path: &[u8]) -> PathRecord {
    const KINDS: [PathKind; 8] = [
        PathKind::Text,
        PathKind::Text,
        PathKind::Text,
        PathKind::Binary,
        PathKind::Large,
        PathKind::Oversize,
        PathKind::Unreadable,
        PathKind::Symlink,
    ];
    let kind = KINDS[random.below(KINDS.len())];
    record(
        path,
        kind,
        random.below(5) as u64,
        random.below(3).try_into().unwrap(),
    )
}

fn state_of(records: &BTreeMap<Vec<u8>, PathRecord>) -> CheckoutState {
    CheckoutState::new(
        Vec::new(),
        Digest128::of(b"conversion"),
        records.values().cloned().collect(),
    )
    .unwrap()
}

fn context(root: &Path) -> AppContext {
    let ctx = AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(root.to_path_buf()),
            storage_dir: Some(root.join("storage")),
            ..Config::default()
        },
    );
    ctx.set_canonical_cache_root(root.to_path_buf());
    ctx
}

/// What one lookup asked of the disk and of the policy.
type Asked = (BTreeSet<Vec<u8>>, BTreeSet<String>);

/// Random files, rules and sessions, with the real policy's verdicts. After
/// every request both forms must give every path the same verdict, name the
/// same members for a live check, count the same denials, and have looked at
/// the same members to get there.
#[test]
fn packed_verdicts_answer_like_the_path_maps_they_replaced() {
    // The policy protects folders below the home folder, which other tests
    // replace for a while. Both forms start over under a changed policy, but
    // the model knows only the rules this test changes.
    let _env = crate::test_env::process_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let ctx = context(&root);
    let policy_root = aft_base::policy_path::policy_path(&root);
    let universe = universe();
    let rules = [
        "src",
        "src/deep",
        "src/file_1.rs",
        "src/deep/file_2.rs",
        "docs",
        "docs/file_3.rs",
        "linked/file_4.rs",
        "file_5.rs",
        "no-such-file",
    ]
    .map(|rule| root.join(rule));
    let mut compared = 0;
    let mut reused = 0;
    let mut refused = 0;
    let mut after_changes = 0;

    for seed in 0..24 {
        let mut random = Random(seed);
        let packed = ReadCountCache::default();
        let mut maps = PathMapCache::default();
        let mut records = BTreeMap::new();
        for path in &universe {
            if !random.one_in(4) {
                records.insert(path.clone(), random_record(&mut random, path));
            }
        }
        // Whether a path names a regular file with one name right now. It
        // changes without the record changing, as between a change on disk
        // and the watcher's report of it.
        let mut single = universe
            .iter()
            .map(|path| (path.clone(), !random.one_in(6)))
            .collect::<BTreeMap<_, _>>();
        let mut version = 0;
        let mut history = vec![records.clone()];
        let mut policies: Vec<Policy> = Vec::new();

        for step in 0..150 {
            match random.below(6) {
                // Edits, creations and removals.
                0 | 1 => {
                    for _ in 0..=random.below(4) {
                        let path = &universe[random.below(universe.len())];
                        if random.one_in(3) {
                            records.remove(path);
                        } else {
                            records.insert(path.clone(), random_record(&mut random, path));
                        }
                    }
                    version += 1;
                    history.push(records.clone());
                    after_changes += 1;
                }
                // The files of an earlier view come back.
                2 if random.one_in(2) => {
                    records = history[random.below(history.len())].clone();
                    version += 1;
                    after_changes += 1;
                }
                3 => {
                    let path = &universe[random.below(universe.len())];
                    let now = single.get_mut(path).unwrap();
                    *now = !*now;
                }
                _ => {}
            }
            // Mostly a recent policy, so that slots are reused and evicted.
            let policy = if policies.is_empty() || random.one_in(5) {
                let deny = rules
                    .iter()
                    .filter(|_| random.one_in(4))
                    .cloned()
                    .collect::<BTreeSet<_>>();
                let policy = (deny, random.one_in(2), random.below(3));
                policies.push(policy.clone());
                policy
            } else {
                let recent = policies.len().min(6);
                policies[policies.len() - 1 - random.below(recent)].clone()
            };
            let (deny, refuse_outside, session) = &policy;
            ctx.update_config(|config| {
                config.sandbox.read_deny = deny.iter().cloned().collect();
                config.file_access.outside_project = if *refuse_outside {
                    OutsideProject::Refuse
                } else {
                    OutsideProject::Ask
                };
            });
            let state = state_of(&records);
            let view = format!("view {version}");
            let access = ctx.access_policy("request").unwrap();

            let asked = || RefCell::new(Asked::default());
            let classify = |asked: &RefCell<Asked>, members: &[&PathRecord]| {
                let mut asked = asked.borrow_mut();
                members
                    .iter()
                    .filter(|record| std::str::from_utf8(&record.path).is_ok())
                    .filter(|record| {
                        asked.0.insert(record.path.to_vec());
                        !matches!(record.kind, PathKind::Symlink | PathKind::Unreadable)
                            && single[record.path.as_slice()]
                    })
                    .map(|record| record.path.to_vec())
                    .collect::<HashSet<_>>()
            };
            let decide = |asked: &RefCell<Asked>, path: &str| {
                asked.borrow_mut().1.insert(path.to_owned());
                ctx.static_read_decision("request", &access, &policy_root.join(path))
            };

            let asked_by_maps = asked();
            let expected = maps.answer(&policy, &view, |maps| {
                maps.examine(
                    &state,
                    |members| classify(&asked_by_maps, members),
                    |path| decide(&asked_by_maps, path),
                )
            });
            let asked_by_packed = asked();
            let session = format!("session {session}");
            let admission = packed.view_admission(&ctx, "request", &session, view, |earlier| {
                let settled = earlier.settle(
                    state.paths(),
                    |members| {
                        let regular = classify(&asked_by_packed, members);
                        members
                            .iter()
                            .map(|record| record.path.as_slice())
                            .filter(|path| regular.contains(*path))
                            .collect()
                    },
                    Some(|path: &str| decide(&asked_by_packed, path)),
                );
                ViewAdmission {
                    verdicts: Arc::new(settled.verdicts),
                    dynamic: settled.dynamic,
                    static_denied: settled.denied,
                    static_denied_graph: 0,
                    uncheckable: settled.uncheckable,
                }
            });
            let statics = universe
                .iter()
                .filter_map(|path| {
                    let verdict = admission.verdicts.get(state.get(path)?)?;
                    Some((path.clone(), verdict))
                })
                .collect();
            let actual = Answer {
                statics,
                dynamic: admission.dynamic.iter().map(|path| path.to_vec()).collect(),
                denied: admission.static_denied,
                uncheckable: admission.uncheckable,
            };
            assert_eq!(actual, expected, "seed {seed}, step {step}, {policy:?}");
            assert_eq!(
                asked_by_packed, asked_by_maps,
                "seed {seed}, step {step}: other members were examined"
            );
            compared += universe.len();
            refused += expected.denied;
            reused += usize::from(asked_by_maps.borrow().0.len() < records.len());
        }
    }
    eprintln!(
        "{compared} verdicts compared, {refused} refused, {after_changes} file list changes, \
         {reused} requests reused verdicts"
    );
    assert!(refused > 1_000 && after_changes > 500 && reused > 1_000);
}

/// A file that takes a member's place under its path is not judged by the
/// verdict settled for the member.
#[test]
fn a_verdict_is_found_only_for_the_record_it_was_settled_for() {
    let settle = |earlier: &MemberVerdicts, records: &[PathRecord], admit: bool| {
        earlier.settle(
            records,
            |members| {
                members
                    .iter()
                    .map(|record| record.path.as_slice())
                    .collect()
            },
            Some(|_: &str| Some(admit)),
        )
    };
    let member = record(b"src/a.rs", PathKind::Text, 1, 1);
    let first = settle(&MemberVerdicts::default(), &[member.clone()], true).verdicts;
    assert_eq!(first.get(&member), Some(true));
    let moved = record(b"src/b.rs", PathKind::Text, 1, 1);
    let edited = record(b"src/a.rs", PathKind::Text, 2, 1);
    let relinked = record(b"src/a.rs", PathKind::Text, 1, 2);
    for other in [&moved, &edited, &relinked] {
        assert_eq!(first.get(other), None, "{other:?}");
    }
    // The next view settles them again, under the rules as they are now.
    let second = settle(&first, &[member.clone(), moved.clone()], false);
    assert_eq!(second.verdicts.get(&member), Some(true));
    assert_eq!(second.verdicts.get(&moved), Some(false));
    assert_eq!(second.denied, 1);
}

/// A session whose policy settles no path by name has every member checked
/// live. The list of them holds the checkout's own path names.
#[test]
fn members_checked_live_share_the_checkouts_names() {
    const FILES: usize = 1_000;
    let records = (0..FILES)
        .map(|file| {
            let path = format!("crates/some-crate/src/file_{file:04}.rs");
            record(path.as_bytes(), PathKind::Text, file as u64, 1)
        })
        .collect::<Vec<_>>();
    let settled = MemberVerdicts::default().settle(
        &records,
        |members| {
            members
                .iter()
                .map(|record| record.path.as_slice())
                .collect()
        },
        Some(|_: &str| None),
    );
    assert_eq!(settled.dynamic.len(), FILES);
    for (path, record) in settled.dynamic.iter().zip(&records) {
        assert!(std::ptr::eq(path.as_slice(), record.path.as_slice()));
    }
    let bytes = heap_bytes_of(&settled.dynamic) + heap_bytes_of(&settled.verdicts);
    assert!(bytes <= 25 * FILES, "{} bytes a file", bytes / FILES);
}

/// Four sessions on a large checkout: the packed form holds about eight bytes
/// per file for the view and a quarter of a byte per file for each session.
#[test]
fn packed_verdicts_cost_a_few_bytes_per_file() {
    const FILES: usize = 11_200;
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(&crate::path_identity::canonicalize_normalized(temp.path()));
    let records = (0..FILES)
        .map(|file| {
            let path = format!("crates/some-crate/src/module_{}/file_{file}.rs", file % 90);
            record(path.as_bytes(), PathKind::Text, file as u64, 1)
        })
        .collect::<Vec<_>>();
    let state = CheckoutState::new(Vec::new(), Digest128::of(b"conversion"), records).unwrap();
    let packed = ReadCountCache::default();
    let mut maps = 0;
    for session in 0..4 {
        packed.view_admission(
            &ctx,
            "request",
            &format!("session {session}"),
            "view".into(),
            |earlier| {
                let settled = earlier.settle(
                    state.paths(),
                    |members| {
                        members
                            .iter()
                            .map(|record| record.path.as_slice())
                            .collect()
                    },
                    Some(|_: &str| Some(true)),
                );
                ViewAdmission {
                    verdicts: Arc::new(settled.verdicts),
                    dynamic: settled.dynamic,
                    static_denied: 0,
                    static_denied_graph: 0,
                    uncheckable: 0,
                }
            },
        );
        let mut slot = PathMaps::default();
        slot.examine(
            &state,
            |members| members.iter().map(|record| record.path.to_vec()).collect(),
            |_| Some(true),
        );
        maps += heap_bytes_of(&slot.identities) + heap_bytes_of(&slot.statics);
    }
    let held = packed.estimated_memory();
    assert_eq!(held.counts["policies"], 4);
    let bytes = usize::try_from(held.estimated_bytes.unwrap()).unwrap();
    eprintln!("{FILES} files, 4 sessions: {bytes} bytes packed, {maps} bytes in path maps");
    assert!(bytes < 10 * FILES, "{bytes} bytes");
    assert!(maps > 50 * bytes, "{maps} against {bytes} bytes");
}

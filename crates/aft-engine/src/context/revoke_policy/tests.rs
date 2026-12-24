use super::*;
use crate::access_policy::AccessDecision;
use crate::db::access_grant_rows::GrantSource;
use std::time::{Duration, Instant};

struct Fixture {
    _temp: tempfile::TempDir,
    ctx: AppContext,
    scope: store::ScopeKey,
    base: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::policy_path::policy_path(tmp.path());
        let root = base.join("project");
        let storage = base.join("data");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&storage).unwrap();
        let ctx = AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                storage_dir: Some(storage.clone()),
                ..Default::default()
            },
        );
        let key = |name: &str| store::ScopeKey {
            owner: "reserved:prefrontal".into(),
            scope_ref: name.into(),
            epoch: 1,
        };
        let scope = key("worker");
        let conn = crate::db::open(&storage.join("aft.db")).unwrap();
        // Everything below `base` is in the head's project, so its policy
        // still opens what it handed over.
        let config = crate::config::Config {
            project_root: Some(base.clone()),
            ..Default::default()
        };
        store::register_scope(&conn, &key("head"), None, &config).unwrap();
        store::register_scope(&conn, &scope, Some(&key("head")), &ctx.config()).unwrap();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(conn)));
        Self {
            _temp: tmp,
            ctx,
            scope,
            base,
        }
    }

    fn insert(&self, name: &str, kind: GrantKind, source: GrantSource) -> std::path::PathBuf {
        let path = self.base.join(name);
        store::insert_with_source(
            &self.ctx.db().unwrap().lock().unwrap(),
            &self.scope,
            &AccessGrant {
                path: path.clone(),
                kind,
                operation: AccessOperation::Read,
            },
            Some("el_path"),
            Some(source),
        )
        .unwrap();
        path
    }

    fn decide(&self, path: &Path, ask_seen: impl FnOnce()) -> AccessDecision {
        access_policy::with_scope(Some(self.scope.clone()), || {
            let decision =
                |policy: &AccessPolicy| policy.decide(AccessOperation::Read, path, false);
            let policy = self
                .ctx
                .policy_for_saved_path("request", AccessOperation::Read, path, false, |policy| {
                    ask_seen();
                    decision(policy) == AccessDecision::Ask
                })
                .unwrap();
            decision(&policy)
        })
    }
}

#[test]
fn grant_revoke_gate_never_waits_for_unrelated_or_ungated_authority() {
    let f = Fixture::new();
    let _running = f.ctx.app.grant_revoke_gate().start_for_test();
    let folder = f.insert("person-folder", GrantKind::Subtree, GrantSource::Person);
    let file = f.insert("person-file", GrantKind::File, GrantSource::Person);
    for (name, source) in [
        ("head-policy", GrantSource::HeadPolicy),
        ("head-grant", GrantSource::HeadGrant),
        ("unknown", GrantSource::Unknown),
    ] {
        let path = f.insert(&format!("person-folder/{name}"), GrantKind::File, source);
        assert_eq!(f.decide(&path, || {}), AccessDecision::Allow);
    }
    assert_eq!(
        f.decide(&f.base.join("uncovered"), || panic!(
            "nothing could cover this path"
        )),
        AccessDecision::Ask
    );
    access_policy::with_scope(Some(f.scope.clone()), || {
        // This is the snapshot consumed by sandbox assembly, not a
        // synthetic policy made from the fixture's paths.
        let policy = f.ctx.access_policy("launch").unwrap();
        assert!(!policy
            .grants
            .iter()
            .any(|grant| grant.path == folder || grant.path == file));
    });
}

#[test]
fn grant_revoke_gate_waits_then_uses_fresh_rows_or_asks() {
    for (kind, revoke) in [(GrantKind::File, false), (GrantKind::Subtree, true)] {
        let f = Fixture::new();
        let _running = f.ctx.app.grant_revoke_gate().start_for_test();
        let path = f.insert("person", kind, GrantSource::Person);
        let target = if kind == GrantKind::Subtree {
            path.join("child")
        } else {
            path.clone()
        };
        let gate = f.ctx.grant_revoke_gate();
        let (start, go) = std::sync::mpsc::channel();
        std::thread::scope(|thread| {
            let scope = &f.scope;
            let db = f.ctx.db().unwrap();
            thread.spawn(move || {
                if go.recv_timeout(Duration::from_secs(3)).is_ok() {
                    if revoke {
                        store::revoke(&db.lock().unwrap(), scope, &path).unwrap();
                    }
                    gate.drain_for_test();
                }
            });
            assert_eq!(
                f.decide(&target, || start.send(()).unwrap()),
                if revoke {
                    AccessDecision::Ask
                } else {
                    AccessDecision::Allow
                }
            );
        });
    }
}

#[test]
fn grant_revoke_gate_times_out_with_the_ordinary_ask() {
    let f = Fixture::new();
    let _running = f.ctx.app.grant_revoke_gate().start_for_test();
    let file = f.insert("person", GrantKind::File, GrantSource::Person);
    let start = Instant::now();
    assert_eq!(f.decide(&file, || {}), AccessDecision::Ask);
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert!(!f.ctx.grant_revoke_gate().programs_ready());
}

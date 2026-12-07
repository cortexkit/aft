use super::*;
use crate::callgraph_store::join::CallgraphBlob;

#[test]
fn evicted_dispatch_answer_is_resolved_again_with_the_same_dependencies() {
    let CallgraphBlob::Parse(parse) = CallgraphBlob::extract(
        "export class Widget { readByte() {} sendByte() {} }",
        "typescript",
        "memo-eviction",
    )
    .unwrap() else {
        panic!("expected a parsed file");
    };
    let resolver = Resolver::new(BTreeMap::from([("widget.ts".into(), &parse)]));
    let get = SiteHint {
        ordinal: 0,
        caller: None,
        line: 1,
        member: Some("readByte".into()),
        receiver: Some("Widget".into()),
        dynamic: false,
    };
    let set = SiteHint {
        member: Some("sendByte".into()),
        ..get.clone()
    };
    let probe = MemoizedResolver::bounded(&resolver, usize::MAX);
    probe.resolve("widget.ts", &get);
    let first_bytes = probe.resolved.borrow().stats().0;
    probe.resolve("widget.ts", &set);
    let both_bytes = probe.resolved.borrow().stats().0;
    let memo = MemoizedResolver::bounded(&resolver, first_bytes.max(both_bytes - first_bytes));
    resolver.take_dependencies();

    let original = memo.resolve("widget.ts", &get);
    assert!(!original.targets.is_empty());
    let keys = resolver.take_dependencies();
    assert!(!keys.is_empty());
    let cached = memo.resolve("widget.ts", &get);
    assert!(std::sync::Arc::ptr_eq(&original, &cached));
    assert_eq!(keys, resolver.take_dependencies());

    memo.resolve("widget.ts", &set);
    assert_eq!(memo.resolved.borrow().stats().2, 1);
    resolver.take_dependencies();
    let recomputed = memo.resolve("widget.ts", &get);
    assert!(!std::sync::Arc::ptr_eq(&original, &recomputed));
    assert_eq!(original, recomputed);
    assert_eq!(keys, resolver.take_dependencies());
}

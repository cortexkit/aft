//! Record producers for the read-side tools (read, grep, search, glob,
//! outline, zoom and the bash task tools). A call gets one when `tool.views`
//! serves a view for its pin, or, in tests, when it uses the fixed test pin
//! while the test resolver is on.
#[cfg(any(test, all(unix, feature = "test-hooks")))]
use std::thread::LocalKey;
use std::{cell::Cell, path::Path};

use super::records::registry::{self, Build, Entry};
use cortexkit_role_tool_display::RecordSchema;
use serde_json::Value;

thread_local! {
    static TEST_RESOLVER: Cell<bool> = const { Cell::new(false) };
    #[cfg(test)]
    static DETAIL_BYTE_LIMIT: Cell<Option<u64>> = const { Cell::new(None) };
}

#[cfg(any(test, all(unix, feature = "test-hooks")))]
pub use registry::pin as test_record_pin;

#[cfg(any(test, all(unix, feature = "test-hooks")))]
pub fn with_test_resolver<T>(f: impl FnOnce() -> T) -> T {
    scope(&TEST_RESOLVER, true, f)
}

#[cfg(test)]
pub(in crate::subc) fn with_detail_byte_limit_for_test<T>(limit: u64, f: impl FnOnce() -> T) -> T {
    scope(&DETAIL_BYTE_LIMIT, Some(limit), f)
}

#[cfg(any(test, all(unix, feature = "test-hooks")))]
fn scope<V: Copy + 'static, T>(
    key: &'static LocalKey<Cell<V>>,
    value: V,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset<V: Copy + 'static>(&'static LocalKey<Cell<V>>, V);
    impl<V: Copy> Drop for Reset<V> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    let _reset = Reset(key, key.replace(value));
    f()
}

#[cfg(test)]
pub(super) fn detail_byte_limit_override() -> Option<u64> {
    DETAIL_BYTE_LIMIT.get()
}

#[cfg(test)]
pub(in crate::subc) struct ObservedPublication {
    pub kind: super::DisplayKind,
    pub call_key: String,
    pub schema_pin: String,
    pub body: Value,
}

#[cfg(test)]
impl super::ActiveCall {
    /// Observe synchronous publications for a call without configuring a writer.
    pub(in crate::subc) fn observe_publications<T>(
        call_key: &str,
        run: impl FnOnce() -> T,
    ) -> (T, Vec<ObservedPublication>) {
        struct Reset(Option<Vec<super::Publication>>);
        impl Drop for Reset {
            fn drop(&mut self) {
                super::TEST_SINK.replace(self.0.take());
            }
        }
        let _reset = Reset(super::TEST_SINK.replace(Some(Vec::new())));
        let result = run();
        let publications = super::TEST_SINK.take().unwrap();
        let publications = publications
            .into_iter()
            .filter(|item| item.identity.call_key == call_key)
            .map(|item| ObservedPublication {
                kind: item.kind,
                call_key: item.identity.call_key,
                schema_pin: item.identity.schema_pin,
                body: item.body,
            })
            .collect();
        (result, publications)
    }
}

/// The record producer for a call, or `None` when the call's pin has no
/// read-side view. The served view must name the called tool, so a pin can't
/// attach one tool's producer to another tool's call.
pub(super) fn resolve_on_registration(tool: &str, pin: Option<&str>) -> Option<Entry> {
    let entry = registry::lookup(tool)?;
    let pin = pin?;
    let admitted = if is_test_pin(tool, pin) {
        TEST_RESOLVER.get()
    } else {
        crate::subc::tool_views::view(pin)
            .is_some_and(|view| view.tool.as_ref().is_some_and(|served| served.name == tool))
    };
    admitted.then_some(entry)
}

/// Test pins never reach the real display writer, even when one is running.
pub(super) fn is_test_pin(tool: &str, pin: &str) -> bool {
    pin == registry::pin(tool)
}

pub(super) fn page_detail_limit(tool: &str, pin: Option<&str>) -> usize {
    let limit = super::detail_byte_limit() as usize;
    if pin.is_some_and(|pin| is_test_pin(tool, pin)) {
        limit
    } else if matches!(tool, "grep" | "glob" | "search" | "outline" | "zoom") {
        limit.min(32 * 1024)
    } else {
        0
    }
}

pub(super) struct ReadSideRecord {
    entry: Entry,
    arguments: Value,
    pub(super) facts: aft_tools::capture::Slot,
}

impl ReadSideRecord {
    /// Only list pages need production detail: their file links come from
    /// renderer facts, while the tool's full reply remains available as text.
    pub(super) fn new(entry: Entry, arguments: &Value, detail_limit: usize) -> Self {
        Self {
            entry,
            arguments: arguments.clone(),
            facts: aft_tools::capture::Slot::new(detail_limit),
        }
    }

    pub(super) fn schema(&self) -> RecordSchema {
        (self.entry.schema)()
    }

    pub(super) fn is_revision(&self) -> bool {
        self.arguments["ref"]
            .as_str()
            .is_some_and(|reference| !reference.trim().is_empty())
    }

    /// Builds the record into `body` and returns the detail. A producer that
    /// panics returns `Err`: the caller drops the record and the tool reply is
    /// unaffected.
    pub(super) fn build(
        &self,
        body: &mut Value,
        root: &Path,
        error: bool,
        consent_denied: bool,
    ) -> Result<Option<Value>, ()> {
        let facts = self.facts.take();
        let detail_limit = self.facts.detail_limit();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.entry.build)(Build {
                body,
                arguments: &self.arguments,
                root,
                facts,
                detail_limit,
                error,
                consent_denied,
            })
        }))
        .map(|detail| detail.filter(|_| detail_limit != 0))
        .map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::{db::call_ledger::Key, protocol::RawRequest, subc::RouteIdentity};
    use aft_tools::capture::current;
    use subc_protocol::tool_call::ToolCallRequest;

    fn setup(test: &str) -> (tempfile::TempDir, RouteIdentity) {
        let (dir, root) = crate::subc::test_support::test_root(test);
        let mut route = crate::subc::test_support::route_identity(&root, test);
        let data = Arc::get_mut(&mut route.0).unwrap();
        data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
        let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut data.spawn_principal
        else {
            panic!("expected a bound route")
        };
        *principal_id = Some("reserved:broca".into());
        (dir, route)
    }

    fn call(route: &RouteIdentity, tool: &str, name: &str, pin: String) -> (Key, ToolCallRequest) {
        let mut call = ToolCallRequest::new(tool, json!({"path":"input.txt"}));
        call.call_key = Some(name.into());
        call.schema_pin = Some(pin);
        (
            crate::subc::tool_provider::LedgerEdge::key(route, name),
            call,
        )
    }

    fn sink() {
        TEST_SINK.with(|sink| sink.replace(Some(Vec::new())));
    }

    fn writes() -> Vec<Publication> {
        TEST_SINK.with(|sink| std::mem::take(sink.borrow_mut().as_mut().unwrap()))
    }

    fn shipped_bash(route: &RouteIdentity, name: &str) {
        let pin = crate::subc::tool_views::legacy_pins()
            .find(|pin| crate::subc::tool_views::has_bash_tail(pin))
            .unwrap()
            .clone();
        let (key, call) = call(route, "bash", name, pin);
        let before = counters::value_for_test(Registered);
        register(&key, route, &call);
        assert!(counters::value_for_test(Registered) > before);
        reply(&key, false, true, Some("failed"));
        let observed = writes();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].kind, DisplayKind::Record);
        assert_eq!(observed[0].identity.call_key, name);
        assert_eq!(observed[0].body["phase"], "foreground_finished");
    }

    fn assert_stub_batch(call: &ToolCallRequest) -> Value {
        let observed = writes();
        assert_eq!(observed.len(), 2);
        for item in &observed {
            assert_eq!(item.identity.call_key, *call.call_key.as_ref().unwrap());
            assert_eq!(item.identity.schema_pin, *call.schema_pin.as_ref().unwrap());
            assert_eq!(item.batch_start, 0);
        }
        assert_eq!(observed[0].kind, DisplayKind::Record);
        assert_eq!(observed[0].body["outcome"], "success");
        assert_eq!(observed[1].kind, DisplayKind::Detail);
        observed[1].body.clone()
    }

    #[test]
    fn resolver_admission_is_separate_from_sink_and_handler_reply() {
        let (dir, route) = setup("display-resolver-admission");
        let (key, call) = call(&route, "read", "read-resolver", test_record_pin("read"));
        let file = dir.path().join("input.txt");
        std::fs::write(&file, "public read result\n").unwrap();
        let context = crate::subc::test_support::inspect_context(route.project_root.as_path());
        let request = RawRequest {
            id: "read-resolver".into(),
            command: "read".into(),
            params: json!({"file":file}),
            lsp_hints: None,
            session_id: None,
        };
        let invoke = || {
            let _guard = enter(Some(&key));
            let response = crate::commands::read::handle_read(&request, &context);
            // Stand in for a producer until the read builder consumes its facts.
            let collected = current().map(|slot| slot.detail_limit());
            handler_ready(Some(&key), &response);
            assert!(response.success, "{:?}", response.data);
            (serde_json::to_value(response).unwrap(), collected)
        };

        sink();
        shipped_bash(&route, "read-resolver-bash-control");
        let (unknown, unknown_call) = self::call(
            &route,
            "bash",
            "read-resolver-unknown",
            "unknown-pin".into(),
        );
        let before = counters::value_for_test(RegisterUnknownView);
        register(&unknown, &route, &unknown_call);
        assert!(counters::value_for_test(RegisterUnknownView) > before);
        reply(&unknown, false, true, None);
        assert!(writes().is_empty());

        let before = counters::value_for_test(RegisterUnsupportedTool);
        register(&key, &route, &call);
        assert!(counters::value_for_test(RegisterUnsupportedTool) > before);
        let (uncaptured, collected) = invoke();
        assert_eq!(collected, None);
        reply(&key, false, false, None);
        assert!(writes().is_empty());

        with_detail_byte_limit_for_test(256, || {
            let before = counters::value_for_test(Registered);
            with_test_resolver(|| register(&key, &route, &call));
            assert!(counters::value_for_test(Registered) > before);
            let (captured, collected) = invoke();
            assert_eq!(collected, Some(256));
            assert_eq!(uncaptured, captured);
            reply(&key, false, false, None);
            let detail = assert_stub_batch(&call);
            assert_eq!(detail_byte_limit(), 256);
            assert_eq!(
                records::cut_detail(detail.clone(), detail_byte_limit() as usize),
                Some(detail)
            );
        });
        assert!(current().is_none());
    }

    #[test]
    fn publishing_threads_use_admitted_resolver_and_observe_switch_off() {
        let (_dir, route) = setup("display-resolver-threading");
        let (on_key, on) = call(
            &route,
            "search",
            "search-resolver-on",
            test_record_pin("search"),
        );
        let (off_key, off) = call(
            &route,
            "search",
            "search-resolver-off",
            test_record_pin("search"),
        );
        sink();
        with_test_resolver(|| register(&on_key, &route, &on));
        assert!(writes().is_empty());
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                start.wait();
                sink();
                shipped_bash(&route, "search-publisher-on-control");
                {
                    let _guard = enter(Some(&on_key));
                    assert!(current().is_some());
                }
                reply(&on_key, false, false, None);
                assert_stub_batch(&on);
            });
            threads.spawn(|| {
                start.wait();
                sink();
                shipped_bash(&route, "search-publisher-off-control");
                let before = counters::value_for_test(RegisterUnsupportedTool);
                register(&off_key, &route, &off);
                assert!(counters::value_for_test(RegisterUnsupportedTool) > before);
                {
                    let _guard = enter(Some(&off_key));
                    assert!(current().is_none());
                }
                reply(&off_key, false, false, None);
                assert!(writes().is_empty());
            });
        });
    }

    mod search {
        use super::*;
        use crate::run_tool_call::{run_tool_call, ToolCallContext, ToolCallOutcome};
        use crate::subc::rich_ui::records::registry;
        use crate::subc::{control_flags, route_key, wire};
        use cortexkit_role_tool_display::{
            canonical_body, schema::validate_detail, validate_write, DisplayWrite,
        };

        #[test]
        fn registered_search_aliases_publish_equal_facts_and_keep_the_wire_reply() {
            let (_dir, route) = setup("display-search-record");
            let root = &route.project_root;
            std::fs::create_dir(root.join("src")).unwrap();
            std::fs::write(root.join("src/lib.rs"), "pub fn sliceNeedle() {}\n").unwrap();
            let ctx = crate::subc::test_support::inspect_context(root);
            ctx.update_config(|config| {
                config.indexes.trigram = true;
                config.indexes.semantic = false;
            });
            aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);

            let run = |name: &str, suffix: &str, args: Value, enabled: bool| {
                let call_key = format!("display-{name}-{suffix}");
                let pin = test_record_pin(name);
                let (key, mut call) = call(&route, name, &call_key, pin.clone());
                call.arguments = args.clone();
                let counter = if enabled {
                    Registered
                } else {
                    RegisterUnsupportedTool
                };
                let before = counters::value_for_test(counter);
                if enabled {
                    with_test_resolver(|| register(&key, &route, &call));
                } else {
                    register(&key, &route, &call);
                }
                assert!(counters::value_for_test(counter) > before);

                let context = ToolCallContext {
                    project_root: root.clone(),
                    request_id: "display-search-reply".into(),
                    ..Default::default()
                };
                // The daemon strips the AFT prefix for translation and rendering
                // but retains the original call name for display registration.
                let format =
                    crate::subc_format::FormatContext::from_tool_call("search", &args, root);
                let result = {
                    let _guard = enter(Some(&key));
                    assert_eq!(current().is_some(), enabled);
                    let ToolCallOutcome::Unary(result) = run_tool_call(
                        "search",
                        args,
                        &format,
                        &context,
                        &ctx,
                        &|request, ctx| {
                            assert_eq!(request.command, "semantic_search");
                            crate::commands::semantic_search::handle_semantic_search(&request, ctx)
                        },
                        None,
                        None,
                    );
                    handler_ready(Some(&key), &result.response);
                    result
                };
                let error = !result.response.success;
                reply(&key, false, error, result.response.data["code"].as_str());

                // Encode both daemon reply forms, retaining the structured body
                // so accidentally serialized capture facts would change the bytes.
                let bytes = [false, true].map(|negotiated| {
                    let mut policy =
                        wire::ToolResponsePolicy::from(crate::subc::BindTrust::FirstParty);
                    policy.tool_result_body = negotiated;
                    let mut outgoing = wire::build_tool_response_frame(
                        subc_protocol::PROTOCOL_VERSION,
                        route_key(41, 1),
                        7,
                        control_flags(),
                        &result,
                        policy,
                    )
                    .unwrap();
                    outgoing.project_tool_result().unwrap();
                    outgoing.frame.body
                });

                let writes = writes();
                if !enabled {
                    assert!(writes.is_empty());
                    return (bytes, Vec::new());
                }
                let schema = (registry::lookup(name).unwrap().schema)();
                assert_eq!(writes.len(), if error { 1 } else { 2 });
                assert_eq!(writes[0].kind, DisplayKind::Record);
                if !error {
                    assert_eq!(writes[1].kind, DisplayKind::Detail);
                }
                let bodies = writes
                    .into_iter()
                    .map(|item| {
                        assert_eq!(item.identity.call_key, call_key);
                        assert_eq!(item.identity.schema_pin, pin);
                        assert_eq!(item.batch_start, 0);
                        let map = item.body.as_object().unwrap();
                        match item.kind {
                            DisplayKind::Record => validate_record(map, &schema).unwrap(),
                            DisplayKind::Detail => validate_detail(map).unwrap(),
                            _ => panic!("unexpected publication: {:?}", item.kind),
                        }
                        let write = DisplayWrite::new(
                            item.identity.runner,
                            &call_key,
                            item.kind,
                            &pin,
                            map.clone(),
                        );
                        let canonical = canonical_body(map).unwrap();
                        assert_eq!(
                            validate_write(&write, &outbox::ceilings()).unwrap(),
                            canonical
                        );
                        assert!(!String::from_utf8(canonical)
                            .unwrap()
                            .contains(&root.to_string_lossy().to_string()));
                        let mut body = item.body;
                        body.as_object_mut().unwrap().remove("durationMs");
                        body
                    })
                    .collect();
                (bytes, bodies)
            };

            sink();
            let args = json!({"query":"sliceNe[e-f]dle", "path":root.join("src")});
            let (golden, _) = run("aft_search", "off", args.clone(), false);
            let (qualified_reply, qualified) = run("aft_search", "on", args.clone(), true);
            let (alias_reply, alias) = run("search", "on", args, true);
            assert_eq!(qualified_reply, golden);
            assert_eq!(alias_reply, golden);
            assert_eq!(
                (registry::lookup("aft_search").unwrap().schema)(),
                (registry::lookup("search").unwrap().schema)()
            );
            assert_eq!(qualified, alias);
            assert_eq!(
                qualified[0],
                json!({"outcome":"success","query":"sliceNe[e-f]dle","folder":"src",
                "shownResults":1,"shownFiles":1,"coverage":"complete","totalResults":1,"totalFiles":1})
            );
            assert_eq!(qualified[1]["files"][0]["path"], "src/lib.rs");
            assert_eq!(qualified[1]["files"][0]["results"][0]["match"], "words");

            let error_args = json!({"query":" leading space", "pattern":r"\q"});
            let (golden_error, _) = run("aft_search", "error-off", error_args.clone(), false);
            let (error_reply, error) = run("aft_search", "error-on", error_args, true);
            assert_eq!(error_reply, golden_error);
            assert_eq!(
                error,
                vec![json!({"outcome":"error","reason":"invalid_pattern"})]
            );
        }
    }

    #[test]
    fn served_read_side_pins_admit_their_own_tool_without_the_test_resolver() {
        let (_dir, route) = setup("display-served-read-side");
        sink();
        let pin = crate::subc::tool_views::read_side_pin("read")
            .unwrap()
            .clone();
        let (key, served) = call(&route, "read", "served-read", pin.clone());
        let before = counters::value_for_test(Registered);
        register(&key, &route, &served);
        assert!(counters::value_for_test(Registered) > before);
        let file = route.project_root.as_path().join("input.txt");
        std::fs::write(&file, "first\nsecond\n").unwrap();
        let context = crate::subc::test_support::inspect_context(route.project_root.as_path());
        let request = RawRequest {
            id: "served-read".into(),
            command: "read".into(),
            params: json!({"file":file}),
            lsp_hints: None,
            session_id: None,
        };
        {
            let _guard = enter(Some(&key));
            assert!(current().is_some(), "the handler gets a facts slot");
            let response = crate::commands::read::handle_read(&request, &context);
            assert!(response.success, "{:?}", response.data);
            handler_ready(Some(&key), &response);
        }
        reply(&key, false, false, None);
        // The served read's detail carries the file origin, not file contents.
        let observed = writes();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].kind, DisplayKind::Record);
        assert_eq!(observed[0].identity.schema_pin, pin);
        assert_eq!(observed[0].body["readKind"], "text");
        assert_eq!(observed[0].body["totalLines"], 2);
        let root = aft_tools::capture::native_path(&route.project_root).unwrap();
        assert_eq!(observed[0].body["root"], root);
        assert_eq!(observed[1].kind, DisplayKind::Detail);
        assert_eq!(observed[1].body["root"], root);
        assert_eq!(
            observed[1].body["path"], "input.txt",
            "{:?}",
            observed[1].body
        );
        assert!(observed[1].body.get("lines").is_none());
        let view = crate::subc::tool_views::view(&pin).unwrap();
        validate_record(observed[0].body.as_object().unwrap(), &view.record_schema).unwrap();

        // Another tool's pin can't attach a producer to this call.
        let other = crate::subc::tool_views::read_side_pin("grep")
            .unwrap()
            .clone();
        let (key, mismatched) = call(&route, "read", "mismatched-read", other);
        let before = counters::value_for_test(RegisterUnsupportedTool);
        register(&key, &route, &mismatched);
        assert!(counters::value_for_test(RegisterUnsupportedTool) > before);
        reply(&key, false, false, None);
        assert!(writes().is_empty());
    }

    #[test]
    fn a_panicking_record_producer_reports_an_error_instead_of_unwinding() {
        let entry = crate::subc::rich_ui::records::registry::lookup("read").unwrap();
        let failing = super::Entry {
            build: |_| panic!("record producer failed"),
            ..entry
        };
        let record = super::ReadSideRecord::new(failing, &json!({"path":"input.txt"}), 1024);
        let mut body = json!({"outcome":"success"});
        assert!(record
            .build(&mut body, Path::new("."), false, false)
            .is_err());
    }

    #[test]
    fn aliases_are_admitted_with_separate_pins_and_the_same_schema() {
        let (_dir, route) = setup("display-resolver-aliases");
        sink();
        for [qualified, alias] in [
            ["aft_search", "search"],
            ["aft_outline", "outline"],
            ["aft_zoom", "zoom"],
        ] {
            assert_eq!(
                (super::registry::lookup(qualified).unwrap().schema)(),
                (super::registry::lookup(alias).unwrap().schema)()
            );
            for name in [qualified, alias] {
                let (key, call) = call(&route, name, name, test_record_pin(name));
                with_test_resolver(|| register(&key, &route, &call));
                {
                    let _guard = enter(Some(&key));
                    assert!(current().is_some());
                }
                reply(&key, false, false, None);
                assert_stub_batch(&call);
            }
        }
    }
}

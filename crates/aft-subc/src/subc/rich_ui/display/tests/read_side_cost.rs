//! Measures what record capture adds to read and grep calls: time on the
//! reply path, display bytes and display writes per call, against the same
//! calls with no display registration. An ignored test that prints a table:
//!
//! ```sh
//! cargo test -p aft-subc --lib measure_read_side_capture_cost -- --ignored --test-threads=1 --nocapture
//! ```
use super::*;
use crate::subc::tool_views::read_side_pin;

const ROUNDS: usize = 400;

struct Cost {
    reply_path_us: Vec<u128>,
    bytes: usize,
    writes: usize,
}

fn run(tool: &'static str, input: Value, captured: bool) -> Cost {
    let (_dir, root) = crate::subc::test_support::test_root("read-side-cost");
    let path = root.as_path().to_path_buf();
    let ctx = crate::subc::test_support::inspect_context(&path);
    std::fs::create_dir_all(path.join("src")).unwrap();
    let source: String = (1..=400)
        .map(|line| format!("fn item_{line}() {{}}\n"))
        .collect();
    std::fs::write(path.join("src/lib.rs"), source).unwrap();
    let mut route = crate::subc::test_support::route_identity(&root, "read-side-cost");
    let data = Arc::get_mut(&mut route.0).unwrap();
    data.role = crate::subc::tool_provider::RouteRole::ToolProviderV1;
    if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } =
        &mut data.spawn_principal
    {
        *principal_id = Some("reserved:broca".into());
    }
    let pin = read_side_pin(tool).unwrap().clone();
    let translated = aft_tools::subc_translate::subc_translate(tool, &input, &path).unwrap();
    let mut params = translated.args;
    params.insert("id".into(), json!("cost"));
    params.insert("command".into(), json!(translated.command));
    let request: crate::protocol::RawRequest =
        serde_json::from_value(Value::Object(params)).unwrap();
    let handler = |request: &crate::protocol::RawRequest| match tool {
        "read" => crate::commands::read::handle_read(request, &ctx),
        _ => crate::commands::grep::handle_grep(request, &ctx),
    };
    // Warm caches and indexes before timing.
    for _ in 0..20 {
        assert!(handler(&request).success);
    }
    let mut cost = Cost {
        reply_path_us: Vec::with_capacity(ROUNDS),
        bytes: 0,
        writes: 0,
    };
    TEST_SINK.with(|sink| sink.replace(Some(Vec::new())));
    for round in 0..ROUNDS {
        let name = format!("cost-{round}");
        let key = crate::subc::tool_provider::LedgerEdge::key(&route, &name);
        let mut call = subc_protocol::tool_call::ToolCallRequest::new(tool, input.clone());
        call.call_key = Some(name.clone());
        call.schema_pin = Some(pin.clone());
        let started = Instant::now();
        if captured {
            register(&key, &route, &call);
        }
        let response = {
            let _active = enter(Some(&key));
            let response = handler(&request);
            handler_ready(Some(&key), &response);
            response
        };
        reply(&key, false, !response.success, None);
        cost.reply_path_us.push(started.elapsed().as_micros());
        let written = TEST_SINK.with(|sink| std::mem::take(sink.borrow_mut().as_mut().unwrap()));
        cost.writes += written.len();
        cost.bytes += written
            .iter()
            .map(|item| {
                cortexkit_role_tool_display::canonical_body(item.body.as_object().unwrap())
                    .unwrap()
                    .len()
            })
            .sum::<usize>();
    }
    TEST_SINK.with(|sink| sink.replace(None));
    cost
}

fn median(values: &mut [u128]) -> u128 {
    values.sort_unstable();
    values[values.len() / 2]
}

fn p95(values: &mut [u128]) -> u128 {
    values.sort_unstable();
    values[values.len() * 95 / 100]
}

#[test]
#[ignore = "measures record capture cost on read and grep"]
fn measure_read_side_capture_cost() {
    println!("| call | capture | median µs | p95 µs | display writes/call | display bytes/call |");
    println!("|---|---|---|---|---|---|");
    for (tool, input) in [
        ("read", json!({"path":"src/lib.rs"})),
        (
            "read",
            json!({"path":"src/lib.rs","startLine":100,"endLine":160}),
        ),
        ("grep", json!({"pattern":"fn item_1","path":"src"})),
    ] {
        for captured in [false, true] {
            let mut cost = run(tool, input.clone(), captured);
            println!(
                "| {tool} {input} | {} | {} | {} | {:.2} | {:.0} |",
                if captured { "on" } else { "off" },
                median(&mut cost.reply_path_us),
                p95(&mut cost.reply_path_us),
                cost.writes as f64 / ROUNDS as f64,
                cost.bytes as f64 / ROUNDS as f64,
            );
        }
    }
}

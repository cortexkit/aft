use super::route_fixture::{Computer, Daemon, Reply};
use super::*;

#[test]
fn inline_limits_and_durable_job_pages_keep_original_embedding_order() {
    let mut computer = Computer::with_model();
    computer.models["result"]["models"][0]["inline_budget"] = json!({"max_items":2,"max_tokens":3});

    let batches = Arc::new(Mutex::new(Vec::new()));
    let job_pages = Arc::new(Mutex::new(Vec::<u64>::new()));
    let issued_items = Arc::new(Mutex::new(Vec::new()));
    computer.replies = Some(Arc::new({
        let batches = batches.clone();
        let job_pages = job_pages.clone();
        move |request| {
            let params = &request["params"];
            let row = |index: usize, item: &Value| {
                json!({
                    "id":item["id"],"content_sha256":item["content_sha256"],"vector":[index as f32,1.0]
                })
            };
            match request["method"].as_str()? {
                BATCH_OPERATION => {
                    let items = params["items"]
                        .as_array()
                        .expect("only a submission can call embed.batch");
                    assert_eq!(params["required_fingerprint"], "pinned");
                    let mut batches = batches.lock().unwrap();
                    batches.push(
                        items
                            .iter()
                            .map(|item| item["text"].as_str().unwrap().to_owned())
                            .collect::<Vec<_>>(),
                    );
                    if batches.len() == 1 {
                        *issued_items.lock().unwrap() = items.clone();
                        // The tokenizer may find a page larger than AFT's estimate.
                        Some(Reply::Response(
                            json!({"result":{"job_id":"job-sample","state":"queued",
                            "module_generation":1,"pages_available":0,"request_key":params["request_key"]}}),
                        ))
                    } else {
                        Some(Reply::Response(
                            json!({"result":{"fingerprint":"pinned","table_epoch":1,
                            "vectors":items.iter().map(|item| {
                                let index = item["id"].as_str().unwrap().strip_prefix("item:").unwrap().parse().unwrap();
                                row(index, item)
                            }).collect::<Vec<_>>()}}),
                        ))
                    }
                }
                RESULT_OPERATION => {
                    let index = params["page"].as_u64().unwrap();
                    assert_eq!(*params, json!({"job_id":"job-sample","page":index}));
                    let mut pages = job_pages.lock().unwrap();
                    pages.push(index);
                    let reply = if pages.len() == 1 {
                        json!({"job_id":"job-sample","state":"running","module_generation":1,"pages_available":0})
                    } else {
                        let done = pages.len() >= 3;
                        let available = if done { 2 } else { 1 };
                        let items = issued_items.lock().unwrap();
                        // Serve the second input first to prove reassembly uses IDs.
                        let item_index = 1 - index as usize;
                        json!({"job_id":"job-sample","state":if done {"done"} else {"running"},
                            "module_generation":1,"job_module_generation":1,"page":index,
                            "pages_available":available,"page_count":available,
                            "fingerprint":"pinned","table_epoch":1,"dims":2,
                            "vectors":[row(item_index, &items[item_index])]})
                    };
                    Some(Reply::Response(json!({"result":reply})))
                }
                _ => None,
            }
        }
    }));
    let daemon = Daemon::with_computer(Arc::new(Mutex::new(computer)));
    let mut client = SynapseEmbeddingClient::from_config(&daemon.config(0)).unwrap();
    let texts = ["aa", "bb", "longer word", "cc", "dd"].map(str::to_owned);
    assert_eq!(
        client.embed_batch(&texts).unwrap(),
        (0..5).map(|i| vec![i as f32, 1.0]).collect::<Vec<_>>()
    );
    assert_eq!(
        *batches.lock().unwrap(),
        [vec!["aa", "bb"], vec!["longer word"], vec!["cc", "dd"]]
    );
    assert_eq!(*job_pages.lock().unwrap(), [0, 0, 0, 1]);
    daemon.finish();
}

const CURRENT: &str = "synapse-1226";
const NEXT: &str = "synapse-1226-next";

#[derive(serde::Deserialize)]
struct Sample {
    request: Value,
    response: Box<serde_json::value::RawValue>,
}

fn sample(set: &str, name: &str) -> Sample {
    let path = Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/fixtures/synapse")
        .join(set)
        .join(format!("{name}.json"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn recorded_daemon(
    set: &str,
    steps: impl IntoIterator<Item = Sample>,
) -> (Daemon, Arc<Mutex<Vec<String>>>) {
    let mut computer = Computer::with_model();
    let inline: Value = serde_json::from_str(sample(set, "batch-inline").response.get()).unwrap();
    computer.models["result"]["table_epoch"] = inline["result"]["table_epoch"].clone();
    let model = &mut computer.models["result"]["models"][0];
    model["fingerprint"] = inline["result"]["fingerprint"].clone();
    model["dims"] = inline["result"]["dims"].clone();
    let steps = Mutex::new(steps.into_iter().collect::<std::collections::VecDeque<_>>());
    let keys = Arc::new(Mutex::new(Vec::new()));
    let sent_keys = Arc::clone(&keys);
    computer.replies = Some(Arc::new(move |request| {
        let method = request["method"].as_str()?;
        if !matches!(method, BATCH_OPERATION | RESULT_OPERATION) {
            return None;
        }
        let step = steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("extra job request");
        assert_eq!(request["method"], step.request["method"]);
        if method == RESULT_OPERATION {
            assert_eq!(request["params"], step.request["params"]);
        } else {
            sent_keys
                .lock()
                .unwrap()
                .push(request["params"]["request_key"].as_str().unwrap().into());
        }
        if step.response.get().starts_with("{\"code\":") {
            Some(Reply::Error(
                serde_json::from_str(step.response.get()).unwrap(),
            ))
        } else {
            Some(Reply::RecordedResponse(
                step.response.get().as_bytes().to_vec(),
            ))
        }
    }));
    (Daemon::with_computer(Arc::new(Mutex::new(computer))), keys)
}

fn recorded_items(set: &str, name: &str) -> Vec<BatchItem> {
    sample(set, name).request["params"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let text = item["text"].as_str().unwrap();
            BatchItem {
                id: item["id"].as_str().unwrap().into(),
                content_sha256: content_sha256(text),
                text: text.into(),
            }
        })
        .collect()
}

#[test]
fn recorded_job_clients_read_both_engines_and_keep_exact_f32_values() {
    for set in [CURRENT, NEXT] {
        let mut steps = [
            "batch-inline",
            "batch-job",
            "queued",
            "running",
            "running-page-0",
            "done-page-0",
            "done-page-1",
            "done-page-2",
        ]
        .into_iter()
        .map(|name| sample(set, name))
        .collect::<Vec<_>>();
        if set == NEXT {
            // Read the last page before the job announces completion. The
            // reader keeps polling page 2; serve the recorded status-only body
            // there to exercise completion without probing past the last page.
            let last = &mut steps.last_mut().unwrap().response;
            *last = serde_json::value::RawValue::from_string(
                last.get()
                    .replace("\"state\":\"done\"", "\"state\":\"running\""),
            )
            .unwrap();
            let mut status = sample(set, "page-after-last");
            assert_eq!(status.request["params"]["page"], 3);
            status.request["params"]["page"] = json!(2);
            steps.push(status);
        }
        let (daemon, _) = recorded_daemon(set, steps);
        let mut client = SynapseEmbeddingClient::from_config(&daemon.config(0)).unwrap();
        let inline = client
            .embed_batch_page(&recorded_items(set, "batch-inline"), "sample-inline", false)
            .unwrap();
        let paged = client
            .embed_batch_page(&recorded_items(set, "batch-job"), "sample-paged", false)
            .unwrap();
        assert_eq!(inline.len(), 1);
        assert_eq!(paged.len(), 3);
        for (id, nonzero, bits) in [
            ("a", &[0, 200, 259][..], 0x3f13_cd3a),
            ("b", &[0, 259][..], 0x3f35_04f3),
            ("c", &[0, 75, 200][..], 0x3f13_cd3a),
        ] {
            let mut expected = vec![0.0; 384];
            for &index in nonzero {
                expected[index] = f32::from_bits(bits);
            }
            assert_eq!(paged[id], expected, "{set} returned wrong row for {id}");
        }
        assert_eq!(inline["a"], paged["a"]);
        daemon.finish();
    }
}

#[test]
fn recorded_job_clients_keep_terminal_refusal_reasons() {
    for (set, permanent_code) in [
        (CURRENT, "idempotency_conflict"),
        (NEXT, "artifact_invalid"),
    ] {
        let mut permanent = sample(set, "failed-permanent");
        // The current engine's recording is for the first uncommitted page
        // after three retained ones. Only the failure envelope matters here.
        permanent.request["params"]["page"] = json!(0);
        let transient = sample(set, "failed-transient-deadline");
        let other_requests = [
            "unknown-job",
            "expired-job",
            "page-out-of-range",
            "ignored-params",
        ]
        .map(|name| sample(set, name));
        let requests = other_requests.each_ref().map(|step| step.request.clone());
        let (daemon, _) = recorded_daemon(
            set,
            [permanent, transient].into_iter().chain(other_requests),
        );
        let mut client = SynapseEmbeddingClient::from_config(&daemon.config(0)).unwrap();
        let timeout = Duration::from_secs(2);
        let error = client
            .read_embedding_job("job-permanent-sample", &[], Instant::now() + timeout)
            .unwrap_err();
        assert!(error.to_string().contains(permanent_code), "{error}");
        let error = client
            .read_embedding_job("job-deadline-sample", &[], Instant::now() + timeout)
            .unwrap_err();
        let SynapseEmbeddingError::LanePaused(pause) = error else {
            panic!("{error}")
        };
        assert!(pause.reason.contains("deadline_exceeded"));
        assert!(!pause.retry_same_request());
        for request in &requests[..3] {
            let error = client
                .runtime
                .block_on(
                    client
                        .state
                        .call(RESULT_OPERATION, request["params"].clone(), timeout),
                )
                .unwrap_err();
            assert!(error.to_string().contains("invalid_request"), "{error}");
        }
        let ignored = client
            .runtime
            .block_on(
                client
                    .state
                    .call(RESULT_OPERATION, requests[3]["params"].clone(), timeout),
            )
            .unwrap();
        assert_eq!(ignored["page"], 0);
        assert_eq!(ignored["vectors"].as_array().unwrap().len(), 1);
        daemon.finish();
    }
}

#[test]
fn recorded_batch_key_conflict_does_not_reuse_the_rejected_key_even_after_success() {
    let (daemon, keys) = recorded_daemon(
        NEXT,
        [
            sample(NEXT, "batch-key-conflict"),
            sample(NEXT, "batch-inline"),
            sample(NEXT, "batch-inline"),
        ],
    );
    let mut client = SynapseEmbeddingClient::from_config(&daemon.config(0)).unwrap();
    let items = recorded_items(NEXT, "batch-inline");
    let stable = "sample-conflicted-batch";
    let error = client.embed_batch_page(&items, stable, false).unwrap_err();
    assert!(error.to_string().contains("idempotency_conflict"));
    for _ in 0..2 {
        assert_eq!(
            client
                .embed_batch_page(&items, stable, false)
                .unwrap()
                .len(),
            1
        );
    }
    {
        let keys = keys.lock().unwrap();
        assert_eq!(keys.len(), 3);
        assert_ne!(keys[0], keys[1]);
        assert_eq!(keys[1], keys[2]);
    }
    daemon.finish();
}

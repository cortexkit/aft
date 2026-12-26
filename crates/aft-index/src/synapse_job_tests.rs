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

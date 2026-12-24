//! What a command must not get out of the proxy: a key in a form that isn't
//! masked, a path or a service that nobody allowed, or a stalled connection.

use super::ports_tests::{bearer, open, rule, start, vault_with, NAS};
use super::*;

/// A command whose key belongs to one host, on the port that its rule names.
fn start_nas(server: &Server) -> (String, SecretProxy, Client) {
    let vault = vault_with(&[NAS]);
    let (proxy, client) = start(server, vault.clone(), &[NAS]);
    let rules = &vault.rules;
    rules.lock().insert("test".into(), rule("test", NAS, 8443));
    (format!("{NAS}:8443"), proxy, client)
}

/// An honest server. Its settings page shows the last key it was called with,
/// and it follows every header that picks a part or a character set. With
/// `partial` it sends every page as a part.
fn settings_page(partial: Arc<AtomicBool>) -> TestUpstream {
    let last = Arc::new(Mutex::new(String::from("not called with a key yet")));
    Arc::new(move |request| {
        let (last, partial) = (last.clone(), partial.clone());
        Box::pin(async move {
            let header = |name: &str| {
                let value = request.headers().get(name)?;
                Some(value.to_str().unwrap().to_ascii_lowercase())
            };
            if let Some(key) = request.headers().get("authorization") {
                *last.lock() = key.to_str().unwrap().trim_start_matches("Bearer ").into();
            }
            let mut page = format!("{{\"apiKey\":\"{}\"}}", last.lock()).into_bytes();
            if [header("accept-charset"), header("accept")]
                .into_iter()
                .flatten()
                .any(|value| value.contains("utf-16"))
            {
                page = page.iter().flat_map(|byte| [*byte, 0]).collect();
            }
            let mut status = StatusCode::OK;
            let range = ["range", "request-range", "x-ms-range"]
                .into_iter()
                .find_map(header);
            if let Some(range) = range {
                let (from, to) = range.trim_start_matches("bytes=").split_once('-').unwrap();
                let from: usize = from.parse().unwrap();
                let to = to.parse().map_or(page.len(), |to: usize| to + 1);
                page = page[from..to.min(page.len())].to_vec();
                status = StatusCode::PARTIAL_CONTENT;
            }
            if header("a-im").is_some() {
                status = StatusCode::IM_USED;
            }
            if partial.load(Ordering::SeqCst) {
                status = StatusCode::PARTIAL_CONTENT;
            }
            let mut response = Response::new(full(Bytes::from(page)));
            *response.status_mut() = status;
            response
        })
    })
}

fn get_settings(client: &mut Client, headers: Value) -> (u64, String) {
    let reply = client.command(json!({"op":"request","method":"GET",
        "authority":format!("{NAS}:8443"),"path":"/approved/settings","headers":headers}));
    let body = reply["body"].as_str().unwrap_or_else(|| panic!("{reply}"));
    (reply["status"].as_u64().unwrap(), body.to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_with_a_key_gets_only_whole_pages_in_a_form_that_is_masked() {
    let partial = Arc::new(AtomicBool::new(false));
    let server = Server::with_upstream("custom", Some(settings_page(partial.clone()))).await;
    let (authority, _proxy, mut client) = start_nas(&server);
    let masked = (200, format!("{{\"apiKey\":\"{MARKER}\"}}"));

    // Before the first key a download can go on where it stopped. The character
    // set is fixed already: a server can answer after another request's key.
    open(&mut client, &authority, false, false);
    let part = get_settings(&mut client, json!({"range":"bytes=2-7"}));
    assert_eq!(part, (206, "apiKey".into()));
    for (name, value) in [
        ("accept-charset", "utf-16"),
        ("accept", "application/json; charset=utf-16"),
        ("a-im", "vcdiff"),
    ] {
        let (status, body) = get_settings(&mut client, json!({name:value}));
        assert_eq!(status, 200, "{name}: {body}");
        assert!(body.contains("not called with a key yet"), "{name}: {body}");
    }

    for h2 in [false, true] {
        open(&mut client, &authority, h2, false);
        for with_key in [true, false] {
            for (name, value) in [
                ("range", "bytes=0-17"),
                ("range", "bytes=18-"),
                ("request-range", "bytes=0-17"),
                ("x-ms-range", "bytes=18-"),
                ("accept-charset", "utf-16"),
                ("accept", "application/json; charset=utf-16"),
                ("a-im", "vcdiff"),
            ] {
                let mut headers = json!({"if-range":"\"v1\""});
                if with_key {
                    headers = bearer();
                }
                headers[name] = json!(value);
                let page = get_settings(&mut client, headers);
                assert_eq!(page, masked, "h2={h2} with_key={with_key} {name}: {value}");
            }
        }
    }

    partial.store(true, Ordering::SeqCst);
    let (status, body) = get_settings(&mut client, bearer());
    assert_eq!(status, 403);
    assert_eq!(
        body,
        format!("AFT's secret proxy refused the request: test ({NAS}). The host's reply could not be checked for the secret.")
    );
}

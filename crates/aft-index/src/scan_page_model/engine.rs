use std::{
    path::Path,
    time::{Duration, Instant},
};

use aft_documents::page_model::{Block, Kind, Layout, Png, Rect};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};

use crate::synapse_embed::page_transport::{Fault, Transport, CATALOG, LAYOUT, READ};

const MAX_REPLY_TEXT: usize = 64 * 1024;
const MAX_LAYOUT_BLOCKS: usize = 512;
const CATALOG_TTL: Duration = Duration::from_secs(10);
const MAX_CALL: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Availability {
    Installed { lane: String, fingerprint: String },
    Download { name: String, bytes: u64 },
    None,
}

pub(super) struct Engine {
    transport: Transport,
    catalog: Option<(Instant, Availability)>,
    paused_until: Option<Instant>,
}

impl Engine {
    pub(super) fn new(connection: &Path) -> Option<Self> {
        Some(Self {
            transport: Transport::new(connection).ok()?,
            catalog: None,
            paused_until: None,
        })
    }

    pub(super) fn availability(&mut self, deadline: Instant) -> Availability {
        let now = Instant::now();
        if self.paused_until.is_some_and(|until| now < until) {
            return Availability::None;
        }
        if let Some((until, state)) = &self.catalog {
            if now < *until {
                return state.clone();
            }
        }
        let response = self.transport.call(
            CATALOG,
            json!({"task":"read_page", "runnable_here":true, "include_preview":true}),
            deadline.min(now + MAX_CALL),
        );
        let state = match response {
            Ok(response) => read_catalog(&response),
            Err(error) => {
                self.note(&error);
                return Availability::None;
            }
        };
        self.catalog = Some((Instant::now() + CATALOG_TTL, state.clone()));
        state
    }

    pub(super) fn for_page(&mut self, lane: String, fingerprint: String) -> Page<'_> {
        Page {
            engine: self,
            lane,
            fingerprint,
            generation: None,
        }
    }

    fn note(&mut self, error: &Fault) {
        let delay = match error {
            Fault::Unavailable => Duration::from_secs(30),
            Fault::StaleModel => Duration::from_secs(2),
            Fault::Retry(delay) => *delay,
            Fault::Invalid => return,
        };
        self.catalog = None;
        self.paused_until = Some(Instant::now() + delay);
    }
}

fn read_catalog(reply: &Value) -> Availability {
    let Some(rows) = reply["models"].as_array() else {
        return Availability::None;
    };
    let mut download = Availability::None;
    for row in rows.iter().filter(|row| row["task"] == "read_page") {
        let Some(backends) = row["backends"].as_array() else {
            continue;
        };
        let mut runnable = false;
        for backend in backends {
            if backend["runnable"] != true
                || !matches!(
                    backend["backend"].as_str(),
                    Some(
                        "metal" | "cuda" | "vulkan" | "owned-metal" | "owned-cuda" | "owned-vulkan"
                    )
                )
            {
                continue;
            }
            runnable = true;
            if backend["installed"] == true && row["install_state"] == "installed" {
                if let (Some(lane), Some(fingerprint)) = (
                    identifier(&backend["lane_id"]),
                    identifier(&backend["fingerprint"]),
                ) {
                    return Availability::Installed {
                        lane: lane.to_owned(),
                        fingerprint: fingerprint.to_owned(),
                    };
                }
            }
        }
        if runnable
            && download == Availability::None
            && matches!(
                row["install_state"].as_str(),
                Some("not_installed" | "stale")
            )
        {
            if let (Some(name), Some(bytes)) = (
                identifier(&row["name"]),
                row["download_bytes"].as_u64().filter(|&n| n != 0),
            ) {
                download = Availability::Download {
                    name: name.to_owned(),
                    bytes,
                };
            }
        }
    }
    download
}

fn identifier(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
}

pub(super) struct Page<'a> {
    engine: &'a mut Engine,
    lane: String,
    fingerprint: String,
    generation: Option<u64>,
}

impl Page<'_> {
    pub(super) fn read(
        &mut self,
        image: &Png,
        kind: Kind,
        deadline: Instant,
    ) -> Result<Option<String>, Fault> {
        let task = if kind == Kind::Table { "table" } else { "text" };
        let reply = self.picture_call(READ, image, Some(task), deadline)?;
        if reply["fingerprint"].as_str() != Some(&self.fingerprint)
            || reply["module_generation"].as_u64().is_none()
        {
            self.engine.note(&Fault::StaleModel);
            return Err(Fault::StaleModel);
        }
        match (reply["finish"].as_str(), reply["empty"].as_bool()) {
            (Some("limit" | "repeated"), _) | (Some("complete"), Some(true)) => Ok(None),
            (Some("complete"), Some(false)) => Ok(reply["text"]
                .as_str()
                .filter(|text| !text.trim().is_empty() && text.len() <= MAX_REPLY_TEXT)
                .map(str::to_owned)),
            _ => Err(Fault::Invalid),
        }
    }

    fn picture_call(
        &mut self,
        method: &str,
        image: &Png,
        task: Option<&str>,
        deadline: Instant,
    ) -> Result<Value, Fault> {
        let now = Instant::now();
        let deadline = deadline.min(now + MAX_CALL);
        let mut request = json!({"image":{"mime":"image/png", "data":STANDARD.encode(&image.bytes)},
            "model":self.lane, "max_queue_ms":100, "deadline_ms": deadline.saturating_duration_since(now).as_millis().max(1) as u64});
        if let Some(task) = task {
            request["task"] = task.into();
        }
        let reply = match self.engine.transport.call(method, request, deadline) {
            Ok(reply) => reply,
            Err(error) => {
                self.engine.note(&error);
                return Err(error);
            }
        };
        if let Some(generation) = reply["module_generation"].as_u64() {
            if self.generation.is_some_and(|old| old != generation) {
                let fault = Fault::Retry(Duration::from_secs(2));
                self.engine.note(&fault);
                return Err(fault);
            }
            self.generation = Some(generation);
        }
        if reply["image"]["width"] != image.width || reply["image"]["height"] != image.height {
            return Err(Fault::Invalid);
        }
        Ok(reply)
    }
}

impl Layout for Page<'_> {
    type Error = Fault;

    fn blocks(&mut self, image: &Png, deadline: Instant) -> Result<Vec<Block>, Fault> {
        let reply = self.picture_call(LAYOUT, image, None, deadline)?;
        let rows = reply["blocks"]
            .as_array()
            .filter(|rows| rows.len() <= MAX_LAYOUT_BLOCKS)
            .ok_or(Fault::Invalid)?;
        rows.iter()
            .enumerate()
            .map(|(order, row)| {
                let rect =
                    Rect(serde_json::from_value(row["box"].clone()).map_err(|_| Fault::Invalid)?);
                let score = row["score"]
                    .as_f64()
                    .filter(|score| (0.0..=1.0).contains(score))
                    .ok_or(Fault::Invalid)? as f32;
                let kind = match row["kind"].as_str().ok_or(Fault::Invalid)? {
                    "table" => Kind::Table,
                    "formula" | "picture" => Kind::Other,
                    // Headings, page headers and footnotes, too. They are only
                    // asked for where the first reader doesn't know the letters.
                    _ => Kind::Text,
                };
                if !rect.fits(image.width, image.height) {
                    return Err(Fault::Invalid);
                }
                Ok(Block {
                    kind,
                    rect,
                    order,
                    score,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(state: &str, backend: &str, runnable: bool) -> Value {
        json!({"models":[{"id":"paddleocr-vl-1.8", "task":"read_page", "name":"PaddleOCR-VL 1.8", "preview":true,
            "install_state":state, "download_bytes":1_250_000_000_u64,
            "backends":[{"backend":backend,"lane_id":"page-cuda","fingerprint":"fp-1","runnable":runnable,"installed":state=="installed"}]}]})
    }

    #[test]
    fn page_model_catalog_requires_a_runnable_gpu() {
        assert_eq!(
            read_catalog(&catalog("not_installed", "cuda", true)),
            Availability::Download {
                name: "PaddleOCR-VL 1.8".into(),
                bytes: 1_250_000_000,
            }
        );
        assert_eq!(
            read_catalog(&catalog("installed", "metal", true)),
            Availability::Installed {
                lane: "page-cuda".into(),
                fingerprint: "fp-1".into()
            }
        );
        assert_eq!(
            read_catalog(&catalog("not_installed", "cpu", true)),
            Availability::None
        );
        assert_eq!(
            read_catalog(&catalog("installed", "vulkan", false)),
            Availability::None
        );
    }

    #[cfg(unix)]
    mod local {
        use super::*;
        use crate::synapse_embed::route_fixture::{Computer, Daemon, Reply};
        use std::sync::{Arc, Mutex};

        fn fixture(f: impl Fn(&Value) -> Option<Reply> + Send + Sync + 'static) -> Computer {
            let mut computer = Computer::without_models(None);
            computer.replies = Some(Arc::new(move |ask: &Value| {
                if ask["op"] == "catalog.list" {
                    return Some(Reply::Response(aft_base::subc_fake::catalog_reply(
                        ask,
                        1,
                        &json!([{
                            "module_id":"synapse", "module_version":"0.1.13", "roles":[{"role":"management_surface",
                                "operations":[{"name":"models.catalog","kind":"query"},{"name":"page.layout","kind":"query"},{"name":"page.read","kind":"query"}],
                                "config_schema":{"type":"object"}, "observability":[], "identity_scope":[]}], "control_ops":[]
                        }]),
                    )));
                }
                if ask["method"] == CATALOG {
                    assert_eq!(
                        ask["params"],
                        json!({"task":"read_page","runnable_here":true,"include_preview":true})
                    );
                    return Some(Reply::Response(
                        json!({"result":catalog("installed", "cuda", true)}),
                    ));
                }
                f(ask)
            }));
            computer
        }

        fn png() -> Png {
            aft_documents::page_model::GrayPage::new(8, 12, vec![127; 96])
                .unwrap()
                .layout(0)
                .unwrap()
                .1
        }

        fn reply_read(generation: u64, finish: &str) -> Reply {
            Reply::Response(
                json!({"result":{"module_generation":generation, "fingerprint":"fp-1",
                "text":"<table><tr><td>12</td></tr></table>", "finish":finish, "empty":false, "image":{"width":8,"height":12}}}),
            )
        }

        fn deadline() -> Instant {
            Instant::now() + Duration::from_secs(3)
        }

        #[test]
        fn page_model_wire_uses_preview_catalog_and_reads_one_block_at_a_time() {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let track = Arc::clone(&calls);
            let fixture = Daemon::with_local_computer(fixture(move |ask| {
                let method = ask["method"].as_str()?;
                track.lock().unwrap().push(method.to_owned());
                assert_eq!(ask["params"]["model"], "page-cuda");
                assert_eq!(ask["params"]["image"]["mime"], "image/png");
                assert!(STANDARD
                    .decode(ask["params"]["image"]["data"].as_str().unwrap())
                    .unwrap()
                    .starts_with(b"\x89PNG\r\n\x1a\n"));
                assert!(ask["params"]["deadline_ms"].as_u64().unwrap() > 0);
                if method == LAYOUT {
                    assert!(ask["params"].get("task").is_none());
                    Some(Reply::Response(
                        json!({"result":{"module_generation":7,"image":{"width":8,"height":12},
                        "blocks":[{"kind":"table","box":[0,1,7,10],"score":0.9},{"kind":"future_kind","box":[0,10,7,12],"score":0.7}]}}),
                    ))
                } else {
                    assert_eq!(method, READ);
                    match ask["params"]["task"].as_str().unwrap() {
                        "table" => Some(reply_read(7, "complete")),
                        "text" => Some(reply_read(7, "repeated")),
                        task => panic!("unexpected page reading task {task}"),
                    }
                }
            }));
            let mut engine = Engine::new(&fixture.path).unwrap();
            let Availability::Installed { lane, fingerprint } = engine.availability(deadline())
            else {
                panic!("installed GPU model not discovered")
            };
            let mut page = engine.for_page(lane, fingerprint);
            let blocks = page.blocks(&png(), deadline()).unwrap();
            assert_eq!(blocks[0].rect, Rect([0, 1, 7, 10]));
            assert_eq!(blocks[1].kind, Kind::Text);
            assert!(page
                .read(&png(), Kind::Table, deadline())
                .unwrap()
                .unwrap()
                .contains("<td>12</td>"));
            assert_eq!(page.read(&png(), Kind::Text, deadline()), Ok(None));
            assert_eq!(*calls.lock().unwrap(), [LAYOUT, READ, READ]);
        }

        #[test]
        fn page_model_does_not_connect_even_to_a_loopback_tcp_daemon() {
            let computer = fixture(|_| panic!("TCP/Synapse must never receive this request"));
            let fixture = Daemon::with_computer(Arc::new(Mutex::new(computer)));
            let mut engine = Engine::new(&fixture.path).unwrap();
            assert_eq!(engine.availability(deadline()), Availability::None);
            assert_eq!(fixture.counts.0.lock().unwrap().connections, 0);
        }

        #[test]
        fn page_model_older_engine_without_layout_is_unavailable() {
            let fixture = Daemon::with_local_computer(Computer::without_models(None));
            let mut engine = Engine::new(&fixture.path).unwrap();
            assert_eq!(engine.availability(deadline()), Availability::None);
            assert_eq!(fixture.counts.0.lock().unwrap().opens, 0);
        }

        #[test]
        fn page_model_hanging_call_returns_at_the_deadline_and_pauses() {
            let fixture = Daemon::with_local_computer(fixture(|ask| {
                (ask["method"] == READ).then_some(Reply::Withhold)
            }));
            let mut engine = Engine::new(&fixture.path).unwrap();
            assert!(matches!(
                engine.availability(deadline()),
                Availability::Installed { .. }
            ));
            let mut page = engine.for_page("page-cuda".into(), "fp-1".into());
            let start = Instant::now();
            assert!(matches!(
                page.read(&png(), Kind::Table, start + Duration::from_millis(100)),
                Err(Fault::Retry(_))
            ));
            assert!(start.elapsed() < Duration::from_secs(2));
            assert_eq!(engine.availability(deadline()), Availability::None);
        }

        #[test]
        fn page_model_drops_limit_and_does_not_mix_restarted_generations() {
            let read = std::sync::atomic::AtomicUsize::new(0);
            let fixture = Daemon::with_local_computer(fixture(move |ask| {
                if ask["method"] != READ {
                    return None;
                }
                Some(
                    if read.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                        reply_read(3, "limit")
                    } else {
                        reply_read(4, "complete")
                    },
                )
            }));
            let mut engine = Engine::new(&fixture.path).unwrap();
            let mut page = engine.for_page("page-cuda".into(), "fp-1".into());
            assert_eq!(page.read(&png(), Kind::Table, deadline()), Ok(None));
            assert!(matches!(
                page.read(&png(), Kind::Table, deadline()),
                Err(Fault::Retry(_))
            ));
        }
    }
}

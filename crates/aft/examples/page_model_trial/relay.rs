use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use aft_index::synapse_embed::route_fixture::{Computer, Daemon, Reply};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};

use super::{
    isolation::{Args, FAKE_WORD},
    Result,
};

const CATALOG: &str = "models.catalog";
const LAYOUT: &str = "page.layout";
const READ: &str = "page.read";
const FINGERPRINT: &str = "page-model-trial-fake";

pub struct Relay {
    pub daemon: Daemon,
    records: Arc<Mutex<Log>>,
}

#[derive(Default)]
struct Log {
    phase: Option<(PathBuf, String)>,
    records: Vec<Record>,
}

#[derive(Clone)]
pub struct Record {
    pub method: String,
    pub elapsed: Duration,
    pub file: Option<String>,
    pub problem: Option<String>,
}

impl Relay {
    pub fn start(args: &Args) -> Result<Self> {
        let bridge = args
            .kit
            .as_ref()
            .filter(|_| !args.fake)
            .map(|kit| Bridge::start(kit, &args.scratch.join("engine")))
            .transpose()?;
        let records = Arc::new(Mutex::new(Log::default()));
        let log = Arc::clone(&records);
        let mut computer = Computer::without_models(None);
        let bridge = Mutex::new(bridge);
        computer.replies = Some(Arc::new(move |message| {
            if message["op"] == "catalog.list" {
                return Some(Reply::Response(aft_base::subc_fake::catalog_reply(
                    message,
                    1,
                    &json!([{
                        "module_id":"synapse", "module_version":"0.1.13", "roles":[{"role":"management_surface",
                            "operations":[{"name":CATALOG,"kind":"query"},{"name":LAYOUT,"kind":"query"},{"name":READ,"kind":"query"}],
                            "config_schema":{"type":"object"},"observability":[],"identity_scope":[]}],"control_ops":[]
                    }]),
                )));
            }
            let method = message["method"].as_str()?;
            if !matches!(method, CATALOG | LAYOUT | READ) {
                return None;
            }
            let phase = log.lock().unwrap().phase.clone();
            let start = Instant::now();
            let params = &message["params"];
            let reply = match bridge.lock().unwrap().as_mut() {
                Some(bridge) => bridge.ask(method, params),
                None => fake_reply(method, params),
            };
            let elapsed = start.elapsed();
            let mut log = log.lock().unwrap();
            let number = log.records.len() + 1;
            let mut record = Record {
                method: method.into(),
                elapsed,
                file: None,
                problem: None,
            };
            let response = match reply {
                Ok(reply) => {
                    if let Some((dir, phase)) = phase {
                        let filename = format!("{phase}-{number:04}-{method}.json");
                        let stored = serde_json::to_vec_pretty(&reply)
                            .map_err(std::io::Error::other)
                            .and_then(|bytes| fs::write(dir.join(&filename), bytes));
                        match stored {
                            Ok(()) => record.file = Some(filename),
                            Err(error) => record.problem = Some(format!("saving reply: {error}")),
                        }
                    }
                    if reply.get("result").is_some() || reply.get("error").is_some() {
                        reply
                    } else {
                        json!({"result": reply})
                    }
                }
                Err(error) => {
                    eprintln!("{method}: {error}");
                    record.problem = Some(error.to_string());
                    json!({"error":{"code":"unavailable","message":error.to_string()}})
                }
            };
            log.records.push(record);
            Some(Reply::Response(response))
        }));
        Ok(Self {
            daemon: Daemon::with_local_computer(computer),
            records,
        })
    }

    pub fn phase(&self, dir: &Path, label: String) -> usize {
        let mut log = self.records.lock().unwrap();
        log.phase = Some((dir.to_owned(), label));
        log.records.len()
    }

    pub fn since(&self, start: usize) -> Vec<Record> {
        self.records.lock().unwrap().records[start..].to_vec()
    }
}

fn fake_reply(method: &str, params: &Value) -> Result<Value> {
    if method == CATALOG {
        if params != &json!({"task":"read_page","runnable_here":true,"include_preview":true}) {
            return Err(format!("unexpected catalog parameters: {params}").into());
        }
        return Ok(
            json!({"result":{"models":[{"task":"read_page","install_state":"installed",
            "backends":[{"backend":"metal","runnable":true,"installed":true,"lane_id":"trial-fake","fingerprint":FINGERPRINT}]}]}}),
        );
    }
    if params["model"] != "trial-fake"
        || params["image"]["mime"] != "image/png"
        || params["deadline_ms"].as_u64().unwrap_or(0) == 0
    {
        return Err("expected a PNG, selected model and a deadline".into());
    }
    let data = params["image"]["data"].as_str().ok_or("missing PNG data")?;
    let header = STANDARD.decode(data.get(..32).ok_or("short PNG")?)?;
    if !header.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return Err("bad PNG header".into());
    }
    let width = u32::from_be_bytes(header[16..20].try_into()?);
    let height = u32::from_be_bytes(header[20..24].try_into()?);
    let image = json!({"width":width,"height":height});
    match method {
        // The synthetic test pages leave this corner blank, so the invented
        // table doesn't replace any numbers from the first reading.
        LAYOUT => Ok(json!({"result":{"module_generation":1,"image":image,
            "blocks":[{"kind":"table","box":[width - width/4,height - height/4,width,height],"score":0.99}]}})),
        READ if params["task"] == "table" => Ok(json!({"result":{"module_generation":1,
            "fingerprint":FINGERPRINT,"image":image,"finish":"complete","empty":false,
            "text":format!("<table><tr><th>Item</th><th>Color</th></tr><tr><td>{FAKE_WORD}</td><td>Gold</td></tr></table>")}})),
        _ => Err("expected a table read".into()),
    }
}

struct Bridge {
    child: Child,
    requests: Option<mpsc::Sender<Value>>,
    replies: mpsc::Receiver<Result<Value>>,
}

impl Bridge {
    fn start(kit: &Path, scratch: &Path) -> Result<Self> {
        eprintln!(
            "Preparing engine in {} (first run downloads the model)",
            scratch.display()
        );
        let mut child = Command::new("python3")
            .args(["-B", "-u", "-c", include_str!("engine_bridge.py")])
            .arg(kit)
            .arg(scratch)
            .env("PYTHONUTF8", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (send, requests) = mpsc::channel::<Value>();
        let (respond, replies) = mpsc::channel();
        thread::spawn(move || {
            let ready = read_json(&mut output);
            let ok = ready.is_ok();
            let _ = respond.send(ready);
            if !ok {
                return;
            }
            for request in requests {
                let reply = (|| {
                    serde_json::to_writer(&mut input, &request)?;
                    input.write_all(b"\n")?;
                    input.flush()?;
                    read_json(&mut output)
                })();
                let ok = reply.is_ok();
                if respond.send(reply).is_err() || !ok {
                    break;
                }
            }
        });
        let mut bridge = Self {
            child,
            requests: Some(send),
            replies,
        };
        let ready = bridge.receive(Duration::from_secs(30 * 60))?;
        if ready["ready"] != true {
            return Err("kit bridge did not report readiness".into());
        }
        Ok(bridge)
    }

    fn ask(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.requests
            .as_ref()
            .ok_or("kit bridge has stopped")?
            .send(json!({"method":method,"params":params}))?;
        // Give the host time to send its refusal at the requested deadline.
        // No retries here: the page reader owns backoff and retry behavior.
        let ms = params["deadline_ms"].as_u64().unwrap_or(10_000).min(90_000);
        self.receive(Duration::from_millis(ms + 2_000))
    }

    fn receive(&mut self, timeout: Duration) -> Result<Value> {
        match self.replies.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(error) => {
                self.requests.take();
                return Err(format!("kit bridge did not reply within {timeout:?}: {error}").into());
            }
        }
    }
}

fn read_json(output: &mut impl BufRead) -> Result<Value> {
    let mut line = Vec::new();
    if output.read_until(b'\n', &mut line)? == 0 {
        return Err("kit bridge closed stdout".into());
    }
    Ok(serde_json::from_slice(&line)?)
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // EOF lets the Python context manager stop its engine. Bound the wait
        // in case the host stopped consuming requests or never finishes ready().
        self.requests.take();
        let stop = Instant::now() + Duration::from_secs(3);
        while Instant::now() < stop {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const VERSION: &str = "0.39.0";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub async fn run(connection: PathBuf, upstream: SocketAddr) -> Result<()> {
    if !upstream.ip().is_loopback() {
        return Err("only a loopback engine is supported".into());
    }
    let front = TcpListener::bind("127.0.0.1:0").await?;
    let key = [0x42; subc_transport::KEY_LEN];
    let daemon_id = [0x24; subc_transport::DAEMON_ID_LEN];
    connection_file::write_atomic(
        &connection,
        &ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: front.local_addr()?.port(),
            }],
            key: key.to_vec(),
            daemon_id,
            pid: std::process::id(),
            daemon_ver: VERSION.into(),
        },
    )?;
    loop {
        let (mut client, _) = front.accept().await?;
        tokio::spawn(async move {
            let _ = session(&mut client, &key, &daemon_id, upstream).await;
        });
    }
}

async fn session(
    client: &mut TcpStream,
    key: &[u8],
    daemon_id: &[u8; subc_transport::DAEMON_ID_LEN],
    upstream: SocketAddr,
) -> Result<()> {
    subc_transport::authenticate_server(client, key, daemon_id, VERSION, Duration::from_secs(30))
        .await?;
    while let Some(request) = aft_base::subc_fake::read_frame(client).await? {
        let body: Value = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(_) => break,
        };
        let response = match body["op"].as_str() {
            Some("route.open") => json!({"op":"route.open","route_channel":7,"route_epoch":1}),
            _ if body["module_id"].as_str() == Some("synapse") && body.get("method").is_none() => {
                aft_base::subc_fake::catalog_reply(
                    &body,
                    1,
                    &json!([{
                        "module_id":"synapse","module_version":"1","roles":[{"role":"management_surface",
                        "operations":[{"name":"models.list","kind":"query"},{"name":"models.catalog","kind":"query"},
                            {"name":"embed.query","kind":"query"},{"name":"embed.batch","kind":"query"}],
                        "config_schema":{"type":"object"},"observability":[],"identity_scope":[]}],"control_ops":[]
                    }]),
                )
            }
            _ => forward(upstream, &body).await.unwrap_or_else(
                |_| json!({"error":{"code":"unavailable","message":"engine fixture unavailable"}}),
            ),
        };
        let frame = Frame::build_with_version(
            request.header.ver,
            FrameType::Response,
            Flags::new(false, Priority::Interactive, false),
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            serde_json::to_vec(&response)?,
        )?;
        subc_transport::write_frame(client, &frame).await?;
    }
    Ok(())
}

async fn forward(upstream: SocketAddr, request: &Value) -> Result<Value> {
    let stream = TcpStream::connect(upstream).await?;
    let (read, mut write) = stream.into_split();
    let mut payload = serde_json::to_vec(request)?;
    payload.push(b'\n');
    write.write_all(&payload).await?;
    let mut line = Vec::new();
    BufReader::new(read).read_until(b'\n', &mut line).await?;
    Ok(serde_json::from_slice(&line)?)
}

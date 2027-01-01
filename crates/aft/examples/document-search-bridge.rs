//! Loopback fixture for measuring public AFT search against a local engine.
//! The bridge carries the real JSON requests without recording their text.

#[cfg(not(feature = "test-hooks"))]
fn main() {
    eprintln!("document-search-bridge requires --features test-hooks");
}

#[cfg(feature = "test-hooks")]
#[path = "document_search_bridge/serve.rs"]
mod serve;

#[cfg(feature = "test-hooks")]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut args = std::env::args_os().skip(1);
    let connection = args.next().ok_or("missing connection file")?.into();
    let upstream = args.next().ok_or("missing engine address")?;
    let upstream = upstream.to_str().ok_or("invalid address")?.parse()?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve::run(connection, upstream))
}

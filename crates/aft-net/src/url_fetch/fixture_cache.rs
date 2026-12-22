use super::*;

/// Convert an HTML fixture with the production converter and cache it without
/// contacting the origin or running a local HTTP server.
pub fn seed_html(storage_dir: &Path, url: &str, html: &[u8]) {
    let base = Url::parse(url).unwrap();
    let (markdown, target) = convert_html_body_to_markdown(html, url, &base).unwrap();
    let hash = hash_url(url);
    let path = content_path(storage_dir, &hash, ".md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, markdown).unwrap();
    let metadata = CacheMeta {
        format_version: URL_CACHE_FORMAT,
        url: url.to_string(),
        content_type: CONVERTED_MARKDOWN_CONTENT_TYPE.to_string(),
        response_content_type: Some("text/html; charset=utf-8".into()),
        extension: ".md".into(),
        html_converted: Some(true),
        html_refresh_target: target.map(String::from),
        fetched_at: now_ms(),
        download_truncated: false,
        downloaded_bytes: html.len(),
        total_bytes: Some(html.len() as u64),
    };
    std::fs::write(
        meta_path(storage_dir, &hash),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
}

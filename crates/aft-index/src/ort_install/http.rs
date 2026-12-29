use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, LOCATION, RANGE,
};
use reqwest::{Client, Response, StatusCode, Url};

use super::{invalid, private_file};

const MAX_PACKAGE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_REDIRECTS: usize = 20;

pub(super) fn client() -> io::Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .connect_timeout(Duration::from_secs(5))
        .proxy(aft_base::outbound_proxy::for_reqwest())
        .use_preconfigured_tls(aft_base::platform_tls::client_config().map_err(io::Error::other)?)
        .user_agent("aft-ort-install")
        .build()
        .map_err(http_error)
}

fn http_error(error: reqwest::Error) -> io::Error {
    // Neither the URL nor the source chain belongs in logs: proxies and
    // redirected URLs may carry credentials.
    if error.is_timeout() {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "ONNX Runtime HTTP request timed out",
        )
    } else {
        io::Error::other("ONNX Runtime HTTP request failed")
    }
}

pub(super) struct Package<'a> {
    pub client: &'a Client,
    pub url: Url,
    pub fallback: &'a Path,
    pub total: u64,
    pub received: u64,
    pub full: Option<File>,
}

impl Package<'_> {
    async fn request(&self, range: String) -> io::Result<Response> {
        let mut url = self.url.clone();
        for redirects in 0..=MAX_REDIRECTS {
            let response = self
                .client
                .get(url.clone())
                .header(RANGE, &range)
                .header(ACCEPT_ENCODING, "identity")
                .send()
                .await
                .map_err(http_error)?;
            let Some(location) = response
                .headers()
                .get(LOCATION)
                .filter(|_| matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308))
            else {
                return Ok(response);
            };
            if redirects == MAX_REDIRECTS {
                break;
            }
            url = location
                .to_str()
                .ok()
                .and_then(|location| url.join(location).ok())
                .filter(|target| {
                    target.scheme() == self.url.scheme()
                        && target.username().is_empty()
                        && target.password().is_none()
                })
                .ok_or_else(|| invalid("unexpected ONNX Runtime redirect"))?;
        }
        Err(invalid("too many ONNX Runtime redirects"))
    }

    pub async fn range(&mut self, start: Option<u64>, count: u64) -> io::Result<Vec<u8>> {
        if self.full.is_none() {
            let range = match start {
                Some(start) => format!("bytes={start}-{}", start + count - 1),
                None => format!("bytes=-{count}"),
            };
            let response = self.request(range).await?;
            if response
                .headers()
                .get(CONTENT_ENCODING)
                .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
            {
                return Err(invalid("unexpected ONNX Runtime Content-Encoding"));
            }
            match response.status() {
                StatusCode::PARTIAL_CONTENT => {
                    let (first, last, total) = response
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|value| value.to_str().ok())
                        .and_then(content_range)
                        .ok_or_else(|| invalid("invalid ONNX Runtime Content-Range"))?;
                    let bounds = range_bounds(start, count, total)?;
                    if (first, last) != bounds || (self.total != 0 && self.total != total) {
                        return Err(invalid("ONNX Runtime Content-Range does not match request"));
                    }
                    self.total = total;
                    let len = last - first + 1;
                    let mut data = Vec::with_capacity(len as usize);
                    self.received += read_body(response, len, Some(len), &mut data).await?;
                    return Ok(data);
                }
                StatusCode::OK => {
                    let mut file = private_file(self.fallback, true)?;
                    let expected = (self.total != 0).then_some(self.total);
                    self.total =
                        read_body(response, MAX_PACKAGE_BYTES, expected, &mut file).await?;
                    self.received += self.total;
                    self.full = Some(file);
                }
                status => {
                    return Err(io::Error::other(format!(
                        "ONNX Runtime download returned HTTP {}",
                        status.as_u16()
                    )))
                }
            }
        }
        let (first, last) = range_bounds(start, count, self.total)?;
        let file = self.full.as_mut().expect("full package was spooled");
        let mut data = vec![0; (last - first + 1) as usize];
        file.seek(SeekFrom::Start(first))?;
        file.read_exact(&mut data)?;
        Ok(data)
    }
}

fn decimal(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (interval, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = interval.split_once('-')?;
    let total = decimal(total)?;
    (total > 0 && total < u64::from(u32::MAX)).then_some((decimal(first)?, decimal(last)?, total))
}

fn range_bounds(start: Option<u64>, count: u64, total: u64) -> io::Result<(u64, u64)> {
    let first = start.unwrap_or_else(|| total.saturating_sub(count));
    let end = start.map_or(Some(total), |first| first.checked_add(count));
    match end {
        Some(end) if first < end && end <= total => Ok((first, end - 1)),
        _ => Err(invalid("ZIP range lies outside the package")),
    }
}

async fn read_body(
    mut response: Response,
    cap: u64,
    mut expected: Option<u64>,
    mut writer: impl Write,
) -> io::Result<u64> {
    if let Some(length) = response.headers().get(CONTENT_LENGTH) {
        let length = length
            .to_str()
            .ok()
            .and_then(decimal)
            .ok_or_else(|| invalid("invalid ONNX Runtime Content-Length"))?;
        if expected.is_some_and(|expected| expected != length) {
            return Err(invalid(
                "ONNX Runtime Content-Length does not match request",
            ));
        }
        expected = Some(length);
    }
    let limit = expected.unwrap_or(cap);
    if limit > cap {
        return Err(invalid("ONNX Runtime response exceeds its byte limit"));
    }
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.map_err(http_error)? {
        size += chunk.len() as u64;
        if size > limit {
            return Err(invalid("ONNX Runtime response exceeds its byte limit"));
        }
        writer.write_all(&chunk)?;
    }
    if expected.is_some_and(|len| size != len) {
        return Err(invalid("short ONNX Runtime response"));
    }
    Ok(size)
}

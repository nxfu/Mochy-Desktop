use super::stream::StreamBuffer;
use mochy_core::dash::{self, Manifest, Part};
use reqwest::{Client, Response, StatusCode};
use std::sync::Arc;
use std::time::Duration;

const MANIFEST_LIMIT: usize = 4 * 1024 * 1024;
const PART_LIMIT: usize = 32 * 1024 * 1024;
const TRACK_LIMIT: u64 = 512 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const EXPIRED: &str =
    "The streaming link expired or access was denied. Retry to request a new link.";

struct DownloadError {
    detail: String,
    expired: bool,
}

pub fn is_manifest(response: &Response) -> bool {
    response
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/dash+xml"))
}

async fn body(
    mut response: Response,
    limit: usize,
    buffer: &Arc<StreamBuffer>,
) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    while !buffer.dropped() {
        let chunk = response
            .chunk()
            .await
            .map_err(|_| "response body interrupted")?;
        let Some(chunk) = chunk else { return Ok(data) };
        if chunk.len() > limit - data.len() {
            return Err("response exceeds size limit".into());
        }
        data.extend_from_slice(&chunk);
    }
    Err("playback cancelled".into())
}

pub async fn manifest(
    http: &Client,
    url: &str,
    buffer: &Arc<StreamBuffer>,
    prefer_atmos: bool,
) -> Result<Manifest, String> {
    let response = http
        .get(url)
        .header("Accept", "application/dash+xml, */*")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_| "manifest request failed")?;
    read_manifest(response, buffer, prefer_atmos).await
}

pub async fn read_manifest(
    response: Response,
    buffer: &Arc<StreamBuffer>,
    prefer_atmos: bool,
) -> Result<Manifest, String> {
    if !response.status().is_success() {
        return Err(format!("manifest HTTP {}", response.status().as_u16()));
    }
    let base = response.url().clone();
    let data = body(response, MANIFEST_LIMIT, buffer).await?;
    let xml = std::str::from_utf8(&data).map_err(|_| "manifest is not UTF-8")?;
    dash::parse_with_atmos_preference(xml.trim_start_matches('\u{feff}'), &base, prefer_atmos)
        .ok_or_else(|| "unsupported or invalid manifest".into())
}

async fn fetch(http: &Client, part: &Part, buffer: &Arc<StreamBuffer>) -> Result<Vec<u8>, String> {
    let mut request = http.get(part.url.clone()).timeout(REQUEST_TIMEOUT);
    let range = part.range.map(|(start, end)| format!("{start}-{end}"));
    if let Some(range) = &range {
        request = request
            .header("Range", format!("bytes={range}"))
            .header("Accept-Encoding", "identity");
    }
    let response = request.send().await.map_err(|_| "segment request failed")?;
    if !response.status().is_success() {
        return Err(format!("segment HTTP {}", response.status().as_u16()));
    }
    if let Some(range) = &range {
        let received = response
            .headers()
            .get("content-range")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.strip_prefix("bytes "))
            .and_then(|s| s.split_once('/'))
            .map(|(range, _)| range);
        if response.status() != StatusCode::PARTIAL_CONTENT || received != Some(range.as_str()) {
            return Err("unexpected segment byte range".into());
        }
    } else if response.status() != StatusCode::OK {
        return Err("unexpected partial segment".into());
    }
    let content_length = response.content_length();
    let data = body(response, PART_LIMIT, buffer).await?;
    let expected = part
        .range
        .and_then(|(start, end)| (end - start).checked_add(1))
        .or(content_length);
    if data.is_empty() || expected.is_some_and(|n| n != data.len() as u64) {
        return Err("incomplete segment".into());
    }
    Ok(data)
}

pub async fn download(http: Client, plan: Result<Manifest, String>, buffer: Arc<StreamBuffer>) {
    buffer.mark_fragmented();
    let result = download_parts(&http, plan, &buffer).await;
    match result {
        Ok(()) => buffer.finish(true),
        Err(error) => {
            if !buffer.dropped() {
                crate::diag::log(&format!("DASH playback failed: {}", error.detail));
            }
            buffer.finish_with_error(false, error.expired.then_some(EXPIRED));
        }
    }
}

async fn download_parts(
    http: &Client,
    plan: Result<Manifest, String>,
    buffer: &Arc<StreamBuffer>,
) -> Result<(), DownloadError> {
    let plan = plan.map_err(|detail| DownloadError {
        expired: expired(&detail),
        detail,
    })?;
    crate::diag::log(&format!(
        "DASH audio opened with {} media segments",
        plan.parts.len() - 1
    ));
    for (index, part) in plan.parts.iter().enumerate() {
        let mut result = Err("playback cancelled".into());
        for attempt in 0..3 {
            if buffer.dropped() || Arc::strong_count(buffer) == 1 {
                return Err(DownloadError {
                    detail: "playback cancelled".into(),
                    expired: false,
                });
            }
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(250 * attempt)).await;
            }
            result = fetch(http, part, buffer).await;
            match &result {
                Ok(_) => break,
                Err(error) if expired(error) => break,
                Err(_) => {}
            }
        }
        // Publish a complete fragment once so retries cannot duplicate partial data.
        let data = result.map_err(|reason| DownloadError {
            expired: expired(&reason),
            detail: format!("part {index}: {reason}"),
        })?;
        if buffer.len() + data.len() as u64 > TRACK_LIMIT {
            return Err(DownloadError {
                detail: "track exceeds size limit".into(),
                expired: false,
            });
        }
        buffer.push(&data);
    }
    Ok(())
}

fn expired(reason: &str) -> bool {
    matches!(
        reason,
        "segment HTTP 401"
            | "segment HTTP 403"
            | "segment HTTP 410"
            | "manifest HTTP 401"
            | "manifest HTTP 403"
            | "manifest HTTP 410"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn extensionless_manifest_and_range_validation() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/audio", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let xml = r#"<MPD><Period><AdaptationSet mimeType="audio/mp4"><Representation>
                <BaseURL>media</BaseURL><SegmentList><Initialization range="0-2"/>
                <SegmentURL mediaRange="3-5"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#;
            for (path, headers, body) in [
                (
                    "/audio",
                    "200 OK\r\nContent-Type: application/dash+xml; charset=utf-8",
                    xml,
                ),
                (
                    "/media",
                    "206 Partial Content\r\nContent-Range: bytes 0-2/6",
                    "abc",
                ),
                ("/media", "200 OK", "abcdef"),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
                let mut lines = BufReader::new(&socket).lines();
                assert!(lines
                    .next()
                    .unwrap()
                    .unwrap()
                    .starts_with(&format!("GET {path} ")));
                let headers_in: Vec<_> = lines
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect();
                if path == "/media" {
                    assert!(headers_in
                        .iter()
                        .any(|line| line.starts_with("range: bytes=")));
                }
                write!(
                    socket,
                    "HTTP/1.1 {headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let http = Client::builder().no_proxy().build().unwrap();
            let buffer = StreamBuffer::new();
            let response = http.get(url).timeout(REQUEST_TIMEOUT).send().await.unwrap();
            assert!(is_manifest(&response));
            let plan = read_manifest(response, &buffer, false).await.unwrap();
            assert_eq!(fetch(&http, &plan.parts[0], &buffer).await.unwrap(), b"abc");
            assert_eq!(
                fetch(&http, &plan.parts[1], &buffer).await.unwrap_err(),
                "unexpected segment byte range"
            );
            assert_eq!(buffer.len(), 0);
        });
        server.join().unwrap();
    }
}

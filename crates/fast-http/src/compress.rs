//! Opt-in dynamic HTTP gzip response compression (`SPIN_FAST_HTTP_COMPRESS=1`).
//!
//! Negotiates `gzip` from the incoming `Accept-Encoding` header for buffered
//! dynamic responses (SSR HTML, JSON, JS, CSS, SVG, Wasm) when `Content-Encoding`
//! is absent and the body exceeds [`MIN_COMPRESS_BYTES`]. Disabled by default so
//! stateless benchmarks and CDN-fronted deployments pay zero overhead.

use std::io::Write;

use flate2::Compression;
use flate2::write::GzEncoder;

/// Minimum response body size in bytes to consider for dynamic compression.
pub(crate) const MIN_COMPRESS_BYTES: usize = 1024;

/// Returns true if `Accept-Encoding` in `request_headers` accepts `gzip`.
///
/// Respects `q=0` refusals and wildcard `*` fallbacks.
pub(crate) fn accepts_gzip(request_headers: &[u8]) -> bool {
    let mut gzip_q: Option<u16> = None;
    let mut star_q: Option<u16> = None;

    for line in request_headers.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = memchr::memchr(b':', line) else {
            continue;
        };
        if !line[..colon].eq_ignore_ascii_case(b"accept-encoding") {
            continue;
        }
        let Ok(value) = std::str::from_utf8(&line[colon + 1..]) else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let token = parts.next().unwrap_or("").trim();
            if token.is_empty() {
                continue;
            }
            let mut q: u16 = 1000;
            for param in parts {
                let param = param.trim();
                if let Some(raw_q) = param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                    && let Some(parsed) = parse_qvalue(raw_q.trim())
                {
                    q = parsed;
                }
            }
            if token.eq_ignore_ascii_case("gzip") || token.eq_ignore_ascii_case("x-gzip") {
                gzip_q = Some(q);
            } else if token == "*" {
                star_q = Some(q);
            }
        }
    }

    gzip_q.or(star_q).unwrap_or(0) > 0
}

fn parse_qvalue(raw: &str) -> Option<u16> {
    let val: f32 = raw.parse().ok()?;
    if !(0.0..=1.0).contains(&val) {
        return None;
    }
    Some((val * 1000.0).round() as u16)
}

/// Returns true if `content_type` (without parameters) is a compressible MIME type.
pub(crate) fn is_compressible_type(content_type: &[u8]) -> bool {
    let Ok(ct) = std::str::from_utf8(content_type) else {
        return false;
    };
    let mime = ct.split(';').next().unwrap_or("").trim();
    if mime.is_empty() {
        return false;
    }
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/javascript"
                | "application/x-javascript"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/rss+xml"
                | "application/atom+xml"
                | "application/wasm"
                | "image/svg+xml"
        )
}

/// Compresses an HTTP/1.1 wire response in `wbuf` with gzip in-place if eligible.
pub(crate) fn maybe_compress_http1_response(
    method: &[u8],
    request_headers: &[u8],
    wbuf: &mut Vec<u8>,
) {
    if method.eq_ignore_ascii_case(b"HEAD") {
        return;
    }
    let Some(head_end) = memchr::memmem::find(wbuf, b"\r\n\r\n") else {
        return;
    };
    let body_start = head_end + 4;
    let body = &wbuf[body_start..];
    if body.len() < MIN_COMPRESS_BYTES {
        return;
    }

    let head = &wbuf[..head_end];
    let Some(status_end) = memchr::memmem::find(head, b"\r\n") else {
        return;
    };
    let status_line = &head[..status_end];
    // Skip 1xx, 204, 206 Partial Content, and 304 responses.
    if let Some(sp) = memchr::memchr(b' ', status_line) {
        let code_bytes = &status_line[sp + 1..];
        if code_bytes.starts_with(b"1")
            || code_bytes.starts_with(b"204")
            || code_bytes.starts_with(b"206")
            || code_bytes.starts_with(b"304")
        {
            return;
        }
    }

    let mut compressible = false;
    let mut has_vary_accept_encoding = false;
    let mut cursor = status_end + 2;
    while cursor < head.len() {
        let rem = &head[cursor..];
        let line_len = memchr::memmem::find(rem, b"\r\n").unwrap_or(rem.len());
        let line = &rem[..line_len];
        cursor += line_len + 2;
        let Some(colon) = memchr::memchr(b':', line) else {
            continue;
        };
        let name = &line[..colon];
        let val = line[colon + 1..].trim_ascii();
        if name.eq_ignore_ascii_case(b"content-encoding")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"content-range")
        {
            return;
        }
        if name.eq_ignore_ascii_case(b"content-type") {
            compressible = is_compressible_type(val);
        } else if name.eq_ignore_ascii_case(b"vary")
            && let Ok(s) = std::str::from_utf8(val)
            && s.split(',').any(|p| {
                let t = p.trim();
                t.eq_ignore_ascii_case("accept-encoding") || t == "*"
            })
        {
            has_vary_accept_encoding = true;
        }
    }

    if !compressible {
        return;
    }

    if !accepts_gzip(request_headers) {
        if !has_vary_accept_encoding {
            let mut rebuilt = Vec::with_capacity(wbuf.len() + 24);
            rebuilt.extend_from_slice(&wbuf[..head_end]);
            rebuilt.extend_from_slice(b"\r\nvary: accept-encoding\r\n\r\n");
            rebuilt.extend_from_slice(&wbuf[body_start..]);
            *wbuf = rebuilt;
        }
        return;
    }

    let mut encoder = GzEncoder::new(Vec::with_capacity(body.len() / 2), Compression::fast());
    if encoder.write_all(body).is_err() {
        return;
    }
    let Ok(compressed) = encoder.finish() else {
        return;
    };
    if compressed.len() >= body.len() {
        return;
    }

    let mut rebuilt = Vec::with_capacity(head.len() + 64 + compressed.len());
    rebuilt.extend_from_slice(status_line);
    rebuilt.extend_from_slice(b"\r\n");

    let mut cursor = status_end + 2;
    while cursor < head.len() {
        let rem = &head[cursor..];
        let line_len = memchr::memmem::find(rem, b"\r\n").unwrap_or(rem.len());
        let line = &rem[..line_len];
        cursor += line_len + 2;
        if let Some(colon) = memchr::memchr(b':', line) {
            let name = &line[..colon];
            if name.eq_ignore_ascii_case(b"content-length") {
                continue;
            }
            // RFC 9110 §8.8.3: weaken strong ETags when changing the representation encoding.
            if name.eq_ignore_ascii_case(b"etag") {
                let val = line[colon + 1..].trim_ascii();
                if val.starts_with(b"\"") {
                    rebuilt.extend_from_slice(name);
                    rebuilt.extend_from_slice(b": W/");
                    rebuilt.extend_from_slice(val);
                    rebuilt.extend_from_slice(b"\r\n");
                    continue;
                }
            }
        }
        rebuilt.extend_from_slice(line);
        rebuilt.extend_from_slice(b"\r\n");
    }

    rebuilt.extend_from_slice(b"content-encoding: gzip\r\n");
    if !has_vary_accept_encoding {
        rebuilt.extend_from_slice(b"vary: accept-encoding\r\n");
    }
    let _ = write!(rebuilt, "content-length: {}\r\n\r\n", compressed.len());
    rebuilt.extend_from_slice(&compressed);
    *wbuf = rebuilt;
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use flate2::read::GzDecoder;

    use super::*;

    #[test]
    fn negotiates_gzip_and_respects_q0() {
        assert!(accepts_gzip(
            b"Host: example.com\r\nAccept-Encoding: br, gzip"
        ));
        assert!(accepts_gzip(b"Accept-Encoding: x-gzip;q=0.5"));
        assert!(accepts_gzip(b"Accept-Encoding: *"));
        assert!(!accepts_gzip(b"Accept-Encoding: br"));
        assert!(!accepts_gzip(b"Accept-Encoding: gzip;q=0, *;q=1"));
        assert!(!accepts_gzip(b"Host: example.com"));
    }

    #[test]
    fn compresses_large_html_and_roundtrips() {
        let body = format!("<html><body>{}</body></html>", "hello world ".repeat(200));
        let mut wbuf = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes();

        maybe_compress_http1_response(b"GET", b"Accept-Encoding: gzip", &mut wbuf);

        let head_end = memchr::memmem::find(&wbuf, b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&wbuf[..head_end]).unwrap();
        assert!(head.contains("content-encoding: gzip"));
        assert!(head.contains("vary: accept-encoding"));

        let mut dec = GzDecoder::new(&wbuf[head_end + 4..]);
        let mut out = String::new();
        dec.read_to_string(&mut out).unwrap();
        assert_eq!(out, body);
    }

    #[test]
    fn skips_small_or_non_compressible_or_head() {
        let small =
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 5\r\n\r\nhello";
        let mut wbuf = small.to_vec();
        maybe_compress_http1_response(b"GET", b"Accept-Encoding: gzip", &mut wbuf);
        assert_eq!(wbuf, small);

        let png_body = vec![0x89u8; 2048];
        let mut png_resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\n\r\n",
            png_body.len()
        )
        .into_bytes();
        png_resp.extend_from_slice(&png_body);
        let orig = png_resp.clone();
        maybe_compress_http1_response(b"GET", b"Accept-Encoding: gzip", &mut png_resp);
        assert_eq!(png_resp, orig);
    }

    #[test]
    fn adds_vary_when_client_omits_gzip_skips_206_and_weakens_strong_etag() {
        let body = "hello world ".repeat(200);

        // 1. Identity response still gets Vary: accept-encoding for shared caches.
        let mut no_gzip = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes();
        maybe_compress_http1_response(b"GET", b"Host: example.com", &mut no_gzip);
        let head_end = memchr::memmem::find(&no_gzip, b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&no_gzip[..head_end]).unwrap();
        assert!(!head.contains("content-encoding: gzip"));
        assert!(head.contains("vary: accept-encoding"));
        assert_eq!(&no_gzip[head_end + 4..], body.as_bytes());

        // 2. 206 Partial Content / Content-Range is never compressed.
        let mut partial = format!(
            "HTTP/1.1 206 Partial Content\r\ncontent-type: text/plain\r\ncontent-range: bytes 0-{}/{}\r\ncontent-length: {}\r\n\r\n{}",
            body.len() - 1,
            body.len() * 2,
            body.len(),
            body
        )
        .into_bytes();
        let orig_partial = partial.clone();
        maybe_compress_http1_response(b"GET", b"Accept-Encoding: gzip", &mut partial);
        assert_eq!(partial, orig_partial);

        // 3. Strong ETag is weakened to W/"..." when gzip-encoded.
        let mut with_etag = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\netag: \"abc123\"\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes();
        maybe_compress_http1_response(b"GET", b"Accept-Encoding: gzip", &mut with_etag);
        let head_end = memchr::memmem::find(&with_etag, b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&with_etag[..head_end]).unwrap();
        assert!(head.contains("content-encoding: gzip"));
        assert!(head.contains("etag: W/\"abc123\""));
    }
}

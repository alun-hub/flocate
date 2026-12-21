use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

pub(super) const MAX_HTTP_HEADER_BYTES: u64 = 16 * 1024;
pub(super) const SESSION_COOKIE_NAME: &str = "flocate_session";

pub(super) struct HttpRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) body: String,
}

pub(super) enum ParseOutcome {
    Empty,
    Request(HttpRequest),
    BadRequest,
    TooLarge,
}

pub(super) fn parse_http_request(stream: &mut TcpStream) -> std::io::Result<ParseOutcome> {
    let mut reader = BufReader::new(stream.try_clone()?.take(MAX_HTTP_HEADER_BYTES));
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(ParseOutcome::Empty);
    }
    if !request_line.ends_with('\n') {
        return Ok(ParseOutcome::TooLarge);
    }

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(ParseOutcome::BadRequest);
    };
    let Some(target) = parts.next() else {
        return Ok(ParseOutcome::BadRequest);
    };
    if parts.next().is_none() {
        return Ok(ParseOutcome::BadRequest);
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };

    let mut headers = HashMap::new();
    let mut line = String::new();
    let mut header_count = 0usize;
    let mut saw_header_end = false;
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            saw_header_end = true;
            break;
        }
        if !line.ends_with('\n') {
            return Ok(ParseOutcome::TooLarge);
        }
        header_count += 1;
        if header_count > 64 {
            return Ok(ParseOutcome::TooLarge);
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            // Reject duplicate Host headers to prevent Host header confusion.
            if key == "host" && headers.contains_key("host") {
                return Ok(ParseOutcome::BadRequest);
            }
            headers.insert(key, v.trim().to_string());
        } else {
            return Ok(ParseOutcome::BadRequest);
        }
    }

    if !saw_header_end {
        if reader.get_ref().limit() == 0 {
            return Ok(ParseOutcome::TooLarge);
        }
        return Ok(ParseOutcome::BadRequest);
    }

    // Read small request body if present (e.g. `POST /auth` form body).
    let mut body = String::new();
    if let Some(cl) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        let to_read = cl.min(4096);
        let mut buf = vec![0u8; to_read];
        if reader.read_exact(&mut buf).is_ok() {
            body = String::from_utf8_lossy(&buf).into_owned();
        }
    }

    Ok(ParseOutcome::Request(HttpRequest {
        method: method.to_string(),
        path,
        query,
        headers,
        body,
    }))
}

pub(super) fn write_unauthorized_json(stream: &mut TcpStream) -> std::io::Result<()> {
    write_response(
        stream,
        "401 Unauthorized",
        "application/json; charset=utf-8",
        br#"{"error":"Authentication required"}"#,
    )
}

pub(super) fn write_auth_redirect(stream: &mut TcpStream, token: &str) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 302 Found\r\n\
         Location: /\r\n\
         Set-Cookie: {SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/\r\n\
         Content-Length: 0\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes())?;
    stream.flush()
}

pub(super) fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; font-src 'self'; form-action 'self'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

pub(super) fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        if let Some(end) = host.find(']') {
            return &host[..=end];
        }
        return host;
    }
    match host.split_once(':') {
        Some((h, _)) => h,
        None => host,
    }
}

pub fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        map.insert(k, v);
    }
    map
}

/// The value of a parameter as it is, also when it is not valid text.
pub(super) fn query_param_bytes(query: &str, key: &str) -> Option<Vec<u8>> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| percent_decode_bytes(v))
}

/// Keeps `/`, so that paths stay readable in the address of the page.
pub(crate) fn percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(input)).into_owned()
}

pub(crate) fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

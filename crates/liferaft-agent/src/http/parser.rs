use crate::http::routes::{api_error, api_error_details};
use std::collections::HashMap;
use std::io::Read;

pub(crate) const MAX_CONCURRENT_API_CONNS: usize = 16;
pub(crate) const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug, Default)]
pub(crate) struct HttpRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadRequestError {
    Closed,
    HeadersTooLarge,
    PayloadTooLarge {
        content_length: usize,
        max_bytes: usize,
    },
    InvalidRequest(String),
}

impl ReadRequestError {
    pub(crate) fn to_http_response(&self) -> Option<(&'static str, String)> {
        match self {
            ReadRequestError::Closed => None,
            ReadRequestError::HeadersTooLarge => Some((
                "HTTP/1.1 431 Request Header Fields Too Large",
                api_error_details(
                    "headers_too_large",
                    format!(
                        "HTTP request headers exceed maximum size of {MAX_HTTP_HEADER_BYTES} bytes"
                    ),
                    serde_json::json!({ "maxHeaderBytes": MAX_HTTP_HEADER_BYTES }),
                ),
            )),
            ReadRequestError::PayloadTooLarge {
                content_length,
                max_bytes,
            } => Some((
                "HTTP/1.1 413 Payload Too Large",
                api_error_details(
                    "payload_too_large",
                    format!(
                        "request body Content-Length ({content_length} bytes) exceeds maximum allowed size ({max_bytes} bytes)"
                    ),
                    serde_json::json!({
                        "contentLength": content_length,
                        "maxBytes": max_bytes,
                    }),
                ),
            )),
            ReadRequestError::InvalidRequest(msg) => Some((
                "HTTP/1.1 400 Bad Request",
                api_error("invalid_request", msg.clone()),
            )),
        }
    }
}

pub(crate) fn read_http_request<R: Read>(stream: &mut R) -> Result<HttpRequest, ReadRequestError> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end = None;

    while header_end.is_none() {
        let n = stream.read(&mut chunk).map_err(|e| {
            if raw.is_empty() {
                ReadRequestError::Closed
            } else {
                ReadRequestError::InvalidRequest(format!("I/O error reading HTTP headers: {e}"))
            }
        })?;
        if n == 0 {
            if raw.is_empty() {
                return Err(ReadRequestError::Closed);
            }
            return Err(ReadRequestError::InvalidRequest(
                "truncated HTTP request before end of headers".to_string(),
            ));
        }
        raw.extend_from_slice(&chunk[..n]);
        header_end = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
        if let Some(end) = header_end {
            if end > MAX_HTTP_HEADER_BYTES {
                return Err(ReadRequestError::HeadersTooLarge);
            }
        } else if raw.len() > MAX_HTTP_HEADER_BYTES {
            return Err(ReadRequestError::HeadersTooLarge);
        }
    }

    let Some(header_end) = header_end else {
        return Err(ReadRequestError::InvalidRequest(
            "truncated HTTP request before end of headers".to_string(),
        ));
    };
    let header_str = std::str::from_utf8(&raw[..header_end]).map_err(|_| {
        ReadRequestError::InvalidRequest("HTTP headers are not valid UTF-8".to_string())
    })?;
    let mut lines = header_str.lines();
    let req_line = lines
        .next()
        .ok_or_else(|| ReadRequestError::InvalidRequest("missing HTTP request line".to_string()))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .filter(|m| !m.is_empty())
        .ok_or_else(|| ReadRequestError::InvalidRequest("missing HTTP method".to_string()))?
        .to_string();
    let full_target = parts.next().ok_or_else(|| {
        ReadRequestError::InvalidRequest("missing HTTP request target".to_string())
    })?;
    let _version = parts
        .next()
        .filter(|v| v.starts_with("HTTP/1."))
        .ok_or_else(|| {
            ReadRequestError::InvalidRequest("unsupported or missing HTTP version".to_string())
        })?;
    let (path, query) = match full_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (full_target.to_string(), String::new()),
    };

    let mut content_len: Option<usize> = None;
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(ReadRequestError::InvalidRequest(
                "malformed HTTP header line".to_string(),
            ));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_string();
        if key == "transfer-encoding" && !val.eq_ignore_ascii_case("identity") {
            return Err(ReadRequestError::InvalidRequest(format!(
                "unsupported Transfer-Encoding '{val}'; send an explicit Content-Length"
            )));
        }
        if key == "content-length" {
            let parsed = val.parse::<usize>().map_err(|_| {
                ReadRequestError::InvalidRequest(format!("invalid Content-Length header '{val}'"))
            })?;
            if let Some(prev) = content_len {
                if prev != parsed {
                    return Err(ReadRequestError::InvalidRequest(
                        "conflicting duplicate Content-Length headers".to_string(),
                    ));
                }
            }
            content_len = Some(parsed);
        }
        headers.insert(key, val);
    }

    let content_len = content_len.unwrap_or(0);
    if content_len > MAX_HTTP_BODY_BYTES {
        return Err(ReadRequestError::PayloadTooLarge {
            content_length: content_len,
            max_bytes: MAX_HTTP_BODY_BYTES,
        });
    }

    let mut body_bytes = raw[header_end..].to_vec();
    while body_bytes.len() < content_len {
        let remaining = content_len - body_bytes.len();
        let to_read = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..to_read]).map_err(|e| {
            ReadRequestError::InvalidRequest(format!("I/O error reading HTTP body: {e}"))
        })?;
        if n == 0 {
            return Err(ReadRequestError::InvalidRequest(format!(
                "truncated HTTP request body: expected {content_len} bytes, got {}",
                body_bytes.len()
            )));
        }
        body_bytes.extend_from_slice(&chunk[..n]);
    }
    body_bytes.truncate(content_len);

    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StorageApplyIntent {
    pub(crate) commit: bool,
    pub(crate) plan_digest: Option<String>,
    pub(crate) state_digest: Option<String>,
}

fn parse_strict_bool(raw: &str, key: &str) -> Result<bool, String> {
    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(format!(
            "invalid boolean value '{raw}' for query parameter '{key}' (expected true/false or 1/0)"
        )),
    }
}

fn validate_sha256_hex(raw: &str, name: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid {name} '{raw}' (expected 64-character SHA-256 hex digest)"
        ));
    }
    Ok(normalized)
}

pub(crate) fn parse_storage_apply_intent(
    query: &str,
    headers: &HashMap<String, String>,
) -> Result<StorageApplyIntent, String> {
    let mut confirm: Option<bool> = None;
    let mut dry_run: Option<bool> = None;
    let mut q_plan_digest: Option<String> = None;
    let mut q_state_digest: Option<String> = None;

    if !query.is_empty() {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| format!("malformed query parameter '{pair}': expected key=value"))?;
            match k {
                "confirm" => {
                    if confirm.is_some() {
                        return Err("duplicate query parameter 'confirm'".to_string());
                    }
                    confirm = Some(parse_strict_bool(v, "confirm")?);
                }
                "dry_run" => {
                    if dry_run.is_some() {
                        return Err("duplicate query parameter 'dry_run'".to_string());
                    }
                    dry_run = Some(parse_strict_bool(v, "dry_run")?);
                }
                "plan_digest" => {
                    if q_plan_digest.is_some() {
                        return Err("duplicate query parameter 'plan_digest'".to_string());
                    }
                    q_plan_digest = Some(validate_sha256_hex(v, "plan_digest")?);
                }
                "state_digest" => {
                    if q_state_digest.is_some() {
                        return Err("duplicate query parameter 'state_digest'".to_string());
                    }
                    q_state_digest = Some(validate_sha256_hex(v, "state_digest")?);
                }
                other => {
                    return Err(format!(
                        "unsupported query parameter '{other}' on POST /v1/storage/apply"
                    ));
                }
            }
        }
    }

    let h_plan_digest = match headers.get("x-liferaft-plan-digest") {
        Some(v) => Some(validate_sha256_hex(v, "X-Liferaft-Plan-Digest")?),
        None => None,
    };
    let h_state_digest = match headers.get("x-liferaft-state-digest") {
        Some(v) => Some(validate_sha256_hex(v, "X-Liferaft-State-Digest")?),
        None => None,
    };

    let plan_digest = match (q_plan_digest, h_plan_digest) {
        (Some(q), Some(h)) if q != h => {
            return Err(
                "conflicting plan_digest query parameter and X-Liferaft-Plan-Digest header"
                    .to_string(),
            );
        }
        (Some(q), _) => Some(q),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    };
    let state_digest = match (q_state_digest, h_state_digest) {
        (Some(q), Some(h)) if q != h => {
            return Err(
                "conflicting state_digest query parameter and X-Liferaft-State-Digest header"
                    .to_string(),
            );
        }
        (Some(q), _) => Some(q),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    };

    if confirm == Some(true) && dry_run == Some(true) {
        return Err(
            "conflicting parameters: confirm=true cannot be combined with dry_run=true".to_string(),
        );
    }

    let commit = confirm == Some(true);
    if commit && plan_digest.is_none() && state_digest.is_none() {
        return Err(
            "confirm=true requires plan_digest (or X-Liferaft-Plan-Digest) or state_digest (or X-Liferaft-State-Digest)"
                .to_string(),
        );
    }

    Ok(StorageApplyIntent {
        commit,
        plan_digest,
        state_digest,
    })
}

//! `GET /api/fs/read` and `GET /api/fs/stat` for files inside the requested project folder.
//! Without a project in the request the original server's settings decide, so it answers.

use std::{
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use hyper::{Request, header::HeaderValue};
use serde_json::{Value, json};

use super::{Params, body_etag, json, params, plain_path, reply_with};
use crate::proxy::Reply;

const KNOWN: [&str; 4] = ["path", "directory", "optional", "allowOutsideWorkspace"];

/// The project folder the request names. The header goes before the query.
fn project<B>(req: &Request<B>, params: &Params) -> Option<PathBuf> {
    let mut headers = req.headers().get_all("x-opencode-directory").iter();
    let named = match (headers.next(), headers.next()) {
        (Some(_), Some(_)) => return None,
        (Some(value), None) if !value.is_empty() => {
            let value = value.to_str().ok()?;
            let encoded = match req.headers().get("x-opencode-directory-encoding") {
                Some(encoding) => encoding == "uri",
                None => false,
            };
            if encoded {
                percent_decode(value)?
            } else {
                value.to_owned()
            }
        }
        _ => params.get("directory")?.clone(),
    };
    Some(plain_path(&named)?.into())
}

/// Strict, like `decodeURIComponent`: `None` where that would throw.
fn percent_decode(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut rest = value.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let digit = |byte: Option<u8>| (byte? as char).to_digit(16);
            let (high, low) = (digit(rest.next())?, digit(rest.next())?);
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

/// The real path of the requested file, if it is a file the original server would serve.
fn find(params: &Params, project: Option<PathBuf>) -> Option<PathBuf> {
    let requested = Path::new(plain_path(params.get("path")?)?);
    if params
        .get("allowOutsideWorkspace")
        .is_none_or(|value| value != "true")
    {
        // Both spellings of the folder count: as requested and with links resolved.
        let project = project?;
        let real = std::fs::canonicalize(&project).ok()?;
        if !real.is_dir() || !(requested.starts_with(&real) || requested.starts_with(&project)) {
            return None;
        }
    }
    let file = std::fs::canonicalize(requested).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

pub async fn read<B>(req: &Request<B>) -> Option<Reply> {
    let params = params(req, &KNOWN)?;
    let project = project(req, &params);
    let body = tokio::task::spawn_blocking(move || {
        let file = find(&params, project)?;
        let body = std::fs::read(&file).ok()?;
        // The original server retries a file that is empty while being written, and
        // recognizes other text encodings.
        let settled = !body.is_empty() || file.metadata().ok()?.len() == 0;
        (settled && std::str::from_utf8(&body).is_ok()).then_some(body)
    })
    .await
    .ok()??;
    let etag = body_etag(&body);
    let mut reply = reply_with(req, "text/plain; charset=utf-8", &etag, body)?;
    reply
        .headers_mut()
        .insert("x-file-encoding", HeaderValue::from_static("utf-8"));
    Some(reply)
}

/// JavaScript writes whole numbers without a fraction.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 {
        json!(value as u64)
    } else {
        json!(value)
    }
}

pub async fn stat<B>(req: &Request<B>) -> Option<Reply> {
    let params = params(req, &KNOWN)?;
    let project = project(req, &params);
    let answer = tokio::task::spawn_blocking(move || {
        let file = find(&params, project)?;
        let meta = file.metadata().ok()?;
        let time = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        let millis = time.as_secs() as f64 * 1000.0 + f64::from(time.subsec_nanos()) / 1e6;
        Some(json!({
            "path": file.to_str()?,
            "isFile": true,
            "size": meta.len(),
            "mtimeMs": number(millis),
        }))
    })
    .await
    .ok()??;
    json(req, &answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_like_javascript() {
        assert_eq!(percent_decode("/a%20%C5%9F+").as_deref(), Some("/a ş+"));
        for broken in ["%", "%4", "%zz", "%ff"] {
            assert_eq!(percent_decode(broken), None, "{broken}");
        }
    }

    #[test]
    fn writes_numbers_like_javascript() {
        assert_eq!(number(1798031283533.0).to_string(), "1798031283533");
        assert_eq!(number(1798031283533.7026).to_string(), "1798031283533.7026");
    }
}

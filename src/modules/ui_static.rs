//! The start page and the hashed bundle files under `/assets/`.

use std::{path::PathBuf, time::UNIX_EPOCH};

use hyper::{
    Request,
    header::{self, HeaderValue},
};

use super::{body_etag, reply_with};
use crate::proxy::Reply;

pub struct UiStatic {
    dist: PathBuf,
}

fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "wasm" => "application/wasm",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        _ => return None,
    })
}

/// Rejects separators, percent escapes, empty and dot segments, so the joined path stays below `assets`.
fn is_plain_asset_path(path: &str) -> bool {
    path.split('/').all(|segment| {
        !segment.is_empty()
            && !segment.starts_with('.')
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    })
}

impl UiStatic {
    pub fn new(dist: PathBuf) -> Self {
        Self { dist }
    }

    pub async fn answer<B>(&self, req: &Request<B>) -> Option<Reply> {
        let path = req.uri().path();
        if path == "/" && req.uri().query().is_none() {
            let body = tokio::fs::read(self.dist.join("index.html")).await.ok()?;
            let etag = body_etag(&body);
            let mut reply = reply_with(req, "text/html; charset=utf-8", &etag, body)?;
            reply
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            return Some(reply);
        }

        let name = path
            .strip_prefix("/assets/")
            .filter(|name| is_plain_asset_path(name))?;
        let content_type = content_type(name)?;
        let file = self.dist.join("assets").join(name);
        let meta = tokio::fs::metadata(&file)
            .await
            .ok()
            .filter(|meta| meta.is_file())?;
        let modified = node_millis(meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?);
        let etag = format!("W/\"{:x}-{:x}\"", meta.len(), modified);
        let body = tokio::fs::read(&file).await.ok()?;
        let mut reply = reply_with(req, content_type, &etag, body)?;
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        Some(reply)
    }
}

/// Node adds seconds and nanoseconds as floating point numbers before it rounds, which
/// moves some times just below half a millisecond up.
fn node_millis(time: std::time::Duration) -> u64 {
    let millis = time.as_secs() as f64 * 1000.0 + f64::from(time.subsec_nanos()) / 1e6;
    millis.round() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_paths_that_could_leave_the_folder() {
        assert!(is_plain_asset_path("index-Ab_1.js"));
        assert!(is_plain_asset_path("fonts/inter.woff2"));
        for path in [
            "",
            "../package.json",
            "a/../../b.js",
            "%2e%2e/b.js",
            "a//b.js",
            ".env",
            "a\\b.js",
        ] {
            assert!(!is_plain_asset_path(path), "{path}");
        }
    }

    #[test]
    fn rounds_file_times_like_node() {
        for (nanos, millis) in [
            (0, 0),
            (499_999, 1),
            (500_000, 1),
            (499_800, 0),
            (499_880, 1),
            (499_900, 1),
            (33_499_700, 33),
            (33_499_950, 34),
            (533_499_890, 534),
            (533_500_000, 534),
            (999_499_870, 999),
            (999_499_999, 1000),
            (999_999_999, 1000),
            (123_456_789, 123),
        ] {
            let time = std::time::Duration::new(1_798_027_939, nanos);
            assert_eq!(node_millis(time) - 1_798_027_939_000, millis, "{nanos}");
        }
    }
}

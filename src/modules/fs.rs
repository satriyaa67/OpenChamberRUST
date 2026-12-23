//! `GET /api/fs/list` and `GET /api/fs/directory-stat` for existing local folders.

use std::path::Path;

use hyper::{
    Request,
    header::{self, HeaderValue},
};
use serde::Serialize;

use super::{is_real, json, params, plain_path};
use crate::proxy::Reply;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    name: String,
    path: String,
    is_directory: bool,
    is_file: bool,
    is_symbolic_link: bool,
}

#[derive(Serialize)]
struct Listing<'a> {
    path: &'a str,
    entries: Vec<Entry>,
}

fn read_entries(requested: &str) -> Option<Vec<Entry>> {
    let real = Path::new(requested);
    if !is_real(real) {
        return None;
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(real).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        let kind = entry.file_type().ok()?;
        let is_directory = kind.is_dir()
            || (kind.is_symlink()
                && std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_dir()));
        let path = Path::new(requested)
            .join(&name)
            .into_os_string()
            .into_string()
            .ok()?;
        entries.push(Entry {
            name,
            path,
            is_directory,
            is_file: kind.is_file(),
            is_symbolic_link: kind.is_symlink(),
        });
    }
    // Node lists folders in byte order.
    entries.sort_unstable_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Some(entries)
}

pub async fn list<B>(req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["path", "respectGitignore"])?;
    if params
        .get("respectGitignore")
        .is_some_and(|value| value != "false")
    {
        return None;
    }
    let requested = plain_path(params.get("path")?)?.to_owned();
    let (requested, entries) = tokio::task::spawn_blocking(move || {
        let entries = read_entries(&requested);
        (requested, entries)
    })
    .await
    .ok()?;
    json(
        req,
        &Listing {
            path: &requested,
            entries: entries?,
        },
    )
}

pub async fn directory_stat<B>(req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["path"])?;
    let requested = plain_path(params.get("path")?)?;
    if !tokio::fs::metadata(requested).await.ok()?.is_dir() {
        return None;
    }
    let mut reply = json(req, &serde_json::json!({ "isDirectory": true }))?;
    reply
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Some(reply)
}

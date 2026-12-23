//! `POST /api/fs/` `write`, `create`, `mkdir`, `rename`, `delete` and `upload` inside the
//! project folder the request names.
//!
//! `None` means that nothing changed on the disk, or only what the original server would do
//! first as well, so it can still take the request. Once a step that can stop halfway has
//! begun, the answer comes from here and the request is never repeated.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use hyper::{
    Request, StatusCode,
    body::Bytes,
    header::{self, HeaderValue},
};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedMutexGuard;

use super::{body_etag, fs_read::project, is_real, params, plain_path};
use crate::proxy::{Reply, full};

/// The existing file is compared with the new text. Larger ones are left to the original server.
const MAX_EXISTING: u64 = 64 * 1024 * 1024;
const BYTE_ORDER_MARK: char = '\u{feff}';

pub fn module_of(path: &str) -> Option<&'static str> {
    Some(match path {
        "/api/fs/write" | "/api/fs/create" => "fs-write",
        "/api/fs/mkdir" | "/api/fs/rename" | "/api/fs/delete" => "fs-change",
        "/api/fs/upload" => "fs-upload",
        _ => return None,
    })
}

/// Changes with the same key happen in the order they arrive, whichever server makes them.
#[derive(Default)]
pub struct Turns(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl Turns {
    pub async fn wait(&self, key: String) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().unwrap();
            // Only the map holds a turn that nobody waits for or uses.
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            turns.entry(key).or_default().clone()
        };
        turn.lock_owned().await
    }
}

/// Saves of one file wait for each other.
pub fn turn_of(req: &Request<Bytes>) -> Option<String> {
    if module_of(req.uri().path()) != Some("fs-write") {
        return None;
    }
    let body: Value = serde_json::from_slice(req.body()).ok()?;
    Some(format!("file {}", body["path"].as_str()?))
}

pub async fn answer(req: &Request<Bytes>) -> Option<Reply> {
    let change = plan(req)?;
    match tokio::task::spawn_blocking(move || change.run()).await {
        Ok(reply) => reply,
        // It is unknown how far it came, so the original server must not start again.
        Err(error) => Some(failed(&io::Error::other(error))),
    }
}

pub fn is_json(content_type: &HeaderValue) -> bool {
    ["application/json", "application/json; charset=utf-8"]
        .iter()
        .any(|json| {
            content_type
                .as_bytes()
                .eq_ignore_ascii_case(json.as_bytes())
        })
}

struct Change {
    project: PathBuf,
    target: PathBuf,
    kind: Kind,
}

enum Kind {
    Write(String),
    Create,
    MakeFolder,
    Rename(PathBuf),
    Delete,
    Upload { overwrite: bool, content: Bytes },
}

fn plan(req: &Request<Bytes>) -> Option<Change> {
    let route = req.uri().path().strip_prefix("/api/fs/")?;
    let upload = route == "upload";
    let known: &[&str] = if upload {
        &["path", "overwrite", "directory"]
    } else {
        &["directory"]
    };
    let params = params(req, known)?;
    let project = project(req, &params)?;
    let content_type = req.headers().get(header::CONTENT_TYPE)?;

    if upload {
        return (content_type == "application/octet-stream").then_some(Change {
            target: plain_path(params.get("path")?)?.into(),
            project,
            kind: Kind::Upload {
                overwrite: params.get("overwrite").is_some_and(|value| value == "true"),
                content: req.body().clone(),
            },
        });
    }

    if !is_json(content_type) {
        return None;
    }
    let mut fields: Map<String, Value> = serde_json::from_slice(req.body()).ok()?;
    let mut text = |name: &str| match fields.remove(name) {
        Some(Value::String(value)) => Some(value),
        _ => None,
    };
    let path = text(if route == "rename" { "oldPath" } else { "path" })?;
    let kind = match route {
        "write" => {
            let content = text("content")?;
            match fields.remove("encoding") {
                None => {}
                Some(Value::String(encoding)) if encoding == "utf-8" => {}
                Some(_) => return None,
            }
            Kind::Write(content)
        }
        "create" => Kind::Create,
        "mkdir" => Kind::MakeFolder,
        "rename" => Kind::Rename(plain_path(&text("newPath")?)?.into()),
        "delete" => Kind::Delete,
        _ => return None,
    };
    // Fields this code does not know could ask for something else.
    fields.is_empty().then_some(Change {
        target: plain_path(&path)?.into(),
        project,
        kind,
    })
}

impl Change {
    fn run(self) -> Option<Reply> {
        let Self {
            project,
            target,
            kind,
        } = self;
        if !is_real(&project) || !project.is_dir() {
            return None;
        }
        let parent = parent_inside(&project, &target)?;
        match kind {
            Kind::Write(content) => {
                let existing = existing_file(&target)?;
                fs::create_dir_all(parent).ok()?;
                if existing {
                    overwrite(&target, content)?
                } else {
                    let mut file = File::create_new(&target).ok()?;
                    file.write_all(content.as_bytes())
                }
            }
            Kind::Create => {
                fs::create_dir_all(parent).ok()?;
                File::create_new(&target).ok()?;
                Ok(())
            }
            Kind::MakeFolder => {
                if fs::symlink_metadata(&target).is_ok_and(|meta| !meta.is_dir()) {
                    return None;
                }
                fs::create_dir_all(&target).ok()?;
                Ok(())
            }
            Kind::Rename(new) => {
                parent_inside(&project, &new)?;
                rename(&target, &new)?;
                return Some(done(&new));
            }
            Kind::Delete => delete(&target),
            Kind::Upload { overwrite, content } => {
                if !is_real(parent) || (existing_file(&target)? && !overwrite) {
                    return None;
                }
                upload(&target, overwrite, &content)?;
                Ok(())
            }
        }
        .map_or_else(|error| Some(failed(&error)), |()| Some(done(&target)))
    }
}

/// The folder of a path strictly inside the project. A link on the way could lead out of it,
/// so the original server judges those.
fn parent_inside<'a>(project: &Path, target: &'a Path) -> Option<&'a Path> {
    let parent = target.parent()?;
    if !parent.starts_with(project) {
        return None;
    }
    for folder in parent.ancestors() {
        match fs::symlink_metadata(folder) {
            Ok(_) => return is_real(folder).then_some(parent),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

/// Whether the file exists. `None` for links, folders, devices and other spellings of a name.
fn existing_file(target: &Path) -> Option<bool> {
    match fs::symlink_metadata(target) {
        Ok(meta) => (meta.is_file() && is_real(target)).then_some(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Replaces the text in place, so the file keeps its owner, mode and other names.
fn overwrite(target: &Path, content: String) -> Option<io::Result<()>> {
    let mut old = Vec::new();
    let mut file = File::open(target).ok()?;
    if file.metadata().ok()?.len() > MAX_EXISTING {
        return None;
    }
    file.read_to_end(&mut old).ok()?;
    // Other encodings are recognized and kept by the original server.
    let old = String::from_utf8(old).ok()?;
    // Browsers drop the mark when they read the file.
    let content = if old.starts_with(BYTE_ORDER_MARK) && !content.starts_with(BYTE_ORDER_MARK) {
        format!("{BYTE_ORDER_MARK}{content}")
    } else {
        content
    };
    if old == content {
        return Some(Ok(()));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .ok()?;
    Some(
        file.write_all(content.as_bytes())
            .and_then(|()| file.set_len(content.len() as u64)),
    )
}

fn rename(old: &Path, new: &Path) -> Option<()> {
    if new != old && new.starts_with(old) {
        return None;
    }
    let source = fs::symlink_metadata(old).ok()?;
    match fs::symlink_metadata(new) {
        // Another spelling of the same name, on disks that ignore case.
        Ok(meta) if same_file(&source, &meta) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        _ => return None,
    }
    fs::rename(old, new).ok()
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(not(unix))]
fn same_file(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    false
}

/// Links are removed, not followed. A missing target counts as deleted.
fn delete(target: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(target),
        Ok(_) => fs::remove_file(target),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// The content becomes visible under its name only when it is complete.
fn upload(target: &Path, overwrite: bool, content: &[u8]) -> Option<()> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let time = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let unique = (time.as_nanos() << 32) | u128::from(COUNT.fetch_add(1, Ordering::Relaxed));
    // As long as the original's, so the same names are too long.
    let mut temporary = target.as_os_str().to_owned();
    temporary.push(format!(".upload-{unique:036x}"));
    let temporary = PathBuf::from(temporary);

    let mut file = File::create_new(&temporary).ok()?;
    let written = file.write_all(content);
    drop(file);
    let placed = written.and_then(|()| {
        if overwrite {
            fs::rename(&temporary, target)
        } else {
            // Unlike a rename, this fails if the name was taken meanwhile.
            fs::hard_link(&temporary, target)
        }
    });
    if placed.is_err() || !overwrite {
        let _ = fs::remove_file(&temporary);
    }
    placed.ok()
}

fn done(path: &Path) -> Reply {
    reply(
        StatusCode::OK,
        &json!({ "success": true, "path": path.to_str() }),
    )
}

fn failed(error: &io::Error) -> Reply {
    eprintln!("a file change stopped halfway: {error}");
    if error.kind() == ErrorKind::PermissionDenied {
        let body = json!({ "error": "Access denied", "reason": "os-permission" });
        return reply(StatusCode::FORBIDDEN, &body);
    }
    let body = json!({ "error": error.to_string() });
    reply(StatusCode::INTERNAL_SERVER_ERROR, &body)
}

pub fn reply(status: StatusCode, body: &Value) -> Reply {
    let body = body.to_string().into_bytes();
    let etag = body_etag(&body);
    let mut reply = Reply::new(full(body));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(etag) = etag.parse() {
        headers.insert(header::ETAG, etag);
    }
    reply
}

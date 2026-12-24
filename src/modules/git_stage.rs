//! `POST /api/git/stage` and `unstage`. Both end in one `git` command that replaces the index
//! completely or not at all, so after a failure the original server can still take the request.

use std::path::Path;

use hyper::{Request, body::Bytes, header};
use serde_json::{Map, Value, json};

use super::{fs_change, git, params};
use crate::{proxy::Reply, shell_env::ShellEnv};

/// Requests that change the index. The original server makes these wait for each other, and
/// its commit takes files out of the index for a moment, so they wait here as well.
pub fn changes_index(path: &str) -> bool {
    path.strip_prefix("/api/git/").is_some_and(|route| {
        matches!(
            route,
            "stage" | "unstage" | "revert" | "commit" | "apply-hunk"
        )
    })
}

/// The repository a request names, whichever of its folders it uses.
pub async fn repository<B>(env: &ShellEnv, req: &Request<B>) -> Option<String> {
    let query = req.uri().query()?;
    let (_, folder) =
        form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "directory")?;
    git::root_of(env, super::plain_path(&folder)?).await
}

fn paths(req: &Request<Bytes>) -> Option<Vec<String>> {
    if !fs_change::is_json(req.headers().get(header::CONTENT_TYPE)?) {
        return None;
    }
    let mut fields: Map<String, Value> = serde_json::from_slice(req.body()).ok()?;
    let values = match (fields.remove("paths"), fields.remove("path")) {
        (Some(Value::Array(values)), None) => values,
        (None, Some(value)) => vec![value],
        _ => return None,
    };
    let mut paths = Vec::new();
    for value in values {
        let Value::String(path) = value else {
            return None;
        };
        if !git::is_repo_path(&path) {
            return None;
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    (fields.is_empty() && !paths.is_empty()).then_some(paths)
}

pub async fn answer(env: &ShellEnv, req: &Request<Bytes>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let root = git::directory(&params)?;
    // Below the root a path could mean two files.
    if git::root_of(env, root).await? != root {
        return None;
    }
    let stage = req.uri().path() == "/api/git/stage";
    let paths = paths(req)?;
    let specs: Vec<String> = paths
        .iter()
        .map(|path| format!(":(literal){path}"))
        .collect();

    // Files that are gone from the folder have to be known to Git.
    let mut gone = Vec::new();
    for (path, spec) in paths.iter().zip(&specs) {
        match std::fs::symlink_metadata(Path::new(root).join(path)) {
            Ok(meta) if meta.is_dir() => return None,
            Ok(_) => {}
            Err(_) => gone.push((path, spec.as_str())),
        }
    }
    if !gone.is_empty() {
        let list = |start: &'static [&'static str]| {
            let args: Vec<&str> = start
                .iter()
                .copied()
                .chain(gone.iter().map(|(_, spec)| *spec))
                .collect();
            async move { git::git(env, root, &args).await }
        };
        let mut known = list(&["ls-files", "-z", "--"]).await?;
        if !stage {
            known += &list(&["ls-tree", "-z", "--name-only", "HEAD", "--"]).await?;
        }
        let known: Vec<&str> = known.split('\0').collect();
        if !gone.iter().all(|(path, _)| known.contains(&path.as_str())) {
            return None;
        }
    }

    let start: &[&str] = if stage {
        &["add", "--"]
    } else {
        &["restore", "--staged", "--"]
    };
    let args: Vec<&str> = start
        .iter()
        .copied()
        .chain(specs.iter().map(String::as_str))
        .collect();
    let status = git::command(env, root, &args)?.status().await.ok()?;
    status
        .success()
        .then(|| fs_change::reply(hyper::StatusCode::OK, &json!({ "success": true })))
}

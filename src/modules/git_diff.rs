//! `GET /api/git/diff` and `file-diff`: the changes in one file that is not committed yet.
//! Only for text files Git knows. New files, pictures, submodules, links and conflicts are
//! left to the original server.

use std::path::Path;

use hyper::Request;
use serde_json::json;
use tokio::io::AsyncReadExt;

use super::{Params, git, json, params};
use crate::{proxy::Reply, shell_env::ShellEnv};

/// The original server looks for a zero byte in this much of a file.
const SNIFFED: usize = 8192;
const MAX_FILE: u64 = 20 * 1024 * 1024;
const PICTURES: [&str; 9] = [
    "png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "bmp", "avif",
];

struct Target<'a> {
    root: String,
    path: &'a str,
    previous: Option<&'a str>,
    staged: bool,
}

impl<'a> Target<'a> {
    async fn new(env: &ShellEnv, params: &'a Params) -> Option<Self> {
        let path = params.get("path").filter(|path| git::is_repo_path(path))?;
        let previous = match params.get("previousPath") {
            Some(previous) if git::is_repo_path(previous) => Some(previous.as_str()),
            Some(_) => return None,
            None => None,
        };
        let root = git::root_of(env, git::directory(params)?).await?;
        let file = Path::new(&root).join(path);
        // A path that is not below the root could be meant from the project folder.
        if !tokio::fs::symlink_metadata(file).await.ok()?.is_file() {
            return None;
        }

        let spec = format!(":(literal){path}");
        let in_index = ["ls-files", "--stage", "-z", "--", &spec];
        let in_commit = ["ls-tree", "-z", "HEAD", "--", &spec];
        let (in_index, in_commit) = tokio::join!(
            git::git(env, &root, &in_index),
            git::git(env, &root, &in_commit)
        );
        let (in_index, in_commit) = (in_index?, in_commit?);
        let (entry, name) = in_index.strip_suffix('\0')?.split_once('\t')?;
        // Stage 0: no conflict.
        if name != path || !entry.starts_with("100") || !entry.ends_with(" 0") {
            return None;
        }
        if !in_commit.is_empty() && !in_commit.starts_with("100") {
            return None;
        }
        Some(Self {
            root,
            path,
            previous,
            staged: params.get("staged").is_some_and(|value| value == "true"),
        })
    }

    async fn diff(&self, env: &ShellEnv, options: &[&str], paths: &[&str]) -> Option<String> {
        let mut args = vec!["diff"];
        args.extend(options);
        if self.staged {
            args.push("--cached");
        }
        args.push("--");
        let specs: Vec<String> = paths.iter().map(|p| format!(":(literal){p}")).collect();
        args.extend(specs.iter().map(String::as_str));
        // It may update the index on the way, so it must not be killed halfway.
        git::finish(env, &self.root, &args).await
    }

    async fn show(&self, env: &ShellEnv, revision: &str) -> Option<String> {
        git::git(env, &self.root, &["show", revision, "--"]).await
    }
}

pub async fn diff<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(
        req,
        &["directory", "path", "staged", "previousPath", "context"],
    )?;
    let context = match params.get("context") {
        Some(value) => git::plain_number(value)?,
        None => 3,
    };
    let target = Target::new(env, &params).await?;
    let context = format!("-U{context}");
    let options = [
        "--no-color",
        "--full-index",
        "--no-ext-diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &context,
    ];
    let paths: Vec<&str> = target.previous.into_iter().chain([target.path]).collect();
    let diff = target.diff(env, &options, &paths).await?;
    // A conflict that appeared just now.
    if diff.starts_with("* Unmerged path") || diff.starts_with("diff --cc") {
        return None;
    }
    json(req, &json!({ "diff": diff, "submodule": null }))
}

pub async fn file_diff<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory", "path", "staged", "previousPath"])?;
    let target = Target::new(env, &params).await?;
    let path = target.path;
    let extension = path.rsplit('.').next()?.to_lowercase();
    let extension = extension.as_str();
    if PICTURES.contains(&extension) || git::DOCUMENTS.contains(&extension) {
        return None;
    }

    let mut file = tokio::fs::File::open(Path::new(&target.root).join(path))
        .await
        .ok()?;
    if file.metadata().await.ok()?.len() > MAX_FILE {
        return None;
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content).await.ok()?;
    let is_binary = content[..content.len().min(SNIFFED)].contains(&0)
        || target
            .diff(env, &["--numstat"], &[path])
            .await?
            .starts_with('-');
    if is_binary {
        return json(
            req,
            &json!({ "original": "", "modified": "", "path": path, "isBinary": true, "submodule": null }),
        );
    }

    let in_index = format!(":{path}");
    let (original, modified) = if target.staged {
        let committed = format!("HEAD:{}", target.previous.unwrap_or(path));
        // It fails for a file that is not committed yet; the original server confirms that.
        tokio::try_join!(
            async { target.show(env, &committed).await.ok_or(()) },
            async { target.show(env, &in_index).await.ok_or(()) }
        )
        .ok()?
    } else {
        // Other encodings are left to the original server.
        (
            target.show(env, &in_index).await?,
            String::from_utf8(content).ok()?,
        )
    };
    json(
        req,
        &json!({
            "original": original.replace("\r\n", "\n"),
            "modified": modified.replace("\r\n", "\n"),
            "path": path,
            "isBinary": false,
            "submodule": null,
        }),
    )
}

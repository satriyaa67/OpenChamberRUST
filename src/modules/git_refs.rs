//! Read-only Git routes about branches, remotes, identity, stashes and ranges.

use hyper::Request;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{
    git::{directory, git, plain_number, printed_folder, root_of, run},
    json, params,
};
use crate::{proxy::Reply, shell_env::ShellEnv};

/// Exactly the text JavaScript's `trim` would leave, or `None` where the two differ.
fn trim(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.starts_with('\u{feff}')
        && !trimmed.ends_with('\u{feff}')
        && !value.contains('\u{85}'))
    .then_some(trimmed)
}

pub async fn branches<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory", "remote"])?;
    if params.get("remote").is_some_and(|value| value == "live") {
        return None;
    }
    let root = root_of(env, directory(&params)?).await?;
    let heads = [
        "for-each-ref",
        "--format=%(refname) %(symref)",
        "refs/remotes",
    ];
    let (list, heads) = tokio::join!(
        git(env, &root, &["branch", "-v", "-a"]),
        git(env, &root, &heads)
    );
    let list = parse_branches(&list?)?;
    let mut defaults = Map::new();
    for line in heads?.lines() {
        let Some((name, target)) = line.split_once(' ') else {
            continue;
        };
        let remote = name
            .strip_prefix("refs/remotes/")
            .and_then(|name| name.strip_suffix("/HEAD"))
            .filter(|remote| !remote.contains('/'));
        let Some(remote) = remote else { continue };
        if let Some(branch) = target.strip_prefix(&format!("refs/remotes/{remote}/")) {
            insert(&mut defaults, remote, json!(branch))?;
        }
    }
    json(
        req,
        &json!({
            "all": list.all, "current": list.current, "branches": list.branches,
            "defaultBranches": defaults,
        }),
    )
}

/// JavaScript moves names that are whole numbers to the front of an object.
fn is_special_key(name: &str) -> bool {
    name.bytes().all(|byte| byte.is_ascii_digit()) || name == "__proto__"
}

fn insert(map: &mut Map<String, Value>, name: &str, value: Value) -> Option<()> {
    if is_special_key(name) {
        return None;
    }
    map.insert(name.into(), value);
    Some(())
}

struct Branches {
    all: Vec<String>,
    current: String,
    branches: Map<String, Value>,
}

fn parse_branches(output: &str) -> Option<Branches> {
    let (mut local, mut remote) = (Vec::new(), Vec::new());
    let (mut current, mut branches) = (String::new(), Map::new());
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let (mark, rest) = (line.get(..2)?, trim(line.get(2..)?)?);
        // No branch is checked out, or a rebase is running.
        if rest.starts_with('(') {
            return None;
        }
        let (name, rest) = rest.split_once(' ')?;
        let rest = rest.trim_start_matches(' ');
        if rest.starts_with("-> ") {
            continue;
        }
        let (commit, label) = rest.split_once(' ').unwrap_or((rest, ""));
        if !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !matches!(mark, "* " | "+ " | "  ")
        {
            return None;
        }
        let branch = json!({
            "current": mark == "* ", "linkedWorkTree": mark == "+ ",
            "name": name, "commit": commit, "label": label,
        });
        insert(&mut branches, name, branch)?;
        if mark == "* " {
            current = name.into();
        }
        if name.starts_with("remotes/") {
            remote.push(name.into());
        } else {
            local.push(name.into());
        }
    }
    local.append(&mut remote);
    Some(Branches {
        all: local,
        current,
        branches,
    })
}

/// A remote address that the original server shows unchanged, apart from a final slash.
/// It rewrites others, for example to hide a password.
fn plain_address(value: &str) -> Option<&str> {
    let is_host = |host: &str| {
        host.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
            && !host.contains("xn--")
            && host.split('.').all(|label| !label.is_empty())
            && host.rsplit('.').next().is_some_and(|last| {
                last.len() > 1 && last.bytes().all(|byte| byte.is_ascii_lowercase())
            })
    };
    let is_path = |path: &str| {
        path.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._~-/".contains(&byte))
            && path
                .split('/')
                .all(|part| !part.is_empty() && !matches!(part, "." | ".."))
    };
    if let Some(rest) = value.strip_prefix("https://") {
        let (host, path) = rest.split_once('/')?;
        let path = path.strip_suffix('/').unwrap_or(path);
        return (is_host(host) && is_path(path)).then(|| value.strip_suffix('/').unwrap_or(value));
    }
    let (user, rest) = value.split_once('@')?;
    let (host, path) = rest.split_once(':')?;
    let is_user = !user.is_empty()
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
    (is_user && is_host(host) && is_path(path)).then_some(value)
}

pub async fn remote_url<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory", "remote"])?;
    let remote = match params.get("remote").map(String::as_str) {
        None => "origin",
        Some(name) if !name.is_empty() && name.trim() == name => name,
        Some(_) => return None,
    };
    let args = ["remote", "get-url", "--", remote];
    let output = git(env, directory(&params)?, &args).await?;
    json(
        req,
        &json!({ "url": plain_address(output.strip_suffix('\n')?)? }),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Remote<'a> {
    name: &'a str,
    fetch_url: &'a str,
    push_url: &'a str,
}

fn parse_remotes(output: &str) -> Option<Vec<Remote<'_>>> {
    let mut remotes = Vec::new();
    let mut lines = output.lines();
    while let Some(fetch) = lines.next() {
        let (name, fetch) = fetch.split_once('\t')?;
        let (same, push) = lines.next()?.split_once('\t')?;
        // The original server collects them in an object, which moves or loses these.
        if name != same || is_special_key(name) {
            return None;
        }
        remotes.push(Remote {
            name,
            fetch_url: plain_address(fetch.strip_suffix(" (fetch)")?)?,
            push_url: plain_address(push.strip_suffix(" (push)")?)?,
        });
    }
    Some(remotes)
}

pub async fn remotes<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let root = root_of(env, directory(&params)?).await?;
    let output = git(env, &root, &["remote", "-v"]).await?;
    json(req, &parse_remotes(&output)?)
}

/// `Some(None)` when the setting does not exist. Several values, or any failure, is `None`.
async fn config(env: &ShellEnv, directory: &str, scope: &str, key: &str) -> Option<Option<String>> {
    let args = ["config", "--null", "--get-all", scope, key];
    let (code, output) = run(env, directory, &args).await?;
    match (code, output.strip_suffix('\0')) {
        (1, None) if output.is_empty() => Some(None),
        (0, Some(value)) if !value.contains(['\0', '\n']) => Some(Some(value.to_owned())),
        _ => None,
    }
}

async fn local_or_global(env: &ShellEnv, directory: &str, key: &str) -> Option<Option<String>> {
    match config(env, directory, "--local", key).await? {
        Some(value) if !value.is_empty() => Some(Some(value)),
        _ => global(env, directory, key).await,
    }
}

async fn global(env: &ShellEnv, directory: &str, key: &str) -> Option<Option<String>> {
    let value = config(env, directory, "--global", key).await?;
    Some(value.filter(|value| !value.is_empty()))
}

pub async fn current_identity<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let directory = directory(&params)?;
    let (name, email) = tokio::join!(
        local_or_global(env, directory, "user.name"),
        local_or_global(env, directory, "user.email")
    );
    json(req, &json!({ "userName": name?, "userEmail": email? }))
}

pub async fn global_identity<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    params(req, &[])?;
    let (name, email) = tokio::join!(
        global(env, "/", "user.name"),
        global(env, "/", "user.email")
    );
    json(req, &json!({ "userName": name?, "userEmail": email? }))
}

pub async fn has_local_identity<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let directory = directory(&params)?;
    let (name, email) = tokio::join!(
        config(env, directory, "--local", "user.name"),
        config(env, directory, "--local", "user.email")
    );
    let mut both = true;
    for value in [name?, email?].iter() {
        both &= !trim(value.as_deref().unwrap_or_default())?.is_empty();
    }
    json(req, &json!({ "hasLocalIdentity": both }))
}

pub async fn worktree_type<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
        "--git-common-dir",
    ];
    let output = git(env, directory(&params)?, &args).await?;
    let (own, common) = output.strip_suffix('\n')?.split_once('\n')?;
    let linked = printed_folder(own)? != printed_folder(common)?;
    json(req, &json!({ "linked": linked }))
}

/// Only a clear yes. The original server explains why a folder is not a repository.
pub async fn check<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let root = root_of(env, directory(&params)?).await?;
    // It does not treat these as repositories.
    let home = std::env::var("HOME").ok()?;
    if root == "/" || root == home.trim_end_matches('/') {
        return None;
    }
    json(req, &json!({ "isGitRepository": true }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Stash<'a> {
    #[serde(rename = "ref")]
    reference: &'a str,
    message: &'a str,
    relative_time: &'a str,
    hash: &'a str,
}

pub async fn stashes<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let root = root_of(env, directory(&params)?).await?;
    let list = ["stash", "list", "--format=%gd%x1f%H%x1f%cr%x1f%gs"];
    let output = git(env, &root, &list).await?;
    let mut stashes = Vec::new();
    for line in output.lines() {
        let mut fields = line.splitn(4, '\x1f');
        let (reference, hash) = (fields.next()?, fields.next()?);
        let (relative_time, message) = (fields.next()?, trim(fields.next()?)?);
        stashes.push(Stash {
            reference,
            message,
            relative_time,
            hash,
        });
    }
    let actions = match stashes.len() {
        0 => json!({ "available": true }),
        1 => {
            // Needs 2.33.1; the original server words the refusal for older versions.
            let version = git(env, &root, &["version"]).await?;
            let mut parts = version.strip_prefix("git version ")?.split('.');
            let number = |part: Option<&str>| part?.trim().parse::<u32>().ok();
            if (number(parts.next())?, number(parts.next())?) < (2, 34) {
                return None;
            }
            json!({ "available": true })
        }
        _ => json!({ "available": false, "reason": "multiple-stashes" }),
    };
    json(req, &json!({ "stashes": stashes, "hashActions": actions }))
}

/// Both ends of a range, if each names a commit that is already here. The original
/// server may have to fetch others first.
async fn range(env: &ShellEnv, root: &str, params: &super::Params) -> Option<String> {
    let mut ends = Vec::new();
    for name in ["base", "head"] {
        let end = params.get(name)?;
        if end.is_empty() || end.starts_with('-') || end.contains("..") || end.trim() != end {
            return None;
        }
        let commit = format!("{end}^{{commit}}");
        git(env, root, &["rev-parse", "--verify", "--quiet", &commit]).await?;
        ends.push(end.as_str());
    }
    Some(ends.join("..."))
}

pub async fn range_diff<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let known = ["directory", "base", "head", "context", "includeWorkingTree"];
    let params = params(req, &known)?;
    if params
        .get("includeWorkingTree")
        .is_some_and(|value| value == "true")
    {
        return None;
    }
    let context = match params.get("context") {
        Some(value) if value.is_empty() => return None,
        Some(value) => plain_number(value)?,
        None => 3,
    };
    let root = root_of(env, directory(&params)?).await?;
    let range = range(env, &root, &params).await?;
    let context = format!("-U{context}");
    let args = [
        "--literal-pathspecs",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &context,
        &range,
        "--",
    ];
    json(req, &json!({ "diff": git(env, &root, &args).await? }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RangeFile<'a> {
    path: &'a str,
    status: char,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_path: Option<&'a str>,
}

pub async fn range_files<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory", "base", "head", "includeWorkingTree"])?;
    if params
        .get("includeWorkingTree")
        .is_some_and(|value| value == "true")
    {
        return None;
    }
    let root = root_of(env, directory(&params)?).await?;
    let range = range(env, &root, &params).await?;
    let output = git(
        env,
        &root,
        &["diff", "--name-status", "-z", "-C", &range, "--"],
    )
    .await?;
    let mut files = Vec::new();
    let mut parts = output.split('\0').filter(|part| !part.is_empty());
    while let Some(status) = parts.next() {
        let status = status.chars().next()?;
        let previous_path = match status {
            'R' | 'C' => Some(parts.next()?),
            _ => None,
        };
        files.push(RangeFile {
            path: parts.next()?,
            status,
            previous_path,
        });
    }
    json(req, &json!({ "files": files }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_only_addresses_that_need_no_rewriting() {
        for (address, shown) in [
            ("https://github.com/a/b.git", "https://github.com/a/b.git"),
            ("https://github.com/a/b/", "https://github.com/a/b"),
            ("git@github.com:a/b.git", "git@github.com:a/b.git"),
        ] {
            assert_eq!(plain_address(address), Some(shown));
        }
        for address in [
            "https://user:secret@github.com/a/b",
            "https://token@github.com/a/b",
            "https://github.com/a/b?token=x",
            "https://github.com/a/b#x",
            "https://github.com:8443/a",
            "https://GitHub.com/a/b",
            "https://10.0.0.1/a",
            "https://github.com/a/../b",
            "ssh://git@github.com/a/b",
            "git@github.com:a/b?token=x",
            "git@github.com:/a",
            "/srv/a.git",
            "../a",
            "file:///srv/a",
            "",
        ] {
            assert_eq!(plain_address(address), None, "{address}");
        }
    }

    #[test]
    fn leaves_unusual_branch_lists_to_the_original_server() {
        let list = parse_branches("* main 1a2b3c one two\n+ tree 1a2b3d x\n  remotes/o/HEAD -> o/main\n  remotes/o/main 1a2b3c one\n").unwrap();
        assert_eq!(list.all, ["main", "tree", "remotes/o/main"]);
        assert_eq!(list.current, "main");
        assert!(parse_branches("* (HEAD detached at 1a2b3c) 1a2b3c x\n").is_none());
        assert!(parse_branches("* 123 1a2b3c x\n").is_none());
    }
}

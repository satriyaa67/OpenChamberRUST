//! Read-only Git routes. Each runs the same `git` commands as the original server.
//! A failing command, or output that is not UTF-8, leaves the request to it.

use std::{collections::HashMap, path::PathBuf, process::Stdio, sync::Arc};

use hyper::{Request, body::Bytes};
use serde::Serialize;
use serde_json::json;

use super::{Params, git_diff, git_refs as refs, git_stage, json, params, plain_path};
use crate::{proxy::Reply, shell_env::ShellEnv};

/// The original server reads command output up to this size.
const MAX_OUTPUT: usize = 20 * 1024 * 1024;
/// These it hands out as data URLs, not as text.
pub const DOCUMENTS: [&str; 6] = ["docx", "xlsx", "pptx", "odt", "ods", "odp"];

pub struct Git {
    env: Arc<ShellEnv>,
    /// Holds variables the user wants Git to run with; only the original server reads it.
    environment_file: PathBuf,
}

impl Git {
    /// `None` when a different Git program was chosen through the environment.
    pub fn new(env: Arc<ShellEnv>) -> Option<Self> {
        let chosen = |name| env.get(name).is_some_and(|value| !value.trim().is_empty());
        if chosen("GIT_BINARY") || chosen("OPENCHAMBER_GIT_BINARY") {
            return None;
        }
        let data = match std::env::var_os("OPENCHAMBER_DATA_DIR") {
            Some(value) if !value.is_empty() => std::path::absolute(value).ok()?,
            _ => PathBuf::from(std::env::var_os("HOME")?).join(".config/openchamber"),
        };
        Some(Self {
            env,
            environment_file: data.join("environment.json"),
        })
    }

    pub async fn change(&self, req: &Request<Bytes>) -> Option<Reply> {
        self.has_no_variables().await?;
        git_stage::answer(&self.env, req).await
    }

    /// Anything but a clear "does not exist" means there may be variables to apply.
    async fn has_no_variables(&self) -> Option<()> {
        let exists = tokio::fs::try_exists(&self.environment_file).await.ok()?;
        (!exists).then_some(())
    }

    pub async fn answer<B>(&self, req: &Request<B>) -> Option<Reply> {
        self.has_no_variables().await?;
        let env = &*self.env;
        match req.uri().path() {
            "/api/git/toplevel" => toplevel(env, req).await,
            "/api/git/primary-root" => primary_root(env, req).await,
            "/api/git/log" => log(env, req).await,
            "/api/git/commit-files" => commit_files(env, req).await,
            "/api/git/commit-diff" => commit_diff(env, req).await,
            "/api/git/commit-file-diff" => commit_file_diff(env, req).await,
            "/api/git/branches" => refs::branches(env, req).await,
            "/api/git/remotes" => refs::remotes(env, req).await,
            "/api/git/remote-url" => refs::remote_url(env, req).await,
            "/api/git/current-identity" => refs::current_identity(env, req).await,
            "/api/git/global-identity" => refs::global_identity(env, req).await,
            "/api/git/has-local-identity" => refs::has_local_identity(env, req).await,
            "/api/git/worktree-type" => refs::worktree_type(env, req).await,
            "/api/git/check" => refs::check(env, req).await,
            "/api/git/stashes" => refs::stashes(env, req).await,
            "/api/git/diff" => git_diff::diff(env, req).await,
            "/api/git/file-diff" => git_diff::file_diff(env, req).await,
            "/api/git/range-diff" => refs::range_diff(env, req).await,
            "/api/git/range-files" => refs::range_files(env, req).await,
            _ => None,
        }
    }
}

/// The module a route belongs to. Checked before anything else, so other Git routes are
/// forwarded without delay.
pub fn module_of(path: &str) -> Option<&'static str> {
    match path.strip_prefix("/api/git/")? {
        "toplevel" | "primary-root" | "log" | "commit-files" | "commit-diff"
        | "commit-file-diff" => Some("git-read"),
        "branches" | "remotes" | "remote-url" | "current-identity" | "global-identity"
        | "has-local-identity" | "worktree-type" | "check" | "stashes" => Some("git-refs"),
        "range-diff" | "range-files" => Some("git-range"),
        "diff" | "file-diff" => Some("git-diff"),
        _ => None,
    }
}

/// The output of a command that succeeded.
pub async fn git(env: &ShellEnv, directory: &str, args: &[&str]) -> Option<String> {
    let (code, output) = run(env, directory, args).await?;
    (code == 0).then_some(output)
}

/// The exit code and output.
pub async fn run(env: &ShellEnv, directory: &str, args: &[&str]) -> Option<(i32, String)> {
    let mut command = command(env, directory, args)?;
    read(command.kill_on_drop(true)).await
}

/// Like `git`, but the command runs to its end even if nobody waits for the answer.
pub async fn finish(env: &ShellEnv, directory: &str, args: &[&str]) -> Option<String> {
    let mut command = command(env, directory, args)?;
    let task = tokio::spawn(async move { read(&mut command).await });
    let (code, output) = task.await.ok()??;
    (code == 0).then_some(output)
}

async fn read(command: &mut tokio::process::Command) -> Option<(i32, String)> {
    let output = command.stdout(Stdio::piped()).output().await.ok()?;
    if output.stdout.len() > MAX_OUTPUT {
        return None;
    }
    Some((
        output.status.code()?,
        String::from_utf8(output.stdout).ok()?,
    ))
}

/// Killed halfway, a command that changes something would leave its lock file behind, so
/// this one runs to its end.
pub fn command(env: &ShellEnv, directory: &str, args: &[&str]) -> Option<tokio::process::Command> {
    let mut command = tokio::process::Command::from(env.git()?);
    command
        .args(args)
        .current_dir(directory)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(name);
    }
    Some(command)
}

pub fn directory(params: &Params) -> Option<&str> {
    plain_path(params.get("directory")?)
}

fn is_hash(value: &str, longest: usize) -> bool {
    (7..=longest).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A path below the repository root, written the way Git writes it.
pub fn is_repo_path(value: &str) -> bool {
    value.trim() == value
        && !value.contains(['\0', '\\'])
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A folder name Git printed. `None` when it would need cleaning up first.
pub fn printed_folder(line: &str) -> Option<&str> {
    (line.starts_with('/') && line.trim() == line && !line.contains('\\')).then_some(line)
}

pub async fn root_of(env: &ShellEnv, directory: &str) -> Option<String> {
    let output = git(env, directory, &["rev-parse", "--show-toplevel"]).await?;
    printed_folder(output.strip_suffix('\n')?).map(str::to_owned)
}

async fn toplevel<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let output = git(
        env,
        directory(&params)?,
        &["rev-parse", "--show-toplevel", "--show-prefix"],
    )
    .await?;
    let (root, prefix) = output.split_once('\n')?;
    let root = printed_folder(root)?;
    let prefix = prefix.lines().next().unwrap_or_default();
    let prefix = prefix.trim().trim_end_matches('/');
    json(req, &json!({ "root": root, "prefix": prefix }))
}

async fn primary_root<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory"])?;
    let output = git(
        env,
        directory(&params)?,
        &["rev-parse", "--absolute-git-dir"],
    )
    .await?;
    let folder = printed_folder(output.strip_suffix('\n')?)?;
    let root = match folder.strip_suffix("/.git") {
        Some(root) => root,
        // A linked worktree belongs to the folder that holds the repository.
        None => folder.split_once("/.git/worktrees/")?.0,
    };
    if root.is_empty() {
        return None;
    }
    json(req, &json!({ "root": root }))
}

#[derive(Serialize, Clone)]
struct Commit {
    hash: String,
    date: String,
    message: String,
    refs: String,
    body: String,
    author_name: String,
    author_email: String,
    #[serde(rename = "filesChanged")]
    files_changed: u64,
    insertions: u64,
    deletions: u64,
    parents: Vec<String>,
}

/// Fields end with 0x1f, records start with 0x1e; the totals follow the last field.
const LOG_FORMAT: &str = "--pretty=format:%x1e%H%x1f%aI%x1f%s%x1f%D%x1f%b%x1f%aN%x1f%aE%x1f%P%x1f";
const LOG_FORMAT_ALL: &str =
    "--pretty=format:%x1e%H%x1f%ad%x1f%s%x1f%D%x1f%x1f%an%x1f%ae%x1f%P%x1f";

fn parse_log(output: &str) -> Option<Vec<Commit>> {
    // The original server's own separators; it would split such a text differently.
    if output.contains(" ò") || output.contains("òò") {
        return None;
    }
    let mut commits = Vec::new();
    for record in output.split('\x1e').skip(1) {
        let fields: Vec<&str> = record.split('\x1f').collect();
        let [
            hash,
            date,
            message,
            refs,
            body,
            author_name,
            author_email,
            parents,
            totals,
        ] = fields[..]
        else {
            return None;
        };
        let mut commit = Commit {
            hash: hash.into(),
            date: date.into(),
            message: message.into(),
            refs: refs.into(),
            body: body.into(),
            author_name: author_name.into(),
            author_email: author_email.into(),
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            parents: parents
                .split(' ')
                .filter(|p| !p.is_empty())
                .map(Into::into)
                .collect(),
        };
        for part in totals.trim().split(", ").filter(|part| !part.is_empty()) {
            let (count, what) = part.trim().split_once(' ')?;
            let count = count.parse().ok()?;
            match what {
                "file changed" | "files changed" => commit.files_changed = count,
                "insertion(+)" | "insertions(+)" => commit.insertions = count,
                "deletion(-)" | "deletions(-)" => commit.deletions = count,
                _ => return None,
            }
        }
        commits.push(commit);
    }
    Some(commits)
}

async fn log<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory", "maxCount", "all"])?;
    let count = match params.get("maxCount") {
        Some(value) => plain_number(value).filter(|count| *count > 0)?,
        None => 50,
    };
    let count = format!("--max-count={count}");
    let directory = directory(&params)?;
    // With these the original server's log holds other text.
    let settings = r"^(i18n\..*encoding|log\.showsignature)$";
    let settings = ["config", "--name-only", "--get-regexp", settings];
    let (root, settings) = tokio::join!(root_of(env, directory), run(env, directory, &settings));
    let root = root?;
    if !matches!(settings?, (0 | 1, names) if names.is_empty()) {
        return None;
    }
    let all = params.get("all").is_some_and(|value| value == "true");
    let output = if all {
        let args = [
            "log",
            &count,
            "--all",
            "--topo-order",
            "--date=iso",
            LOG_FORMAT_ALL,
            "--shortstat",
        ];
        git(env, &root, &args).await?
    } else {
        git(env, &root, &["log", &count, LOG_FORMAT, "--shortstat"]).await?
    };
    let commits = parse_log(&output)?;
    json(
        req,
        &json!({ "all": commits, "latest": commits.first(), "total": commits.len() }),
    )
}

/// Digits only: the original server also takes `12abc`, signs and fractions.
pub fn plain_number(value: &str) -> Option<u32> {
    (value.len() <= 9 && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())?
}

/// The repository root and the full commit id.
async fn commit_in(env: &ShellEnv, directory: &str, hash: &str) -> Option<(String, String)> {
    let revision = format!("{hash}^{{commit}}");
    let verify = ["rev-parse", "--verify", "--end-of-options", &revision];
    let (root, commit) = tokio::join!(root_of(env, directory), git(env, directory, &verify));
    Some((root?, commit?.trim().to_owned()))
}

fn show<'a>(commit: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "show",
        "--format=",
        "--root",
        "--diff-merges=first-parent",
        "--find-renames",
        commit,
    ];
    args.extend(rest);
    args
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CommitFile<'a> {
    path: &'a str,
    insertions: u64,
    deletions: u64,
    is_binary: bool,
    change_type: char,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_path: Option<&'a str>,
}

/// `added \t removed \t path`, or an empty path followed by the old and new name.
fn parse_totals(output: &str) -> Option<HashMap<&str, (u64, u64, bool)>> {
    let mut totals = HashMap::new();
    let mut parts = output.split('\0');
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        let mut columns = part.splitn(3, '\t');
        let (added, removed, path) = (columns.next()?, columns.next()?, columns.next()?);
        let path = if path.is_empty() { parts.nth(1)? } else { path };
        let count = |value: &str| match value {
            "-" => Some(0),
            _ => value.parse().ok(),
        };
        totals.insert(path, (count(added)?, count(removed)?, added == "-"));
    }
    Some(totals)
}

fn parse_files<'a>(numstat: &'a str, names: &'a str) -> Option<Vec<CommitFile<'a>>> {
    let totals = parse_totals(numstat)?;
    let mut files = Vec::new();
    let mut parts = names.split('\0');
    while let Some(status) = parts.next() {
        let Some(change_type) = status.chars().next() else {
            continue;
        };
        let previous_path = match change_type {
            'R' | 'C' => Some(parts.next()?),
            _ => None,
        };
        let path = parts.next()?;
        let &(insertions, deletions, is_binary) = totals.get(path)?;
        files.push(CommitFile {
            path,
            insertions,
            deletions,
            is_binary,
            change_type,
            previous_path,
        });
    }
    Some(files)
}

async fn commit_files<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(req, &["directory", "hash"])?;
    let hash = params.get("hash").filter(|hash| is_hash(hash, 64))?;
    let (root, commit) = commit_in(env, directory(&params)?, hash).await?;
    let (numstat, names) = (
        show(&commit, &["--numstat", "-z", "--"]),
        show(&commit, &["--name-status", "-z", "--"]),
    );
    let (numstat, names) = tokio::join!(git(env, &root, &numstat), git(env, &root, &names));
    let (numstat, names) = (numstat?, names?);
    json(req, &json!({ "files": parse_files(&numstat, &names)? }))
}

async fn commit_diff<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(
        req,
        &["directory", "hash", "path", "previousPath", "context"],
    )?;
    let hash = params.get("hash").filter(|hash| is_hash(hash, 64))?;
    let context = match params.get("context") {
        Some(value) if !value.is_empty() => plain_number(value)?,
        Some(_) => return None,
        None => 3,
    };
    let mut paths = Vec::new();
    for name in ["path", "previousPath"] {
        if let Some(path) = params.get(name) {
            if !is_repo_path(path) {
                return None;
            }
            paths.push(format!(":(literal){path}"));
        }
    }
    let (root, commit) = commit_in(env, directory(&params)?, hash).await?;
    let context = format!("-U{context}");
    let mut args = show(
        &commit,
        &[
            "--no-color",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &context,
            "--",
        ],
    );
    args.extend(paths.iter().map(String::as_str));
    json(req, &json!({ "diff": git(env, &root, &args).await? }))
}

async fn commit_file_diff<B>(env: &ShellEnv, req: &Request<B>) -> Option<Reply> {
    let params = params(
        req,
        &["directory", "hash", "path", "previousPath", "binary"],
    )?;
    let hash = params.get("hash").filter(|hash| is_hash(hash, 40))?;
    let path = params.get("path").filter(|path| is_repo_path(path))?;
    let extension = path.rsplit('.').next()?.to_lowercase();
    if params.get("binary").is_some_and(|value| value == "true")
        || DOCUMENTS.contains(&extension.as_str())
    {
        return None;
    }
    let root = root_of(env, directory(&params)?).await?;
    let (before, after) = (format!("{hash}^:{path}"), format!("{hash}:{path}"));
    let (before, after) = (["show", before.as_str()], ["show", after.as_str()]);
    let (original, modified) = tokio::join!(git(env, &root, &before), git(env, &root, &after));
    // One side is missing for added and deleted files. A failure for any other reason
    // looks the same, so the original server confirms those.
    let (original, modified) = (original?, modified?);
    json(
        req,
        &json!({ "original": original, "modified": modified, "isBinary": false }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_totals_after_a_body_with_blank_lines() {
        let log = "\x1ea1\x1fd\x1fsubject\x1f\x1fone\n\ntwo\n\x1fn\x1fe\x1fp1 p2\x1f\n 2 files changed, 1 insertion(+), 3 deletions(-)\n\x1ea2\x1fd\x1fs\x1f\x1f\x1fn\x1fe\x1f\x1f";
        let commits = parse_log(log).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].body, "one\n\ntwo\n");
        assert_eq!(commits[0].parents, ["p1", "p2"]);
        let first = &commits[0];
        assert_eq!(
            (first.files_changed, first.insertions, first.deletions),
            (2, 1, 3)
        );
        assert_eq!(commits[1].files_changed, 0);
        assert!(parse_log("\x1ea\x1fb").is_none());
    }

    #[test]
    fn reads_renames() {
        let files = parse_files("1\t2\ta\0-\t-\t\0old\0new\0", "M\0a\0R100\0old\0new\0").unwrap();
        assert_eq!((files[0].path, files[0].insertions), ("a", 1));
        assert_eq!(files[1].previous_path, Some("old"));
        assert!(files[1].is_binary);
        assert!(parse_files("", "M\0a\0").is_none());
    }
}

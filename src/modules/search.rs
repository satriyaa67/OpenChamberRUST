//! `GET /api/fs/search`: fuzzy file name search below one folder.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use hyper::{
    Request,
    header::{self, HeaderValue},
};
use serde::Serialize;

use super::{git::plain_number, is_real, json, params, plain_path};
use crate::{proxy::Reply, shell_env::ShellEnv};

const DEADLINE: Duration = Duration::from_secs(30);
const IGNORED_LIST_TIMEOUT: Duration = Duration::from_millis(2500);

struct Search {
    root: String,
    query: Vec<u16>,
    limit: usize,
    hidden: bool,
    gitignore: bool,
}

struct Found {
    name: String,
    relative: String,
    length: usize,
    score: i64,
}

#[derive(Serialize)]
struct File {
    name: String,
    path: String,
    #[serde(rename = "relativePath")]
    relative_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    extension: Option<String>,
}

fn utf16(value: &str) -> Vec<u16> {
    value.encode_utf16().collect()
}

fn is_boundary(unit: u16) -> bool {
    b"/_-. ".iter().any(|byte| u16::from(*byte) == unit)
}

/// The original server's scoring, in its UTF-16 units. Both sides are lower case.
fn score(query: &[u16], text: &[u16]) -> Option<i64> {
    let length = text.len() as i64;
    if let Some(at) = text.windows(query.len()).position(|part| part == query) {
        let bonus = match at {
            0 => 20,
            _ if is_boundary(text[at - 1]) => 15,
            _ => 0,
        };
        return Some(100 + bonus - (at as i64).min(20) - length / 5);
    }
    let (mut score, mut next, mut consecutive) = (0, 0, 0);
    for unit in query.iter().filter(|unit| **unit != u16::from(b' ')) {
        let gap = text[next..].iter().position(|other| other == unit)?;
        let at = next + gap;
        consecutive = if gap == 0 { consecutive + 1 } else { 0 };
        score += 10 + (18 - at as i64).max(0) - (gap as i64).min(10);
        score += match at {
            0 => 12,
            _ if is_boundary(text[at - 1]) => 10,
            _ => 0,
        };
        score += if consecutive > 0 { 12 } else { 0 };
        next = at + 1;
    }
    Some(score + (24 - length / 3).max(0))
}

/// Order of JavaScript's `localeCompare` for printable ASCII.
const COLLATION: &[u8] = b" _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";

/// `None` where the order depends on more than ASCII rules.
fn locale_compare(a: &str, b: &str, turkish: bool) -> Option<Ordering> {
    let rank = |byte: u8| {
        COLLATION
            .iter()
            .position(|c| *c == byte.to_ascii_lowercase())
    };
    let mut case = Ordering::Equal;
    let mut primary = Ordering::Equal;
    if a.len() != b.len() || (turkish && (a.contains('I') || b.contains('I'))) {
        return None;
    }
    for (x, y) in a.bytes().zip(b.bytes()) {
        primary = primary.then(rank(x)?.cmp(&rank(y)?));
        // Lower case sorts first.
        case = case.then(x.is_ascii_uppercase().cmp(&y.is_ascii_uppercase()));
    }
    Some(primary.then(case))
}

/// Whether names sort by Turkish rules; `None` for languages whose order is not known here.
/// Looks at both environments, because the original server picks its language early.
fn sorts_turkish(env: &ShellEnv) -> Option<bool> {
    const NAMES: [&str; 3] = ["LC_ALL", "LC_MESSAGES", "LANG"];
    const KNOWN: [&str; 9] = ["", "C", "POSIX", "en", "de", "fr", "it", "pt", "nl"];
    let own = |name: &&str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let merged = |name: &&str| env.get(name).filter(|value| !value.is_empty());
    let own = NAMES.iter().find_map(own).unwrap_or_default();
    let merged = NAMES.iter().find_map(merged).unwrap_or_default();
    let mut turkish = false;
    for value in [own.as_str(), merged] {
        let language = value.split(['_', '.', '-', '@']).next()?;
        turkish |= language == "tr";
        if language != "tr" && !KNOWN.contains(&language) {
            return None;
        }
    }
    Some(turkish)
}

/// What Git ignores below `root`; empty when it is no repository or Git takes too long.
fn ignored_below(env: &ShellEnv, root: &Path) -> HashSet<Vec<u8>> {
    let run = || -> std::io::Result<Vec<u8>> {
        let mut child = env
            .git()
            .ok_or(std::io::ErrorKind::NotFound)?
            .arg("-C")
            .arg(root)
            .args([
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ])
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdout = child.stdout.take().expect("piped");
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut output = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut output);
            let _ = send.send(output);
        });
        let output = receive
            .recv_timeout(IGNORED_LIST_TIMEOUT)
            .unwrap_or_default();
        let _ = child.kill();
        child.wait()?;
        Ok(output)
    };
    run()
        .unwrap_or_default()
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| path.strip_suffix(b"/").unwrap_or(path).to_vec())
        .collect()
}

fn find(env: &ShellEnv, search: &Search) -> Option<Vec<Found>> {
    let started = Instant::now();
    let root = PathBuf::from(&search.root);
    if !is_real(&root) || !root.is_dir() {
        return None;
    }
    let mut found = Vec::new();
    let mut ignored: HashMap<PathBuf, HashSet<Vec<u8>>> = HashMap::new();
    // Folder, its path below the search root, and the repository it belongs to.
    let mut queue = VecDeque::from([(root.clone(), String::new(), root)]);
    'folders: while let Some((folder, relative, mut repository)) = queue.pop_front() {
        if started.elapsed() > DEADLINE {
            return None;
        }
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&folder).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            entries.push((name, entry.file_type().ok()?));
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if entries.iter().any(|(name, _)| name == ".git") {
            repository = folder.clone();
        }
        let skip = if search.gitignore {
            if !ignored.contains_key(&repository) {
                ignored.insert(repository.clone(), ignored_below(env, &repository));
            }
            ignored.get(&repository)
        } else {
            None
        };
        // Git prints "./" when the whole folder is ignored.
        if skip.is_some_and(|skip| skip.contains(&b"."[..])) {
            continue;
        }
        let in_repository = folder.strip_prefix(&repository).ok()?.to_str()?.to_owned();
        for (name, kind) in entries {
            if !search.hidden && name.starts_with('.') {
                continue;
            }
            let below = |parent: &str| match parent {
                "" => name.clone(),
                _ => format!("{parent}/{name}"),
            };
            if skip.is_some_and(|skip| skip.contains(below(&in_repository).as_bytes())) {
                continue;
            }
            let path = below(&relative);
            if kind.is_dir() {
                if !matches!(name.to_lowercase().as_str(), ".git" | "node_modules") {
                    queue.push_back((folder.join(&name), path, repository.clone()));
                }
            } else if kind.is_file() {
                let score = if search.query.is_empty() {
                    0
                } else {
                    match score(&search.query, &utf16(&path.to_lowercase())) {
                        Some(score) => score,
                        None => continue,
                    }
                };
                let length = path.encode_utf16().count();
                found.push(Found {
                    name,
                    relative: path,
                    length,
                    score,
                });
                if search.query.is_empty() && found.len() >= search.limit {
                    // The original server has opened the next folders by now and fails if
                    // it may not read one.
                    if queue.iter().any(|next| std::fs::read_dir(&next.0).is_err()) {
                        return None;
                    }
                    break 'folders;
                }
            }
        }
    }
    Some(found)
}

/// Best first. `None` when a tie cannot be ordered the way the original server would.
fn rank(mut found: Vec<Found>, turkish: Option<bool>) -> Option<Vec<Found>> {
    let mut unsure = false;
    found.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(a.length.cmp(&b.length))
            .then_with(|| {
                turkish
                    .and_then(|turkish| locale_compare(&a.relative, &b.relative, turkish))
                    .unwrap_or_else(|| {
                        unsure = true;
                        a.relative.cmp(&b.relative)
                    })
            })
    });
    (!unsure).then_some(found)
}

pub async fn search<B>(req: &Request<B>, env: &Arc<ShellEnv>) -> Option<Reply> {
    if std::env::var_os("OPENCHAMBER_GIT_CHECK_IGNORE_TIMEOUT_MS").is_some() {
        return None;
    }
    let params = params(
        req,
        &[
            "directory",
            "query",
            "limit",
            "includeHidden",
            "respectGitignore",
        ],
    )?;
    let query = params.get("query").map_or("", |query| query.trim());
    let search = Search {
        root: plain_path(params.get("directory")?)?.to_owned(),
        query: utf16(&query.to_lowercase()),
        limit: match params.get("limit") {
            Some(value) => plain_number(value)?.clamp(1, 500) as usize,
            None => 60,
        },
        hidden: params
            .get("includeHidden")
            .is_some_and(|value| value == "true"),
        gitignore: params
            .get("respectGitignore")
            .is_none_or(|value| value != "false"),
    };
    let env = env.clone();
    let files = tokio::task::spawn_blocking(move || {
        let mut found = find(&env, &search)?;
        if !search.query.is_empty() {
            found = rank(found, sorts_turkish(&env))?;
        }
        found.truncate(search.limit);
        let files = found.into_iter().map(|file| {
            let path = Path::new(&search.root).join(&file.relative);
            Some(File {
                path: path.into_os_string().into_string().ok()?,
                extension: file
                    .name
                    .rsplit_once('.')
                    .map(|(_, end)| end.to_lowercase()),
                name: file.name,
                relative_path: file.relative,
            })
        });
        files.collect::<Option<Vec<File>>>()
    })
    .await
    .ok()??;
    let mut reply = json(req, &serde_json::json!({ "files": files }))?;
    reply
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_like_javascript() {
        let compare = |a, b| locale_compare(a, b, false);
        assert_eq!(compare("a/b", "a_b"), Some(Ordering::Greater));
        assert_eq!(compare("Ab", "aa"), Some(Ordering::Greater));
        assert_eq!(compare("ab", "Ab"), Some(Ordering::Less));
        assert_eq!(compare("ş", "s "), None);
        assert_eq!(locale_compare("I", "i", true), None);
    }
}

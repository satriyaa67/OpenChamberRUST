//! Routes answered in Rust. Every handler returns `None` when the request is not a
//! plain success, and the original server then produces the answer, errors included.

mod fs;
mod fs_change;
mod fs_read;
mod git;
mod git_diff;
mod git_refs;
mod git_stage;
mod saves;
mod search;
mod ui_static;

use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::Arc,
};

use base64::Engine;
use http_body_util::BodyExt;
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderMap, HeaderName, HeaderValue},
};
use sha1::{Digest, Sha1};
use tokio::sync::OwnedMutexGuard;

use crate::{
    Error, gate,
    proxy::{Proxy, Reply, empty, error_reply, full},
    shell_env::ShellEnv,
};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Compat {
    upstream_version: String,
    modules: HashSet<String>,
}

pub struct Modules {
    enabled: HashSet<String>,
    ui: ui_static::UiStatic,
    env: Arc<ShellEnv>,
    git: Option<git::Git>,
    turns: fs_change::Turns,
    saves: saves::Saves,
    common_headers: HeaderMap,
}

const COMMON_HEADERS: [&str; 4] = [
    "x-robots-tag",
    "x-content-type-options",
    "referrer-policy",
    "content-security-policy",
];

impl Modules {
    pub async fn load(package_dir: &Path, proxy: &Proxy) -> Result<Self, Error> {
        let compat: Compat = serde_json::from_str(include_str!("../compat.json"))?;
        let package: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(package_dir.join("package.json")).await?)?;
        let version = package["version"].as_str().unwrap_or("unknown");

        // The routes were compared with one release. On any other, forward everything.
        let mut enabled = compat.modules;
        if version != compat.upstream_version {
            println!(
                "original server is {version}, routes were verified with {}: forwarding everything",
                compat.upstream_version
            );
            enabled.clear();
        }
        if let Ok(disabled) = std::env::var("OPENCHAMBER_RUST_DISABLE") {
            for name in disabled.split(',') {
                if name.trim() == "all" {
                    enabled.clear()
                } else {
                    enabled.remove(name.trim());
                }
            }
        }

        // These depend on the original server's settings, so take them from its answer.
        let page = proxy.get("/", None).await?;
        let mut common_headers = HeaderMap::new();
        for name in COMMON_HEADERS {
            if let Some(value) = page.headers().get(name) {
                common_headers.insert(HeaderName::from_static(name), value.clone());
            }
        }
        // A custom or absent UI folder is the original server's business.
        let dist = package_dir.join("dist");
        if std::env::var_os("OPENCHAMBER_DIST_DIR").is_some()
            || !page.status().is_success()
            || !dist.is_dir()
        {
            enabled.remove("ui-static");
        }
        // The original server then adds headers for pages of other local servers.
        let is_on = |name| std::env::var_os(name).is_some_and(|value| value == "1");
        if is_on("OPENCHAMBER_ELECTRON_DEV") || is_on("OPENCHAMBER_ALLOW_DEV_ORIGINS") {
            for name in ["fs-write", "fs-change", "fs-upload", "git-stage"] {
                enabled.remove(name);
            }
        }
        if std::env::var_os("OPENCHAMBER_FS_UPLOAD_MAX_BYTES").is_some() {
            enabled.remove("fs-upload");
        }
        let env = Arc::new(ShellEnv::load().await);
        let git = git::Git::new(env.clone());
        if git.is_none() {
            for name in ["git-read", "git-refs", "git-range", "git-diff", "git-stage"] {
                enabled.remove(name);
            }
        }
        Ok(Self {
            enabled,
            ui: ui_static::UiStatic::new(dist),
            env,
            git,
            turns: fs_change::Turns::default(),
            saves: saves::Saves::default(),
            common_headers,
        })
    }

    pub fn describe(&self) -> String {
        if self.enabled.is_empty() {
            return "nothing".into();
        }
        let mut names: Vec<&str> = self.enabled.iter().map(String::as_str).collect();
        names.sort_unstable();
        names.join(", ")
    }

    pub async fn try_answer<B>(&self, req: &Request<B>, proxy: &Proxy) -> Option<Reply> {
        if self.enabled.is_empty() || !gate::is_plain_local_get(req) {
            return None;
        }
        let path = req.uri().path();
        let module = module_of(path);
        if !self.enabled.contains(module) {
            return None;
        }
        // The only place that lets a request reach data, so no route can miss it.
        if module != "ui-static" && !gate::is_authorized(proxy, req.headers()).await {
            return None;
        }
        let mut reply = match path {
            "/api/fs/list" => fs::list(req).await?,
            "/api/fs/directory-stat" => fs::directory_stat(req).await?,
            "/api/fs/search" => search::search(req, &self.env).await?,
            "/api/fs/read" => fs_read::read(req).await?,
            "/api/fs/stat" => fs_read::stat(req).await?,
            _ if module == "ui-static" => self.ui.answer(req).await?,
            _ => self.git.as_ref()?.answer(req).await?,
        };
        self.mark(&mut reply);
        Some(reply)
    }

    /// Whether the request is a change that may be made in Rust, so its body is worth reading.
    fn may_change<B>(&self, req: &Request<B>) -> bool {
        let module = match req.uri().path() {
            "/api/git/stage" | "/api/git/unstage" => Some("git-stage"),
            path => fs_change::module_of(path),
        };
        module.is_some_and(|name| self.enabled.contains(name)) && gate::is_plain_local_post(req)
    }

    fn changes_index<B>(&self, req: &Request<B>) -> bool {
        self.enabled.contains("git-stage") && git_stage::changes_index(req.uri().path())
    }

    /// Takes a change that is made here, or must not run at the same time as one made here.
    /// Call it at once: it gives a save its place in the order.
    pub fn accept<B>(&self, req: &Request<B>) -> Option<Option<saves::Place>> {
        if req.method() != Method::POST {
            return None;
        }
        let path = req.uri().path();
        if self.enabled.contains("fs-write") && fs_change::module_of(path) == Some("fs-write") {
            return Some(Some(self.saves.enter()));
        }
        (self.may_change(req) || self.changes_index(req)).then_some(None)
    }

    async fn repository_turn<B>(&self, req: &Request<B>) -> Option<OwnedMutexGuard<()>> {
        let root = git_stage::repository(&self.env, req).await?;
        Some(self.turns.wait(format!("repository {root}")).await)
    }

    /// Makes the change here or lets the original server make it, never both.
    pub async fn change(
        &self,
        req: Request<Incoming>,
        place: Option<saves::Place>,
        proxy: &Proxy,
    ) -> Reply {
        let here = self.may_change(&req);
        if !here && !(place.is_some() && gate::has_readable_body(&req)) {
            if let Some(place) = &place {
                place.wait(saves::File::Any).await;
            }
            let _turn = match self.changes_index(&req) {
                true => self.repository_turn(&req).await,
                false => None,
            };
            return proxy.forward(req).await;
        }

        let (parts, body) = req.into_parts();
        let Ok(body) = body.collect().await else {
            return error_reply(StatusCode::BAD_REQUEST, "Incomplete body");
        };
        let req = Request::from_parts(parts, body.to_bytes());
        let is_first = match &place {
            Some(place) => place.wait(saves::File::named_in(req.body())).await,
            None => true,
        };
        let is_git = self.changes_index(&req);
        let _turn = match is_git {
            true => self.repository_turn(&req).await,
            false => None,
        };
        if here && is_first && gate::is_authorized(proxy, req.headers()).await {
            let reply = match &self.git {
                Some(git) if is_git => git.change(&req).await,
                _ => fs_change::answer(&req).await,
            };
            if let Some(mut reply) = reply {
                self.mark(&mut reply);
                return reply;
            }
        }
        proxy.forward(req.map(full)).await
    }

    fn mark(&self, reply: &mut Reply) {
        for (name, value) in &self.common_headers {
            reply.headers_mut().insert(name.clone(), value.clone());
        }
        reply
            .headers_mut()
            .insert("x-openchamber-rust", HeaderValue::from_static("rust"));
    }
}

/// The module that answers a path. An API path of no module gets a name that is never enabled.
fn module_of(path: &str) -> &'static str {
    match path {
        "/api/fs/list" => "fs-list",
        "/api/fs/directory-stat" => "fs-directory-stat",
        "/api/fs/search" => "fs-search",
        "/api/fs/read" | "/api/fs/stat" => "fs-read",
        _ => match git::module_of(path) {
            Some(module) => module,
            None if path == "/" || path.starts_with("/assets/") => "ui-static",
            None => "",
        },
    }
}

/// Folders of remote machines and isolated spaces are written as paths below these
/// roots and belong to another computer or container.
const REMOTE_ROOTS: [&str; 2] = ["/spaces", "/nodes"];

/// An absolute path that needs no normalization. `..`, `~`, doubled slashes, surrounding
/// spaces and Windows paths are left to the original server.
fn plain_path(value: &str) -> Option<&str> {
    let path = if value.len() > 1 {
        value.strip_suffix('/').unwrap_or(value)
    } else {
        value
    };
    let plain = path == "/"
        || (path.starts_with('/')
            && path[1..]
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".."));
    let remote = REMOTE_ROOTS.iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    });
    // JavaScript also trims the byte order mark.
    let clean = path.trim() == path && !path.contains(['\0', '\\', '\u{feff}']);
    (plain && clean && !remote).then_some(path)
}

/// Whether a folder's path has no links in it. The original server remembers for ten minutes
/// where a link pointed, so it answers for the others.
fn is_real(folder: &Path) -> bool {
    std::fs::canonicalize(folder).is_ok_and(|real| real.as_os_str() == folder.as_os_str())
}

type Params = BTreeMap<String, String>;

/// The query, if every parameter is known, appears once and is valid text.
fn params<B>(req: &Request<B>, known: &[&str]) -> Option<Params> {
    // The header names the active project and can route the request to another machine.
    let mut directories = req.headers().get_all("x-opencode-directory").iter();
    let directory = directories.next();
    if directories.next().is_some() {
        return None;
    }
    if let Some(value) = directory {
        let value = value.to_str().ok()?.replace('+', "%2B");
        let decoded = form_urlencoded::parse(format!("v={value}").as_bytes())
            .next()?
            .1
            .into_owned();
        plain_path(&decoded)?;
    }
    let mut params = Params::new();
    for (name, value) in form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes()) {
        if !known.contains(&name.as_ref()) || value.contains('\u{fffd}') {
            return None;
        }
        if params
            .insert(name.into_owned(), value.into_owned())
            .is_some()
        {
            return None;
        }
    }
    Some(params)
}

/// Express' weak validator: hex length and the first 27 characters of the SHA-1.
fn body_etag(body: &[u8]) -> String {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha1::digest(body));
    format!("W/\"{:x}-{}\"", body.len(), &hash[..27])
}

/// `None` when only the original server can judge the request's cache conditions.
fn reply_with<B>(
    req: &Request<B>,
    content_type: &'static str,
    etag: &str,
    body: Vec<u8>,
) -> Option<Reply> {
    let headers = req.headers();
    if headers.contains_key(header::IF_MODIFIED_SINCE)
        && !headers.contains_key(header::IF_NONE_MATCH)
    {
        return None;
    }
    let list = |name| {
        let value = headers.get(name)?.to_str().ok()?;
        Some(value.split(',').map(str::trim))
    };
    let no_cache =
        list(header::CACHE_CONTROL).is_some_and(|mut parts| parts.any(|part| part == "no-cache"));
    if list(header::IF_NONE_MATCH).is_some_and(|mut tags| tags.any(|tag| tag == "*")) {
        return None;
    }
    let unchanged = !no_cache
        && headers
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .any(|tag| tag.trim().trim_start_matches("W/") == etag.trim_start_matches("W/"))
            });
    let mut reply = Response::new(if unchanged { empty() } else { full(body) });
    if unchanged {
        *reply.status_mut() = StatusCode::NOT_MODIFIED;
    } else {
        reply
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    }
    reply.headers_mut().insert(header::ETAG, etag.parse().ok()?);
    Some(reply)
}

fn json<B>(req: &Request<B>, value: &impl serde::Serialize) -> Option<Reply> {
    let body = serde_json::to_vec(value).ok()?;
    let etag = body_etag(&body);
    reply_with(req, "application/json; charset=utf-8", &etag, body)
}

#[cfg(test)]
mod tests {
    use super::plain_path;

    #[test]
    fn accepts_only_paths_that_mean_themselves() {
        assert_eq!(plain_path("/"), Some("/"));
        assert_eq!(plain_path("/a/b/"), Some("/a/b"));
        assert_eq!(plain_path("/a/ş b"), Some("/a/ş b"));
        for path in [
            "",
            "a",
            "~/a",
            "/a/../b",
            "/a//b",
            "/a/./b",
            "/a ",
            "/a//",
            "C:\\a",
            "/spaces/x/p",
            "/nodes/x",
            "/a\\b",
            "/a\u{feff}",
        ] {
            assert_eq!(plain_path(path), None, "{path}");
        }
    }
}

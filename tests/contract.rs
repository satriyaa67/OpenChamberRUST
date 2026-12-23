//! Sends the same request to the original server and through the gateway and
//! requires the same answer. Needs `scripts/fetch-upstream.sh` to have run.
//! Uses a throwaway home folder, so no real settings are read or written.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Gateway {
    process: Child,
    port: u16,
    upstream_port: u16,
    home: PathBuf,
}

impl Gateway {
    fn start(name: &str, env: &[(&str, &str)]) -> Self {
        let package = package_dir();
        let home = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("openchamber-rust-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_openchamber-rust"));
        command
            .args(["--port", "0", "--upstream-dir"])
            .arg(package)
            .env_remove("OPENCHAMBER_UI_PASSWORD")
            .env_remove("OPENCODE_UI_PASSWORD")
            .env("HOME", &home)
            .env("OPENCHAMBER_DATA_DIR", home.join("data"))
            .env("OPENCHAMBER_SKIP_OPENCODE_START", "true")
            .env("OPENCHAMBER_RELAY_HOST", "off")
            .envs(env.iter().copied())
            .stdout(Stdio::piped());
        let mut process = command.spawn().unwrap();
        let mut lines = BufReader::new(process.stdout.take().unwrap()).lines();
        let (port, upstream_port) = loop {
            let line = lines
                .next()
                .expect("gateway ended before listening")
                .unwrap();
            println!("{line}");
            if let Some(rest) = line.strip_prefix("listening on http://127.0.0.1:") {
                let (port, rest) = rest.split_once(' ').unwrap();
                let upstream = rest.rsplit(' ').next().unwrap().trim_end_matches(')');
                break (port.parse().unwrap(), upstream.parse().unwrap());
            }
        };
        std::thread::spawn(move || lines.for_each(drop));
        Self {
            process,
            port,
            upstream_port,
            home,
        }
    }

    fn both(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (Answer, Answer) {
        (
            send(self.upstream_port, method, target, headers, body),
            send(self.port, method, target, headers, body),
        )
    }

    /// Same answer from both; returns the one that came through the gateway.
    fn same(&self, method: &str, target: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let (mut original, ours) = self.both(method, target, headers, body);
        // The session cookie is named after the port the browser sees.
        if let Some(cookie) = original.headers.get_mut("set-cookie") {
            *cookie = cookie.replace(&self.upstream_port.to_string(), &self.port.to_string());
        }
        assert_eq!(original.status, ours.status, "{method} {target}");
        assert!(
            original.body == ours.body,
            "{method} {target}: bodies differ\n{}\n{}",
            original.text(),
            ours.text()
        );
        assert_eq!(
            original.compared_headers(),
            ours.compared_headers(),
            "{method} {target}"
        );
        ours
    }

    fn native(&self, target: &str) -> Answer {
        let answer = self.same("GET", target, &[], "");
        assert!(answer.is_native(), "{target} was forwarded");
        answer
    }

    fn forwarded(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Answer {
        let answer = self.same(method, target, headers, body);
        assert!(
            !answer.is_native(),
            "{method} {target} was answered in Rust"
        );
        answer
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.process.id().to_string())
            .status();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn package_dir() -> PathBuf {
    std::env::var_os("OPENCHAMBER_RUST_UPSTREAM")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("upstream/node_modules/@openchamber/web")
        })
}

struct Answer {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Answer {
    fn is_native(&self) -> bool {
        self.headers.contains_key("x-openchamber-rust")
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body)
            .chars()
            .take(600)
            .collect()
    }

    /// Everything except transport details, the clock, and Express' advertisement.
    /// `Vary`, `Accept-Ranges` and `Last-Modified` announce compression, ranges and
    /// date checks, which the gateway leaves to the original server.
    fn compared_headers(&self) -> BTreeMap<&str, &str> {
        const IGNORED: [&str; 11] = [
            "connection",
            "keep-alive",
            "transfer-encoding",
            "content-length",
            "date",
            "x-powered-by",
            "x-openchamber-rust",
            "vary",
            "accept-ranges",
            "last-modified",
            "server-timing",
        ];
        self.headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .filter(|(k, _)| !IGNORED.contains(k))
            .collect()
    }
}

fn send(port: u16, method: &str, target: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut request = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(name, _)| *name == "Host") {
        request += &format!("Host: localhost:{port}\r\n");
    }
    for (name, value) in headers {
        request += &format!("{name}: {value}\r\n");
    }
    if !body.is_empty() {
        request += &format!("Content-Length: {}\r\n", body.len());
    }
    stream
        .write_all((request + "\r\n" + body).as_bytes())
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .expect("no header end");
    let head = String::from_utf8(raw[..split].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(k, v)| (k.to_lowercase(), v.to_owned()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value == "chunked")
    {
        body = unchunk(&body);
    }
    Answer {
        status,
        headers,
        body,
    }
}

fn unchunk(mut raw: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let end = raw.windows(2).position(|part| part == b"\r\n").unwrap();
        let size = usize::from_str_radix(std::str::from_utf8(&raw[..end]).unwrap(), 16).unwrap();
        if size == 0 {
            return body;
        }
        body.extend_from_slice(&raw[end + 2..end + 2 + size]);
        raw = &raw[end + 4 + size..];
    }
}

fn encode(value: &Path) -> String {
    form_urlencoded::byte_serialize(value.to_str().unwrap().as_bytes()).collect()
}

/// A folder with awkward names, links and enough files to be compressed.
fn sample_project(home: &Path) -> PathBuf {
    let project = home.join("proje ş+&");
    std::fs::create_dir_all(project.join("Zeta/inner")).unwrap();
    std::fs::create_dir_all(project.join(".hidden")).unwrap();
    for name in [
        "a.txt",
        "B.txt",
        "ğ.md",
        "10",
        "9",
        "emoji 🦀.rs",
        "quote\".txt",
        "line\nbreak",
    ] {
        std::fs::write(project.join(name), "x").unwrap();
    }
    for index in 0..150 {
        std::fs::write(project.join("Zeta").join(format!("file-{index}")), "").unwrap();
    }
    std::os::unix::fs::symlink(project.join("Zeta"), project.join("link-folder")).unwrap();
    std::os::unix::fs::symlink(project.join("a.txt"), project.join("link-file")).unwrap();
    std::os::unix::fs::symlink("nowhere", project.join("link-broken")).unwrap();
    project
}

// `scripts/update-upstream.sh` runs every module's `module_<name>*` tests on their own. A module whose test
// fails with a new release is switched off there, so each test may rely on its module only.

#[test]
fn module_ui_static() {
    let gateway = Gateway::start("ui", &[]);
    let page = gateway.native("/");
    let html = String::from_utf8(page.body).unwrap();
    let assets: Vec<&str> = html
        .split('"')
        .filter(|part| part.starts_with("/assets/"))
        .collect();
    assert!(!assets.is_empty());
    for asset in assets {
        gateway.native(asset);
    }
    // One file of every type the bundle holds.
    let mut by_type = BTreeMap::new();
    for entry in std::fs::read_dir(package_dir().join("dist/assets")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if let Some((_, extension)) = name.rsplit_once('.') {
            by_type.insert(extension.to_owned(), name);
        }
    }
    for name in by_type.values() {
        gateway.same("GET", &format!("/assets/{name}"), &[], "");
    }
    gateway.forwarded("GET", "/assets/%2e%2e/%2e%2e/package.json", &[], "");
    gateway.forwarded("GET", "/assets/missing.js", &[], "");
    gateway.forwarded("GET", "/some/page", &[], "");
    gateway.forwarded("GET", "/robots.txt", &[], "");
}

#[test]
fn module_fs_list() {
    let gateway = Gateway::start("list", &[]);
    let project = sample_project(&gateway.home);
    let at = |name: &str| encode(&project.join(name));
    let root = encode(&project);
    let list = format!("/api/fs/list?path={root}");

    let listing = gateway.native(&list);
    assert!(String::from_utf8_lossy(&listing.body).contains("Zeta"));
    gateway.native(&format!(
        "/api/fs/list?path={root}%2F&respectGitignore=false"
    ));
    for folder in ["Zeta", "Zeta/inner", "link-folder"] {
        gateway.native(&format!("/api/fs/list?path={}", at(folder)));
    }
    let directory = [("X-OpenCode-Directory", root.as_str())];
    assert!(gateway.same("GET", &list, &directory, "").is_native());

    // Cache validation.
    let tag = [("If-None-Match", listing.headers["etag"].as_str())];
    let unchanged = gateway.same("GET", &list, &tag, "");
    assert_eq!((unchanged.status, unchanged.is_native()), (304, true));
    gateway.same("GET", &list, &[("If-None-Match", "W/\"other\"")], "");

    let missing = format!("/api/fs/list?path={}", at("missing"));
    assert_eq!(gateway.forwarded("GET", &missing, &[], "").status, 404);
    for target in [
        format!("/api/fs/list?path={}", at("a.txt")),
        format!("/api/fs/list?path={}", at("Zeta/../.hidden")),
        format!("{list}&respectGitignore=true"),
        format!("{list}&path=/"),
        "/api/fs/list".into(),
    ] {
        gateway.forwarded("GET", &target, &[], "");
    }
}

#[test]
fn module_fs_list_for_signed_in_browsers() {
    let env = [("OPENCHAMBER_UI_PASSWORD", "only-for-this-test")];
    let gateway = Gateway::start("signed-in", &env);
    let list = format!("/api/fs/list?path={}", encode(&gateway.home));
    let json = [("Content-Type", "application/json")];
    let password = "{\"password\":\"only-for-this-test\"}";
    let login = send(gateway.port, "POST", "/auth/session", &json, password);
    let cookie = login.headers["set-cookie"].split(';').next().unwrap();
    let listed = send(gateway.port, "GET", &list, &[("Cookie", cookie)], "");
    assert_eq!((listed.status, listed.is_native()), (200, true));
}

#[test]
fn module_fs_directory_stat() {
    let gateway = Gateway::start("stat", &[]);
    let project = sample_project(&gateway.home);
    let stat = |path: &Path| format!("/api/fs/directory-stat?path={}", encode(path));
    gateway.native(&stat(&project));
    gateway.forwarded("GET", &stat(&project.join("missing")), &[], "");
    gateway.forwarded("GET", "/api/fs/directory-stat", &[], "");
}

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ayşe")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "Ayşe")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn module_fs_search() {
    let gateway = Gateway::start("search", &[]);
    let project = sample_project(&gateway.home);
    for folder in [
        "src/app",
        "node_modules/x",
        "build",
        "nested/deep",
        ".git-not",
        "src/A-b",
    ] {
        std::fs::create_dir_all(project.join(folder)).unwrap();
    }
    for name in [
        "src/app/main.rs",
        "src/app/Main.rs2",
        "src/a_b.rs",
        "src/a-b.rs",
        "src/a.b.rs",
        "src/aXb.rs",
        "src/A-b/x.rs",
        "src/app/README",
        "src/app/trailing.",
        "node_modules/x/main.js",
        "build/main.o",
        "nested/deep/main.txt",
        "nested/skip.log",
        "keep.log",
        ".git-not/main",
        ".env",
    ] {
        std::fs::write(project.join(name), "x").unwrap();
    }
    std::fs::write(project.join(".gitignore"), "build/\n*.log\n").unwrap();
    git(&project, &["init", "-q"]);
    // A repository inside the repository has its own rules.
    git(&project.join("nested"), &["init", "-q"]);
    std::fs::write(project.join("nested/.gitignore"), "deep/\n").unwrap();

    let base = format!("/api/fs/search?directory={}", encode(&project));
    for query in [
        "main",
        "MAIN",
        "m",
        "ab",
        "a-b",
        "src/a",
        "file%201",
        "mrs",
        "readme",
        "zzzz",
        "x.rs",
        "log",
        "%F0%9F%A6%80",
        "",
        "%20",
        "file",
        "f1",
    ] {
        for rest in [
            "",
            "&limit=5",
            "&limit=0",
            "&limit=9999",
            "&includeHidden=true",
            "&respectGitignore=false&limit=500",
        ] {
            let target = format!("{base}&query={query}{rest}");
            let answer = gateway.same("GET", &target, &[], "");
            // Ties between names outside ASCII are the original server's to order.
            assert!(
                answer.is_native() || query.len() < 3,
                "{target} was forwarded"
            );
        }
    }
    let plain = encode(&project.join("Zeta"));
    gateway.native(&format!("/api/fs/search?directory={plain}&query=file"));
    let missing = encode(&project.join("missing"));
    gateway.forwarded(
        "GET",
        &format!("/api/fs/search?directory={missing}"),
        &[],
        "",
    );
    gateway.forwarded("GET", &format!("{base}&limit=5x"), &[], "");
    gateway.forwarded("GET", &format!("{base}&unknown=1"), &[], "");
}

#[test]
fn module_git_read() {
    let gateway = Gateway::start("git", &[]);
    let project = gateway.home.join("depo ş");
    std::fs::create_dir_all(project.join("alt/iç")).unwrap();
    let write = |name: &str, text: &[u8]| std::fs::write(project.join(name), text).unwrap();
    git(&project, &["init", "-q"]);
    let dir = encode(&project);
    // No commit yet.
    gateway.forwarded("GET", &format!("/api/git/log?directory={dir}"), &[], "");

    let commit = |message: &str| {
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "--allow-empty", "-m", message]);
        git(&project, &["rev-parse", "HEAD"])
    };
    write("a.txt", b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n");
    write("alt/iç/ç.txt", "ğüş\n".as_bytes());
    write("blob.bin", b"\0\x01\x02\xff");
    let first = commit("ilk: çok satırlı\n\ngövde 1\n\n2 files changed, 9 insertions(+)\n");
    write(
        "a.txt",
        b"one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
    );
    write("blob.bin", b"\0\x01\x03\xfe");
    git(&project, &["mv", "alt/iç/ç.txt", "alt/taşındı.txt"]);
    let second = commit("ikinci \"tırnak\" \\ ters");
    let empty = commit("boş");
    git(&project, &["checkout", "-q", "-b", "dal", &first]);
    write("yeni.txt", b"x\n");
    let side = commit("dalda");
    git(&project, &["checkout", "-q", "main"]);
    git(
        &project,
        &["merge", "-q", "--no-ff", "-m", "birleşme", "dal"],
    );
    let merge = git(&project, &["rev-parse", "HEAD"]);
    git(&project, &["tag", "v1"]);
    let tree = gateway.home.join("ek-agac");
    git(
        &project,
        &["worktree", "add", "-q", tree.to_str().unwrap(), "dal"],
    );

    let sub = encode(&project.join("alt"));
    let tree = encode(&tree);
    for directory in [&dir, &sub, &tree] {
        for route in ["toplevel", "primary-root", "log"] {
            gateway.native(&format!("/api/git/{route}?directory={directory}"));
        }
        for rest in [
            "maxCount=2",
            "maxCount=100&all=true",
            "all=true",
            "all=false",
        ] {
            gateway.native(&format!("/api/git/log?directory={directory}&{rest}"));
        }
        for hash in [
            &first,
            &second,
            &empty,
            &side,
            &merge,
            &second[..9].to_owned(),
        ] {
            let query = format!("directory={directory}&hash={hash}");
            gateway.native(&format!("/api/git/commit-files?{query}"));
            gateway.native(&format!("/api/git/commit-diff?{query}"));
            gateway.native(&format!(
                "/api/git/commit-diff?{query}&path=a.txt&context=0"
            ));
        }
        let query = format!("directory={directory}&hash={second}&path=a.txt");
        gateway.native(&format!("/api/git/commit-file-diff?{query}&binary=false"));
        gateway.forwarded(
            "GET",
            &format!("/api/git/commit-file-diff?{query}&binary=true"),
            &[],
            "",
        );
    }
    // Added file, missing file, file that is not text.
    for path in ["yeni.txt", "yok.txt", "blob.bin"] {
        let hash = if path == "blob.bin" { &second } else { &side };
        let target = format!("/api/git/commit-file-diff?directory={dir}&hash={hash}&path={path}");
        gateway.forwarded("GET", &target, &[], "");
    }
    let outside = encode(&gateway.home);
    for target in [
        format!("/api/git/log?directory={outside}"),
        format!("/api/git/toplevel?directory={outside}"),
        format!("/api/git/log?directory={dir}&file=a.txt"),
        format!("/api/git/log?directory={dir}&to=yok"),
        format!("/api/git/commit-files?directory={dir}&hash=--output=x"),
        format!("/api/git/commit-files?directory={dir}&hash=deadbeefdeadbeef"),
        format!("/api/git/status?directory={dir}"),
        "/api/git/log".into(),
    ] {
        gateway.forwarded("GET", &target, &[], "");
    }

    // Variables the user sets for Git are applied by the original server.
    std::fs::write(gateway.home.join("data/environment.json"), "{}").unwrap();
    gateway.forwarded("GET", &format!("/api/git/log?directory={dir}"), &[], "");
}

/// The original server puts the login shell's `PATH` first. With another `git` at the front
/// of this process' own `PATH`, both must still pick the same one.
#[test]
fn module_git_read_uses_the_same_git() {
    use std::os::unix::fs::PermissionsExt;
    let folder = std::env::temp_dir().join(format!("openchamber-rust-bin-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let path = std::env::var("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|folder| folder.join("git"))
        .find(|file| file.is_file())
        .unwrap();
    let script = format!("#!/bin/sh\n{} \"$@\" | sed s/konu/baska/\n", real.display());
    std::fs::write(folder.join("git"), script).unwrap();
    let executable = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(folder.join("git"), executable).unwrap();

    let path = format!("{}:{path}", folder.display());
    let gateway = Gateway::start("path", &[("PATH", &path)]);
    let project = gateway.home.join("depo");
    std::fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "-q"]);
    git(&project, &["commit", "-q", "--allow-empty", "-m", "konu"]);
    gateway.native(&format!("/api/git/log?directory={}", encode(&project)));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn refusals_survive() {
    let gateway = Gateway::start("refuse", &[]);
    let list = format!("/api/fs/list?path={}", encode(&gateway.home));
    gateway.forwarded(
        "POST",
        "/api/fs/directory-stats",
        &[("Content-Type", "application/json")],
        &format!("{{\"paths\":[{:?}]}}", gateway.home),
    );
    let foreign = [("Host", "evil.example.com")];
    assert_eq!(gateway.forwarded("GET", &list, &foreign, "").status, 403);
    assert_eq!(gateway.forwarded("GET", "/", &foreign, "").status, 403);
    let cross_site = [
        ("Origin", "https://evil.example.com"),
        ("Content-Type", "application/json"),
    ];
    assert_eq!(
        gateway
            .forwarded("POST", "/api/fs/mkdir", &cross_site, "{}")
            .status,
        403
    );
    let token = [("Authorization", "Bearer oc_client_wrong")];
    gateway.forwarded("GET", &list, &token, "");
    gateway.forwarded("GET", &list, &[("X-Forwarded-For", "203.0.113.7")], "");
}

#[test]
fn with_a_password() {
    let gateway = Gateway::start(
        "locked",
        &[("OPENCHAMBER_UI_PASSWORD", "only-for-this-test")],
    );
    let list = format!("/api/fs/list?path={}", encode(&gateway.home));
    assert_eq!(gateway.forwarded("GET", &list, &[], "").status, 401);
    assert_eq!(
        gateway
            .forwarded(
                "GET",
                &format!("/api/fs/directory-stat?path={}", encode(&gateway.home)),
                &[],
                ""
            )
            .status,
        401
    );

    let search = format!("/api/fs/search?query=x&directory={}", encode(&gateway.home));
    let log = format!("/api/git/log?directory={}", encode(&gateway.home));
    for target in [&search, &log] {
        assert_eq!(gateway.forwarded("GET", target, &[], "").status, 401);
    }

    // Signing in through the gateway opens the API; signing out or a forged cookie closes it.
    let json = [("Content-Type", "application/json")];
    let password = "{\"password\":\"only-for-this-test\"}";
    let login = send(gateway.port, "POST", "/auth/session", &json, password);
    assert_eq!(login.status, 200, "{}", login.text());
    let cookie = login.headers["set-cookie"].split(';').next().unwrap();
    let listed = send(gateway.port, "GET", &list, &[("Cookie", cookie)], "");
    assert_eq!(listed.status, 200);
    let forged = format!("{}x", &cookie[..cookie.len() - 4]);
    let refused = send(gateway.port, "GET", &list, &[("Cookie", &forged)], "");
    assert_eq!((refused.status, refused.is_native()), (401, false));
}

#[test]
fn streams_and_sockets_pass_through() {
    let gateway = Gateway::start("streams", &[]);
    for port in [gateway.upstream_port, gateway.port] {
        // Headers and the first event arrive while the stream stays open.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(stream, "GET /api/openchamber/events HTTP/1.1\r\nHost: localhost:{port}\r\nAccept: text/event-stream\r\n\r\n").unwrap();
        let mut seen = String::new();
        let mut buffer = [0; 4096];
        while !seen.contains("data:") {
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0, "stream ended early: {seen}");
            seen += &String::from_utf8_lossy(&buffer[..count]);
        }
        assert!(
            seen.starts_with("HTTP/1.1 200") && seen.to_lowercase().contains("text/event-stream"),
            "{seen}"
        );

        let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(
            socket,
            "GET /api/global/event/ws HTTP/1.1\r\nHost: localhost:{port}\r\nOrigin: http://localhost:{port}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        )
        .unwrap();
        let count = socket.read(&mut buffer).unwrap();
        let answer = String::from_utf8_lossy(&buffer[..count]).to_lowercase();
        println!("{port}: {}", answer.lines().next().unwrap_or_default());
        assert!(answer.starts_with("http/1.1 101"), "{answer}");
        assert!(answer.contains("s3pplmbitxaq9kygzzhzrbk+xoo="), "{answer}");
    }
}

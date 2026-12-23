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
    /// `Accept-Ranges` and `Last-Modified` announce ranges and date checks, which the gateway
    /// leaves to the original server. It does not compress, as it only answers this computer.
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
        let target = format!("/assets/{name}");
        // The original server knows no type for these.
        if name.ends_with(".onnx") {
            gateway.forwarded("GET", &target, &[], "");
        } else {
            gateway.native(&target);
        }
    }
    let script = format!("/assets/{}", by_type["js"]);
    for target in ["/", script.as_str()] {
        let tag = gateway.native(target).headers["etag"].clone();
        for (name, value) in [
            ("Cache-Control", "x-no-cache"),
            ("Cache-Control", "max-age=0"),
        ] {
            let headers = [("If-None-Match", tag.as_str()), (name, value)];
            let answer = gateway.same("GET", target, &headers, "");
            assert_eq!((answer.status, answer.is_native()), (304, true));
        }
        let fresh = [
            ("If-None-Match", tag.as_str()),
            ("Cache-Control", "no-cache"),
        ];
        let answer = gateway.same("GET", target, &fresh, "");
        assert_eq!((answer.status, answer.is_native()), (200, true));
        for (name, value) in [
            ("If-None-Match", "*"),
            ("If-Match", "\"nomatch\""),
            ("If-Unmodified-Since", "Sat, 01 Jan 2000 00:00:00 GMT"),
            ("If-Modified-Since", "Sat, 01 Jan 2050 00:00:00 GMT"),
            ("Host", "localhost:99999999"),
        ] {
            gateway.forwarded("GET", target, &[(name, value)], "");
        }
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
    for folder in ["Zeta", "Zeta/inner"] {
        gateway.native(&format!("/api/fs/list?path={}", at(folder)));
    }
    let directory = [("X-OpenCode-Directory", root.as_str())];
    assert!(gateway.same("GET", &list, &directory, "").is_native());

    let twice = [directory[0], directory[0]];
    assert_eq!(gateway.forwarded("GET", &list, &twice, "").status, 400);
    // The original server remembers where a link pointed.
    let link = format!("/api/fs/list?path={}", at("link-folder"));
    gateway.forwarded("GET", &link, &[], "");
    std::fs::remove_file(project.join("link-folder")).unwrap();
    std::os::unix::fs::symlink(project.join("Zeta/inner"), project.join("link-folder")).unwrap();
    gateway.forwarded("GET", &link, &[], "");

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
                answer.is_native() || ["m", "ab", "f1"].contains(&query),
                "{target} was forwarded"
            );
        }
    }
    gateway.native(&format!("{base}&query=&limit=3"));
    use std::os::unix::fs::PermissionsExt;
    let closed = project.join("kapali");
    for folder in ["a", "b", "c"] {
        std::fs::create_dir_all(closed.join(folder)).unwrap();
        std::fs::write(closed.join(folder).join("x"), "").unwrap();
    }
    let mode = |mode| std::fs::set_permissions(closed.join("b"), PermissionsExt::from_mode(mode));
    mode(0).unwrap();
    let target = format!("/api/fs/search?directory={}&limit=1", encode(&closed));
    gateway.forwarded("GET", &target, &[], "");
    mode(0o755).unwrap();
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

    // Text and settings that change what the original server reads from the log.
    let log = format!("/api/git/log?directory={dir}");
    for (key, value) in [
        ("log.showSignature", "true"),
        ("i18n.logOutputEncoding", "ISO-8859-1"),
    ] {
        git(&project, &["config", key, value]);
        gateway.forwarded("GET", &log, &[], "");
        git(&project, &["config", "--unset", key]);
    }
    gateway.native(&log);
    commit("x\n\nòòòòòò eklenmiş");
    gateway.forwarded("GET", &log, &[], "");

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
fn module_fs_read() {
    let gateway = Gateway::start("read", &[]);
    let project = sample_project(&gateway.home);
    let write = |name: &str, bytes: &[u8]| std::fs::write(project.join(name), bytes).unwrap();
    write("utf8.txt", "\u{feff}ğüş 🦀\r\nson".as_bytes());
    write("latin.txt", b"caf\xe9");
    write("blob.bin", b"\0\x01\xff\xfe");
    write("page.html", b"<script>alert(1)</script>");
    let secret = gateway.home.join("disarida.txt");
    std::fs::write(&secret, "x").unwrap();
    std::os::unix::fs::symlink(&secret, project.join("kacis")).unwrap();
    let alias = gateway.home.join("takma");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    let whole = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let file = std::fs::File::options()
        .write(true)
        .open(project.join("a.txt"))
        .unwrap();
    file.set_modified(whole).unwrap();

    let dir = encode(&project);
    for route in ["read", "stat"] {
        let target =
            |file: &Path, rest: &str| format!("/api/fs/{route}?path={}{rest}", encode(file));
        let inside = format!("&directory={dir}");
        for name in [
            "a.txt",
            "utf8.txt",
            "page.html",
            "emoji 🦀.rs",
            "Zeta/file-3",
            "link-file",
            "kacis",
        ] {
            gateway.native(&target(&project.join(name), &inside));
        }
        for file in [alias.join("a.txt"), project.join("a.txt")] {
            let target = target(&file, &format!("&directory={}", encode(&alias)));
            gateway.forwarded("GET", &target, &[], "");
        }
        gateway.native(&target(&secret, "&allowOutsideWorkspace=true"));

        // Outside the project, not a file, missing, no project, remote or unusual.
        let sibling = PathBuf::from(format!("{}-komsu", project.display()));
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("a.txt"), "x").unwrap();
        for refused in [
            target(&secret, &inside),
            target(&sibling.join("a.txt"), &inside),
            target(&project.join("../disarida.txt"), &inside),
            target(&project.join("Zeta"), &inside),
            target(&project.join("yok"), &inside),
            target(&project.join("yok"), &format!("{inside}&optional=true")),
            target(&project.join("link-broken"), &inside),
            target(&project.join("a.txt"), ""),
            target(&project.join("a.txt"), "&directory=/spaces/x"),
            target(
                &project.join("a.txt"),
                &format!("{inside}&outsideFileGrant=x"),
            ),
            target(&secret, &format!("{inside}&allowOutsideWorkspace=false")),
        ] {
            gateway.forwarded("GET", &refused, &[], "");
        }

        // The header names the project first, whatever the query says.
        let plain = target(&project.join("a.txt"), &inside);
        let home = gateway.home.to_str().unwrap();
        let answer = gateway.same("GET", &plain, &[("x-opencode-directory", home)], "");
        assert!(answer.is_native());
        let header = dir.replace('+', "%20");
        let encoded = [
            ("x-opencode-directory", header.as_str()),
            ("x-opencode-directory-encoding", "uri"),
        ];
        let answer = gateway.same("GET", &target(&project.join("a.txt"), ""), &encoded, "");
        assert!(answer.is_native());
        for second in ["uri", "no"] {
            let twice = [
                encoded[0],
                encoded[1],
                ("x-opencode-directory-encoding", second),
            ];
            gateway.forwarded("GET", &target(&project.join("a.txt"), ""), &twice, "");
        }
        let other = sibling.to_str().unwrap().replace('ş', "s");
        gateway.forwarded("GET", &plain, &[("x-opencode-directory", &other)], "");
    }
    // Too large to hold in memory. Not compared: the original server would send all of it.
    let large = std::fs::File::create(project.join("dev.txt")).unwrap();
    large.set_len(537_000_000).unwrap();
    let target = format!(
        "/api/fs/read?path={}&directory={dir}",
        encode(&project.join("dev.txt"))
    );
    assert_eq!(gateway.forwarded("GET", &target, &[], "").status, 500);
    // Other encodings are recognized by the original server only.
    for name in ["latin.txt", "blob.bin"] {
        let target = format!(
            "/api/fs/read?path={}&directory={dir}",
            encode(&project.join(name))
        );
        gateway.forwarded("GET", &target, &[], "");
    }
}

#[test]
fn module_git_refs() {
    let gateway = Gateway::start("refs", &[]);
    let project = gateway.home.join("depo ş");
    std::fs::create_dir_all(project.join("alt")).unwrap();
    let dir = encode(&project);
    let outside = encode(&gateway.home);
    let ask = |route: &str, directory: &str| format!("/api/git/{route}?directory={directory}");

    // No global settings, then a name only, then both.
    let config = gateway.home.join(".gitconfig");
    gateway.native("/api/git/global-identity");
    std::fs::write(&config, "[user]\nname = Genel Ş\n").unwrap();
    gateway.native("/api/git/global-identity");
    std::fs::write(&config, "[user]\nname = Genel Ş\nemail = g@example.com\n").unwrap();
    gateway.native("/api/git/global-identity");

    git(&project, &["init", "-q"]);
    gateway.native(&ask("check", &dir));
    gateway.native(&ask("remotes", &dir));
    gateway.native(&ask("branches", &dir));
    gateway.native(&ask("stashes", &dir));
    gateway.forwarded("GET", &ask("remote-url", &dir), &[], "");
    std::fs::write(project.join("a.txt"), "1\n").unwrap();
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "ilk  iki boşluk"]);
    for branch in ["özellik/ş", "ağaç"] {
        git(&project, &["branch", branch]);
    }
    let tree = gateway.home.join("ek-agac");
    git(
        &project,
        &["worktree", "add", "-q", tree.to_str().unwrap(), "ağaç"],
    );
    let github = "https://github.com/a/b.git";
    git(&project, &["remote", "add", "origin", github]);
    git(
        &project,
        &["remote", "add", "ayna", "git@example.com:a/b.git"],
    );
    git(
        &project,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(&project, &["update-ref", "refs/remotes/origin/x/y", "HEAD"]);
    git(
        &project,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );

    let sub = encode(&project.join("alt"));
    let tree_dir = encode(&tree);
    let all = [
        "check",
        "branches",
        "remotes",
        "remote-url",
        "current-identity",
        "has-local-identity",
        "worktree-type",
        "stashes",
    ];
    for directory in [&dir, &sub, &tree_dir] {
        for route in all {
            gateway.native(&ask(route, directory));
        }
    }
    gateway.native(&format!("{}&remote=ayna", ask("remote-url", &dir)));
    gateway.forwarded(
        "GET",
        &format!("{}&remote=yok", ask("remote-url", &dir)),
        &[],
        "",
    );
    gateway.forwarded(
        "GET",
        &format!("{}&remote=-v", ask("remote-url", &dir)),
        &[],
        "",
    );

    git(&project, &["config", "user.name", "Yerel"]);
    gateway.native(&ask("current-identity", &dir));
    gateway.native(&ask("has-local-identity", &dir));
    git(&project, &["config", "user.email", "y@example.com"]);
    gateway.native(&ask("current-identity", &dir));
    gateway.native(&ask("has-local-identity", &dir));
    git(
        &project,
        &["config", "--add", "user.email", "z@example.com"],
    );
    gateway.forwarded("GET", &ask("current-identity", &dir), &[], "");

    git(&project, &["config", "--unset-all", "user.email"]);
    git(&project, &["config", "user.name", "iki\nsatır"]);
    gateway.forwarded("GET", &ask("current-identity", &dir), &[], "");
    gateway.forwarded("GET", &ask("has-local-identity", &dir), &[], "");
    for name in ["10", "__proto__"] {
        git(&project, &["config", &format!("remote.{name}.url"), github]);
        gateway.forwarded("GET", &ask("remotes", &dir), &[], "");
        git(
            &project,
            &["config", "--remove-section", &format!("remote.{name}")],
        );
    }
    gateway.native(&ask("remotes", &dir));

    // The age of a stash is shown in words, so give it one that does not change.
    for text in ["2\n", "3\n"] {
        std::fs::write(project.join("a.txt"), text).unwrap();
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=a",
                "-c",
                "user.email=b",
                "stash",
                "push",
                "-m",
                "sakla ş",
            ])
            .current_dir(&project)
            .env("GIT_COMMITTER_DATE", "2020-01-02T03:04:05Z")
            .output()
            .unwrap();
        assert!(output.status.success());
        gateway.native(&ask("stashes", &dir));
    }

    // A password in an address must be hidden, so the original server answers.
    let secret = "https://ali:gizli-parola@example.com/a/b.git";
    git(&project, &["remote", "add", "gizli", secret]);
    for target in [
        ask("remotes", &dir),
        format!("{}&remote=gizli", ask("remote-url", &dir)),
    ] {
        let answer = gateway.forwarded("GET", &target, &[], "");
        assert!(!answer.text().contains("gizli-parola"));
    }

    git(&project, &["checkout", "-q", "--detach"]);
    gateway.forwarded("GET", &ask("branches", &dir), &[], "");
    git(&project, &["checkout", "-q", "main"]);
    git(&project, &["branch", "2024"]);
    gateway.forwarded("GET", &ask("branches", &dir), &[], "");
    for route in ["check", "branches", "remotes", "worktree-type", "stashes"] {
        gateway.forwarded("GET", &ask(route, &outside), &[], "");
    }
    gateway.forwarded("GET", "/api/git/branches", &[], "");
    // A home folder that is a repository does not count as one.
    git(&gateway.home, &["init", "-q"]);
    gateway.forwarded("GET", &ask("check", &outside), &[], "");
}

#[test]
fn module_git_range() {
    let gateway = Gateway::start("range", &[]);
    let project = gateway.home.join("depo");
    std::fs::create_dir_all(project.join("alt")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
    git(&project, &["init", "-q"]);
    let long: String = (0..40).map(|line| format!("satır {line}\n")).collect();
    write("uzun.txt", &long);
    write("a ş.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
    write("sil.txt", "x\n");
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "ilk"]);
    let first = git(&project, &["rev-parse", "HEAD"]);
    git(&project, &["checkout", "-q", "-b", "dal/ş"]);
    git(&project, &["mv", "uzun.txt", "alt/yeni.txt"]);
    git(&project, &["rm", "-q", "sil.txt"]);
    write("a ş.txt", "1\n2\n3\n4\nBEŞ\n6\n7\n8\n9\n");
    write("ek", "e\n");
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "iki"]);

    let dir = encode(&project);
    let branch = encode(Path::new("dal/ş"));
    for route in ["range-diff", "range-files"] {
        for (base, head) in [
            ("main", &branch),
            (&branch, &"main".into()),
            (&first, &branch),
        ] {
            let query = format!("directory={dir}&base={base}&head={head}");
            gateway.native(&format!("/api/git/{route}?{query}"));
            gateway.native(&format!(
                "/api/git/{route}?{query}&includeWorkingTree=false"
            ));
            gateway.forwarded(
                "GET",
                &format!("/api/git/{route}?{query}&includeWorkingTree=true"),
                &[],
                "",
            );
        }
        for query in [
            "base=yok&head=main",
            "base=--output%3Dx&head=main",
            "base=main..main&head=main",
            "base=main",
        ] {
            let target = format!("/api/git/{route}?directory={dir}&{query}");
            gateway.forwarded("GET", &target, &[], "");
        }
    }
    let query = format!("directory={dir}&base=main&head={branch}");
    gateway.native(&format!("/api/git/range-diff?{query}&context=0"));
    gateway.native(&format!("/api/git/range-diff?{query}&context=20"));
    gateway.forwarded(
        "GET",
        &format!("/api/git/range-diff?{query}&path=ek"),
        &[],
        "",
    );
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

/// The same small project every time, with all file times in the past.
fn reset(project: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if project.exists() {
        // Folders that a test closed cannot be removed.
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(project)
            .status();
        std::fs::remove_dir_all(project).unwrap();
    }
    std::fs::create_dir_all(project.join("dolu/iç/boş")).unwrap();
    std::fs::create_dir_all(project.join("dış")).unwrap();
    let files: [(&str, &[u8]); 9] = [
        ("a.txt", b"bir\niki\n"),
        ("ğ ü+&.txt", "ş".as_bytes()),
        ("bom.txt", b"\xef\xbb\xbfbir"),
        ("latin.txt", b"caf\xe9 ol\xe9 "),
        ("bilinmeyen.bin", b"\x00\xff\xfe\x01"),
        ("salt-okunur.txt", b"sabit"),
        ("betik.sh", b"#!/bin/sh\n"),
        ("dolu/x", b"x"),
        ("dolu/iç/y", b"y"),
    ];
    let past = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for (name, content) in files {
        std::fs::write(project.join(name), content).unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(project.join(name))
            .unwrap();
        file.set_modified(past).unwrap();
    }
    for (name, mode) in [("salt-okunur.txt", 0o444), ("betik.sh", 0o751)] {
        std::fs::set_permissions(project.join(name), PermissionsExt::from_mode(mode)).unwrap();
    }
    std::fs::hard_link(project.join("a.txt"), project.join("ikiz.txt")).unwrap();
    for (target, name) in [
        ("a.txt", "link-file"),
        ("dolu", "link-folder"),
        ("yok", "link-broken"),
    ] {
        std::os::unix::fs::symlink(target, project.join(name)).unwrap();
    }
    // A folder of its own, so that nothing left from another run can hide an escape.
    let outside = project.with_file_name("dışarı");
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(outside, project.join("link-out")).unwrap();
}

/// Names, kinds, modes, contents, link targets, link counts and whether files were touched.
fn disk(folder: &Path) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut entries = Vec::new();
    let mut names: Vec<PathBuf> = match std::fs::read_dir(folder) {
        Ok(items) => items.map(|item| item.unwrap().path()).collect(),
        Err(error) => return vec![format!("{}: {:?}", folder.display(), error.kind())],
    };
    names.sort();
    for path in names {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let detail = if meta.is_symlink() {
            format!("-> {}", std::fs::read_link(&path).unwrap().display())
        } else if meta.is_file() {
            let content = std::fs::read(&path).map(|bytes| bytes.escape_ascii().to_string());
            format!(
                "{} {} {content:?}",
                meta.nlink(),
                meta.mtime() == 1_000_000_000
            )
        } else {
            String::new()
        };
        entries.push(format!("{} {:o} {detail}", path.display(), meta.mode()));
        if meta.is_dir() {
            entries.extend(disk(&path));
        }
    }
    entries
}

/// Makes the same change with each server on a fresh project; answers and disks must match.
fn change(
    gateway: &Gateway,
    project: &Path,
    target: &str,
    headers: &[(&str, &str)],
    body: &str,
    prepare: &dyn Fn(),
) -> Answer {
    let run = |port: u16| {
        reset(project);
        prepare();
        // The session cookie is named after the port.
        let headers: Vec<(&str, String)> = headers
            .iter()
            .map(|(name, value)| {
                (
                    *name,
                    value.replace(&gateway.port.to_string(), &port.to_string()),
                )
            })
            .collect();
        let headers: Vec<_> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let answer = send(port, "POST", target, &headers, body);
        (
            answer,
            disk(project),
            disk(&project.with_file_name("dışarı")),
        )
    };
    let (original, expected, _) = run(gateway.upstream_port);
    let (ours, found, outside) = run(gateway.port);
    assert_eq!(outside, Vec::<String>::new(), "{target} {body}");
    let label = format!("{target} {}", body.chars().take(200).collect::<String>());
    assert_eq!(
        original.status,
        ours.status,
        "{label}: {} / {}",
        original.text(),
        ours.text()
    );
    if original.text().contains(".upload-") {
        // The message names a temporary file, which has another name each time.
        let start = |answer: &Answer| answer.text().split(".upload-").next().unwrap().to_owned();
        assert_eq!(start(&original), start(&ours), "{label}");
    } else {
        assert_eq!(original.text(), ours.text(), "{label}");
        assert_eq!(
            original.compared_headers(),
            ours.compared_headers(),
            "{label}"
        );
    }
    assert_eq!(expected, found, "{label}");
    ours
}

const JSON: (&str, &str) = ("Content-Type", "application/json");
const BYTES: (&str, &str) = ("Content-Type", "application/octet-stream");

/// Sends `{fields}` with `@` standing for the project folder. The status says whether it
/// should succeed; `native` whether Rust should have done it.
fn change_json(gateway: &Gateway, project: &Path, route: &str, fields: &str, native: bool) -> u16 {
    let target = format!("/api/fs/{route}?directory={}", encode(project));
    let body = fields.replace('@', project.to_str().unwrap());
    let answer = change(gateway, project, &target, &[JSON], &body, &|| {});
    assert_eq!(
        answer.is_native(),
        native,
        "{route} {fields}: {}",
        answer.text()
    );
    if native {
        assert_eq!(answer.status, 200, "{route} {fields}: {}", answer.text());
    }
    answer.status
}

#[test]
fn module_fs_write() {
    let gateway = Gateway::start("write", &[]);
    let project = gateway.home.join("proje ş");
    let write = |fields: &str, native| change_json(&gateway, &project, "write", fields, native);
    for fields in [
        r#"{"path":"@/a.txt","content":"kısa"}"#,
        r#"{"path":"@/a.txt","content":"daha uzun bir metin\nikinci satır 🦀\n"}"#,
        r#"{"path":"@/a.txt","content":""}"#,
        r#"{"path":"@/a.txt","content":"bir\niki\n"}"#,
        r#"{"path":"@/a.txt/","content":"\u0000\ud83e\udd80"}"#,
        r#"{"path":"@/ğ ü+&.txt","content":"x","encoding":"utf-8"}"#,
        r#"{"path":"@/betik.sh","content":"x"}"#,
        r#"{"path":"@/bom.txt","content":"bir"}"#,
        r#"{"path":"@/bom.txt","content":"iki"}"#,
        r#"{"path":"@/bom.txt","content":"\ufeffiki"}"#,
        r#"{"path":"@/yeni.txt","content":"yeni"}"#,
        r#"{"path":"@/yeni.txt","content":"\ufeffyeni","encoding":"utf-8"}"#,
        r#"{"path":"@/yeni/iç/dosya.txt","content":"yeni"}"#,
        r#"{"path":"@/a.txt","content":"ilk","content":"son"}"#,
    ] {
        write(fields, true);
    }
    for (status, fields) in [
        (200, r#"{"path":"@/latin.txt","content":"café"}"#),
        (422, r#"{"path":"@/latin.txt","content":"ş"}"#),
        (422, r#"{"path":"@/bilinmeyen.bin","content":"x"}"#),
        (
            200,
            r#"{"path":"@/yeni.txt","content":"é","encoding":"windows-1252"}"#,
        ),
        (200, r#"{"path":"@/link-file","content":"bağdan"}"#),
        (200, r#"{"path":"@/link-folder/x","content":"bağdan"}"#),
        (403, r#"{"path":"@/link-broken","content":"x"}"#),
        (
            403,
            r#"{"path":"@/link-out/openchamber-rust-must-not-exist","content":"x"}"#,
        ),
        (403, r#"{"path":"@/salt-okunur.txt","content":"x"}"#),
        (500, r#"{"path":"@/dolu","content":"x"}"#),
        (500, r#"{"path":"@/a.txt/x","content":"x"}"#),
        (400, r#"{"path":"@/../dışarı.txt","content":"x"}"#),
        (400, r#"{"path":"/dışarı.txt","content":"x"}"#),
        (400, r#"{"path":"@","content":""}"#),
        (400, r#"{"path":"@/a.txt"}"#),
        (400, r#"{"path":"","content":"x"}"#),
        (400, r#"{"path":["@/a.txt"],"content":"x"}"#),
        (200, r#"{"path":"@/a.txt","content":"x","fazla":1}"#),
        (200, r#"{"path":"@/a.txt","content":"\ud800"}"#),
        (400, r#"{"path":"@/a.txt","content":"x""#),
    ] {
        let found = write(fields, false);
        // Refusals of the project folder itself differ between a folder and a file.
        if !fields.contains(r#""@""#) {
            assert_eq!(found, status, "{fields}");
        }
    }

    let create = |fields: &str, native| change_json(&gateway, &project, "create", fields, native);
    create(r#"{"path":"@/yeni.txt"}"#, true);
    create(r#"{"path":"@/yeni/iç/dosya"}"#, true);
    for (status, fields) in [
        (409, r#"{"path":"@/a.txt"}"#),
        (409, r#"{"path":"@/dolu"}"#),
        (409, r#"{"path":"@/link-broken"}"#),
        (200, r#"{"path":"@/link-folder/yeni"}"#),
        (
            403,
            r#"{"path":"@/link-out/openchamber-rust-must-not-exist"}"#,
        ),
        (400, r#"{"path":"/tmp/openchamber-rust-must-not-exist"}"#),
    ] {
        assert_eq!(create(fields, false), status, "{fields}");
    }

    // The project can be named in a header, as the interface does. Links lead elsewhere.
    let body = format!(r#"{{"path":{:?},"content":"x"}}"#, project.join("a.txt"));
    let named = format!(
        "/{}",
        project.to_str().unwrap()[1..]
            .replace(' ', "%20")
            .replace('ş', "%C5%9F")
    );
    let headers = [
        JSON,
        ("x-opencode-directory", &named),
        ("x-opencode-directory-encoding", "uri"),
    ];
    assert!(change(&gateway, &project, "/api/fs/write", &headers, &body, &|| {}).is_native());
    let none = change(&gateway, &project, "/api/fs/write", &[JSON], &body, &|| {});
    assert!(!none.is_native());
    let alias = gateway.home.join("takma");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    let target = format!("/api/fs/write?directory={}", encode(&alias));
    assert!(!change(&gateway, &project, &target, &[JSON], &body, &|| {}).is_native());

    // Only the page itself may change files.
    let target = format!("/api/fs/write?directory={}", encode(&project));
    let own = format!("http://localhost:{}", gateway.port);
    reset(&project);
    let headers = [JSON, ("Origin", &own), ("Sec-Fetch-Site", "same-origin")];
    let answer = send(gateway.port, "POST", &target, &headers, &body);
    assert_eq!(
        (answer.status, answer.is_native()),
        (200, true),
        "{}",
        answer.text()
    );
    for foreign in [
        [
            ("Origin", "http://evil.example"),
            ("Sec-Fetch-Site", "cross-site"),
        ],
        [("Origin", "null"), ("Sec-Fetch-Site", "same-origin")],
        [("Origin", ""), ("Sec-Fetch-Site", "same-site")],
        [
            ("Origin", "http://evil.example"),
            ("Connection", "close, origin"),
        ],
        [("Origin", "http://localhost:1"), ("X-A", "b")],
        [("Sec-Fetch-Site", "cross-site"), ("X-A", "b")],
    ] {
        let headers = [JSON, foreign[0], foreign[1]];
        reset(&project);
        let before = disk(&project);
        let answer = send(gateway.port, "POST", &target, &headers, &body);
        assert_eq!(
            (answer.status, answer.is_native()),
            (403, false),
            "{foreign:?}"
        );
        assert_eq!(disk(&project), before, "{foreign:?}");
    }
    let plain = change(
        &gateway,
        &project,
        &target,
        &[("Content-Type", "text/plain")],
        &body,
        &|| {},
    );
    assert_eq!((plain.status, plain.is_native()), (400, false));

    // Saves by both servers at once never mix two texts.
    reset(&project);
    let texts: Vec<String> = (0..24)
        .map(|n| format!("{n:02}").repeat(200_000 - n * 7_000))
        .collect();
    std::thread::scope(|scope| {
        for (n, text) in texts.iter().enumerate() {
            let extra = if n % 3 == 0 { r#","fazla":1"# } else { "" };
            let body = format!(
                r#"{{"path":{:?},"content":"{text}"{extra}}}"#,
                project.join("a.txt")
            );
            let target = &target;
            let port = gateway.port;
            scope.spawn(move || assert_eq!(send(port, "POST", target, &[JSON], &body).status, 200));
        }
    });
    let last = std::fs::read_to_string(project.join("a.txt")).unwrap();
    assert!(texts.contains(&last), "{} bytes", last.len());
}

#[test]
fn module_fs_change() {
    use std::os::unix::fs::PermissionsExt;
    let gateway = Gateway::start("change", &[]);
    let project = gateway.home.join("proje ş");
    for (route, native, status, fields) in [
        ("mkdir", true, 200, r#"{"path":"@/yeni"}"#),
        ("mkdir", true, 200, r#"{"path":"@/yeni/iç/en iç/"}"#),
        ("mkdir", true, 200, r#"{"path":"@/dolu"}"#),
        ("mkdir", false, 200, r#"{"path":"@"}"#),
        ("mkdir", false, 500, r#"{"path":"@/a.txt"}"#),
        ("mkdir", false, 200, r#"{"path":"@/link-folder/yeni"}"#),
        (
            "mkdir",
            false,
            403,
            r#"{"path":"@/link-out/openchamber-rust-must-not-exist"}"#,
        ),
        (
            "mkdir",
            false,
            403,
            r#"{"path":"@/yeni","allowOutsideWorkspace":true}"#,
        ),
        (
            "mkdir",
            false,
            400,
            r#"{"path":"/openchamber-rust-must-not-exist"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/a.txt","newPath":"@/b.txt"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/a.txt","newPath":"@/dolu/iç/a.txt"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/a.txt","newPath":"@/a.txt"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/a.txt","newPath":"@/A.TXT"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/a.txt","newPath":"@/ikiz.txt"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/dolu","newPath":"@/dolu2"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/link-broken","newPath":"@/link2"}"#,
        ),
        (
            "rename",
            true,
            200,
            r#"{"oldPath":"@/link-folder","newPath":"@/dış/link"}"#,
        ),
        (
            "rename",
            false,
            409,
            r#"{"oldPath":"@/a.txt","newPath":"@/betik.sh"}"#,
        ),
        (
            "rename",
            false,
            409,
            r#"{"oldPath":"@/dolu","newPath":"@/dış"}"#,
        ),
        (
            "rename",
            false,
            409,
            r#"{"oldPath":"@/betik.sh","newPath":"@/link-file"}"#,
        ),
        (
            "rename",
            false,
            400,
            r#"{"oldPath":"@/dolu","newPath":"@/dolu/iç/dolu"}"#,
        ),
        (
            "rename",
            false,
            404,
            r#"{"oldPath":"@/yok","newPath":"@/b"}"#,
        ),
        (
            "rename",
            false,
            404,
            r#"{"oldPath":"@/a.txt","newPath":"@/yok/b"}"#,
        ),
        (
            "rename",
            false,
            400,
            r#"{"oldPath":"@/a.txt","newPath":"@/../b"}"#,
        ),
        (
            "rename",
            false,
            403,
            r#"{"oldPath":"@/a.txt","newPath":"@/link-out/openchamber-rust-must-not-exist"}"#,
        ),
        ("delete", true, 200, r#"{"path":"@/a.txt"}"#),
        ("delete", true, 200, r#"{"path":"@/salt-okunur.txt"}"#),
        ("delete", false, 200, r#"{"path":"@/dolu"}"#),
        ("delete", false, 200, r#"{"path":"@/dolu/iç/"}"#),
        ("delete", true, 200, r#"{"path":"@/dolu/iç/boş"}"#),
        ("delete", true, 200, r#"{"path":"@/dış/"}"#),
        ("delete", true, 200, r#"{"path":"@/link-file"}"#),
        ("delete", true, 200, r#"{"path":"@/link-folder"}"#),
        ("delete", true, 200, r#"{"path":"@/link-out"}"#),
        ("delete", true, 200, r#"{"path":"@/link-broken"}"#),
        ("delete", true, 200, r#"{"path":"@/yok"}"#),
        ("delete", true, 200, r#"{"path":"@/yok/hiç"}"#),
        ("delete", false, 200, r#"{"path":"@/link-folder/iç"}"#),
        ("delete", false, 400, r#"{"path":"@/.."}"#),
        (
            "delete",
            false,
            400,
            r#"{"path":"/openchamber-rust-does-not-exist"}"#,
        ),
        ("delete", false, 400, r#"{"path":""}"#),
        ("delete", false, 400, r#"{}"#),
    ] {
        let found = change_json(&gateway, &project, route, fields, native);
        assert_eq!(found, status, "{route} {fields}");
    }

    // Protected folders keep their content, and so does the folder that holds them.
    let target = format!("/api/fs/delete?directory={}", encode(&project));
    let mode = |name: &str, mode: u32| {
        std::fs::set_permissions(project.join(name), PermissionsExt::from_mode(mode)).unwrap()
    };
    for (closed, name) in [
        ("dolu", "dolu/iç"),
        ("dolu", "dolu/x"),
        ("dolu", "dolu"),
        ("dolu/iç", "dolu"),
        ("dolu/iç", "dolu/iç/boş"),
        ("dolu/iç/boş", "dolu/iç/boş"),
    ] {
        for bits in [0o555, 0o000] {
            let body = format!(r#"{{"path":{:?}}}"#, project.join(name));
            change(&gateway, &project, &target, &[JSON], &body, &|| {
                mode(closed, bits)
            });
        }
    }
    let body = format!(r#"{{"path":{:?}}}"#, project.join("dolu/iç"));
    let answer = change(&gateway, &project, &target, &[JSON], &body, &|| {
        mode("dolu", 0o555)
    });
    assert_eq!(answer.status, 403);
    assert!(project.join("dolu/iç/y").exists());

    // Other methods, and a project folder reached through a link, are not for Rust.
    gateway.forwarded("GET", &target, &[JSON], "");
    let alias = gateway.home.join("takma");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    let target = format!("/api/fs/delete?directory={}", encode(&alias));
    let body = format!(r#"{{"path":{:?}}}"#, alias.join("a.txt"));
    let answer = change(&gateway, &project, &target, &[JSON], &body, &|| {});
    assert_eq!((answer.status, answer.is_native()), (200, false));
}

/// Starts a request without waiting for its answer.
fn start(port: u16, target: &str, extra: &str, body: &str) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let head = format!(
        "POST {target} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all((head + body).as_bytes()).unwrap();
    stream
}

/// Sends a body that has no length of its own.
fn send_raw_body(port: u16, target: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut head =
        format!("POST {target} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n");
    for (name, value) in headers {
        head += &format!("{name}: {value}\r\n");
    }
    stream.write_all((head + "\r\n" + body).as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

#[test]
fn module_fs_write_keeps_the_order() {
    let gateway = Gateway::start("order", &[]);
    let project = gateway.home.join("proje ş");
    reset(&project);
    let target = format!("/api/fs/write?directory={}", encode(&project));
    let file = project.join("a.txt");
    let body = |text: &str, rest: &str| format!(r#"{{"path":{file:?},"content":"{text}"{rest}}}"#);
    let large = "A".repeat(4_000_000);
    let huge = "A".repeat(17_000_000);
    let last = "B".repeat(3_000);
    // Large first saves by Rust, by the original and beyond Rust's limit; then a small one.
    for (text, rest, extra, rounds) in [
        (&large, "", "", 12),
        (&large, r#","fazla":1"#, "", 6),
        (&large, "", "X-Forwarded-For: 1.2.3.4\r\n", 6),
        (&huge, "", "", 3),
    ] {
        for round in 0..rounds {
            let mut first = start(gateway.port, &target, extra, &body(text, rest));
            let answer = send(gateway.port, "POST", &target, &[JSON], &body(&last, ""));
            assert_eq!(answer.status, 200, "{}", answer.text());
            let mut reply = String::new();
            first.read_to_string(&mut reply).unwrap();
            assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
            let found = std::fs::read_to_string(&file).unwrap();
            assert!(
                found == last,
                "round {round} {rest}{extra}: {} bytes",
                found.len()
            );
        }
    }

    // The later save is one that Rust leaves to the original without reading it.
    for round in 0..12 {
        let mut first = start(gateway.port, &target, "", &body(&large, ""));
        let headers = [
            JSON,
            ("X-Forwarded-For", "1.2.3.4"),
            ("Transfer-Encoding", "chunked"),
        ];
        let text = body(&last, "");
        let chunked = format!("{:x}\r\n{text}\r\n0\r\n\r\n", text.len());
        let answer = send_raw_body(gateway.port, &target, &headers, &chunked);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        first.read_to_string(&mut String::new()).unwrap();
        let found = std::fs::read_to_string(&file).unwrap();
        assert!(found == last, "round {round}: {} bytes", found.len());
    }

    // A browser that stops waiting does not lose its save.
    for round in 0..60 {
        let stream = start(
            gateway.port,
            &target,
            "",
            &body(&format!("tur {round}"), ""),
        );
        // From not at all to long enough to be reading the body.
        std::thread::sleep(Duration::from_micros(200 * (round % 10)));
        drop(stream);
        let saved = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            std::fs::read_to_string(&file).unwrap() == format!("tur {round}")
        });
        assert!(saved, "round {round}");
    }
}

#[test]
fn settings_leave_changes_to_the_original() {
    let env = [
        ("OPENCHAMBER_ALLOW_DEV_ORIGINS", "1"),
        ("OPENCHAMBER_FS_UPLOAD_MAX_BYTES", "4"),
    ];
    for (index, setting) in env.iter().enumerate() {
        let gateway = Gateway::start(&format!("setting-{index}"), &[*setting]);
        let project = gateway.home.join("proje");
        let dir = encode(&project);
        let path = encode(&project.join("yeni"));
        let target = format!("/api/fs/upload?path={path}&directory={dir}");
        let answer = change(&gateway, &project, &target, &[BYTES], "12345", &|| {});
        assert_eq!(
            (answer.status, answer.is_native()),
            ([200, 413][index], false)
        );
    }
}

#[test]
fn module_fs_upload() {
    let gateway = Gateway::start("upload", &[]);
    let project = gateway.home.join("proje ş");
    let dir = encode(&project);
    let at = |name: &str| encode(&project.join(name));
    let long = "u".repeat(230);
    for (native, status, name, rest) in [
        (true, 200, "yeni.bin", ""),
        (true, 200, "dolu/iç/yeni ş.bin", "&overwrite=false"),
        (true, 200, "a.txt", "&overwrite=true"),
        (true, 200, "betik.sh", "&overwrite=true"),
        (true, 200, "salt-okunur.txt", "&overwrite=true"),
        (true, 200, "yeni.bin", "&overwrite=true"),
        (false, 409, "a.txt", ""),
        (false, 200, "link-file", "&overwrite=true"),
        (false, 200, "link-folder/yeni", ""),
        (false, 409, "link-broken", ""),
        (false, 403, "link-out/openchamber-rust-must-not-exist", ""),
        (false, 400, "dolu", "&overwrite=true"),
        (false, 404, "yok/yeni", ""),
        (false, 400, "../yeni", ""),
        (false, 500, long.as_str(), ""),
    ] {
        let target = format!("/api/fs/upload?path={}&directory={dir}{rest}", at(name));
        let answer = change(
            &gateway,
            &project,
            &target,
            &[BYTES],
            "içerik\0\u{1}",
            &|| {},
        );
        let found = (answer.status, answer.is_native());
        assert_eq!(found, (status, native), "{name}{rest}: {}", answer.text());
    }
    let target = format!("/api/fs/upload?path={}&directory={dir}", at("yeni.bin"));
    let answer = change(&gateway, &project, &target, &[JSON], "{}", &|| {});
    assert_eq!((answer.status, answer.is_native()), (415, false));
    let empty = [BYTES, ("Content-Length", "0")];
    assert!(change(&gateway, &project, &target, &empty, "", &|| {}).is_native());

    // Too large to hold in memory, but not too large to upload.
    let large = "x".repeat(17 * 1024 * 1024);
    reset(&project);
    let answer = send(gateway.port, "POST", &target, &[BYTES], &large);
    assert_eq!((answer.status, answer.is_native()), (200, false));
    assert_eq!(
        std::fs::metadata(project.join("yeni.bin")).unwrap().len(),
        large.len() as u64
    );

    // An upload that breaks off leaves nothing behind.
    reset(&project);
    let before = disk(&project);
    let mut stream = TcpStream::connect(("127.0.0.1", gateway.port)).unwrap();
    let head = format!(
        "POST {target} HTTP/1.1\r\nHost: localhost:{}\r\nContent-Type: application/octet-stream\r\nContent-Length: 1000\r\n\r\nyarım",
        gateway.port
    );
    stream.write_all(head.as_bytes()).unwrap();
    drop(stream);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(disk(&project), before);

    // Of many uploads to one new name, exactly one wins.
    let wins: Vec<u16> = std::thread::scope(|scope| {
        let tasks: Vec<_> = (0..6)
            .map(|n| {
                let (target, port) = (&target, gateway.port);
                scope.spawn(move || {
                    send(
                        port,
                        "POST",
                        target,
                        &[BYTES],
                        &n.to_string().repeat(2_000_000),
                    )
                    .status
                })
            })
            .collect();
        tasks.into_iter().map(|task| task.join().unwrap()).collect()
    });
    assert_eq!(
        wins.iter().filter(|status| **status == 200).count(),
        1,
        "{wins:?}"
    );
    assert_eq!(
        wins.iter().filter(|status| **status == 409).count(),
        5,
        "{wins:?}"
    );
    let names = std::fs::read_dir(&project).unwrap();
    assert!(
        names
            .flatten()
            .all(|item| !item.file_name().to_string_lossy().contains(".upload-"))
    );
}

#[test]
fn module_git_diff() {
    let gateway = Gateway::start("diff", &[]);
    let project = gateway.home.join("depo ş");
    std::fs::create_dir_all(project.join("alt")).unwrap();
    let write = |name: &str, text: &[u8]| std::fs::write(project.join(name), text).unwrap();
    git(&project, &["init", "-q"]);
    let lines = |changed: usize| {
        (0..40)
            .map(|n| {
                if n == changed {
                    "başka\n".into()
                } else {
                    format!("satır {n}\n")
                }
            })
            .collect::<String>()
    };
    let same = [
        "aynı.txt",
        "crlf.txt",
        "ikili.bin",
        "latin.txt",
        "resim.png",
        "belge.docx",
    ];
    for name in same
        .iter()
        .chain(&["a.txt", "alt/ç +&.txt", "eski.txt", "*.txt", "calis.sh"])
    {
        write(name, lines(99).as_bytes());
    }
    write("ikili.bin", b"\0\x01\x02");
    write("geç.bin", &[&[b'a'; 9000][..], b"\0"].concat());
    write("boş.txt", b"");
    git(&project, &["add", "-A"]);
    // Nothing is committed yet.
    let dir = encode(&project);
    gateway.forwarded(
        "GET",
        &format!("/api/git/diff?directory={dir}&path=a.txt"),
        &[],
        "",
    );
    git(&project, &["commit", "-qm", "ilk"]);

    write("a.txt", lines(5).as_bytes());
    write("alt/ç +&.txt", lines(7).as_bytes());
    git(&project, &["add", "a.txt", "alt"]);
    write("a.txt", lines(30).as_bytes());
    git(&project, &["mv", "eski.txt", "taşındı.txt"]);
    write("taşındı.txt", lines(3).as_bytes());
    write("crlf.txt", lines(4).replace('\n', "\r\n").as_bytes());
    write("*.txt", b"x");
    write("boş.txt", "\u{feff}dolu".as_bytes());
    write("geç.bin", &[&[b'b'; 9000][..], b"\0"].concat());
    write("ikili.bin", b"\0\x01\x03");
    write("latin.txt", b"caf\xe9\n");
    write("resim.png", b"x");
    write("belge.docx", b"x");
    write("yeni.txt", b"x\n");
    write("eklendi.txt", b"x\n");
    git(&project, &["add", "eklendi.txt"]);
    std::os::unix::fs::symlink("a.txt", project.join("bağ")).unwrap();
    std::fs::set_permissions(
        project.join("calis.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    let state = || git(&project, &["ls-files", "--stage"]);
    let before = state();
    for (file, diff, whole, whole_staged) in [
        ("a.txt", true, true, true),
        ("alt/ç +&.txt", true, true, true),
        ("taşındı.txt", true, true, false),
        ("aynı.txt", true, true, true),
        ("crlf.txt", true, true, true),
        ("*.txt", true, true, true),
        ("boş.txt", true, true, true),
        ("calis.sh", true, true, true),
        ("geç.bin", true, true, true),
        ("ikili.bin", true, true, true),
        ("latin.txt", false, false, true),
        ("resim.png", true, false, false),
        ("belge.docx", true, false, false),
        ("eklendi.txt", true, true, false),
        ("yeni.txt", false, false, false),
        ("bağ", false, false, false),
        ("alt", false, false, false),
        ("yok", false, false, false),
        ("eski.txt", false, false, false),
        ("../a.txt", false, false, false),
        ("a.txt/", false, false, false),
    ] {
        let path = encode(Path::new(file));
        for (staged, whole) in [
            ("", whole),
            ("&staged=false", whole),
            ("&staged=true", whole_staged),
        ] {
            for (route, native) in [
                (
                    "diff",
                    diff || (file == "latin.txt" && staged == "&staged=true"),
                ),
                ("file-diff", whole),
            ] {
                let target = format!("/api/git/{route}?directory={dir}&path={path}{staged}");
                if native {
                    gateway.native(&target);
                } else {
                    gateway.forwarded("GET", &target, &[], "");
                }
            }
        }
    }
    let renamed = format!(
        "path={}&previousPath=eski.txt",
        encode(Path::new("taşındı.txt"))
    );
    let sub = encode(&project.join("alt"));
    for query in [
        format!("diff?directory={dir}&{renamed}&staged=true"),
        format!("diff?directory={dir}&{renamed}"),
        format!("file-diff?directory={dir}&{renamed}&staged=true"),
        format!("file-diff?directory={dir}&{renamed}"),
        format!("diff?directory={dir}&path=a.txt&context=0"),
        format!("diff?directory={dir}&path=a.txt&context=100000"),
        format!("diff?directory={sub}&path=a.txt"),
        format!("file-diff?directory={sub}&path=a.txt"),
    ] {
        gateway.native(&format!("/api/git/{query}"));
    }
    for query in [
        format!("diff?directory={dir}&path=a.txt&context=-1"),
        format!("diff?directory={dir}&path=a.txt&context=x"),
        format!("diff?directory={dir}"),
        "diff?path=a.txt".into(),
        format!("diff?directory={}&path=a.txt", encode(&gateway.home)),
        format!("file-diff?directory={dir}&path=a.txt&path=b"),
    ] {
        gateway.forwarded("GET", &format!("/api/git/{query}"), &[], "");
    }
    assert_eq!(state(), before);

    // The user's own settings change the text of a diff for both servers.
    for (name, value) in [
        ("diff.algorithm", "histogram"),
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("diff.external", "false"),
        ("core.autocrlf", "true"),
        ("diff.wordRegex", "."),
        ("color.ui", "always"),
    ] {
        git(&project, &["config", name, value]);
        for file in ["a.txt", "crlf.txt", "ikili.bin"] {
            for route in ["diff", "file-diff"] {
                let target = format!("/api/git/{route}?directory={dir}&path={file}");
                gateway.native(&target);
            }
        }
        git(&project, &["config", "--unset", name]);
    }

    // A conflict.
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-qm", "iki"]);
    git(&project, &["checkout", "-qb", "dal", "HEAD~1"]);
    write("a.txt", lines(29).replace("satır 30\n", "dal\n").as_bytes());
    git(&project, &["commit", "-qam", "dal"]);
    let merge = Command::new("git")
        .args(["merge", "-q", "main"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(!merge.status.success());
    for route in ["diff", "file-diff"] {
        let target = format!("/api/git/{route}?directory={dir}&path=a.txt");
        gateway.forwarded("GET", &target, &[], "");
    }
}

#[test]
fn module_git_stage() {
    let gateway = Gateway::start("stage", &[]);
    let project = gateway.home.join("proje ş");
    let prepare = || {
        reset(&project);
        git(&project, &["init", "-q"]);
        git(&project, &["config", "user.name", "Deneme"]);
        git(&project, &["config", "user.email", "deneme@example.com"]);
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "ilk"]);
        let write = |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
        write("a.txt", "değişti\n");
        write("ğ ü+&.txt", "değişti\n");
        write("betik.sh", "hazır\n");
        write("yeni.txt", "yeni\n");
        write("*.txt", "yıldız\n");
        write(":(top)x", "iki nokta\n");
        write("hazır-yeni.txt", "x");
        write(".gitignore", "gizli\n");
        write("gizli", "x");
        std::fs::create_dir(project.join("klasör")).unwrap();
        write("klasör/z", "z");
        std::fs::remove_file(project.join("bom.txt")).unwrap();
        std::fs::remove_file(project.join("latin.txt")).unwrap();
        std::fs::remove_file(project.join("link-broken")).unwrap();
        git(&project, &["add", "betik.sh", "hazır-yeni.txt"]);
        git(&project, &["rm", "-q", "--cached", "latin.txt"]);
    };
    let state = || {
        let list = git(&project, &["ls-files", "--stage"]);
        let status = git(
            &project,
            &["status", "--porcelain", "--untracked-files=all"],
        );
        format!(
            "{list}\n{status}\n{}",
            project.join(".git/index.lock").exists()
        )
    };
    let check = |folder: &Path, route: &str, body: &str, native: bool| {
        let target = format!("/api/git/{route}?directory={}", encode(folder));
        let run = |port| {
            prepare();
            let answer = send(port, "POST", &target, &[JSON], body);
            (answer, state())
        };
        let (original, expected) = run(gateway.upstream_port);
        let (ours, found) = run(gateway.port);
        let label = format!("{route} {body}");
        assert_eq!(
            original.status,
            ours.status,
            "{label}: {} / {}",
            original.text(),
            ours.text()
        );
        assert_eq!(original.text(), ours.text(), "{label}");
        assert_eq!(
            original.compared_headers(),
            ours.compared_headers(),
            "{label}"
        );
        assert_eq!(expected, found, "{label}");
        assert_eq!(ours.is_native(), native, "{label}: {}", ours.text());
        assert!(!native || ours.status == 200, "{label}: {}", ours.text());
    };
    for (route, native, body) in [
        ("stage", true, r#"{"path":"a.txt"}"#),
        (
            "stage",
            true,
            r#"{"paths":["a.txt","ğ ü+&.txt","yeni.txt","a.txt"]}"#,
        ),
        ("stage", true, r#"{"path":"*.txt"}"#),
        ("stage", true, r#"{"path":":(top)x"}"#),
        ("stage", true, r#"{"path":"bom.txt"}"#),
        ("stage", true, r#"{"path":"link-broken"}"#),
        ("stage", true, r#"{"paths":["klasör/z","bom.txt"]}"#),
        ("stage", true, r#"{"path":"betik.sh"}"#),
        ("stage", false, r#"{"path":"klasör"}"#),
        ("stage", false, r#"{"path":"klasör/"}"#),
        ("stage", false, r#"{"path":"gizli"}"#),
        ("stage", false, r#"{"path":"yok"}"#),
        ("stage", false, r#"{"paths":["a.txt","yok"]}"#),
        ("stage", false, r#"{"path":"../a.txt"}"#),
        ("stage", false, r#"{"path":"link-folder/x"}"#),
        ("stage", false, r#"{"paths":[]}"#),
        ("stage", false, r#"{"paths":["a.txt",1]}"#),
        ("stage", false, r#"{"path":"a.txt","fazla":1}"#),
        ("unstage", true, r#"{"path":"betik.sh"}"#),
        ("unstage", true, r#"{"path":"hazır-yeni.txt"}"#),
        ("unstage", true, r#"{"path":"latin.txt"}"#),
        (
            "unstage",
            true,
            r#"{"paths":["betik.sh","hazır-yeni.txt","latin.txt","a.txt"]}"#,
        ),
        ("unstage", false, r#"{"path":"yeni.txt"}"#),
        ("unstage", false, r#"{"path":"yok"}"#),
    ] {
        check(&project, route, body, native);
    }
    check(&project.join("dolu"), "stage", r#"{"path":"a.txt"}"#, false);

    // Another program holds the index: refused, and nothing is left behind.
    let target = format!("/api/git/stage?directory={}", encode(&project));
    prepare();
    std::fs::write(project.join(".git/index.lock"), "").unwrap();
    let answer = send(
        gateway.port,
        "POST",
        &target,
        &[JSON],
        r#"{"path":"a.txt"}"#,
    );
    assert_eq!((answer.status, answer.is_native()), (500, false));
    std::fs::remove_file(project.join(".git/index.lock")).unwrap();

    // A commit takes files out of the index for a while. Staging waits until it is done.
    prepare();
    let hook = project.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ntouch .git/in-hook\nsleep 1\n").unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::thread::scope(|scope| {
        let (port, commit) = (gateway.port, target.replace("/stage", "/commit"));
        scope.spawn(move || {
            let body = r#"{"message":"bekleyen","files":["betik.sh"]}"#;
            let answer = send(port, "POST", &commit, &[JSON], body);
            assert_eq!(answer.status, 200, "{}", answer.text());
        });
        for _ in 0..200 {
            if project.join(".git/in-hook").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(git(&project, &["log", "-1", "--format=%s"]).trim(), "ilk");
        let answer = send(port, "POST", &target, &[JSON], r#"{"path":"a.txt"}"#);
        assert_eq!((answer.status, answer.is_native()), (200, true));
        assert_eq!(
            git(&project, &["log", "-1", "--format=%s"]).trim(),
            "bekleyen"
        );
    });
    let staged = git(&project, &["diff", "--cached", "--name-only"]);
    assert!(staged.contains("a.txt"), "{staged}");

    // Staging while the original server commits other files loses neither.
    prepare();
    for n in 0..24 {
        std::fs::write(project.join(format!("s{n}")), "x").unwrap();
        std::fs::write(project.join(format!("c{n}")), "x").unwrap();
    }
    git(&project, &["add", "c0", "c1", "c2", "c3", "c4", "c5"]);
    std::thread::scope(|scope| {
        for n in 0..24 {
            let (target, port) = (&target, gateway.port);
            scope.spawn(move || {
                let body = format!(r#"{{"path":"s{n}"}}"#);
                let answer = send(port, "POST", target, &[JSON], &body);
                assert_eq!(
                    (answer.status, answer.is_native()),
                    (200, true),
                    "{}",
                    answer.text()
                );
            });
        }
        let port = gateway.port;
        let commit = target.replace("/stage", "/commit");
        scope.spawn(move || {
            for n in 0..6 {
                let body = format!(r#"{{"message":"c{n}","files":["c{n}"]}}"#);
                let answer = send(port, "POST", &commit, &[JSON], &body);
                assert_eq!(answer.status, 200, "{}", answer.text());
            }
        });
    });
    let staged = git(&project, &["diff", "--cached", "--name-only"]);
    let staged: Vec<&str> = staged.lines().collect();
    for n in 0..24 {
        assert!(
            staged.contains(&format!("s{n}").as_str()),
            "s{n} was lost: {staged:?}"
        );
    }
    let log = git(&project, &["log", "--format=%s", "--name-only"]);
    assert!(
        (0..6).all(|n| log.contains(&format!("c{n}\n\nc{n}"))),
        "{log}"
    );
}

/// Every route that Rust answers, on data that exists, so only the sign-in can refuse it.
/// A module that is switched off still has to refuse, but need not answer in Rust.
#[test]
fn with_a_password() {
    let env = [("OPENCHAMBER_UI_PASSWORD", "only-for-this-test")];
    let gateway = Gateway::start("locked", &env);
    let project = gateway.home.join("depo");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "1\n").unwrap();
    git(&project, &["init", "-q"]);
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "ilk"]);
    git(&project, &["commit", "-q", "--allow-empty", "-m", "iki"]);
    git(
        &project,
        &["remote", "add", "origin", "https://example.com/a.git"],
    );
    let dir = encode(&project);
    let file = encode(&project.join("a.txt"));
    let mut targets = vec![
        ("fs-list", format!("/api/fs/list?path={dir}")),
        (
            "fs-directory-stat",
            format!("/api/fs/directory-stat?path={dir}"),
        ),
        (
            "fs-search",
            format!("/api/fs/search?query=a&directory={dir}"),
        ),
        (
            "fs-read",
            format!("/api/fs/read?path={file}&directory={dir}"),
        ),
        (
            "fs-read",
            format!("/api/fs/stat?path={file}&directory={dir}"),
        ),
        ("git-refs", "/api/git/global-identity".into()),
    ];
    for (module, routes) in [
        (
            "git-read",
            "toplevel primary-root log commit-files&hash=HASH commit-diff&hash=HASH commit-file-diff&hash=HASH&path=a.txt",
        ),
        (
            "git-refs",
            "branches remotes remote-url current-identity has-local-identity worktree-type check stashes",
        ),
        (
            "git-range",
            "range-diff&base=HASH&head=HASH range-files&base=HASH&head=HASH",
        ),
    ] {
        let hash = git(&project, &["rev-parse", "HEAD"]);
        for route in routes.replace("HASH", &hash).split(' ') {
            let (route, rest) = route.split_once('&').unwrap_or((route, ""));
            targets.push((module, format!("/api/git/{route}?directory={dir}&{rest}")));
        }
    }
    let compat = include_str!("../compat.json");
    for (_, target) in &targets {
        assert_eq!(
            gateway.forwarded("GET", target, &[], "").status,
            401,
            "{target}"
        );
    }

    // Signing in through the gateway opens the API; a forged cookie or signing out closes it.
    let json = [("Content-Type", "application/json")];
    let password = "{\"password\":\"only-for-this-test\"}";
    let login = send(gateway.port, "POST", "/auth/session", &json, password);
    assert_eq!(login.status, 200, "{}", login.text());
    let cookie = login.headers["set-cookie"].split(';').next().unwrap();
    let forged = format!("{}x", &cookie[..cookie.len() - 4]);
    for (module, target) in &targets {
        let answer = send(gateway.port, "GET", target, &[("Cookie", cookie)], "");
        // The file did not change in the last commit's parent, so both sides exist.
        assert_eq!(answer.status, 200, "{target}: {}", answer.text());
        let enabled = compat.contains(&format!("\"{module}\""));
        assert_eq!(answer.is_native(), enabled, "{target}");
        let refused = send(gateway.port, "GET", target, &[("Cookie", &forged)], "");
        assert_eq!(
            (refused.status, refused.is_native()),
            (401, false),
            "{target}"
        );
    }

    // Changes: nothing happens without the sign-in.
    let project = gateway.home.join("proje");
    let dir = encode(&project);
    let at = |name: &str| project.join(name).to_str().unwrap().to_owned();
    for (module, route, body) in [
        (
            "fs-write",
            "write",
            format!(r#"{{"path":"{}","content":"x"}}"#, at("a.txt")),
        ),
        (
            "fs-write",
            "create",
            format!(r#"{{"path":"{}"}}"#, at("yeni")),
        ),
        (
            "fs-change",
            "mkdir",
            format!(r#"{{"path":"{}"}}"#, at("yeni")),
        ),
        (
            "fs-change",
            "rename",
            format!(r#"{{"oldPath":"{}","newPath":"{}"}}"#, at("a.txt"), at("b")),
        ),
        (
            "fs-change",
            "delete",
            format!(r#"{{"path":"{}"}}"#, at("a.txt")),
        ),
        ("fs-upload", "upload", "x".into()),
    ] {
        let (kind, target) = if route == "upload" {
            let path = encode(&project.join("yeni"));
            (BYTES, format!("/api/fs/upload?path={path}&directory={dir}"))
        } else {
            (JSON, format!("/api/fs/{route}?directory={dir}"))
        };
        reset(&project);
        let before = disk(&project);
        for headers in [&[kind][..], &[kind, ("Cookie", &forged)]] {
            let refused = send(gateway.port, "POST", &target, headers, &body);
            assert_eq!(
                (refused.status, refused.is_native()),
                (401, false),
                "{route}"
            );
            assert_eq!(disk(&project), before, "{route}");
        }
        let headers = [kind, ("Cookie", cookie)];
        let answer = change(&gateway, &project, &target, &headers, &body, &|| {});
        let enabled = compat.contains(&format!("\"{module}\""));
        assert_eq!(
            (answer.status, answer.is_native()),
            (200, enabled),
            "{route}"
        );
    }

    reset(&project);
    git(&project, &["init", "-q"]);
    git(&project, &["add", "betik.sh"]);
    git(&project, &["commit", "-qm", "ilk"]);
    std::fs::write(project.join("betik.sh"), "yeni").unwrap();
    git(&project, &["add", "betik.sh"]);
    for (route, file) in [("stage", "a.txt"), ("unstage", "betik.sh")] {
        let staged = || git(&project, &["ls-files", "--stage"]);
        let target = format!("/api/git/{route}?directory={dir}");
        let body = format!(r#"{{"path":"{file}"}}"#);
        let before = staged();
        for headers in [&[JSON][..], &[JSON, ("Cookie", &forged)]] {
            let refused = send(gateway.port, "POST", &target, headers, &body);
            assert_eq!(
                (refused.status, refused.is_native()),
                (401, false),
                "{route}"
            );
            assert_eq!(staged(), before, "{route}");
        }
        let answer = send(
            gateway.port,
            "POST",
            &target,
            &[JSON, ("Cookie", cookie)],
            &body,
        );
        let enabled = compat.contains("\"git-stage\"");
        assert_eq!(
            (answer.status, answer.is_native()),
            (200, enabled),
            "{route}"
        );
        assert_ne!(staged(), before, "{route}");
    }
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

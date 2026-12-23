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

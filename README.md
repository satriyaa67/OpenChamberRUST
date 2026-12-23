# OpenChamberRUST

A Rust front server for [OpenChamber](https://github.com/openchamber/openchamber). Unofficial:
not affiliated with or endorsed by the OpenChamber project or the Rust Foundation.

The interface and most of the server are the original, unmodified OpenChamber package,
downloaded at setup and not stored here. This repository holds only the Rust part. It answers
the routes ported so far and forwards the rest, including WebSockets and event streams.

| Answered in Rust | Routes |
|---|---|
| `ui-static` | `/` and `/assets/*` |
| `fs-list`, `fs-directory-stat` | `GET /api/fs/list`, `GET /api/fs/directory-stat` |
| `fs-search` | `GET /api/fs/search` |
| `fs-read` | `GET /api/fs/read`, `GET /api/fs/stat` |
| `fs-write`, `fs-change` | `POST /api/fs/` `write`, `create`, `mkdir`, `rename`, `delete` (folders with content are deleted by the original) |
| `fs-upload` | `POST /api/fs/upload` up to 16 MB |
| `git-refs` | `GET /api/git/` `branches`, `remotes`, `remote-url`, `current-identity`, `global-identity`, `has-local-identity`, `worktree-type`, `check`, `stashes` |
| `git-range` | `GET /api/git/` `range-diff`, `range-files` |
| `git-diff` | `GET /api/git/` `diff`, `file-diff` (text files that Git knows) |
| `git-stage` | `POST /api/git/` `stage`, `unstage` |
| `git-read` | `GET /api/git/` `log`, `commit-files`, `commit-diff`, `commit-file-diff`, `toplevel`, `primary-root` |

This covers local requests from a browser, with or without a UI password. The original server
still decides on every request whether the browser is signed in. Paired devices and tunnels are
forwarded. Git status stays with the original server because it also updates state kept there.

Two differences are intended. Answers from Rust are not compressed, because they never leave this
computer. The original also remembers for up to a minute that a folder was missing; Rust looks again.

Errors and unusual requests go to the original server. A change to files is made by one of the two,
never both, and saves of one file keep their order across both. If the installed original is not
the version in `compat.json`, everything is forwarded.

## Run

Needs Node 24.14 or newer with npm. Packages for macOS and Linux are on the
[releases page](https://github.com/satriyaa67/OpenChamberRUST/releases/latest). Pick `macos-arm64`,
`macos-x64`, `linux-arm64` or `linux-x64`:

```sh
curl -fsSL https://github.com/satriyaa67/OpenChamberRUST/releases/latest/download/openchamber-rust-macos-arm64.tar.gz | tar xz
cd openchamber-rust
scripts/fetch-upstream.sh
./openchamber-rust --port 3000
```

Then open http://localhost:3000. The macOS files are not signed by a registered developer, so
macOS may block a package downloaded with a browser; the command above avoids that.

From source, with Rust installed:

```sh
scripts/fetch-upstream.sh
cargo run --release -- --port 3000
```

It listens on 127.0.0.1 only. `OPENCHAMBER_RUST_DISABLE=fs-list` (or `all`) turns routes off.

## Test

`cargo test` sends the same requests to the original server and through the gateway and
requires equal answers. It uses a temporary home folder.

## Following the original

`scripts/update-upstream.sh` installs the newest original release and compares every module with
it. Modules that no longer match are left out of `compat.json` and their routes are forwarded.
If forwarding or sign-in breaks, it changes nothing and fails. `.github/workflows/follow-upstream.yml`
does this every 30 minutes and publishes a release when it succeeds.

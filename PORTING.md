# Porting the whole server to Rust

Goal: everything except the web interface runs in Rust, without the original Node server.
Source: OpenChamber 2.11.2, `packages/web/server` (about 283,000 lines, plus 277,000 lines of tests).

Until a part and everything that shares its state is done, the original server keeps
answering its routes. Parts that keep state in memory (sessions, queues, terminals, events) are
switched over together at the end; a request is never handled by both.

## Rules for every part

1. One crate per part: `crates/<name>`, package `oc-<name>`. Change nothing outside your own crates.
2. Depend on `oc-core` and on outside crates, never on another part. What you need from another
   part, declare as a small trait in your crate with only the methods you call; the server connects them.
3. The original source is the specification, its `DOCUMENTATION.md` the explanation, and its
   tests are the acceptance test. Port behavior exactly: status, JSON field order, null versus
   missing, error text, file formats on disk, file permissions, limits, timeouts, order of checks.
   Never leave something out silently. No `todo!()`, no stubs that pretend to work.
   Whatever is not done goes into `crates/<name>/STATUS.md`, with the reason.
4. Port the tests too, case by case, to `crates/<name>/tests` or `#[cfg(test)]`. `STATUS.md` lists
   original test files with the number of cases ported, merged and left out (with the reason).
   Never weaken a test to make it pass.
5. HTTP: `pub fn routes(state) -> axum::Router`, full paths. Answers through `oc_core::http`.
   Sign-in, origin checks, compression and ETag are added by the server around all routes; note
   in `STATUS.md` which routes need something special.
6. App files: `oc_core::json_store`. Blocking file work belongs in `spawn_blocking`. No lock is held across
   a network call. Unknown fields in stored files survive a save.
7. Time, random ids, network addresses and folders are passed in, so tests need neither the
   internet nor the user's real files. Never read or write the real home folder in a test.
8. It must run on macOS, Linux and Windows: no `/`-only paths, `#[cfg(unix)]` where needed.
9. No `unsafe` unless there is no other way, then with a `// SAFETY:` line. No `unwrap` on anything
   that comes from outside.
10. Before finishing: `cargo fmt`, `cargo clippy -p oc-<name> --all-targets -- -D warnings`,
    `cargo test -p oc-<name>`. Always with `-p`, and `-j 2`: the machine has 8 GB of memory and
    others are building too.
11. Changes (anything but a read):
    - Read and check the whole request body before taking a queue, lock or turn. An unfinished or
      signed-out request must never delay another one. Order is the order in which bodies are complete.
    - Once a complete request has arrived, the change runs to its end in its own task, even if the
      client disconnects at that moment. Test it with a client that closes right after sending.
    - Queue by the resolved folder or file, so `/.`, `..`, links, letter case and Unicode forms of
      one path share a queue.
    - Never report a refusal after part of the change was made, unless the original does the same.

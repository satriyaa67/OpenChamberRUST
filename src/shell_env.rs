//! The environment the original server runs its commands with. At startup it adds the
//! login shell's variables to its own and puts the shell's `PATH` first, which can
//! select another `git` than the one this process would find.

use std::{collections::HashMap, path::PathBuf, process::Stdio, time::Duration};

const PROBE_TIMEOUT: Duration = Duration::from_millis(5_000);
const MARKER: &str = "__OPENCHAMBER_RUST_ENV__";

pub struct ShellEnv {
    vars: HashMap<String, String>,
    git: Option<PathBuf>,
}

impl ShellEnv {
    pub async fn load() -> Self {
        let own: HashMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let vars = merge(own, login_shell().await.unwrap_or_default());
        let git = vars.get("PATH").and_then(|path| find_git(path));
        Self { vars, git }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// `git` as the original server would start it.
    pub fn git(&self) -> Option<std::process::Command> {
        let mut command = std::process::Command::new(self.git.as_ref()?);
        command.envs(&self.vars);
        Some(command)
    }
}

fn find_git(path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join("git"))
        .find(|file| {
            file.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn merge(
    mut own: HashMap<String, String>,
    shell: HashMap<String, String>,
) -> HashMap<String, String> {
    let mut path: Vec<&str> = Vec::new();
    for source in [&shell, &own] {
        for folder in source.get("PATH").map_or("", String::as_str).split(':') {
            if !folder.is_empty() && !path.contains(&folder) {
                path.push(folder);
            }
        }
    }
    let path = path.join(":");
    for (name, value) in shell {
        let skipped = matches!(name.as_str(), "PWD" | "OLDPWD" | "SHLVL" | "_" | "ARGV0");
        if !skipped && own.get(&name).is_none_or(String::is_empty) {
            own.insert(name, value);
        }
    }
    own.insert("PATH".into(), path);
    own
}

async fn login_shell() -> Option<HashMap<String, String>> {
    let chosen = std::env::var("SHELL").unwrap_or_default();
    for shell in [chosen.as_str(), "/bin/zsh", "/bin/bash", "/bin/sh"] {
        if shell.is_empty() {
            continue;
        }
        let mut command = tokio::process::Command::new(shell);
        command
            .args(["-lic", &format!("echo {MARKER}; env -0")])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // An interactive shell would otherwise take over the user's terminal.
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let Ok(Ok(output)) = tokio::time::timeout(PROBE_TIMEOUT, command.output()).await else {
            continue;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        if let (true, Some((_, list))) = (
            output.status.success(),
            text.rsplit_once(&format!("{MARKER}\n")),
        ) {
            return Some(
                list.split('\0')
                    .filter_map(|entry| entry.split_once('='))
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .collect(),
            );
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_path_goes_first_and_own_values_stay() {
        let vars = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let merged = merge(
            vars(&[("PATH", "/own:/both"), ("A", "own"), ("EMPTY", "")]),
            vars(&[
                ("PATH", "/shell:/both:"),
                ("A", "x"),
                ("EMPTY", "x"),
                ("PWD", "/"),
            ]),
        );
        assert_eq!(merged["PATH"], "/shell:/both:/own");
        assert_eq!((&*merged["A"], &*merged["EMPTY"]), ("own", "x"));
        assert!(!merged.contains_key("PWD"));
    }
}

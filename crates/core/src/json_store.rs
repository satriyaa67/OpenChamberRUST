//! Saving the app's JSON files (`lib/shared/atomic-json.ts`): a file is replaced as a whole,
//! links to it are kept, and so are its permissions.

use std::{
    collections::HashSet,
    fs,
    io::{self, ErrorKind, Write},
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

use unicode_normalization::UnicodeNormalization;

const MAX_LINK_HOPS: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Links {
    /// Replace the file a link points to.
    #[default]
    Follow,
    /// Replace the link itself.
    Replace,
    /// The path is already resolved; keep its permissions.
    Pinned,
}

/// The real path of a file that may not exist yet, with every link on the way followed.
pub fn resolve_write_target(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        result => return result,
    }
    let absolute = std::path::absolute(path)?;
    let mut folder = PathBuf::new();
    // Reversed, so the next part is the last one.
    let mut pending: Vec<PathBuf> = parts(&absolute);
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        match part.components().next() {
            Some(Component::Prefix(_) | Component::RootDir) => {
                folder.push(&part);
                continue;
            }
            Some(Component::ParentDir) => {
                folder.pop();
                continue;
            }
            Some(Component::Normal(_)) => {}
            Some(Component::CurDir) | None => continue,
        }
        let candidate = folder.join(&part);
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && !pending.iter().any(|part| part.as_os_str() == "..") =>
            {
                return Ok(pending
                    .iter()
                    .rev()
                    .fold(candidate, |all, part| all.join(part)));
            }
            Err(error) => return Err(error),
        };
        if !meta.is_symlink() {
            if !pending.is_empty() && !meta.is_dir() {
                let text = format!("Not a directory: {}", candidate.display());
                return Err(io::Error::new(ErrorKind::NotADirectory, text));
            }
            folder = fs::canonicalize(&candidate)?;
            continue;
        }
        hops += 1;
        if hops > MAX_LINK_HOPS {
            let text = format!("Too many symbolic links: {}", path.display());
            return Err(io::Error::other(text));
        }
        pending.extend(parts(&fs::read_link(&candidate)?));
    }
    Ok(folder)
}

fn parts(path: &Path) -> Vec<PathBuf> {
    let mut parts: Vec<PathBuf> = path
        .components()
        .map(|part| part.as_os_str().into())
        .collect();
    parts.reverse();
    parts
}

/// Writes next to the file and renames, so a reader never sees half of it. Blocking.
pub fn write_atomic(
    path: &Path,
    text: &str,
    links: Links,
    new_file_mode: Option<u32>,
) -> io::Result<()> {
    let target = match links {
        Links::Follow => resolve_write_target(path)?,
        _ => path.to_owned(),
    };
    let existing = match fs::symlink_metadata(&target) {
        _ if links == Links::Replace => None,
        Ok(meta) if !meta.is_file() => {
            let text = format!("Expected a regular JSON file: {}", target.display());
            return Err(io::Error::other(text));
        }
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(folder) = target.parent() {
        fs::create_dir_all(folder)?;
    }
    let mut temporary = target.clone().into_os_string();
    temporary.push(format!(
        ".tmp-{}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let temporary = PathBuf::from(temporary);

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = existing
            .map(|meta| meta.permissions().mode() & 0o7777)
            .or(new_file_mode);
        options.mode(mode.unwrap_or(0o666));
        mode
    };
    #[cfg(not(unix))]
    let _ = (existing, new_file_mode);
    let mut file = options.open(&temporary)?;
    let written = (|| {
        file.write_all(text.as_bytes())?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        // Windows does not rename an open file.
        drop(file);
        fs::rename(&temporary, &target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

static ACTIVE: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Holds app files against other saves. `None` while another save has one of them; the
/// original server then answers 409.
pub struct Hold(Vec<String>);

impl Hold {
    pub fn new(files: &[&Path]) -> io::Result<Option<Self>> {
        let mut names = Vec::new();
        for file in files {
            let target = resolve_write_target(file)?;
            let name: String = target.to_string_lossy().to_uppercase().nfc().collect();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let mut active = ACTIVE.lock().unwrap();
        let active = active.get_or_insert_default();
        if names.iter().any(|name| active.contains(name)) {
            return Ok(None);
        }
        active.extend(names.iter().cloned());
        Ok(Some(Self(names)))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(active) = ACTIVE.lock().unwrap().as_mut() {
            for name in &self.0 {
                active.remove(name);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[test]
    fn keeps_links_and_permissions() {
        let folder = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(folder.path()).unwrap();
        let (real, link) = (root.join("real/a.json"), root.join("a.json"));
        // The link's target does not exist yet.
        symlink("real/../real/a.json", &link).unwrap();
        assert!(resolve_write_target(&link).is_err());
        fs::create_dir(root.join("real")).unwrap();
        write_atomic(&link, "1", Links::Follow, Some(0o600)).unwrap();
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&real, PermissionsExt::from_mode(0o640)).unwrap();
        write_atomic(&link, "2", Links::Follow, Some(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&real).unwrap(), "2");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_dir(root.join("real")).unwrap().count(), 1);

        write_atomic(&link, "3", Links::Replace, None).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(fs::read_to_string(&real).unwrap(), "2");
    }

    #[test]
    fn stops_at_link_circles_and_folders() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        symlink("b", root.join("a")).unwrap();
        symlink("a", root.join("b")).unwrap();
        assert!(write_atomic(&root.join("a"), "1", Links::Follow, None).is_err());
        assert!(write_atomic(root, "1", Links::Follow, None).is_err());
        write_atomic(&root.join("new/deep/c.json"), "1", Links::Follow, None).unwrap();
    }

    #[test]
    fn one_save_at_a_time() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.json");
        let hold = Hold::new(&[&file, &file]).unwrap().unwrap();
        assert!(
            Hold::new(&[&folder.path().join("A.json")])
                .unwrap()
                .is_none()
        );
        drop(hold);
        assert!(Hold::new(&[&file]).unwrap().is_some());
    }
}

//! The order of saves. A save takes its place when its first bytes arrive, before its text is
//! read, and waits for earlier saves of the same file, whichever server makes them.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::Notify;

use super::plain_path;

/// After this long the original server decides the order, as it would alone.
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Saves(Arc<Line>);

#[derive(Default)]
struct Line {
    waiting: Mutex<(u64, Vec<(u64, File)>)>,
    changed: Notify,
}

#[derive(PartialEq)]
pub enum File {
    /// Not known, so it could be any file.
    Any,
    At(PathBuf),
}

impl File {
    /// The file a save names, with links resolved.
    pub fn named_in(body: &[u8]) -> Self {
        #[derive(serde::Deserialize)]
        struct Named {
            path: String,
        }
        let Ok(Named { path }) = serde_json::from_slice(body) else {
            return Self::Any;
        };
        let Some(path) = plain_path(&path).map(Path::new) else {
            return Self::Any;
        };
        let new_file = || {
            let folder = std::fs::canonicalize(path.parent()?).ok()?;
            Some(folder.join(path.file_name()?))
        };
        let real = std::fs::canonicalize(path).ok().or_else(new_file);
        Self::At(real.unwrap_or_else(|| path.to_owned()))
    }

    fn may_be(&self, other: &Self) -> bool {
        *self == Self::Any || *other == Self::Any || self == other
    }
}

pub struct Place {
    line: Arc<Line>,
    number: u64,
}

impl Saves {
    pub fn enter(&self) -> Place {
        let mut waiting = self.0.waiting.lock().unwrap();
        waiting.0 += 1;
        let number = waiting.0;
        waiting.1.push((number, File::Any));
        Place {
            line: self.0.clone(),
            number,
        }
    }
}

impl Place {
    /// Whether every earlier save of this file is done.
    pub async fn wait(&self, file: File) -> bool {
        for (number, known) in &mut self.line.waiting.lock().unwrap().1 {
            if *number == self.number {
                *known = file;
                break;
            }
        }
        self.line.changed.notify_waiters();
        let turn = async {
            loop {
                let changed = self.line.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.is_first() {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(PATIENCE, turn).await.is_ok()
    }

    fn is_first(&self) -> bool {
        let waiting = self.line.waiting.lock().unwrap();
        let own = waiting.1.iter().position(|(n, _)| *n == self.number);
        let own = own.expect("a place stays in the line until it is dropped");
        let (earlier, rest) = waiting.1.split_at(own);
        !earlier.iter().any(|(_, file)| file.may_be(&rest[0].1))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut waiting = self.line.waiting.lock().unwrap();
        waiting.1.retain(|(number, _)| *number != self.number);
        drop(waiting);
        self.line.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_save_waits_only_for_earlier_saves_of_its_file() {
        let saves = Saves::default();
        let (first, second, third) = (saves.enter(), saves.enter(), saves.enter());
        let file = |name: &str| File::At(name.into());
        // The first one's text has not arrived, so its file is unknown.
        assert!(!second.wait(file("/b")).await);
        assert!(first.wait(file("/a")).await);
        assert!(second.wait(file("/b")).await);
        assert!(!third.wait(file("/a")).await);
        drop(first);
        assert!(third.wait(file("/a")).await);
        assert!(!saves.enter().wait(File::Any).await);
    }
}

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::request::Source;

/// A storage that hangs, or a question of macOS that nobody answers, gives no error at all.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    /// The storage or the disk can come back, so a later attempt can succeed.
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Failed(String),
}

/// A source file, with the root of its storage when it has one.
#[derive(Debug, Clone)]
pub struct Location {
    root: Option<PathBuf>,
    path: PathBuf,
}

impl Location {
    /// # Errors
    /// When the configuration no longer has the storage of the source.
    pub fn of(source: &Source, storage: &BTreeMap<String, PathBuf>) -> Result<Self, FileError> {
        let Source {
            storage: name,
            path,
        } = source;
        let Some(name) = name else {
            return Ok(Self {
                root: None,
                path: path.clone(),
            });
        };
        let Some(root) = storage.get(name) else {
            let problem = format!("the storage `{name}` is not in the configuration");
            return Err(FileError::Failed(problem));
        };
        Ok(Self {
            root: Some(root.clone()),
            path: root.join(path),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The mount point of a storage that is not mounted is missing or empty.
    ///
    /// # Errors
    /// When the root of the storage is not available.
    pub fn check_root(&self) -> Result<(), FileError> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let problem = match std::fs::read_dir(root) {
            Ok(mut entries) => match entries.next() {
                Some(Ok(_)) => return Ok(()),
                Some(Err(error)) => error.to_string(),
                None => "it is empty".to_string(),
            },
            Err(error) => error.to_string(),
        };
        let problem = format!(
            "the storage `{}` is not available: {problem}",
            root.display()
        );
        Err(FileError::Unavailable(problem))
    }

    /// Tells a missing file from a storage that went away.
    #[must_use]
    pub fn explain(&self, error: &io::Error) -> FileError {
        if let Err(error) = self.check_root() {
            return error;
        }
        let problem = format!("`{}`: {error}", self.path.display());
        let permanent = [
            ErrorKind::NotFound,
            ErrorKind::IsADirectory,
            ErrorKind::NotADirectory,
        ];
        if permanent.contains(&error.kind()) {
            FileError::Failed(problem)
        } else {
            FileError::Unavailable(problem)
        }
    }
}

/// Makes a call to the storage of the source on another thread, so that a storage that hangs holds
/// up nothing else.
///
/// # Errors
/// The error of the call, or `Unavailable` when it does not end in time.
///
/// # Panics
/// When the call panics.
pub async fn ask<T: Send + 'static>(
    source: &Location,
    limit: Duration,
    call: impl FnOnce(&Location) -> Result<T, FileError> + Send + 'static,
) -> Result<T, FileError> {
    let asked = source.clone();
    match timeout(limit, spawn_blocking(move || call(&asked))).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Ok(Err(_)) => Err(FileError::Unavailable("murdock stops".to_string())),
        Err(_) => {
            let path = source.path.display();
            let problem = format!("`{path}` gave no answer in {} s", limit.as_secs());
            Err(FileError::Unavailable(problem))
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::{Location, Path};

    pub fn location(root: Option<&Path>, path: &Path) -> Location {
        Location {
            root: root.map(Path::to_path_buf),
            path: path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::location;
    use super::*;

    #[test]
    fn a_storage_gives_the_root_of_the_path() {
        let storage = BTreeMap::from([("media".to_string(), PathBuf::from("/media"))]);
        let source = |storage: Option<&str>, path: &str| Source {
            storage: storage.map(str::to_string),
            path: PathBuf::from(path),
        };
        let found = Location::of(&source(Some("media"), "a/b.mp3"), &storage).unwrap();
        assert_eq!(found.path(), Path::new("/media/a/b.mp3"));
        let found = Location::of(&source(None, "/c.mp3"), &storage).unwrap();
        assert_eq!(found.path(), Path::new("/c.mp3"));
        let error = Location::of(&source(Some("other"), "b.mp3"), &storage).unwrap_err();
        assert!(error.to_string().contains("`other`"));
    }

    #[test]
    fn a_missing_file_fails_only_in_an_available_root() {
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().join("full");
        let empty = dir.path().join("empty");
        std::fs::create_dir(&full).unwrap();
        std::fs::create_dir(&empty).unwrap();
        std::fs::write(full.join("other"), "").unwrap();
        let absent = dir.path().join("absent");
        let missing = || io::Error::from(ErrorKind::NotFound);
        let denied = || io::Error::from(ErrorKind::PermissionDenied);
        let broken = || io::Error::from_raw_os_error(5);
        let cases = [
            (Some(full.as_path()), missing(), "failed"),
            (Some(full.as_path()), denied(), "unavailable"),
            (Some(full.as_path()), broken(), "unavailable"),
            (Some(empty.as_path()), missing(), "unavailable"),
            (Some(absent.as_path()), missing(), "unavailable"),
            (None, missing(), "failed"),
            (None, denied(), "unavailable"),
        ];
        for (root, error, expected) in cases {
            let kind = match location(root, Path::new("/x")).explain(&error) {
                FileError::Unavailable(_) => "unavailable",
                FileError::Failed(_) => "failed",
            };
            assert_eq!(kind, expected, "{root:?} {error}");
        }
    }

    /// The test has one thread, as the select of the daemon has one task.
    #[tokio::test]
    async fn a_storage_that_hangs_holds_up_nothing_else() {
        let source = location(None, Path::new("/x"));
        let (release, hang) = std::sync::mpsc::channel::<()>();
        let (limit, short) = (Duration::from_millis(200), Duration::from_millis(1));
        let asked = ask(&source, limit, move |_| {
            hang.recv().expect("the test releases the call");
            Ok(())
        });
        let other = async {
            for _ in 0..20 {
                tokio::time::sleep(short).await;
            }
            std::time::Instant::now()
        };
        let started = std::time::Instant::now();
        let (asked, other) = tokio::join!(asked, other);
        assert!(other - started < limit);
        let error = asked.unwrap_err();
        assert!(is_unavailable(&error), "{error}");
        release.send(()).unwrap();
    }

    fn is_unavailable(error: &FileError) -> bool {
        match error {
            FileError::Unavailable(_) => true,
            FileError::Failed(_) => false,
        }
    }
}

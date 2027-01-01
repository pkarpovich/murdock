use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::request::Source;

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
}

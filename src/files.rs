use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Semaphore, watch};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::request::Source;

/// A storage that hangs, or a question of macOS that nobody answers, gives no error at all.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(30);
/// Two preparations and one transcript can be in work at once.
const CALLS: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    /// The storage or the disk can come back, so a later attempt can succeed.
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Failed(String),
}

/// The storages of the configuration, with the calls in progress on each disk.
pub struct Storages {
    roots: BTreeMap<String, PathBuf>,
    calls: Mutex<BTreeMap<PathBuf, Arc<Semaphore>>>,
}

impl Storages {
    #[must_use]
    pub fn new(roots: BTreeMap<String, PathBuf>) -> Self {
        Self {
            roots,
            calls: Mutex::default(),
        }
    }

    /// # Errors
    /// When the configuration no longer has the storage of the source.
    pub fn locate(&self, source: &Source) -> Result<Location, FileError> {
        let Source { storage, path } = source;
        let (disk, root) = match storage {
            None => (disk_of(path), None),
            Some(name) => {
                let Some(root) = self.roots.get(name) else {
                    let problem = format!("the storage `{name}` is not in the configuration");
                    return Err(FileError::Failed(problem));
                };
                (root.clone(), Some(root.clone()))
            }
        };
        let path = match &root {
            Some(root) => root.join(path),
            None => path.clone(),
        };
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        let calls = calls
            .entry(disk)
            .or_insert_with(|| Arc::new(Semaphore::new(CALLS)));
        Ok(Location {
            root,
            path,
            calls: Arc::clone(calls),
        })
    }
}

/// `/Volumes/name` for an external disk. To ask the system for the mount point can hang too. In a
/// home directory each folder is apart, because macOS asks about the access to each of them.
fn disk_of(path: &Path) -> PathBuf {
    let depth = if path.starts_with("/Users") { 4 } else { 3 };
    let directory = path.parent().unwrap_or(path);
    directory.components().take(depth).collect()
}

/// A source file, with the root of its storage when it has one.
#[derive(Debug, Clone)]
pub struct Location {
    root: Option<PathBuf>,
    path: PathBuf,
    calls: Arc<Semaphore>,
}

impl Location {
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
            ErrorKind::InvalidFilename,
        ];
        if permanent.contains(&error.kind()) {
            FileError::Failed(problem)
        } else {
            FileError::Unavailable(problem)
        }
    }
}

/// Shows that a long call makes progress.
pub struct Pulse(watch::Sender<()>);

impl Pulse {
    /// # Errors
    /// When the call took too long before this, and another attempt can be in work.
    pub fn beat(&self) -> Result<(), FileError> {
        match self.0.send(()) {
            Ok(()) => Ok(()),
            Err(_) => Err(FileError::Unavailable("the call was given up".to_string())),
        }
    }
}

/// Makes a call to the storage of the source on another thread, so that a storage that hangs holds
/// up nothing else. The limit is for the time without a beat of the pulse.
///
/// # Errors
/// The error of the call, or `Unavailable` when the storage gives no answer.
///
/// # Panics
/// When the call panics.
pub async fn ask<T: Send + 'static>(
    source: &Location,
    limit: Duration,
    call: impl FnOnce(&Location, &Pulse) -> Result<T, FileError> + Send + 'static,
) -> Result<T, FileError> {
    let no_answer = || {
        let path = source.path.display();
        let problem = format!("`{path}` gave no answer in {} s", limit.as_secs());
        Err(FileError::Unavailable(problem))
    };
    // A call that hangs cannot be stopped and keeps its thread. The permit stays with the thread.
    // Without a free one the disk hangs already, and to wait for it would hold up the other jobs.
    let Ok(permit) = Arc::clone(&source.calls).try_acquire_owned() else {
        let path = source.path.display();
        let problem = format!("earlier calls to the disk of `{path}` still have no answer");
        return Err(FileError::Unavailable(problem));
    };
    let (sender, mut beats) = watch::channel(());
    let asked = source.clone();
    let mut answer = spawn_blocking(move || {
        let _permit = permit;
        call(&asked, &Pulse(sender))
    });
    loop {
        let next = async {
            tokio::select! {
                answer = &mut answer => Some(answer),
                Ok(()) = beats.changed() => None,
            }
        };
        match timeout(limit, next).await {
            Ok(None) => {}
            Ok(Some(Ok(result))) => return result,
            Ok(Some(Err(error))) if error.is_panic() => {
                std::panic::resume_unwind(error.into_panic())
            }
            Ok(Some(Err(_))) => return Err(FileError::Unavailable("murdock stops".to_string())),
            Err(_) => return no_answer(),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::{Arc, CALLS, Location, Path, Pulse, Semaphore, watch};

    pub fn pulse() -> (Pulse, watch::Receiver<()>) {
        let (sender, beats) = watch::channel(());
        (Pulse(sender), beats)
    }

    pub fn location(root: Option<&Path>, path: &Path) -> Location {
        Location {
            root: root.map(Path::to_path_buf),
            path: path.to_path_buf(),
            calls: Arc::new(Semaphore::new(CALLS)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use super::testing::location;
    use super::*;

    const PATIENCE: Duration = Duration::from_secs(10);

    #[test]
    fn a_storage_gives_the_root_and_the_calls_of_its_disk() {
        let roots = BTreeMap::from([("media".to_string(), PathBuf::from("/media"))]);
        let storages = Storages::new(roots);
        let locate = |storage: Option<&str>, path: &str| {
            storages.locate(&Source {
                storage: storage.map(str::to_string),
                path: PathBuf::from(path),
            })
        };
        let media = locate(Some("media"), "a/b.mp3").unwrap();
        assert_eq!(media.path(), Path::new("/media/a/b.mp3"));
        let usb = locate(None, "/Volumes/usb/c.mp3").unwrap();
        assert_eq!(usb.path(), Path::new("/Volumes/usb/c.mp3"));
        let same = locate(None, "/Volumes/usb/x/d.mp3").unwrap();
        assert!(Arc::ptr_eq(&usb.calls, &same.calls));
        for other in [&media, &locate(None, "/Volumes/other/c.mp3").unwrap()] {
            assert!(!Arc::ptr_eq(&usb.calls, &other.calls));
        }
        let documents = locate(None, "/Users/me/Documents/a.m4a").unwrap();
        let movies = locate(None, "/Users/me/Movies/b.m4a").unwrap();
        let deeper = locate(None, "/Users/me/Movies/x/c.m4a").unwrap();
        assert!(!Arc::ptr_eq(&documents.calls, &movies.calls));
        assert!(Arc::ptr_eq(&movies.calls, &deeper.calls));
        let (one, two) = ("/Users/me/a.m4a", "/Users/me/b.m4a");
        let (one, two) = (locate(None, one).unwrap(), locate(None, two).unwrap());
        assert!(Arc::ptr_eq(&one.calls, &two.calls));
        let error = locate(Some("other"), "b.mp3").unwrap_err();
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

    fn unavailable<T: std::fmt::Debug>(result: Result<T, FileError>) -> String {
        match result.unwrap_err() {
            FileError::Unavailable(problem) => problem,
            FileError::Failed(problem) => panic!("{problem}"),
        }
    }

    /// The test has one thread, as the select of the daemon has one task.
    #[tokio::test]
    async fn a_storage_that_hangs_holds_up_nothing_else_and_few_threads() {
        let source = location(None, Path::new("/x"));
        let limit = Duration::from_millis(100);
        let started = Arc::new(AtomicUsize::new(0));
        let mut hanging = Vec::new();
        for call in 0..CALLS + 2 {
            let (release, hang) = std::sync::mpsc::channel::<()>();
            let started = Arc::clone(&started);
            let asked = ask(&source, limit, move |_, _| {
                started.fetch_add(1, Ordering::SeqCst);
                hang.recv().expect("the test releases the call");
                Ok(())
            });
            let ticks = async {
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Instant::now()
            };
            let start = Instant::now();
            let (asked, ticked) = tokio::join!(asked, ticks);
            assert!(ticked - start < limit);
            assert!(unavailable(asked).contains("no answer"));
            if call >= CALLS {
                assert!(start.elapsed() < limit, "a call over the number waits");
            }
            hanging.push(release);
        }
        assert_eq!(started.load(Ordering::SeqCst), CALLS);
        for release in hanging {
            let _ = release.send(());
        }
        let start = Instant::now();
        while ask(&source, PATIENCE, |_, _| Ok(())).await.is_err() {
            assert!(start.elapsed() < PATIENCE, "the calls did not end");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[tokio::test]
    async fn a_call_with_a_pulse_can_be_long_until_the_pulse_stops() {
        let source = location(None, Path::new("/x"));
        let limit = Duration::from_millis(300);
        let pause = Duration::from_millis(50);
        let long = ask(&source, limit, move |_, pulse| {
            for _ in 0..12 {
                std::thread::sleep(pause);
                pulse.beat()?;
            }
            Ok("done")
        });
        assert_eq!(long.await.unwrap(), "done");

        let (report, late) = std::sync::mpsc::channel();
        let stopped = ask(&source, limit, move |_, pulse| {
            pulse.beat()?;
            std::thread::sleep(3 * limit);
            report.send(pulse.beat()).expect("the test waits");
            Ok(())
        });
        assert!(unavailable(stopped.await).contains("no answer"));
        assert!(unavailable(late.recv_timeout(PATIENCE).unwrap()).contains("given up"));
    }
}

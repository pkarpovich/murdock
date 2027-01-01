use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde::Serialize;

/// macOS keeps the access to network volumes under this id. It must never change.
pub const LABEL: &str = "dev.pkarpovich.murdock";

const EXECUTABLE: &str = "Murdock.app/Contents/MacOS/murdock";
/// launchd gives an agent only the system directories, and ffmpeg is not in them.
const PATH: &str = "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const EXIT_LIMIT: Duration = Duration::from_secs(20);
const LOOK: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("`{0}` is not in Murdock.app, so macOS would take away its access with each build")]
    NotBundled(PathBuf),
    #[error("`{path}` could not be changed")]
    File {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the agent could not be written")]
    Plist(#[from] plist::Error),
    #[error("launchctl could not start")]
    Launchctl(#[source] std::io::Error),
    #[error("launchctl did not start the agent: {0}")]
    Refused(String),
    #[error("the agent did not stop: {0}")]
    StillLoaded(String),
}

/// The resources of the application that holds `program`.
///
/// # Errors
/// When the program is not in the application.
pub fn resources(program: &Path) -> Result<PathBuf, ServiceError> {
    match program.ancestors().nth(2) {
        Some(contents) if program.ends_with(EXECUTABLE) => Ok(contents.join("Resources")),
        _ => Err(ServiceError::NotBundled(program.to_path_buf())),
    }
}

/// The `LaunchAgent` of one user.
#[derive(Debug)]
pub struct Service {
    pub launchctl: PathBuf,
    pub home: PathBuf,
    pub user: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Agent<'a> {
    label: &'a str,
    program_arguments: [&'a Path; 1],
    environment_variables: Environment<'a>,
    run_at_load: bool,
    keep_alive: bool,
    exit_time_out: u64,
    associated_bundle_identifiers: &'a str,
    standard_out_path: &'a Path,
    standard_error_path: &'a Path,
}

#[derive(Serialize)]
#[serde(rename_all = "UPPERCASE")]
struct Environment<'a> {
    path: &'a str,
}

impl Service {
    #[must_use]
    pub fn plist(&self) -> PathBuf {
        self.home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    #[must_use]
    pub fn log(&self) -> PathBuf {
        self.home.join("Library/Logs/murdock/murdock.log")
    }

    /// Replaces the agent that is there and starts the new one.
    ///
    /// # Errors
    /// When the program is not in the application, or a file or launchd refuses the change.
    pub fn install(&self, program: &Path) -> Result<(), ServiceError> {
        resources(program)?;
        self.unload()?;
        let (plist, log) = (self.plist(), self.log());
        create_parent(&plist)?;
        create_parent(&log)?;
        let agent = Agent {
            label: LABEL,
            program_arguments: [program],
            environment_variables: Environment { path: PATH },
            run_at_load: true,
            keep_alive: true,
            exit_time_out: EXIT_LIMIT.as_secs(),
            associated_bundle_identifiers: LABEL,
            standard_out_path: &log,
            standard_error_path: &log,
        };
        plist::to_file_xml(&plist, &agent)?;
        let domain = format!("gui/{}", self.user);
        let started = self.call(&["bootstrap".as_ref(), domain.as_ref(), plist.as_ref()])?;
        if !started.status.success() {
            return Err(ServiceError::Refused(message(&started)));
        }
        Ok(())
    }

    /// Stops the agent and removes it. The configuration, the jobs and the logs stay.
    ///
    /// # Errors
    /// When the agent does not stop or its file cannot be removed.
    pub fn uninstall(&self) -> Result<(), ServiceError> {
        self.unload()?;
        let plist = self.plist();
        match std::fs::remove_file(&plist) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(ServiceError::File {
                path: plist,
                source,
            }),
        }
    }

    fn unload(&self) -> Result<(), ServiceError> {
        if !self.is_loaded()? {
            return Ok(());
        }
        let stopped = self.call(&["bootout".as_ref(), self.target().as_ref()])?;
        // `bootout` can return before the daemon has ended.
        let deadline = Instant::now() + EXIT_LIMIT + Duration::from_secs(5);
        while self.is_loaded()? {
            if !stopped.status.success() || Instant::now() > deadline {
                return Err(ServiceError::StillLoaded(message(&stopped)));
            }
            sleep(LOOK);
        }
        Ok(())
    }

    fn is_loaded(&self) -> Result<bool, ServiceError> {
        let found = self.call(&["print".as_ref(), self.target().as_ref()])?;
        Ok(found.status.success())
    }

    fn target(&self) -> String {
        format!("gui/{}/{LABEL}", self.user)
    }

    fn call(&self, arguments: &[&OsStr]) -> Result<Output, ServiceError> {
        Command::new(&self.launchctl)
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .map_err(ServiceError::Launchctl)
    }
}

fn message(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    format!("{}, {}", output.status, text.trim())
}

fn create_parent(path: &Path) -> Result<(), ServiceError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent).map_err(|source| ServiceError::File {
        path: parent.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;

    /// Writes its calls to `calls`. The agent is loaded while the file `loaded` exists.
    const LAUNCHCTL: &str = r#"#!/bin/sh
cd "$(dirname "$0")"
echo "$@" >> calls
case "$1" in
print) test -e loaded ;;
bootout) test -e stuck && { echo "not now" >&2; exit 5; }; (sleep 0.3; rm loaded) > /dev/null 2>&1 & ;;
bootstrap) test -e refuse && { echo "no such domain" >&2; exit 5; }; touch loaded ;;
esac
"#;

    struct Mac {
        dir: TempDir,
        service: Service,
    }

    impl Mac {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let launchctl = dir.path().join("launchctl");
            std::fs::write(&launchctl, LAUNCHCTL).unwrap();
            std::fs::set_permissions(&launchctl, PermissionsExt::from_mode(0o755)).unwrap();
            let service = Service {
                launchctl,
                home: dir.path().join("home & <me>"),
                user: 501,
            };
            Self { dir, service }
        }

        fn program(&self) -> PathBuf {
            self.dir.path().join(EXECUTABLE)
        }

        fn mark(&self, name: &str) {
            std::fs::write(self.dir.path().join(name), "").unwrap();
        }

        fn calls(&self) -> Vec<String> {
            let text = std::fs::read_to_string(self.dir.path().join("calls")).unwrap();
            let mut calls = Vec::new();
            for line in text.lines() {
                let (call, _) = line.split_once(' ').unwrap();
                calls.push(call.to_string());
            }
            calls
        }
    }

    #[test]
    fn launchd_can_read_the_agent() {
        let mac = Mac::new();
        mac.service.install(&mac.program()).unwrap();
        let read = Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(mac.service.plist())
            .output()
            .unwrap();
        let agent: serde_json::Value = serde_json::from_slice(&read.stdout).unwrap();
        let log = mac.service.home.join("Library/Logs/murdock/murdock.log");
        assert_eq!(
            agent,
            serde_json::json!({
                "Label": "dev.pkarpovich.murdock",
                "ProgramArguments": [mac.program()],
                "EnvironmentVariables": {"PATH": "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"},
                "RunAtLoad": true,
                "KeepAlive": true,
                "ExitTimeOut": 20,
                "AssociatedBundleIdentifiers": "dev.pkarpovich.murdock",
                "StandardOutPath": log,
                "StandardErrorPath": log,
            })
        );
        assert!(log.parent().unwrap().is_dir());
    }

    #[test]
    fn a_second_installation_waits_for_the_old_daemon() {
        let mac = Mac::new();
        mac.service.install(&mac.program()).unwrap();
        mac.service.install(&mac.program()).unwrap();
        let mut calls = mac.calls();
        calls.dedup();
        let expected = [
            "print",
            "bootstrap",
            "print",
            "bootout",
            "print",
            "bootstrap",
        ];
        assert_eq!(calls, expected);
    }

    #[test]
    fn uninstall_removes_the_agent_and_can_be_repeated() {
        let mac = Mac::new();
        mac.service.install(&mac.program()).unwrap();
        mac.service.uninstall().unwrap();
        assert!(!mac.service.plist().exists());
        mac.service.uninstall().unwrap();
    }

    #[test]
    fn the_resources_are_beside_the_program_directory() {
        let program = Path::new("/Applications/Murdock.app/Contents/MacOS/murdock");
        assert_eq!(
            resources(program).unwrap(),
            Path::new("/Applications/Murdock.app/Contents/Resources")
        );
    }

    #[test]
    fn a_program_outside_the_application_is_refused() {
        let mac = Mac::new();
        let error = mac
            .service
            .install(Path::new("/code/target/release/murdock"))
            .unwrap_err();
        assert!(error.to_string().contains("/code/target/release/murdock"));
        assert!(!mac.service.plist().exists());
    }

    #[test]
    fn a_refusal_of_launchd_gives_its_message() {
        let mac = Mac::new();
        mac.mark("refuse");
        let error = mac.service.install(&mac.program()).unwrap_err();
        assert!(error.to_string().contains("no such domain"), "{error}");

        let mac = Mac::new();
        mac.mark("loaded");
        mac.mark("stuck");
        let error = mac.service.uninstall().unwrap_err();
        assert!(error.to_string().contains("not now"), "{error}");
    }
}

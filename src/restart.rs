//! Notice when a new glog binary replaces the running one, and restart into it.
use std::{
    fs,
    path::PathBuf,
    process::{Command, ExitCode},
    sync::mpsc,
    time::SystemTime,
};

/// The executable glog started from, as installed then.
pub struct Installed {
    /// Recorded at startup: once the file is replaced, some platforms report
    /// the running executable as deleted rather than by this path.
    path: Option<PathBuf>,
    modified: Option<SystemTime>,
    /// The version check of a replaced executable, which runs it.
    probe: Option<mpsc::Receiver<Option<(SystemTime, String)>>>,
}

impl Installed {
    pub fn current() -> Self {
        let path = invoked().or_else(|| std::env::current_exe().ok());
        let modified = path.as_deref().and_then(modified);
        Self {
            path,
            modified,
            probe: None,
        }
    }

    /// Start checking whether another version was installed in place of
    /// the running one since startup or the last version [`Self::poll`]
    /// returned. Running it may take any time, so it runs in the background.
    pub fn check(&mut self) {
        if self.probe.is_some() {
            return;
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        let Some(modified) = modified(&path).filter(|time| Some(*time) != self.modified) else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(version(&path).map(|version| (modified, version)));
        });
        self.probe = Some(receiver);
    }

    /// The newly installed version, once a check finds one.
    pub fn poll(&mut self) -> Option<String> {
        let (modified, version) = match self.probe.as_ref()?.try_recv() {
            Ok(found) => {
                self.probe = None;
                found?
            }
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.probe = None;
                return None;
            }
        };
        self.modified = Some(modified);
        Some(version)
    }

    /// Replace this process with the installed glog, which has the same
    /// terminal, directory and environment. Returns only if that fails.
    pub fn restart(&self, args: &[String]) -> ExitCode {
        let Some(path) = &self.path else {
            eprintln!("glog: could not find the glog executable to restart");
            return ExitCode::FAILURE;
        };
        let mut command = Command::new(path);
        command.args(args);
        #[cfg(unix)]
        let error = {
            use std::os::unix::process::CommandExt;
            command.exec()
        };
        #[cfg(not(unix))]
        let error = match command.status() {
            Ok(status) => {
                return u8::try_from(status.code().unwrap_or(1))
                    .map_or(ExitCode::FAILURE, ExitCode::from)
            }
            Err(error) => error,
        };
        eprintln!("glog: could not restart {}: {error}", path.display());
        ExitCode::FAILURE
    }
}

/// The version of the glog at `path`. Running it also confirms that the
/// install has finished writing it.
fn version(path: &std::path::Path) -> Option<String> {
    let output = Command::new(path).arg("--version").output().ok()?;
    let version = String::from_utf8(output.stdout).ok()?;
    let version = version.trim().strip_prefix("glog ")?;
    (output.status.success() && !version.is_empty()).then(|| version.to_owned())
}

/// The path glog was started by, if it leads to the running executable.
/// Unlike that executable's own path, which Linux reports with symlinks
/// resolved, it keeps leading to the installed glog when an upgrade points
/// its symlink at a new version elsewhere, such as Homebrew's.
fn invoked() -> Option<PathBuf> {
    let name = PathBuf::from(std::env::args_os().next()?);
    let cwd = std::env::current_dir().ok()?;
    let path = if name.components().count() > 1 {
        cwd.join(name)
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| cwd.join(dir).join(&name))
            .find(|path| path.is_file())?
    };
    let running = fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    (fs::canonicalize(&path).ok()? == running).then_some(path)
}

fn modified(path: &std::path::Path) -> Option<SystemTime> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

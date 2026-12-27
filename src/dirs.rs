//! Where glog keeps its files.

use std::{
    env,
    path::{Path, PathBuf},
};

/// For what glog remembers between sessions, such as prompt histories.
pub fn state() -> Option<PathBuf> {
    glog_dir("XDG_STATE_HOME", "LOCALAPPDATA", ".local/state")
}

/// For settings.
pub fn config() -> Option<PathBuf> {
    glog_dir("XDG_CONFIG_HOME", "APPDATA", ".config")
}

fn glog_dir(variable: &str, windows_variable: &str, home_path: &str) -> Option<PathBuf> {
    // The XDG spec says to ignore relative paths, which would otherwise put
    // the files inside whichever repository glog was started in.
    env::var_os(variable)
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                return env::var_os(windows_variable).map(PathBuf::from);
            }
            env::var_os("HOME")
                .filter(|path| !path.is_empty())
                .map(|home| PathBuf::from(home).join(home_path))
        })
        .map(|dir| dir.join("glog"))
}

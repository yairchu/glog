use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const LIMIT: usize = 100;

/// Stands for a newline within a saved entry, as each takes one line. Unlike
/// an escape sequence, it can't occur in entries saved by earlier versions.
const SAVED_NEWLINE: &str = "\0";

#[derive(Default)]
pub struct Histories {
    pub searches: History,
    pub commands: History,
}

impl Histories {
    pub fn load() -> Self {
        let (search, command) = if let Some(path) = env::var_os("GLOG_HISTFILE") {
            if path.is_empty() || path == "-" || path == "/dev/null" {
                return Self::default();
            }
            let mut command = path.clone();
            command.push(".commands");
            (PathBuf::from(path), PathBuf::from(command))
        } else if let Some(dir) = history_dir() {
            (dir.join("search_history"), dir.join("command_history"))
        } else {
            return Self::default();
        };
        Self {
            searches: History::from_path(Some(search)),
            commands: History::from_path(Some(command)),
        }
    }
}

#[derive(Default)]
pub struct History {
    pub entries: Vec<String>,
    path: Option<PathBuf>,
}

impl History {
    fn from_path(path: Option<PathBuf>) -> Self {
        let entries = path
            .as_ref()
            .and_then(|path| {
                let mut file = File::open(path).ok()?;
                file.lock_shared().ok()?;
                read(&mut file).ok()
            })
            .unwrap_or_default();
        Self { entries, path }
    }

    pub fn record(&mut self, entry: &str) {
        if entry.is_empty() || self.entries.last().is_some_and(|last| last == entry) {
            return;
        }
        push(&mut self.entries, entry);
        // Missing or unwritable state storage must not interrupt prompt use.
        let _ = self.save(entry);
    }

    fn save(&self, entry: &str) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        // Merge under the same lock used to write, preserving other sessions' entries.
        file.lock()?;
        let mut entries = read(&mut file)?;
        push(&mut entries, entry);
        let text = entries
            .iter()
            .map(|entry| entry.replace('\n', SAVED_NEWLINE) + "\n")
            .collect::<String>();
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        file.write_all(text.as_bytes())
    }
}

fn push(entries: &mut Vec<String>, entry: &str) {
    if entries.last().is_none_or(|last| last != entry) {
        entries.push(entry.to_owned());
    }
    if entries.len() > LIMIT {
        entries.drain(..entries.len() - LIMIT);
    }
}

/// Read the saved entries, tolerating invalid UTF-8 so that one bad byte
/// cannot stop later entries from being saved.
fn read(file: &mut File) -> io::Result<Vec<String>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut entries = Vec::new();
    for entry in String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|entry| !entry.is_empty())
    {
        push(&mut entries, &entry.replace(SAVED_NEWLINE, "\n"));
    }
    Ok(entries)
}

fn history_dir() -> Option<PathBuf> {
    // The XDG spec says to ignore relative paths, which would otherwise put
    // the history inside whichever repository glog was started in.
    let state = env::var_os("XDG_STATE_HOME").filter(|path| Path::new(path).is_absolute());
    #[cfg(windows)]
    let state = state.or_else(|| env::var_os("LOCALAPPDATA"));
    #[cfg(not(windows))]
    let state = state.or_else(|| {
        env::var_os("HOME")
            .filter(|path| !path.is_empty())
            .map(|home| PathBuf::from(home).join(".local/state").into_os_string())
    });
    state.map(|state| PathBuf::from(state).join("glog"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::TestDirectory;

    #[test]
    fn searches_survive_new_sessions_without_overwriting_other_sessions() {
        let directory = TestDirectory::new();
        let path = directory.path().join("state/search_history");
        let mut first = History::from_path(Some(path.clone()));
        let mut second = History::from_path(Some(path.clone()));
        first.record("older");
        second.record("日本語");
        first.record("newer");
        first.record("newer");
        first.record("");
        assert_eq!(
            History::from_path(Some(path)).entries,
            ["older", "日本語", "newer"]
        );
    }

    #[test]
    fn entries_with_newlines_survive_new_sessions() {
        let directory = TestDirectory::new();
        let path = directory.path().join("command_history");
        let entries = ["blame 'new\nline.txt'", r"grep 'a\nb'"];
        for entry in entries {
            History::from_path(Some(path.clone())).record(entry);
        }
        assert_eq!(History::from_path(Some(path)).entries, entries);
    }

    #[test]
    fn persisted_history_stays_bounded() {
        let directory = TestDirectory::new();
        let path = directory.path().join("search_history");
        let mut history = History::from_path(Some(path.clone()));
        for entry in 0..LIMIT + 5 {
            history.record(&entry.to_string());
        }
        let reloaded = History::from_path(Some(path));
        assert_eq!(reloaded.entries, history.entries);
        assert_eq!(reloaded.entries.len(), LIMIT);
        assert_eq!(reloaded.entries.first().unwrap(), "5");
    }

    #[test]
    fn concurrent_writers_preserve_each_others_entries() {
        let directory = TestDirectory::new();
        let path = directory.path().join("search_history");
        std::thread::scope(|scope| {
            for session in 0..4 {
                let path = &path;
                scope.spawn(move || {
                    let mut history = History::from_path(Some(path.clone()));
                    for entry in 0..10 {
                        history.record(&format!("{session}-{entry}"));
                    }
                });
            }
        });
        let history = History::from_path(Some(path));
        assert_eq!(history.entries.len(), 40);
        for session in 0..4 {
            for entry in 0..10 {
                assert!(history.entries.contains(&format!("{session}-{entry}")));
            }
        }
    }

    #[test]
    fn invalid_utf8_keeps_history_loading_and_saving() {
        let directory = TestDirectory::new();
        let path = directory.path().join("search_history");
        fs::write(&path, b"older\n\xff\n").unwrap();
        let mut history = History::from_path(Some(path.clone()));
        assert_eq!(history.entries, ["older", "\u{fffd}"]);
        history.record("newer");
        assert_eq!(
            History::from_path(Some(path)).entries,
            ["older", "\u{fffd}", "newer"]
        );
    }

    #[test]
    fn unavailable_storage_keeps_in_memory_history_working() {
        let directory = TestDirectory::new();
        let mut history = History::from_path(Some(directory.path().to_owned()));
        history.record("entry");
        assert_eq!(history.entries, ["entry"]);
    }
}

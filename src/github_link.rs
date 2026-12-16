//! Links to GitHub pages, opened in the local clone instead.

use std::collections::HashMap;

use crate::{app::App, blame, git, Command};

/// The parts of a link such as
/// `https://github.com/OWNER/REPO/blame/REVISION/PATH#L10`.
#[derive(Debug, PartialEq, Eq)]
pub struct Link {
    /// As `OWNER/REPO`.
    repository: String,
    page: Page,
    /// The decoded commit hash, or the URL-encoded revision and path.
    target: String,
    line: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Blame,
    File,
    Commit,
}

/// The link that the arguments consist of, if any. No command, revision, or
/// path looks like a URL, so links need no command of their own.
pub fn from_args(args: &[String]) -> Option<Result<Link, String>> {
    let [url] = args else {
        return None;
    };
    without_scheme(url)?;
    Some(
        Link::parse(url)
            .ok_or_else(|| "Only GitHub blame, file, and commit links open here".into()),
    )
}

fn without_scheme(url: &str) -> Option<&str> {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
}

/// The first line of a fragment such as `L10`, `L10-L20`, or `L10C5-L12C1`.
fn line(fragment: &str) -> Option<usize> {
    let digits = fragment.strip_prefix('L')?;
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse().ok().filter(|&line| line > 0)
}

fn percent_decode(text: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            decoded.push((digit()? * 16 + digit()?) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

impl Link {
    fn parse(url: &str) -> Option<Self> {
        let (host, rest) = without_scheme(url)?.split_once('/')?;
        if !["github.com", "www.github.com"]
            .iter()
            .any(|github| host.eq_ignore_ascii_case(github))
        {
            return None;
        }
        let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
        let rest = rest.split('?').next()?.trim_end_matches('/');
        let mut parts = rest.splitn(4, '/');
        let (owner, name, page, target) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let page = match page {
            "blame" => Page::Blame,
            "blob" => Page::File,
            "commit" => Page::Commit,
            _ => return None,
        };
        let decoded = percent_decode(target)?;
        let target = match page {
            Page::Blame | Page::File if target.contains('/') => target.to_owned(),
            Page::Commit if is_hash(&decoded) => decoded,
            _ => return None,
        };
        Some(Self {
            repository: format!("{owner}/{name}"),
            page,
            target,
            line: line(fragment),
        })
    }

    /// Load the view for the linked page, and the command it corresponds to.
    pub fn open(&self, date: Option<&str>, cancel: &git::Cancel) -> Result<(Command, App), String> {
        let repository = git::Repository::main()?;
        if self.page == Page::Commit {
            let commit = self.resolve_commit(&repository)?;
            let mut app = git::load_show_app(std::slice::from_ref(&commit))?;
            app.context = format!("show {}", &commit[..7]).into();
            return Ok((Command::Show, app));
        }
        let (revision, path) = self.resolve_file(&repository, cancel)?;
        if self.page == Page::Blame {
            let version = git::Version::Revision(revision);
            let line = self.line.unwrap_or(1);
            let app = blame::load_version_at_line(
                version,
                true,
                line,
                path.as_bytes(),
                repository,
                date,
            )?;
            return Ok((Command::Blame, app));
        }
        let app = blame::load_file_at(revision, path.into(), repository, self.line, true)?;
        Ok((Command::Show, app))
    }

    /// The local remote for the linked repository.
    fn remote(&self, repository: &git::Repository) -> Result<String, String> {
        git::github_remotes_at(Some(repository))
            .into_iter()
            .find(|(_, url)| {
                url.strip_prefix("https://github.com/")
                    .is_some_and(|name| name.eq_ignore_ascii_case(&self.repository))
            })
            .map(|(remote, _)| remote)
            .ok_or_else(|| {
                format!(
                    "No remote here is {}; open its link in a clone of it",
                    self.repository
                )
            })
    }

    /// A commit is the same in any clone or fork that has it.
    fn resolve_commit(&self, repository: &git::Repository) -> Result<String, String> {
        let hash = self.target.as_str();
        if let Some(commit) = git::resolve_commits([hash], Some(repository)).remove(hash) {
            return Ok(commit);
        }
        let remote = self.remote(repository)?;
        Err(unavailable(&format!("Commit {}", &hash[..7]), &remote))
    }

    /// The linked commit, and the path from the repository root.
    fn resolve_file(
        &self,
        repository: &git::Repository,
        cancel: &git::Cancel,
    ) -> Result<(String, String), String> {
        let decode = |part| percent_decode(part).ok_or("Invalid URL encoding in the link");
        let (first, path) = self.target.split_once('/').ok_or("The link has no file")?;
        let first = decode(first)?;
        let first = first.as_str();
        if is_hash(first) {
            if let Some(commit) = git::resolve_commits([first], Some(repository)).remove(first) {
                return Ok((commit, decode(path)?));
            }
        }
        let remote = self.remote(repository)?;
        if is_hash(first) && matches!(first.len(), 40 | 64) {
            return Err(unavailable(&format!("Commit {}", &first[..7]), &remote));
        }
        // Literal slashes can delimit the ref. Encoded slashes belong to
        // the ref or path on their side of that boundary.
        let namespaces = ["refs/heads/", "refs/tags/"];
        let decoded = decode(&self.target)?;
        let explicit = namespaces
            .into_iter()
            .find(|prefix| decoded.starts_with(prefix));
        let mut candidates: Vec<_> = self
            .target
            .match_indices('/')
            .filter_map(|(end, _)| {
                let name = percent_decode(&self.target[..end])?;
                Some((name, &self.target[end + 1..]))
            })
            .flat_map(|(name, path)| {
                namespaces
                    .into_iter()
                    .filter_map(move |prefix| match explicit {
                        Some(namespace) if namespace == prefix => name
                            .strip_prefix(prefix)
                            .filter(|suffix| !suffix.is_empty())
                            .map(|_| (name.clone(), path)),
                        Some(_) => None,
                        None => Some((format!("{prefix}{name}"), path)),
                    })
            })
            .collect();
        if first == "HEAD" {
            // GitHub's name for the default branch.
            candidates.push((first.to_owned(), path));
        }
        let mut command = git::read_command_at(Some(repository));
        command.args(["ls-remote", "--", &remote]);
        for (name, _) in &candidates {
            command.arg(name);
            if name.starts_with("refs/tags/") {
                command.arg(format!("{name}^{{}}"));
            }
        }
        cancel.check()?;
        let output = git::output_without_terminal_cancellable(&mut command, cancel);
        cancel.check()?;
        let output =
            output.map_err(|error| format!("Could not look up refs on {remote}: {error}"))?;
        if !output.status.success() {
            return Err(git::stderr_message(
                &format!("Could not look up refs on {remote}"),
                &output.stderr,
            ));
        }
        let refs = String::from_utf8_lossy(&output.stdout);
        let refs: HashMap<_, _> = refs
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(hash, name)| (name, hash))
            .collect();
        let mut found = Vec::new();
        for (name, path) in &candidates {
            let hash = refs
                .get(format!("{name}^{{}}").as_str())
                .or_else(|| refs.get(name.as_str()));
            if let Some(hash) = hash {
                found.push((*hash, decode(path)?));
            }
        }
        let commits = git::resolve_commits(found.iter().map(|(hash, _)| *hash), Some(repository));
        let has_file = |(hash, path): &&(&str, String)| {
            commits.get(*hash).is_some_and(|commit| {
                git::read_command_at(Some(repository))
                    .args(["cat-file", "-e", &format!("{commit}:{path}")])
                    .output()
                    .is_ok_and(|output| output.status.success())
            })
        };
        // Refs can share their start, as a tag v1 and a branch v1/fixes do.
        // The link's has the file, unless it needs fetching to tell.
        let (hash, path) = match &found[..] {
            [only] => Some(only),
            _ => found
                .iter()
                .find(has_file)
                .or_else(|| found.iter().find(|(hash, _)| !commits.contains_key(*hash)))
                .or(found.first()),
        }
        .ok_or_else(|| format!("The link's branch or tag was not found on {remote}"))?;
        let commit = commits
            .get(*hash)
            .ok_or_else(|| unavailable(&format!("Commit {}", &hash[..7]), &remote))?;
        Ok((commit.clone(), path.clone()))
    }
}

fn unavailable(revision: &str, remote: &str) -> String {
    format!("{revision} isn't available locally; try git fetch {remote}")
}

fn is_hash(text: &str) -> bool {
    text.len() >= 7 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git_command, succeed, trimmed, CurrentDirGuard, TestDirectory};

    #[test]
    fn only_supported_pages_parse() {
        let parsed =
            Link::parse("https://github.com/o/r/blame/main/a%20b/c.rs?plain=1#L10C2-L20").unwrap();
        assert_eq!(parsed.repository, "o/r");
        assert_eq!(parsed.target, "main/a%20b/c.rs");
        assert_eq!((parsed.page, parsed.line), (Page::Blame, Some(10)));
        for other in [
            "https://github.com/o/r/blame/main",
            "https://github.com/o/r/commit/main",
            "https://github.com/o/r/pull/1",
            "https://example.com/o/r/blame/main/a",
            "https://github.com/o/r/blame/main/%",
            "github.com/o/r/blame/main/a",
            "src/main.rs",
        ] {
            assert_eq!(Link::parse(other), None, "{other}");
        }
    }

    #[test]
    fn links_resolve_the_named_remotes_live_refs() {
        let git = |args: &[&str]| trimmed(succeed(&mut git_command(args)));
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        let fork_url = "git@github.com:me/repo.git";
        let origin_url = "git@github.com:Owner/Repo.git";
        for (name, url) in [("fork", fork_url), ("origin", origin_url)] {
            let remote = directory.path().join(format!("{name}.git"));
            let remote = remote.to_str().unwrap();
            git(&["init", "-q", "--bare", remote]);
            git(&["remote", "add", name, url]);
            git(&["config", &format!("url.{remote}.insteadOf"), url]);
        }
        let mut commit = |message| {
            git(&["commit", "-q", "--allow-empty", "-m", message]);
            git(&["rev-parse", "HEAD"])
        };
        let [pushed, topic, forked, tagged] =
            ["pushed", "topic", "forked", "tagged"].map(&mut commit);
        let stale = commit("local main is ahead");
        git(&["tag", "v1", &tagged]);
        git(&["tag", "release", &tagged]);
        git(&["tag", "-a", "v2/rc", "-m", "Release candidate", &tagged]);
        let origin = directory.path().join("origin.git");
        let fork = directory.path().join("fork.git");
        git(&[
            "push",
            "-q",
            origin.to_str().unwrap(),
            &format!("{pushed}:refs/heads/main"),
            &format!("{topic}:refs/heads/feat/x"),
            &format!("{topic}:refs/heads/release/2025"),
            &format!("{pushed}:refs/heads/v1"),
            "refs/tags/release",
            "refs/tags/v1",
            "refs/tags/v2/rc",
        ]);
        git(&[
            "push",
            "-q",
            fork.to_str().unwrap(),
            &format!("{forked}:refs/heads/main"),
            &format!("{forked}:refs/tags/v1"),
        ]);
        git(&["update-ref", "refs/remotes/origin/main", &stale]);
        // A tag shared by the clones' remotes may denote different commits.
        git(&["tag", "-f", "v1", &stale]);
        let repository = git::Repository::main().unwrap();
        let open = |rest: &str| {
            Link::parse(&format!("https://github.com/{rest}"))
                .unwrap()
                .resolve_file(&repository, &git::Cancel::default())
        };
        let at = |revision: &String, path: &str| Ok((revision.clone(), path.to_owned()));
        assert_eq!(open("owner/repo/blame/main/a/b"), at(&pushed, "a/b"));
        assert_eq!(open("owner/repo/blob/feat/x/a/b"), at(&topic, "a/b"));
        assert_eq!(
            open("owner/repo/blob/release%2F2025/a/b"),
            at(&topic, "a/b")
        );
        assert_eq!(open("me/repo/blame/main/a"), at(&forked, "a"));
        assert_eq!(open("owner/repo/blame/v1/a"), at(&pushed, "a"));
        assert_eq!(open("owner/repo/blame/v2/rc/a"), at(&tagged, "a"));
        assert_eq!(open("owner/repo/blob/refs/tags/v1/a"), at(&tagged, "a"));
        assert_eq!(open("me/repo/blob/refs/tags/v1/a"), at(&forked, "a"));
        assert_eq!(open("owner/repo/blob/refs/heads/v1/a"), at(&pushed, "a"));
        assert!(open("owner/repo/blob/refs/tags/main/a").is_err());
        assert!(open("owner/repo/blob/refs/heads/v2/a").is_err());
        assert_eq!(open("owner/repo/blame/refs/heads/main/a"), at(&pushed, "a"));
        let origin_git = |args: &[&str]| {
            git(&[&["--git-dir", origin.to_str().unwrap()], args].concat());
        };
        origin_git(&["symbolic-ref", "HEAD", "refs/heads/feat/x"]);
        assert_eq!(open("owner/repo/blob/HEAD/a/b"), at(&topic, "a/b"));
        // A commit needs no matching remote; a branch does.
        assert_eq!(
            open(&format!("other/fork/blame/{topic}/a")),
            at(&topic, "a")
        );
        assert!(open("other/fork/blame/main/a")
            .unwrap_err()
            .contains("other/fork"));
        assert!(open("owner/repo/blame/gone/a")
            .unwrap_err()
            .contains("not found on origin"));
        // A tag named like the start of the branch doesn't have the file.
        std::fs::create_dir("src").unwrap();
        std::fs::write("src/a.rs", "\n").unwrap();
        git(&["add", "src"]);
        let dated = commit("has a file");
        let branch = format!("{dated}:refs/heads/release/2026");
        git(&["push", "-q", origin.to_str().unwrap(), &branch]);
        assert_eq!(
            open("owner/repo/blob/release/2026/src/a.rs"),
            at(&dated, "src/a.rs")
        );
        let tree = git(&["rev-parse", "HEAD^{tree}"]);
        let missing = git(&[
            "--git-dir",
            origin.to_str().unwrap(),
            "commit-tree",
            &tree,
            "-m",
            "Only on origin",
        ]);
        git(&[
            "--git-dir",
            origin.to_str().unwrap(),
            "update-ref",
            "refs/heads/new",
            &missing,
        ]);
        let error = open("owner/repo/blob/new/a").unwrap_err();
        assert!(
            error.contains(&missing[..7]) && error.contains("git fetch origin"),
            "{error}"
        );
    }
}

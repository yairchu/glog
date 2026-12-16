//! Links to GitHub pages, opened in the local clone instead.

use crate::{app::App, blame, git, Command};

/// The parts of a link such as
/// `https://github.com/OWNER/REPO/blame/REVISION/PATH#L10`.
#[derive(Debug, PartialEq, Eq)]
pub struct Link {
    /// As `OWNER/REPO`.
    repository: String,
    page: Page,
    /// The commit, or the revision and path, which both may contain slashes.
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
        let target = percent_decode(target)?;
        let valid = match page {
            Page::Blame | Page::File => target.contains('/'),
            Page::Commit => is_hash(&target),
        };
        valid.then(|| Self {
            repository: format!("{owner}/{name}"),
            page,
            target,
            line: line(fragment),
        })
    }

    /// Load the view for the linked page, and the command it corresponds to.
    pub fn open(&self, date: Option<&str>) -> Result<(Command, App), String> {
        let repository = git::Repository::main()?;
        if self.page == Page::Commit {
            let commit = self.resolve_commit(&repository)?;
            let mut app = git::load_show_app(std::slice::from_ref(&commit))?;
            app.context = format!("show {}", &commit[..7]).into();
            return Ok((Command::Show, app));
        }
        let (revision, path) = self.resolve_file(&repository)?;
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
    fn resolve_file(&self, repository: &git::Repository) -> Result<(String, String), String> {
        let (first, path) = self.target.split_once('/').ok_or("The link has no file")?;
        if is_hash(first) {
            if let Some(commit) = git::resolve_commits([first], Some(repository)).remove(first) {
                return Ok((commit, path.to_owned()));
            }
        }
        let remote = self.remote(repository)?;
        // Only the refs tell where a branch name with slashes ends. Local
        // branches may differ from GitHub's, so use the remote's.
        let (target, branches, tags) = if let Some(target) = self.target.strip_prefix("refs/heads/")
        {
            (target, true, false)
        } else if let Some(target) = self.target.strip_prefix("refs/tags/") {
            (target, false, true)
        } else {
            (self.target.as_str(), true, true)
        };
        let candidates: Vec<_> = target
            .match_indices('/')
            .flat_map(|(end, _)| {
                let (name, path) = (&target[..end], &target[end + 1..]);
                [
                    branches.then(|| (format!("refs/remotes/{remote}/{name}"), path)),
                    tags.then(|| (format!("refs/tags/{name}"), path)),
                ]
                .into_iter()
                .flatten()
            })
            .collect();
        let mut commits = git::resolve_names(
            candidates.iter().map(|(name, _)| name.as_str()),
            Some(repository),
        );
        candidates
            .iter()
            .find_map(|(name, path)| Some((commits.remove(name.as_str())?, (*path).to_owned())))
            .ok_or_else(|| {
                let revision = if is_hash(first) {
                    format!("Commit {}", &first[..7])
                } else {
                    "The link's branch or tag".into()
                };
                unavailable(&revision, &remote)
            })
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
        assert_eq!(parsed.target, "main/a b/c.rs");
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
    fn links_resolve_through_the_remotes_refs() {
        let git = |args: &[&str]| trimmed(succeed(&mut git_command(args)));
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        git(&["init", "-q", "-b", "main"]);
        git(&["remote", "add", "fork", "git@github.com:me/repo.git"]);
        git(&["remote", "add", "origin", "git@github.com:Owner/Repo.git"]);
        let mut commit = |message| {
            git(&["commit", "-q", "--allow-empty", "-m", message]);
            git(&["rev-parse", "HEAD"])
        };
        let [pushed, topic, forked, tagged] =
            ["pushed", "topic", "forked", "tagged"].map(&mut commit);
        commit("local main is ahead");
        git(&["update-ref", "refs/remotes/origin/main", &pushed]);
        git(&["update-ref", "refs/remotes/origin/feat/x", &topic]);
        git(&["update-ref", "refs/remotes/fork/main", &forked]);
        git(&["update-ref", "refs/remotes/origin/v1", &pushed]);
        git(&["update-ref", "refs/remotes/origin/refs/tags/v1", &topic]);
        git(&["tag", "v1", &tagged]);
        git(&["tag", "v2", &tagged]);
        let repository = git::Repository::main().unwrap();
        let open = |rest: &str| {
            Link::parse(&format!("https://github.com/{rest}"))
                .unwrap()
                .resolve_file(&repository)
        };
        let at = |revision: &String, path: &str| Ok((revision.clone(), path.to_owned()));
        assert_eq!(open("owner/repo/blame/main/a/b"), at(&pushed, "a/b"));
        assert_eq!(open("owner/repo/blob/feat/x/a/b"), at(&topic, "a/b"));
        assert_eq!(open("me/repo/blame/main/a"), at(&forked, "a"));
        assert_eq!(open("owner/repo/blame/v1/a"), at(&pushed, "a"));
        assert_eq!(open("owner/repo/blame/v2/a"), at(&tagged, "a"));
        assert_eq!(open("owner/repo/blob/refs/tags/v1/a"), at(&tagged, "a"));
        assert_eq!(open("owner/repo/blob/refs/heads/v1/a"), at(&pushed, "a"));
        assert!(open("owner/repo/blob/refs/tags/main/a").is_err());
        assert!(open("owner/repo/blob/refs/heads/v2/a").is_err());
        assert_eq!(open("owner/repo/blame/refs/heads/main/a"), at(&pushed, "a"));
        // A commit needs no matching remote; a branch does.
        assert_eq!(
            open(&format!("other/fork/blame/{topic}/a")),
            at(&topic, "a")
        );
        assert!(open("other/fork/blame/main/a")
            .unwrap_err()
            .contains("other/fork"));
        for missing in ["gone", &"0".repeat(40)] {
            let error = open(&format!("owner/repo/blame/{missing}/a")).unwrap_err();
            assert!(error.contains("git fetch origin"), "{error}");
        }
    }
}

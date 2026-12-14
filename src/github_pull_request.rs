//! Read the original commits of a merged GitHub pull request on demand.
use crate::git;
use serde::Deserialize;
use std::process::Command;

#[derive(Deserialize)]
struct PullRequest {
    merged: bool,
    merge_commit_sha: Option<String>,
    commits: usize,
}

#[derive(Deserialize)]
struct Revision {
    sha: String,
}

#[derive(Deserialize)]
struct Repository {
    parent: Option<Upstream>,
    source: Option<Upstream>,
}

#[derive(Deserialize)]
struct Upstream {
    html_url: String,
}

/// Why a pull request's original commits can't be browsed from a commit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Unbrowsable {
    NotMergedHere,
    SingleCommit,
    TooManyCommits,
}

impl Unbrowsable {
    /// A short reason, shown beside the greyed-out menu option.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NotMergedHere => "not merged as this commit",
            Self::SingleCommit => "single commit",
            Self::TooManyCommits => "over 250 commits",
        }
    }

    fn error(self, number: u64) -> String {
        match self {
            Self::NotMergedHere => format!("This commit is not the merge result of PR #{number}"),
            Self::SingleCommit => format!("PR #{number} has no individual commits to expand"),
            // GitHub's pull request commits endpoint serves at most 250 commits.
            Self::TooManyCommits => {
                format!("PR #{number} exceeds GitHub's 250-commit listing limit")
            }
        }
    }
}

impl PullRequest {
    fn merged_as(&self, merge: &str) -> bool {
        self.merged && self.merge_commit_sha.as_deref() == Some(merge)
    }

    fn unbrowsable(&self, merge: &str) -> Option<Unbrowsable> {
        if !self.merged_as(merge) {
            Some(Unbrowsable::NotMergedHere)
        } else if self.commits < 2 {
            Some(Unbrowsable::SingleCommit)
        } else if self.commits > 250 {
            Some(Unbrowsable::TooManyCommits)
        } else {
            None
        }
    }
}

fn endpoint(url: &str, number: u64) -> Result<String, String> {
    let slug = url
        .strip_prefix("https://github.com/")
        .ok_or("Expected a GitHub repository")?;
    Ok(format!("repos/{slug}/pulls/{number}"))
}

fn pull_request(endpoint: &str, number: u64, cancel: &git::Cancel) -> Result<PullRequest, String> {
    let response = crate::github_search::run(Command::new("gh").args(["api", endpoint]), cancel)?;
    serde_json::from_slice(&response)
        .map_err(|error| format!("Could not read PR #{number}: {error}"))
}

/// Find the repository whose PR `number` was merged as `merge`.
///
/// A squash subject's number refers to the repository that merged it, which
/// differs from `url` when origin is a fork. Try `url`, then the repositories
/// it was forked from, then the other GitHub remotes. If none merged the PR
/// as `merge`, keep `url` and its PR, or the first repository that has the PR
/// when `url` doesn't.
fn resolve(
    url: &str,
    number: u64,
    merge: &str,
    repository: Option<&git::Repository>,
    cancel: &git::Cancel,
) -> Result<(String, PullRequest), String> {
    let lookup = |candidate: &str| {
        endpoint(candidate, number).and_then(|endpoint| pull_request(&endpoint, number, cancel))
    };
    // A fork usually has no PR with the number, so a failed lookup here
    // mustn't stop the search; report it only if no other repository matches.
    let origin = lookup(url);
    if origin.as_ref().is_ok_and(|pull| pull.merged_as(merge)) {
        return origin.map(|pull| (url.to_owned(), pull));
    }
    let upstreams = || -> Vec<String> {
        let Some(slug) = url.strip_prefix("https://github.com/") else {
            return Vec::new();
        };
        crate::github_search::run(
            Command::new("gh").args(["api", &format!("repos/{slug}")]),
            cancel,
        )
        .ok()
        .and_then(|response| serde_json::from_slice::<Repository>(&response).ok())
        .map(|fork| {
            [fork.parent, fork.source]
                .into_iter()
                .flatten()
                .map(|upstream| upstream.html_url)
                .collect()
        })
        .unwrap_or_default()
    };
    let remotes = || {
        git::github_remotes_at(repository)
            .into_iter()
            .map(|(_, url)| url)
    };
    let mut tried = vec![url.to_owned()];
    let mut fallback = origin.map(|pull| (url.to_owned(), pull));
    for candidate in upstreams().into_iter().chain(remotes()) {
        cancel.check()?;
        if tried
            .iter()
            .any(|seen| seen.eq_ignore_ascii_case(&candidate))
        {
            continue;
        }
        // Another repository may have no such PR; that's just not a match.
        if let Ok(found) = lookup(&candidate) {
            if found.merged_as(merge) {
                return Ok((candidate, found));
            }
            // Without the PR in origin, report the first repository that has it.
            if fallback.is_err() {
                fallback = Ok((candidate.clone(), found));
            }
        }
        tried.push(candidate);
    }
    cancel.check()?;
    fallback
}

/// Check whether `commits` can succeed, reading only PR metadata.
/// Return the repository that merged the PR, as `resolve` finds it.
pub(crate) fn unbrowsable(
    url: &str,
    number: u64,
    merge: &str,
    repository: Option<&git::Repository>,
    cancel: &git::Cancel,
) -> Result<(String, Option<Unbrowsable>), String> {
    let (url, pull) = resolve(url, number, merge, repository, cancel)?;
    let reason = pull.unbrowsable(merge);
    Ok((url, reason))
}

/// Load the PR's original commits, with the repository that merged it.
pub(crate) fn commits(
    url: &str,
    number: u64,
    merge: &str,
    repository: Option<&git::Repository>,
    cancel: &git::Cancel,
) -> Result<(String, Vec<git::Commit>), String> {
    let (url, pull) = resolve(url, number, merge, repository, cancel)?;
    let endpoint = endpoint(&url, number)?;
    if let Some(reason) = pull.unbrowsable(merge) {
        return Err(reason.error(number));
    }
    let response = crate::github_search::run(
        Command::new("gh").args([
            "api",
            "--paginate",
            "--slurp",
            &format!("{endpoint}/commits?per_page=100"),
        ]),
        cancel,
    )
    .map_err(|error| {
        // gh releases before `--slurp` reject it as an unknown flag.
        if error.contains("--slurp") {
            format!("Listing PR commits needs a newer gh; upgrade gh and try again ({error})")
        } else {
            error
        }
    })?;
    let pages: Vec<Vec<Revision>> = serde_json::from_slice(&response)
        .map_err(|error| format!("Could not read commits of PR #{number}: {error}"))?;
    let revisions: Vec<_> = pages
        .into_iter()
        .flatten()
        .map(|commit| commit.sha)
        .collect();
    if revisions.len() != pull.commits
        || revisions.iter().any(|sha| {
            sha.len() != merge.len() || !sha.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        || revisions
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != revisions.len()
    {
        return Err(format!(
            "GitHub returned an incomplete or invalid commit list for PR #{number}"
        ));
    }
    let mut args = vec!["--no-graph".to_owned(), "--no-walk=unsorted".to_owned()];
    args.extend(revisions.into_iter().rev());
    args.push("--".to_owned());
    let load = || git::load_log_cancellable(&args, repository, cancel).map(|log| log.commits);
    match load() {
        Ok(commits) if commits.len() == pull.commits => return Ok((url, commits)),
        _ => cancel.check()?,
    }

    // Fetching into a shallow clone can pull in the PR's whole ancestry and
    // move the shallow boundary, so only browse commits already present.
    let shallow = git::output_cancellable(
        git::read_command_at(repository).args(["rev-parse", "--is-shallow-repository"]),
        cancel,
    )
    .map_err(|error| format!("Could not inspect the repository: {error}"))?;
    if !shallow.status.success() || shallow.stdout.trim_ascii() != b"false" {
        return Err(format!(
            "PR #{number}'s commits are not in this shallow clone; unshallow it to browse them"
        ));
    }
    // The PR head ref can survive deletion of its source branch. Prefer a
    // configured remote, for its authentication, and never update refs.
    let remote = git::github_remotes_at(repository)
        .into_iter()
        .find(|(_, remote_url)| remote_url.eq_ignore_ascii_case(&url))
        .map_or_else(|| url.clone(), |(remote, _)| remote);
    let output = git::output_cancellable(
        git::without_terminal(&mut git::read_command_at(repository)).args([
            "fetch",
            "--no-tags",
            "--no-prune",
            "--no-prune-tags",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--no-recurse-submodules",
            "--refmap=",
            "--",
            &remote,
            &format!("refs/pull/{number}/head"),
        ]),
        cancel,
    )
    .map_err(|error| format!("Could not fetch PR #{number}: {error}"))?;
    cancel.check()?;
    if !output.status.success() {
        return Err(git::stderr_message(
            &format!("Could not fetch PR #{number}"),
            &output.stderr,
        ));
    }

    let commits = load()?;
    if commits.len() != pull.commits {
        return Err(format!(
            "Could not find all original commits of PR #{number}"
        ));
    }
    Ok((url, commits))
}

#[cfg(all(test, unix))]
mod tests {
    use crate::{
        app::Mode,
        git::{
            self,
            tests::{git, CurrentDirGuard, TestDirectory},
        },
        input,
    };
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };

    #[test]
    fn gh_without_paginated_slurp_asks_for_an_upgrade() {
        let directory = TestDirectory::new();
        let root = directory.path();
        let _cwd = CurrentDirGuard::enter(root);
        let merge = "a".repeat(40);
        let gh = root.join("gh");
        fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
case "$*" in
  'api repos/example/glog-fixture/pulls/7') echo '{{"merged": true, "merge_commit_sha": "{merge}", "commits": 2}}' ;;
  *--slurp*) echo 'unknown flag: --slurp' >&2; exit 1 ;;
  *) exit 1 ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let original_path = env::var_os("PATH").unwrap();
        struct RestorePath(std::ffi::OsString);
        impl Drop for RestorePath {
            fn drop(&mut self) {
                env::set_var("PATH", &self.0);
            }
        }
        let _path = RestorePath(original_path.clone());
        env::set_var(
            "PATH",
            env::join_paths(
                std::iter::once(root.to_owned()).chain(env::split_paths(&original_path)),
            )
            .unwrap(),
        );

        let error = match super::commits(
            "https://github.com/example/glog-fixture",
            7,
            &merge,
            None,
            &git::Cancel::default(),
        ) {
            Ok(_) => panic!("listing commits with an old gh should fail"),
            Err(error) => error,
        };
        assert!(error.contains("upgrade gh"), "{error}");
    }

    #[test]
    fn fork_clones_find_the_pr_in_the_repository_that_merged_it() {
        let directory = TestDirectory::new();
        let root = directory.path();
        let _cwd = CurrentDirGuard::enter(root);
        let upstream = root.join("upstream");
        git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        let in_upstream = |args: &[&str]| {
            let mut command = vec!["-C", upstream.to_str().unwrap()];
            command.extend_from_slice(args);
            git(&command)
        };
        in_upstream(&["commit", "--allow-empty", "-qm", "base"]);
        in_upstream(&["switch", "-qc", "feature"]);
        in_upstream(&["commit", "--allow-empty", "-qm", "first change"]);
        let first = in_upstream(&["rev-parse", "HEAD"]);
        in_upstream(&["commit", "--allow-empty", "-qm", "second change"]);
        let second = in_upstream(&["rev-parse", "HEAD"]);
        in_upstream(&["update-ref", "refs/pull/7/head", &second]);
        in_upstream(&["switch", "-q", "main"]);
        in_upstream(&["commit", "--allow-empty", "-qm", "Combine changes (#7)"]);
        let squash = in_upstream(&["rev-parse", "HEAD"]);

        git(&["clone", "-q", "--single-branch", "upstream", "checkout"]);
        env::set_current_dir(root.join("checkout")).unwrap();
        const FORK: &str = "https://github.com/me/fork";
        const PROJECT: &str = "https://github.com/org/proj";
        git(&["remote", "set-url", "origin", FORK]);
        // Fetching from the merging repository works with no remote for it.
        git(&[
            "config",
            &format!("url.{}.insteadOf", upstream.display()),
            PROJECT,
        ]);

        let gh = root.join("gh");
        fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
case "$*" in
  'api repos/me/fork/pulls/7') cat ../fork-pull 2>/dev/null || {{ echo 'HTTP 404: Not Found' >&2; exit 1; }} ;;
  'api repos/me/fork') cat ../fork ;;
  'api repos/org/proj/pulls/7') echo '{{"merged": true, "merge_commit_sha": "{squash}", "commits": 2}}' ;;
  'api --paginate --slurp repos/org/proj/pulls/7/commits?per_page=100') echo '[[{{"sha": "{first}"}}, {{"sha": "{second}"}}]]' ;;
  *) exit 1 ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let original_path = env::var_os("PATH").unwrap();
        struct RestorePath(std::ffi::OsString);
        impl Drop for RestorePath {
            fn drop(&mut self) {
                env::set_var("PATH", &self.0);
            }
        }
        let _path = RestorePath(original_path.clone());
        env::set_var(
            "PATH",
            env::join_paths(
                std::iter::once(root.to_owned()).chain(env::split_paths(&original_path)),
            )
            .unwrap(),
        );
        let cancel = git::Cancel::default();
        let check = || super::unbrowsable(FORK, 7, &squash, None, &cancel).unwrap();

        fs::write(
            "../fork",
            format!(r#"{{"parent": {{"html_url": "{PROJECT}"}}}}"#),
        )
        .unwrap();
        // The fork usually has no PR with the number.
        assert_eq!(check(), (PROJECT.to_owned(), None));
        fs::write(
            "../fork-pull",
            format!(
                r#"{{"merged": true, "merge_commit_sha": "{}", "commits": 1}}"#,
                "b".repeat(40)
            ),
        )
        .unwrap();
        assert_eq!(check(), (PROJECT.to_owned(), None));
        let (url, commits) = super::commits(FORK, 7, &squash, None, &cancel).unwrap();
        assert_eq!(url, PROJECT);
        assert_eq!(
            commits
                .iter()
                .map(|commit| &commit.hash)
                .collect::<Vec<_>>(),
            [&second, &first]
        );

        fs::write("../fork", "{}").unwrap();
        assert_eq!(
            check(),
            (FORK.to_owned(), Some(super::Unbrowsable::NotMergedHere))
        );
        git(&["remote", "add", "upstream", PROJECT]);
        assert_eq!(check(), (PROJECT.to_owned(), None));
    }

    #[test]
    fn forks_without_the_pr_report_the_upstream_pr_merged_elsewhere() {
        let directory = TestDirectory::new();
        let root = directory.path();
        let _cwd = CurrentDirGuard::enter(root);
        const FORK: &str = "https://github.com/me/fork";
        const PROJECT: &str = "https://github.com/org/proj";
        let gh = root.join("gh");
        fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
case "$*" in
  'api repos/me/fork/pulls/7') echo 'HTTP 404: Not Found' >&2; exit 1 ;;
  'api repos/me/fork') echo '{{"parent": {{"html_url": "{PROJECT}"}}}}' ;;
  'api repos/org/proj/pulls/7') echo '{{"merged": true, "merge_commit_sha": "{}", "commits": 2}}' ;;
  *) exit 1 ;;
esac
"#,
                "b".repeat(40)
            ),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let original_path = env::var_os("PATH").unwrap();
        struct RestorePath(std::ffi::OsString);
        impl Drop for RestorePath {
            fn drop(&mut self) {
                env::set_var("PATH", &self.0);
            }
        }
        let _path = RestorePath(original_path.clone());
        env::set_var(
            "PATH",
            env::join_paths(
                std::iter::once(root.to_owned()).chain(env::split_paths(&original_path)),
            )
            .unwrap(),
        );

        let merge = "a".repeat(40);
        let cancel = git::Cancel::default();
        assert_eq!(
            super::unbrowsable(FORK, 7, &merge, None, &cancel),
            Ok((PROJECT.to_owned(), Some(super::Unbrowsable::NotMergedHere)))
        );
    }

    #[test]
    fn shallow_clones_are_not_deepened_to_fetch_pr_commits() {
        let directory = TestDirectory::new();
        let root = directory.path();
        let _cwd = CurrentDirGuard::enter(root);
        let upstream = root.join("upstream");
        git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        let in_upstream = |args: &[&str]| {
            let mut command = vec!["-C", upstream.to_str().unwrap()];
            command.extend_from_slice(args);
            git(&command)
        };
        in_upstream(&["commit", "--allow-empty", "-qm", "base"]);
        in_upstream(&["switch", "-qc", "feature"]);
        in_upstream(&["commit", "--allow-empty", "-qm", "first change"]);
        let first = in_upstream(&["rev-parse", "HEAD"]);
        in_upstream(&["commit", "--allow-empty", "-qm", "second change"]);
        let second = in_upstream(&["rev-parse", "HEAD"]);
        in_upstream(&["update-ref", "refs/pull/7/head", &second]);
        in_upstream(&["switch", "-q", "main"]);
        in_upstream(&["commit", "--allow-empty", "-qm", "Combine changes (#7)"]);
        let squash = in_upstream(&["rev-parse", "HEAD"]);

        let source = format!("file://{}", upstream.display());
        git(&["clone", "-q", "--depth=1", &source, "checkout"]);
        env::set_current_dir(root.join("checkout")).unwrap();
        const URL: &str = "https://github.com/example/glog-fixture";
        git(&["remote", "set-url", "origin", URL]);
        git(&["config", &format!("url.{source}.insteadOf"), URL]);
        let shallow = fs::read(".git/shallow").unwrap();

        let gh = root.join("gh");
        fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
case "$*" in
  'api repos/example/glog-fixture/pulls/7') echo '{{"merged": true, "merge_commit_sha": "{squash}", "commits": 2}}' ;;
  *--slurp*) echo '[[{{"sha": "{first}"}}, {{"sha": "{second}"}}]]' ;;
  *) exit 1 ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let original_path = env::var_os("PATH").unwrap();
        struct RestorePath(std::ffi::OsString);
        impl Drop for RestorePath {
            fn drop(&mut self) {
                env::set_var("PATH", &self.0);
            }
        }
        let _path = RestorePath(original_path.clone());
        env::set_var(
            "PATH",
            env::join_paths(
                std::iter::once(root.to_owned()).chain(env::split_paths(&original_path)),
            )
            .unwrap(),
        );

        let error = match super::commits(URL, 7, &squash, None, &git::Cancel::default()) {
            Ok(_) => panic!("a shallow clone should not fetch PR commits"),
            Err(error) => error,
        };
        assert!(error.contains("shallow clone"), "{error}");
        assert_eq!(fs::read(".git/shallow").unwrap(), shallow);
        assert!(git::tests::git_command(&["cat-file", "-e", &first])
            .status()
            .is_ok_and(|status| !status.success()));
    }

    #[test]
    fn show_opens_verified_pr_commits_missing_from_the_clone() {
        let directory = TestDirectory::new();
        let root = directory.path();
        let _cwd = CurrentDirGuard::enter(root);
        let upstream = root.join("upstream");
        git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        let in_upstream = |args: &[&str]| {
            let mut command = vec!["-C", upstream.to_str().unwrap()];
            command.extend_from_slice(args);
            git(&command)
        };
        in_upstream(&["commit", "--allow-empty", "-qm", "base"]);
        in_upstream(&["switch", "-qc", "feature"]);
        fs::write(upstream.join("file.rs"), "fn first() {}\n").unwrap();
        in_upstream(&["add", "file.rs"]);
        in_upstream(&["commit", "-qm", "first change"]);
        let first = in_upstream(&["rev-parse", "HEAD"]);
        fs::write(upstream.join("file.rs"), "fn first() {}\nfn second() {}\n").unwrap();
        in_upstream(&["commit", "-qam", "fixup! first change"]);
        let second = in_upstream(&["rev-parse", "HEAD"]);
        fs::write(upstream.join("notes.txt"), "tidy\n").unwrap();
        in_upstream(&["add", "notes.txt"]);
        in_upstream(&["commit", "-qm", "chore: tidy"]);
        let third = in_upstream(&["rev-parse", "HEAD"]);
        in_upstream(&["update-ref", "refs/pull/123456/head", &third]);
        in_upstream(&["switch", "-q", "main"]);
        in_upstream(&["merge", "--squash", "feature"]);
        in_upstream(&["commit", "-qm", "Combine changes (#123456)"]);
        let squash = in_upstream(&["rev-parse", "HEAD"]);
        in_upstream(&["config", "uploadpack.allowFilter", "true"]);

        git(&[
            "clone",
            "-q",
            "--no-local",
            "--single-branch",
            "--filter=blob:none",
            "upstream",
            "checkout",
        ]);
        env::set_current_dir(root.join("checkout")).unwrap();
        const URL: &str = "https://github.com/example/glog-fixture";
        git(&["remote", "set-url", "origin", URL]);
        // Record whether each fetch from this partial clone can prompt.
        let upload_pack = root.join("upload-pack");
        fs::write(
            &upload_pack,
            "#!/bin/sh\necho \"prompt=$GIT_TERMINAL_PROMPT\" >> ../fetches\nexec git-upload-pack \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&upload_pack, fs::Permissions::from_mode(0o755)).unwrap();
        git(&[
            "config",
            "remote.origin.uploadpack",
            upload_pack.to_str().unwrap(),
        ]);
        git(&[
            "config",
            &format!("url.{}.insteadOf", upstream.display()),
            URL,
        ]);
        assert!(git::tests::git_command(&["cat-file", "-e", &first])
            .env("GIT_NO_LAZY_FETCH", "1")
            .status()
            .is_ok_and(|status| !status.success()));
        let refs = git(&["show-ref"]);
        let fetch_head = fs::read(".git/FETCH_HEAD").ok();
        let metadata = |hash: &str, commits: usize| {
            fs::write(
                "../metadata",
                serde_json::json!({
                    "merged": true, "merge_commit_sha": hash, "commits": commits
                })
                .to_string(),
            )
            .unwrap();
        };
        metadata(&squash, 1);
        fs::write(
            "../commits",
            serde_json::json!([[{"sha": first}], [{"sha": second}], [{"sha": third}]]).to_string(),
        )
        .unwrap();
        let gh = root.join("gh");
        fs::write(&gh, r#"#!/bin/sh
case "$*" in
  'api repos/example/glog-fixture/pulls/123456') cat ../metadata ;;
  'api --paginate --slurp repos/example/glog-fixture/pulls/123456/commits?per_page=100') cat ../commits ;;
  *) exit 1 ;;
esac
"#).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let original_path = env::var_os("PATH").unwrap();
        struct RestorePath(std::ffi::OsString);
        impl Drop for RestorePath {
            fn drop(&mut self) {
                env::set_var("PATH", &self.0);
            }
        }
        let _path = RestorePath(original_path.clone());
        env::set_var(
            "PATH",
            env::join_paths(
                std::iter::once(root.to_owned()).chain(env::split_paths(&original_path)),
            )
            .unwrap(),
        );

        let mut app = git::load_show_app(std::slice::from_ref(&squash)).unwrap();
        app.log_format.toggle(crate::log_format::Field::Author);
        app.log_folds.hidden_types.insert("chore".into());
        app.show_cursor = app
            .show_rows
            .iter()
            .position(|row| row.text.contains("Combine changes"))
            .unwrap();
        let cursor = app.show_cursor;
        let press = |app: &mut crate::app::App, key| {
            input::handle(Event::Key(KeyEvent::from(key)), app);
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let (rect, _) = app
            .visible_show_links
            .iter()
            .find(|(_, target)| matches!(target, crate::commit_links::Target::PullRequest { .. }))
            .unwrap();
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        input::handle(click, &mut app);
        assert_eq!(app.show_link_menu.as_ref().unwrap().options.len(), 2);
        press(&mut app, KeyCode::Esc);

        let open_menu = |app: &mut crate::app::App| {
            press(app, KeyCode::Enter);
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.checking_show_link() {
                assert!(Instant::now() < deadline, "checking the PR timed out");
                std::thread::sleep(Duration::from_millis(5));
                app.poll_show_link_menu();
            }
            let menu = app.show_link_menu.as_ref().unwrap();
            assert_eq!(menu.selected, 0);
            assert_eq!(
                menu.options[1].1,
                crate::commit_links::Target::Url(format!("{URL}/pull/123456"))
            );
        };
        open_menu(&mut app);
        let menu = app.show_link_menu.as_ref().unwrap();
        assert!(menu.disabled(0));
        assert_eq!(
            menu.options[0].0,
            "Browse PR #123456 commits (single commit)"
        );
        press(&mut app, KeyCode::Enter);
        assert!(app.show_link_menu.is_some() && !app.loading_message_link());
        press(&mut app, KeyCode::Esc);

        metadata(&squash, 3);
        open_menu(&mut app);
        let menu = app.show_link_menu.as_ref().unwrap();
        assert!(!menu.disabled(0));
        assert_eq!(menu.options[0].0, "Browse PR #123456 commits");
        fs::write("../fetches", "").unwrap();
        // Let a fetch inherit no prompt setting from the test's environment.
        struct RestorePrompt(Option<std::ffi::OsString>);
        impl Drop for RestorePrompt {
            fn drop(&mut self) {
                match &self.0 {
                    Some(prompt) => env::set_var("GIT_TERMINAL_PROMPT", prompt),
                    None => env::remove_var("GIT_TERMINAL_PROMPT"),
                }
            }
        }
        let _prompt = RestorePrompt(env::var_os("GIT_TERMINAL_PROMPT"));
        env::remove_var("GIT_TERMINAL_PROMPT");
        press(&mut app, KeyCode::Enter);
        assert!(app.loading_message_link());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.poll_message_link() {
            assert!(Instant::now() < deadline, "loading PR commits timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.mode, Mode::Log, "{:?}", app.message());
        // Missing commits are fetched only without a terminal to prompt on.
        assert_eq!(fs::read_to_string("../fetches").unwrap(), "prompt=0\n");
        assert_eq!(
            app.commits
                .iter()
                .map(|commit| commit.hash.as_str())
                .collect::<Vec<_>>(),
            [&third, &second, &first]
        );
        // The PR Log keeps the Log's settings, lays out fixups, and selects
        // the newest commit its filters show.
        assert!(!app.log_format.shows(crate::log_format::Field::Author));
        assert!(app.fixup_label(1).is_some());
        assert_eq!(app.commits[app.selected].hash, second);
        press(&mut app, KeyCode::Enter);
        assert!(crate::ansi::plain(&app.show_text).contains("+fn second() {}"));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Log);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Show);
        assert_eq!(app.commits[app.selected].hash, squash);
        assert_eq!(app.show_cursor, cursor);
        assert_eq!(git(&["show-ref"]), refs);
        assert_eq!(fs::read(".git/FETCH_HEAD").ok(), fetch_head);
    }
}

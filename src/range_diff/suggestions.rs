//! Comparisons worth making now: the current branch before it was rewritten,
//! or as pushed, against what it is now.
use std::collections::HashSet;

use crate::git::{self, Cancel};

/// How many rewrites to offer, the latest first.
const MAX_REWRITES: usize = 3;
const REFLOG_ENTRIES: &str = "50";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub args: Vec<String>,
    pub summary: String,
}

/// Read only stored refs and reflogs. Nothing to suggest isn't an error.
pub fn load(cancel: &Cancel) -> Vec<Suggestion> {
    let Some(branch) = read(&["symbolic-ref", "--quiet", "--short", "HEAD"], cancel) else {
        return Vec::new();
    };
    let upstream = name_of("@{upstream}", cancel);
    let pushed = name_of("@{push}", cancel)
        .or_else(|| upstream.clone().filter(|name| copies(name, &branch)));
    // Naming the base keeps commits that only it gained out of the comparison.
    let base = upstream
        .filter(|name| !copies(name, &branch))
        .or_else(crate::branches::default_remote_branch)
        .or_else(|| {
            ["main", "master"]
                .into_iter()
                .filter(|name| *name != branch)
                .find(|name| tip(name, cancel).is_some())
                .map(str::to_owned)
        });

    let mut candidates = rewrites(&branch, cancel);
    if let Some(name) = pushed.filter(|name| base.as_ref() != Some(name)) {
        if let Some(hash) = tip(&name, cancel) {
            let summary = format!("as pushed to {name}, and now");
            candidates.push((name, hash, summary));
        }
    }
    let diverged = diverged(&candidates, base.as_deref(), cancel);
    let mut rewrites = 0;
    candidates
        .into_iter()
        .filter(|(old, hash, _)| {
            let rewrite = old.ends_with('}');
            let offered = diverged.contains(hash) && (!rewrite || rewrites < MAX_REWRITES);
            rewrites += usize::from(offered && rewrite);
            offered
        })
        .map(|(old, _, summary)| Suggestion {
            args: match &base {
                Some(base) => vec![base.clone(), old, branch.clone()],
                None => vec![format!("{old}...{branch}")],
            },
            summary,
        })
        .collect()
}

/// Whether a remote branch such as `origin/topic` is the branch's own copy.
fn copies(remote: &str, branch: &str) -> bool {
    remote
        .strip_suffix(branch)
        .is_some_and(|remote| remote.ends_with('/'))
}

/// Where the branch pointed before each rewrite, with its hash and a summary.
fn rewrites(branch: &str, cancel: &Cancel) -> Vec<(String, String, String)> {
    let Some(log) = read(
        &[
            "log",
            "--walk-reflogs",
            "--no-show-signature",
            "--no-color",
            "--date=relative",
            "--format=%H%x00%gd%x00%gs",
            "-n",
            REFLOG_ENTRIES,
            &format!("refs/heads/{branch}"),
            "--",
        ],
        cancel,
    ) else {
        return Vec::new();
    };
    let entries: Vec<Vec<_>> = log
        .lines()
        .map(|line| line.splitn(3, '\0').collect())
        .collect();
    let mut seen = HashSet::new();
    entries
        .windows(2)
        .enumerate()
        .filter_map(|(index, pair)| {
            let ([_, selector, message], [old, ..]) = (&pair[0][..], &pair[1][..]) else {
                return None;
            };
            let action = action(message)?;
            let when = selector.rsplit_once("@{")?.1.trim_end_matches('}');
            seen.insert(*old).then(|| {
                (
                    format!("{branch}@{{{}}}", index + 1),
                    (*old).to_owned(),
                    format!("before {action} {when}, and now"),
                )
            })
        })
        .collect()
}

/// What a reflog message says replaced commits, if it did.
fn action(message: &str) -> Option<&'static str> {
    let action = message.split(':').next()?;
    if action == "commit (amend)" {
        Some("amend")
    } else if action.contains("rebase") {
        Some("rebase")
    } else if action.starts_with("reset") {
        Some("reset")
    } else {
        None
    }
}

/// The old tips HEAD no longer contains that leave a series on both sides.
fn diverged(
    candidates: &[(String, String, String)],
    base: Option<&str>,
    cancel: &Cancel,
) -> HashSet<String> {
    let outside = |tips: &[&str], excluded: &[&str]| -> HashSet<String> {
        let mut args = vec!["rev-list"];
        args.extend(tips);
        args.push("--not");
        args.extend(excluded);
        args.push("--");
        read(&args, cancel)
            .map(|hashes| hashes.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    };
    let tips: Vec<_> = candidates
        .iter()
        .map(|(_, hash, _)| hash.as_str())
        .collect();
    if tips.is_empty() || base.is_some_and(|base| outside(&["HEAD"], &[base]).is_empty()) {
        return HashSet::new();
    }
    let excluded: Vec<_> = ["HEAD"].into_iter().chain(base).collect();
    outside(&tips, &excluded)
}

fn name_of(revision: &str, cancel: &Cancel) -> Option<String> {
    read(&["rev-parse", "--abbrev-ref", revision], cancel)
}

fn tip(name: &str, cancel: &Cancel) -> Option<String> {
    let commit = format!("{name}^{{commit}}");
    read(&["rev-parse", "--verify", "--quiet", &commit], cancel)
}

fn read(args: &[&str], cancel: &Cancel) -> Option<String> {
    let output = git::output_cancellable(git::read_command().args(args), cancel).ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, CurrentDirGuard, TestDirectory};

    #[test]
    fn rewrites_and_pushed_versions_compare_only_the_branch() {
        let directory = TestDirectory::new();
        let _cwd = CurrentDirGuard::enter(directory.path());
        let commit = |name: &str| {
            std::fs::write(name, name).unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", name]);
        };
        let suggested = || -> Vec<(String, String)> {
            load(&Cancel::default())
                .into_iter()
                .map(|found| {
                    let action = found.summary.split(' ').nth(1).unwrap().to_owned();
                    (found.args.join(" "), action)
                })
                .collect()
        };
        git(&["init", "-qb", "main"]);
        commit("base");
        git(&["checkout", "-qb", "topic"]);
        commit("one");
        commit("two");
        // Adding commits rewrites nothing.
        assert!(suggested().is_empty());

        git(&["checkout", "-q", "main"]);
        commit("upstream");
        git(&["checkout", "-q", "topic"]);
        git(&["rebase", "-q", "main"]);
        let rebase = |index| (format!("main topic@{{{index}}} topic"), "rebase".into());
        assert_eq!(suggested(), [rebase(1)]);
        commit("three");
        assert_eq!(suggested(), [rebase(2)]);
        git(&["commit", "-q", "--amend", "-m", "three, reworded"]);
        assert_eq!(
            suggested(),
            [("main topic@{1} topic".into(), "amend".into()), rebase(3)]
        );

        // The pushed version differs once it is rewritten, too.
        git(&["config", "remote.origin.url", "."]);
        git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        git(&["config", "branch.topic.remote", "origin"]);
        git(&["config", "branch.topic.merge", "refs/heads/topic"]);
        git(&["update-ref", "refs/remotes/origin/topic", "topic@{1}"]);
        git(&["update-ref", "refs/remotes/origin/main", "main"]);
        assert_eq!(
            suggested().last().unwrap(),
            &("origin/main origin/topic topic".into(), "pushed".into())
        );
    }
}

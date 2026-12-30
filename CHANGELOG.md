# Changelog

Notable user-visible changes to `glog` are recorded here. This project follows
[Semantic Versioning](https://semver.org/).

## Unreleased

## 1.10.0 - 2026-12-30

### Added

- Open the bisect graph from the `V` view menu while bisecting, under Bisect.
- Status shows the last commands a rebase has done and the next ones to do, as
  `git status` does. Enter opens a command's commit in Show.
- Status tells when all conflicts are fixed, whether a rebase stopped for editing
  or splitting a commit, and when a `git am` patch is empty. It also shows the
  tag or branch a detached HEAD was checked out from, how much of a sparse
  checkout is present, and, with `status.showStash`, the number of stashes.
- Print Log, Branches, Reflog, and Stashes without opening them, with
  `glog --no-pager` or by piping or redirecting the output, as in
  `glog -n 20 | cat`. `--color=always` keeps colors in a pipe.

### Changed

- `↑` at the top of a menu goes to its last entry, and `↓` at the bottom to the
  first.
- The Unicode log graph draws a merged branch beside the line it was merged into
  when both start at a commit that another line leads to, instead of in its place.
  They end there together, as in `├─┴─╯`.
- Branches from the same commit that were merged one after another share a column
  in the Unicode log graph, joining the line on their right as in `╰─┤`, instead
  of crossing it.
- The Unicode log graph opens the new branches of an octopus merge on the merge's
  own row, as in `●─┬─╮`, instead of on a row each below it.

### Fixed

- `glog log --output=FILE` no longer empties the file. Log now rejects the option.
- Views opened with their output piped or redirected no longer write terminal
  control codes into it. Those that can't be printed say so instead.
- The Unicode log graph no longer leaves an empty column beside a branch whose
  oldest commit merges another branch from the same starting commit, or for a
  merged branch drawn in its merge's own column.
- The Unicode log graph no longer draws a line that leads nowhere when
  `--boundary` lists a commit above another that descends from it.
- Log no longer shows stray graph characters after some subjects when given options
  such as `-p` or `--stat`.
- Log no longer shows garbled commits when given `-z`.
- Branches, Reflog, and Stashes accept `--color=WHEN`, and color options can go
  before any command, as in `glog --color=never branch`. They apply until glog
  quits, also to views opened later.
- `--color=auto` no longer turns off colors in Log's graph and in Range-diff.
- The branch list left on the terminal after quitting Branches is no longer
  colored when Git's configuration turns color off.

## 1.9.0 - 2026-12-28

### Added

- Click a commit in Range-diff, or press Enter, to show it. Clicking the old hash
  shows the old version.
- Fold a commit's changes in Range-diff with `z`, or all of them with `Z`, and
  move between commits with `Shift-←/→`.
- Press `.` or right-click a row in Log, Branches, Range-diff, Show, Status,
  Blame, Files, or Grep for a menu of what you can do with it, such as blaming a
  file or browsing its history. At a commit that other branches leave from, it
  offers each branch's own log. Branches that diverged from where they are
  pushed, such as after a rebase, also offer a range-diff, in both Log and
  Branches.
- Press `y` to copy the selected commit's full hash, the branch name in
  Branches, or the path in Status, Files, and Grep. The `.` menu also copies
  branch and tag names, paths with line numbers, and GitHub links to commits and
  PRs.
- Browse the repository's tracked files from the `V` view menu, under Files.
- Press `H` on a folder in Files to browse its history.
- Press `H` in Show, Status, Blame, or Grep for the history of the selected file.
  It ends at the shown or searched revision, and also works on folders in Grep
  and in Show's file summary.
- `glog ls-files --watch`, or `W` in Files, updates the list as files are added
  and removed, keeping the selection, folds, and extension filters.
- Change keys from the key help: press `h`, select a key, press `Enter`, and
  then the new one. If another action uses it in the same view, press a new key
  for that one too, or `Enter` to swap the two. `+` adds a key and `Delete`
  removes one. Changes are saved in `~/.config/glog/keys.json`
  (`%APPDATA%\glog\keys.json` on Windows).
- Press `?` in the key help to read more about the selected action, such as
  what a search looks at in the current view.

### Changed

- The key help lists each action on a line of its own.
- Filters in Log that match every commit keep the newest one, rather than leave
  an empty view.

### Fixed

- Status shows the commits of an operation in progress inside an expanded
  submodule, rather than blank rows.
- A range-diff opened from Branches waits for an open menu or prompt, rather than
  replace the view under it.

## 1.8.0 - 2026-12-23

### Changed

- The Unicode log graph leaves room beside a branch for shorter ones that open
  and close while it lasts, so that fewer lanes cross.

### Fixed

- `-UN` and `--unified=N` set the context lines in Log and `glog show`, like
  `--context=N`. Log ignored them, slowly generating every commit's patch, and
  `glog show` rejected them.

## 1.7.0 - 2026-12-21

### Added

- Press `L` in File or Blame to toggle line numbers when copying code.

- Press `+` or `-` in Show to show one more or one fewer context line around
  changes. Later patches keep the new count, except diffs given their own
  `-U`.
- Changed Git dependency revisions in stack.yaml, CMake (CPM and
  FetchContent), Cargo.toml, Cargo.lock and flake.lock patches are underlined;
  click one to offer comparing the two revisions on GitHub. Expanding a
  submodule whose commits are not available locally offers the same.
- Name the branches that leave Log's history at each ⦵, such as
  `⑂ feature +2`. The selected row lists them all; click a name to see that
  branch's own commits. A local branch stands for the same-named remote branch
  it tracks.
- `--watch` and Status check for changes less often while their terminal
  doesn't have focus, waiting up to 30 seconds between checks that find
  nothing, and check right away when it regains focus.
- When a new glog is installed, returning to a running one says so; type
  `:restart` to reopen the current view in it, keeping options such as
  `--color-moved` and the context lines set with `+` and `-`, except in
  Grep, Files and GitHub search and views opened from them.

### Changed

- Type filters also hide merges whose merged commits they all hide, folded or
  not, unless the merge's own subject has a shown type or it is labelled with
  a ref.
- Type filters keep branch points visible only where shown branches fork, so
  hiding a branch's commits also hides where it branched off.

### Fixed

- Hunk headers of C++ `.h` files name their enclosing definitions, rather
  than falling back to Git's nearest unindented line where C couldn't parse
  the C++ around them.
- `F` and `B` work on a collapsed file in Show, and they and `e` open a file
  header at the file's first change.
- `--reverse` no longer fails with Git's "options '--graph' and '--reverse'
  cannot be used together". Reversed history is drawn with its graph upside
  down.
- Selected rows, cursors and bars stay readable in themes whose bright black
  is as light as their text: on terminals with 256 colours, their background
  is now a fixed dark grey.
- In diffs without context lines, `e` and blame no longer open the line before
  a change that only adds or only removes lines.

## 1.6.0 - 2026-12-18

### Added

- Press Ctrl-R in the `/` or `?` prompt to search with a regular expression.
  Literal search is the default, `n` and `N` repeat either kind of search, and
  recalled searches keep their kind.
- Literal `log -S` searches without `-i` and simple `log -G` patterns set
  the `/` search so Show highlights matching changes. Regexes with a
  wildcard dot or a negated character class stay in Git. In Grep, `n` and `N`
  visit Git’s results until you enter a pager search. A single case-sensitive
  literal pattern carries into Blame and Show when used without word matching
  or negation.

### Changed

- `/` and `?` searches match case when the pattern has an uppercase letter.

### Fixed

- Patch hunk headers use the scope at the first displayed line, including
  unchanged context.
- Cancelling a `?` search no longer reverses the direction of `n` and `N`.
- Slow commands entered at the `:` prompt show progress and the Esc shortcut
  in the footer where the command was typed.

## 1.5.0 - 2026-12-17

### Added

- Browse tracked files with `glog ls-files [-- pathspec...]`. Open a file,
  trace its history, or jump to blame from the list.

- Tab at the `:` prompt completes tracked files, one directory at a time, and
  branches and tags, such as in `:blame src/ma` or `:log main..top`. After four
  digits of a commit hash, it completes the hash and shows the commit's subject.
- Open a GitHub blame, file, or commit link in a local clone with `glog URL`, or
  by pasting it at the `:` prompt. Branch and tag links look up the commit on
  the remote. Links pinned to a local commit work offline.
- After `:range-diff`, Tab suggests comparing the current branch to what it was
  before its latest rebases, amends, and resets. The prompt and help also cover
  range-diff's forms and main options.
- Type a file's path at the `:` prompt, such as `:src/main.rs` or
  `:src/main.rs:120`, to read it without leaving glog. Press `B` there for blame.
- Press `B` in Blame to hide all its columns, leaving a plain file view, or in a
  file view to show them.
- Symlinks in a file view are marked with an arrow, and Enter opens their targets.

### Changed

- Commands typed at the `:` prompt, such as `:grep TODO`, get their own entries in
  the `V` view menu rather than taking over the entry of the view they were typed
  in. Switch to Branches or Status and Log and back without losing your place.
  The menu keeps the last three, and shows what you opened from each view, such
  as `grep TODO › blame src/main.rs`.
- Titles of files opened from other views match the Git command showing them
  where there is one, such as `show 1a2b3c4:src/main.rs` after `F` in a patch.
- Enter on a `glog grep` match opens the file without blame columns, so it
  opens sooner and leaves more room for code. Press `B` to open it in Blame.

### Fixed

- Blame opened from a `glog grep` match in a file with a staged rename shows the
  file's history, rather than every line as uncommitted.

## 1.4.0 - 2026-12-15

### Added

- Follow a trailing `(#123)` on a squash commit's subject in Show to browse the
  original commits or open the pull request on GitHub. Press Esc to return to the
  squash after browsing its commits.

### Changed

- Key help (`h`) lists only the keys of the focused view, such as the Log,
  Show, or Status, rather than those of every view in the session.

### Fixed

- Press `z` to fold files directly in a patch, including newly added files, or
  press Enter on a file's header. Folded files show the same row as in the file
  summary, and `▼` marks the header of each unfolded file.

## 1.3.0 - 2026-12-13

### Added

- Type a glog command such as `:grep TODO` or `:log --author=Alex` from any
  view. Use Up/Down to recall commands across sessions and repositories.
  Press Esc to return to where you left off. The prompt shows each command's
  arguments, Tab completes commands and their options, and `:help grep` shows
  a command's full help.
- Patch hunk headers show enclosing classes and functions for supported source files,
  and heading paths with short bullet-list introductions in Markdown.
- Press `F` in Show to read the surrounding code without blame columns.
  Deleted lines open in the parent version. Esc or Backspace returns to the patch.

### Changed

- Image previews show transparent areas over a subtle gray checkerboard
  so light and dark artwork stay visible on any terminal background.
- After following a commit link in Show, press Esc or Backspace to return.
  Press Tab to view the linked commit in the originating log when it appears there.
- Files added by a commit or staged as new now start expanded, like other
  patches. Only untracked files start folded. Added files are labeled in
  patch headers and file summaries.
- Grep shows matches as Git finds them, so large searches open right away.

### Fixed

- Grep no longer underlines blank space beneath a matching filename.
- Prevent delta's terminal color queries from swallowing keystrokes or
  leaving stray text in the prompt while highlighting results and patches.

## 1.2.0 - 2026-12-08

### Added

- Press `U` in Show or Status to cycle summary counts between lines, words,
  and characters. Large edits can show a net change when detailed counts
  exceed the comparison limit.
- Click a file path or `path:LINE` in a commit message to open the file in
  that commit. Use backticks around paths that contain spaces. Binary files
  open as a hex preview.
- Press Enter on a commit-message line to follow its link. When the line has
  multiple destinations, choose one with Up or Down and press Enter.

## 1.1.0 - 2026-12-08

### Added

- Click quoted text in a commit message to search that commit for the phrase.
  If it has no matches, search the commit's parents.
- Open Blame at a source line with `glog blame file:LINE`. Press `:` in
  Blame or the local file view to jump to a source line.
- Open a GitHub file at a source line with `glog gh repo read-file PATH:LINE`.
  Press `:` in any GitHub file view to jump to a source line.

### Changed

- When `e` cannot open a path from an older commit, report a detected
  rename to its destination in HEAD, a deletion, or a path still in HEAD.
  The lookup runs in the background and can be canceled with Esc.

## 1.0.0 - 2026-12-03

### Added

- Pan long lines with Left/Right or horizontal mouse scrolling in Show, Diff,
  Blame, and local file views. Press `S` to toggle line wrapping. Blame keeps
  attribution and line numbers visible while panning.
- After opening a `glog grep` result in Blame or Show, use `n` and `N` to
  search for the single inline pattern as case-insensitive literal text.

### Fixed

- Prevent search highlighting from crashing when lowercasing Unicode shifts
  character boundaries.
- Page Up/Down and `b`/Space in Blame move by a full screen rather than 20
  lines.

## 0.12.3 - 2026-11-29

### Added

- Edit search queries in place with Left/Right, Home/End, Ctrl+A/Ctrl+E,
  Delete, Alt+B/Alt+F/Alt+D word motions, Ctrl+W to delete the previous word,
  and Ctrl+U to clear the query.

## 0.12.2 - 2026-11-27

### Added

- Use `--exit-on-esc` with any interactive command. Escape dismisses prompts
  and returns from nested views before quitting.

### Fixed

- Highlight branch graph routing rows with the node whose outgoing edges they
  draw. Clicking a routing row opens that node's log.

## 0.12.1 - 2026-11-24

### Added

- Press `A` in Status to blame the selected file or patch line. Return to
  Status with Esc or Backspace.

### Changed

- Highlight log graph routing rows with the commit whose outgoing edges they
  draw. Clicking a routing row selects that commit.

### Fixed

- Follow uncommitted Blame lines back to the file at HEAD with `p`.

## 0.12.0 - 2026-11-23

### Added

- Expand a submodule commit change in Status to browse the diff between its
  recorded commits.

- Open GitHub files with `glog gh repo read-file`. GitHub code search previews
  show the command for reopening the file at the same revision.

### Changed

- Draw simple branch openings on the expanded merge row in the Unicode log
  graph.

- Use delta for syntax highlighting in Grep, GitHub code search results, and
  GitHub file previews when available.

## 0.11.3 - 2026-11-22

### Changed

- Open Reflog immediately from the command line or view menu and show recent
  entries while the full history and its folds load in the background.

## 0.11.2 - 2026-11-19

### Added

- Press `z` on a commit inside a merged branch to fold its innermost enclosing
  merge. If the selected commit becomes hidden, the cursor moves to the merge.
  On the log's first-parent trunk, `z` only acts on merge commits.

- Switching from Blame to Branches selects the branching point or branch tip
  containing the blamed commit, even when that commit is hidden by the compact
  graph.

- Flash the screen and briefly suggest checking the keyboard layout when a
  non-ASCII letter is pressed outside search input.

### Changed

- Use `Z` instead of `m` to fold or expand all merge histories in Log and all
  files and folders in Grep and GitHub search.

## 0.11.1 - 2026-11-17

### Added

- Show a concise command overview with `glog --help` and command-specific
  options and details with `glog <command> --help`, including nested commands
  such as `glog stash show --help` and `glog bisect log --help`.

- Press `r` or click the Range-diff button in Branches to compare the selected
  branch with the remote branch it pushes to when their histories diverge. Resolve the
  remote series by replacing the local tip in the branch graph, preserving
  independent bases for rebased or diverged histories. Load in the background,
  show both ranges above the comparison, and return with Escape or Backspace.

- Show compact patch-equivalence summaries in Branches, such as “4 equivalent
  patches across 2 other branches”. Comparisons run in the background, reuse
  fingerprints during watch refreshes, and exclude shared ancestry, merge
  commits, and empty commits.

- Show a shared activity indicator in the top bar for background PR lookups,
  GitHub files, code statistics, history reads, image previews, and browser
  launches. Brief tasks stay quiet; longer tasks show an animated label scoped
  to the current view.

- Show GitHub PR numbers and open, draft, merged, or closed badges in Branches,
  using `gh` authentication. Click a badge or press `e` to open a branch's PR.
  Badges load in the background and refresh once a minute while watching.

### Fixed

- Switching views while a GitHub search result is loading no longer opens the
  file later on return.

## 0.11.0 - 2026-11-16

### Added

- Keep the selected commit when switching between Log and Branches when it
  appears in both views.

- Recognize Copilot Autofix coauthor trailers with a 🤖 badge in Log and Show.

- Mark shared ancestors with other local and remote branches with ⦵ in Log,
  making branch connections visible when their tips have moved ahead. Ancestors
  with a local or remote branch ref retain their ordinary node; tags alone
  leave the interchange marker visible.

- Browse GitHub code search with `glog gh search code`, grouped by repository,
  folder, and file. Enter opens a remote file without a checkout; `e` opens the
  result or selected file line on GitHub.

- Move through wrapped lines one screen row at a time in Show and Diff. Only
  the focused row is highlighted; `e` opens the editor at that row's source
  column, accounting for word wrapping, tabs, and Unicode.

- Press `e` in Grep, Blame, and file views (`glog show REV:path`) to open the
  selected line in your editor. Positions from the index or a revision map to
  the corresponding working-tree line.

- Toggle code statistics with `C` in Show, Diff, and Status. Summaries exclude
  blank and comment-only lines across supported languages, including Python
  docstrings. Lines mixing code and comments still count. Unsupported or
  unavailable source snapshots retain ordinary counts.

### Fixed

- Show coauthor icons when opening commits from Reflog.

- Limit horizontal panning in Status to overflowing content, and only offer
  the pan shortcut when lines extend beyond the screen.

- Wrap long help descriptions and allow scrolling through every shortcut on
  smaller terminals with pager keys and the mouse wheel.

- Keep every folder selectable in Show and Diff summaries so folders containing
  a single changed file can be hidden with `t`.

## 0.10.0 - 2026-11-12

### Added

- Browse the current bisect session by clicking its indicator in Status or
  pressing `B` there, or with `glog bisect log`. A compact ancestry graph
  connects numbered results, shared ancestors, and HEAD, including the
  candidate in `--no-checkout` sessions. Aligned columns keep HEAD's cyan label
  separate from good/bad results and the culprit marker (`!`, or `?` for a
  possible culprit), including when HEAD is the culprit. Refs retain branches,
  remotes, and tags without repeating HEAD. The header shows Git's estimated
  steps after the current test, honoring session paths, terms, and first-parent
  mode. Range rows between landmarks count distinct intervening commits,
  excluding the endpoints. Select a range with Up/Down and press Enter/z to
  expand its commits in the graph, or click to focus it and click again to
  expand, or focus a commit's ranges with Left/Right. Press `z` within an
  expanded gap to collapse it. Open commits with Enter; watch progress with
  `--watch` or `W`, preserving expanded sections. Completed sessions identify
  the culprit or the possibilities left by skipped commits.

- Filter files in Show and Diff with clickable header categories, `t` to hide the
  selected file's category, and `T` to show all files. Summary totals count only
  visible files. Hide `*_test.go` or lockfiles separately from their extensions;
  `.go` still includes all Go files. Filters persist while browsing commits. The
  lockfiles filter starts on, replacing automatic lockfile folding in Show and
  Diff and the `L` shortcut; Status still folds lockfiles. Summary paths share
  Grep's compact folder controls: focus components with a click or Left/Right,
  click the focused component again or press Enter/z to fold it into an
  aggregate row, or hide its subtree with `t`. Expanded folders add no rows; folding keeps their changes in totals.

### Changed

- **Breaking:** Shift-Left/Right now move between commits, reflog entries,
  stashes, and Blame chunks, in place of plain Left/Right. Plain Left/Right
  act within the view, as horizontal keys do in pagers: they pan in Status
  and choose folders in Show summaries.

### Fixed

- Follow moved code to its original location when opening a Blame line's parent,
  including moves across files and indentation changes. Keep the corresponding
  line selected, and use the usual diff mapping when the origin is ambiguous.

## 0.9.0 - 2026-11-10

### Added

- Press `V` to switch between Status and Log, Branches, Stashes, and Reflog while
  keeping each view's selection, scroll position, and followed references. Newly
  opened views watch by default; `W` freezes or resumes each view. Logs scoped
  by revision or path remain available as a separate Log view.

- Watch stash lists and reflogs with `--watch` or `W`, preserving the selected
  stash or reflog visit as entries arrive or disappear.

- Set terminal titles to identify the repository and browsing session, restoring
  the previous title on exit or while an external editor is open. Diff titles
  include the supplied comparison arguments. Show titles include an explicitly
  supplied revision and stay stable when switching to Log.

- Leave the full branch graph in the terminal after quitting `glog branch`,
  so branch names remain available to copy while deciding what to merge or delete.

### Fixed

- Include the total files changed, insertions, and deletions in file summary mode,
  counting each file once across stash layers.

## 0.8.1 - 2026-11-07

### Fixed

- Show both old and new paths in renamed- and copied-file summaries,
  abbreviating shared directories like Git's diffstat.
- Show the correct path for exact copies (with `-C`) whose names contain
  ` b/`.

## 0.8.0 - 2026-11-05

### Added

- Browse file matches with `glog grep`, including working-tree, staged, and
  historical contents. Compact rows show each full path beside its first match,
  with clickable folder components for folding. A visible path cursor selects
  components containing multiple findings with left/right; right pans beyond
  the last fold target. Components covering the same findings share one target.
  Fold files and folders, filter by file extension,
  and open matching lines in Blame with Backspace to return to the results.

- Browse `git range-diff` comparisons with `glog range-diff`, preserving
  Git's colors with mouse-wheel scrolling, paging, and search.

- Link `fixup!`, `squash!`, and `amend!` subjects to the older commits they
  name in Log, by subject, revision, or subject prefix, as autosquash matches
  them. Selecting either commit highlights the related hashes; click the
  inserted target hash to jump to it, revealing folded or filtered history,
  and press Backspace to return. Ambiguous and missing targets are labeled.

### Fixed

- Accept `--color-moved-ws=MODES` and `--no-color-moved-ws` consistently in
  Show and other commands. Apply the whitespace policy to patches throughout
  the session, including patches opened from Log.

- Find Blame lines by the commit details their chunk's first line shows, such
  as the author, rather than skipping lines that leave them blank.

- Highlight a Log row's short hash when searching for more of its full hash.

- Keep search highlighting from drawing a truncated author twice when the
  query matches both its label and the full name.

## 0.7.2 - 2026-11-04

### Added

- Highlight the selected Reflog commit and its other visible entries with
  bold magenta hashes.

- Show ancestry in Reflog using ▲/▼ nodes and side-path arrowheads pointing
  from parents into commits, ◆ for merges, and hollow nodes for checkout/reset
  visits. Straight histories use a single column; forks and merges keep one
  line per entry. Folded rebases connect through their hidden steps. Repeated
  visits to the same commit use • and start folded, with amend versions kept
  nested; the commit-producing entry represents the group when available,
  and expanded fold arrows indicate entries above, below, or on both sides.
  Expansion shows the visits on one lane. Commits with a shared parent
  reuse its path, keeping expanded amend chains and other siblings compact.

- Show rebases, merges, cherry-picks, reverts, `git am` sessions and
  bisections in progress in the Status heading and the Working tree item,
  along with the commit a detached HEAD is at and when an upstream is gone.
  Status lists the commit being applied, such as the one a rebase stopped at,
  in a Commits section; Enter opens it in Show. `glog status` opens Status during an operation even
  when no files have changed.

### Changed

- Align Reflog's update-time and actor columns using the same table layout as
  Log, including compact actor names and search of their full names.

- Connect continuing graph lanes directly, with diagonals between adjacent
  lanes and elbows through the gaps between farther ones, so forks can join
  occupied lanes without a detour. Paths now cross at `┼` instead of `╪`.

## 0.7.1 - 2026-11-02

### Added

- Align metadata columns in the default Log layout, keeping refs immediately
  before the subject. Hashes follow their graph closely, with padding after
  the hash. Graph/hash and author columns are sized to visible rows.
  Author names over 15 columns show later words as initials, here and in
  Blame, such as `Margaret H.` for `Margaret Hamilton`, and are truncated
  past the column's limit while preserving coauthor badges. Search still
  finds full names, and custom formats retain their explicit layout.

- Shorten bot authors in the default Log: show `Copilot 🤖` and `Dependabot 🤖`,
  and replace other `[bot]` suffixes with `🤖`. Search finds both labels and
  original names, which remain visible in Show and explicit formats.

- Watch the branch picker with `glog branch --watch`, including when only one
  branch remains or the list is empty. Refresh preserves the selected branch
  as its tip moves. Press `W` in Branches or Log/Show to toggle watching;
  watched Logs retain their original revision and path arguments, and those
  that name no revision or path keep the Working tree item. Logs opened from Branches
  follow the selected branch's ref when watching is enabled.

- Fold consecutive rebases of the same branch into a chain when their targets
  advance along an ancestry path, including when commits are skipped. Expand
  the chain to browse individual rebases; search reveals their hidden steps.

- Press `O` to open the selected commit on GitHub. In Show, jump to the
  selected file or code line in the commit's diff, including deleted lines.

### Fixed

- Use Git's decoration colors for local branches, remote refs, HEAD, and tags
  in Log and Branches, including configured `color.decorate.*` styles.

- Pick up repository changes made while a `--watch` session starts.

- Retry a failing watch refresh after increasing delays, or as soon as the
  repository changes, rather than rerunning Git and rewriting the footer every
  second.

## 0.7.0 - 2026-10-28

### Added

- Browse local branches with `glog branch` in a compact graph of branch tips
  and shared ancestors, including the remote default tip such as `origin/main`.
  Show Git's usual ref decorations and the latest branch update times (falling
  back to commit dates). Distinct markers identify the current branch, other
  local branches, and remote tips.
  Enter or click opens the commits since the next shared node; Backspace or
  Escape returns from the Log. Merged branches stay visible with a label and
  open their full history without cutting off other Logs. With only the
  current branch, print the branch list and exit.

- Remember the last 100 searches between sessions; press Up or Down in the
  search prompt to recall them.

- Highlight moved code blocks with zebra colors by default, respecting Git's
  `diff.colorMoved` and `diff.colorMovedWS` settings. Use `--color-moved[=MODE]`
  or `--no-color-moved` to override highlighting for a session.

- Press `B` on a code line in Show, including uncommitted changes, stashes, and
  expanded submodule patches, to open the full file in Blame at that line.
  Deleted lines open the old version.
  Escape or Backspace returns to the review position.

### Fixed

- Expand tabs consistently when rendering diffs so cursor highlights and
  wrapped lines stay aligned. Tabs in diffs and Blame now stop every 8
  columns, matching `git show` in a terminal.

- Select the matching line when pressing `p` in Blame on files with a
  `textconv` diff driver.

- Recognize commit types with consecutive parenthesized groups, such as
  `test(failing)(dsp):`, for highlighting and filtering.

- Keep moving through large patches in Show responsive: redraws no longer
  restyle and rewrap every line of the patch.

## 0.6.1 - 2026-10-20

### Added

- Draw empty non-merge commits with a smaller bullet, including empty root
  commits. Merge commits retain their filled marker.

- Show a smaller bullet for a clean working tree, keeping the larger marker
  when there are changes.

- Fold finished or aborted rebases in Reflog at their final entry; `z` expands
  or folds the steps, including amendments, cherry-picks, resets, and
  fast-forwards. Search reveals matching steps, and the entry before each
  rebase stays visible. Incomplete or ambiguous sequences stay expanded.

- Fold consecutive amendments in Reflog under the newest version, including
  the adjacent original commit when available. `z` toggles the fold and search
  reveals earlier versions. Chains stay within one ref, stop at intervening
  actions, and remain part of their rebase when inside a rebase fold.

### Fixed

- Prevent background status and diff checks from refreshing and locking the
  index, which could interrupt concurrent commits and rebases.

- Highlight the refs in Reflog's rebase abort entries, and in start and finish
  entries also for `git pull --rebase`, `git rebase -i` in older Git versions,
  and continued rebases.

## 0.6.0 - 2026-10-15

### Added

- Press `e` in Status, Diff, or Show to open the working file in `$VISUAL`
  or `$EDITOR` at the selected line. Adjust positions for staged and historical
  changes, and handle VS Code and Xcode line-navigation flags automatically.

- Draw commit graphs with Unicode lines, rounded corners, and filled commit
  dots. Crossings remain distinct from joins, including in folded and filtered
  histories, respecting first-parent traversal and marking excluded boundary
  commits with hollow circles. Preserve left/right and patch-equivalence
  markers in comparison histories. Lanes keep their columns as others end, so
  wide histories stay as compact as Git's. First-parent chains keep their
  colors through merges, folds, and filters. Use `--ascii-graph` for the original
  Git-style drawing and coloring.

- Emphasize breaking-change markers in Log, Reflog, and Show, including
  `!`, `BREAKING CHANGE:`, and `BREAKING-CHANGE:`. Show also emphasizes
  section headings and footer labels while keeping their values plain.

- Recognize Conventional Commit types case-insensitively in highlighting
  and filters, preserving the subject's original spelling. Show titles use
  the same highlighting as Log.

- Highlight branch names and revision targets in Reflog checkout, reset,
  branch creation/rename, and rebase start/finish messages.

- Mark Gemini CLI and Gemini Code Assist coauthors with a blue `✦` in Log,
  Blame, and Show.

- Click underlined commit hashes in Show messages to browse the referenced
  commit, including commits outside the current history or path filters.
  Hashes use lowercase hex and need seven or more characters, or with a `#`
  prefix, four or five including a letter. Six-character `#` references are
  left plain, as they are usually colors.
  Backspace returns through followed references, preserving the previous
  view's reading position and expanded files.

- Click URLs and issue references (`#` plus 1–5 digits) in Show messages to
  open them in the browser. The GitHub repository is taken from `origin`, or
  without one, from the only GitHub remote; numeric references with seven or
  more digits remain commit candidates. Links to that repository's commits,
  and comparisons between commit hashes, open in glog when the history is
  available locally.

### Fixed

- Folded and filtered graphs keep Git's lane colours into `<`, `>`, `=`, and
  `o` commits of comparison and boundary histories.

- Folded and filtered graphs no longer connect rows through the side branch
  of a merge omitted by Git's filters.

- Folded and filtered graphs keep lanes to parents below a count limit such
  as `-n`, as Git draws them, rather than dropping them.

- Folding merges or filtering by type in path- or grep-filtered histories no
  longer freezes the Log while Git reads the history those filters omitted.
  The request applies once the read completes, and `q` quits in the meantime.

- A click right after fast trackpad scrolling selects what's under the
  pointer, rather than what was there before the scroll.

## 0.5.2 - 2026-10-08

### Changed

- `glog status` starts in Log with the Clean working-tree row selected when
  there are no changes. Status refreshes keep the current view.

## 0.5.1 - 2026-10-07

### Added

- `glog --exit-on-esc` lets Escape exit from the Log list, for returning to
  a calling tool after browsing commits.

- `glog show REV:path` opens a complete text file. Showing a hash, date, or
  author column turns it into a blame. Configured Git textconv filters
  provide the readable contents, as in blame.

- Show marks Codex and Claude Code `Co-authored-by` trailers with the same
  icons as Log's coauthor badges.

### Changed

- Paths passed to `glog show REV -- path` now filter Log history as well as
  Show patches. Show still opens the requested commit first, even if it has
  no matching changes.

## 0.5.0 - 2026-10-04

### Added

- Added `glog stash` / `glog stash list` to browse saved work and
  `glog stash show` to open a stash by index or reference. Patches include
  separate staged, unstaged, and saved untracked changes, with search, file folding,
  summary mode, navigation between stashes, and toggleable author/date columns.
- Added `glog blame` to see which commit last changed each line of a file.
  Enter opens the commit at that file, `p` blames the file as it was before
  that commit, following renames, and `Backspace` goes back. Supports
  revisions, `-L` to open at a line, and date formatting; dates default to
  just the day. `x`, `d`, and `a` toggle the hash, date, and author columns,
  and code is syntax-highlighted with delta when it is installed.

### Fixed

- Commit-type filters keep branch points and commits labelled with refs visible
  as context, including branch tips in linear history after a rebase.
- `glog FILE` now shows the file's history, like `git log FILE`, instead of
  failing unless the path follows `--`.

## 0.4.0 - 2026-10-01

### Added

- Added `glog reflog` to browse local ref updates with commit hashes, update
  times, identities, and actions. Enter opens the commit; search and navigation
  keep repeated visits to the same commit separate. Supports named refs,
  `--all`, entry limits, and date formatting.
- Added highlighting of recognized Conventional Commit types in Log, in the
  same light blue as the type-filter controls.

## 0.3.2 - 2026-09-30

### Added

- Added `f` as a forward-page shortcut in Log, matching Space and Page Down.
- Added commit-type filtering in Log: `t` or the top-bar button hides the
  selected commit's Conventional Commit type, clicking a hidden type restores
  it, and `T` clears all filters. `--hide-types=test,refactor,docs` hides types
  at startup, including in watch mode. Scopes, `!` markers, and issue numbers
  such as `test #234(failing):` are recognized, and `doc`/`docs`,
  `tests`/`test`, and `feature`/`feat` share a filter. Untyped commits stay
  visible.
- Added merge-commit filtering in Log: `M`, the top-bar button, or
  `--hide-merges` hides merge commits while keeping their branch history.
  Merge and type filters combine, and the top bar shows how many commits are
  hidden. Navigation and search skip hidden commits, the graph keeps visible
  history connected, and watch refreshes preserve filters. Folded merges stay
  shown so their history can still be expanded.
- `--watch` now also accepts `--oneline` and `--format`/`--pretty`.

### Fixed

- Folding merges no longer recolors the graph: redrawn lanes keep the colors
  Git gave the commits they lead to.
- Mouse scrolling and clicks no longer act on the view hidden behind the help
  overlay or while a search is being typed.

## 0.3.1 - 2026-09-28

### Added

- Added merge-history folding in Log: `z` collapses or expands a merge's
  introduced commits, `m` toggles all merge histories, and `--fold-merges`
  starts with merges folded, including in watch mode. Folded merges show commit
  counts; navigation skips hidden commits, search reveals matching commits, and
  watch refreshes preserve fold choices. Nested merges fold independently, and
  revision/path filters still apply.

## 0.3.0 - 2026-09-24

### Added

- Added on-demand inline expansion of committed submodule pointer changes in
  Show and Diff, with nested file summaries, patches, and image previews from
  locally available recorded commits, including combined merge diffs whose parents record the same
  submodule commit. Expanded nested patches and their reading position survive
  watch refreshes when the recorded submodule commits are unchanged. Toggling
  summary mode back restores the reading line inside expanded submodules.
  Collapsing a nested patch keeps the cursor on that file's summary. `[` and
  `]` land on an expanded submodule's summary, and `L` keeps the cursor in
  place inside an expanded submodule.

- Added Left/Right shortcuts in Log to select the previous/newer or next/older
  commit while staying in Log, matching commit navigation in Show and Status.

- Added `less`-style `<` and `>` shortcuts to jump to the top and bottom in
  Show, Diff, Status, and Log.

- Added revision comparisons to `glog diff`: `A..`, `..A`, `A..B`, `A B`,
  `A...B`, a single revision against the working tree, and `--cached A` against
  the index. Diff also accepts pathspec filters, after `--` or, as in
  `git diff`, directly after the revisions when the paths exist. Summary mode,
  folding, and image previews are available for comparisons. Comparisons open
  a standalone diff with a command context header, no tabs, and no
  adjacent-commit navigation.

- Show branch names and tags beside the commit hash in Show using Git's native
  ref decorations, refreshing them in watch mode when refs change while
  preserving the reading position.

- Added inline Before/After image previews in expanded Show, Diff, and Status
  patches using Kitty graphics (automatically enabled in Kitty and Ghostty).
  Previews load lazily, scroll and fold with the diff, and display the correct
  historical, staged, or working-tree contents, regardless of Git diff prefix
  or relative-path settings. Merge commits preview each parent and the result.
  `GLOG_IMAGES=off` disables them; `GLOG_IMAGES=kitty` explicitly enables them,
  including through configured tmux.

- Added `glog status` and a live Status detail view with branch/upstream
  information, clean-tree state, expandable conflict/staged/unstaged/untracked
  sections, and lazily loaded inline patches. Watch mode has one Working tree
  item that opens Status, including when clean; its Log summary always shows
  Clean or counts of changed and untracked files. Commits open Show. Left/Right
  navigates between Working tree and commits, with Shift-Left/Right for panning
  long Status lines. File statistics always show green additions and red deletions.
  Live refreshes reuse unchanged patches and file statistics, invalidating them
  when effective Git attributes change. Tracked statistics are fetched in batches.
  Status uses consistent rename detection for file entries, patches, and statistics
  even when Git's status and diff rename settings disagree. Non-UTF-8 filenames
  retain distinct patches, statistics, and folding state.
  Repository paths retain non-UTF-8 bytes and trailing newlines when opening Status.
  Unreadable untracked files show individual errors while other entries keep refreshing.
  Dirty submodules can be expanded into summaries of their live staged, unstaged,
  and untracked changes, like submodules in Show, with nested file patches
  expanding individually. Diff submodule summaries retain the
  dirty indicator alongside the commit comparison.
  Untracked statistics stream file contents without
  generating patches or invoking delta. Status shares Show’s default folding rules and
  `s` summary-mode setting, restoring the patch reading line, including inside
  expanded dirty submodules, when toggled back. Enter/z can fold any file
  from its statistics line, retaining that choice across live refreshes.

- Added expandable file summaries with `glog show --stat`, `glog diff --stat`,
  and the Show `s` toggle, including combined merge diffs. Enter/z expands
  individual patches beneath their summaries, search reveals matching loaded
  patches, and switching back to the
  patch restores the reading line. Non-UTF-8 filenames retain distinct file
  identities and default lockfile folding in Show and Diff, including when
  Git's `core.quotePath` setting is disabled. Show, Diff, and Status display
  filenames with Git-style escapes for control characters, backslashes, and
  non-UTF-8 bytes, so distinct names look distinct.

### Changed

- Rendered Git notes headings in bold in Show, keeping note bodies plain.

- Limited the Working tree Log item to watch sessions. Ordinary Log now loads
  committed history only, without inspecting working-tree changes. Direct
  `glog diff` and `glog diff --cached` remain available without watch mode.

- Made `glog diff` and `glog diff --cached` standalone views, like revision
  comparisons: they show the command as a context header and no longer switch
  to Log. Use `glog --watch` or `glog status` to move between working-tree
  changes and history.

### Fixed

- Kept search from expanding untracked files in `glog diff` whose contents are
  not loaded yet, which showed an internal placeholder line. Matching their
  header now selects the file.

- Listed untracked files from the whole repository when running `glog diff`
  from a subdirectory, labeling them by repository-relative path like tracked
  changes, and refreshed watch sessions when those files change.

- Expanded untracked files with non-UTF-8 names in `glog diff`, instead of
  failing to find them, keeping similarly named files distinct.

- Preserved non-UTF-8 untracked filenames when fingerprinting watch sessions,
  preventing startup failures on filesystems that support these names.

- Explained why untracked nested repositories in `glog diff` have no patch
  when expanded, instead of removing their section.

- Preserved reading position and expanded files when watch mode refreshes,
  keeping the selected commit selected and following surviving lines in changed
  working-tree patches. Log keeps its scroll position, so changed history
  visibly moves, and scrolls only to keep the selected commit on screen.

## 0.2.1 - 2026-09-15

### Added

- Added `Ctrl-L` to redraw the screen, including while searching or viewing help.

### Fixed

- Kept the Show viewport steady when the next or previous search match is
  already visible, scrolling only enough to reveal off-screen matches,
  accounting for wrapped lines and revealing matches in their continuations.
  Made `G`/End reach the final wrapped screen row.
- Highlighted the full Show cursor row with a lighter background, brightening
  existing diff backgrounds while preserving search highlight colors and
  following wrapped cursor rows.
- Recognized `Co-authored-by: Codex <noreply@openai.com>` as a Codex contribution.
- Made Log search match full commit hashes and longer abbreviations, including
  when hashes are hidden from the displayed rows.

## 0.2.0 - 2026-09-14

### Added

- Added compact collaborator badges beside the Log author: `꩜` for Codex,
  terracotta `❋` for Claude Code, and gray `+N` for multiple or unrecognized coauthors,
  based on deduplicated `Co-authored-by` trailers and following the author toggle.

- Added configurable, colored Log rows with `--pretty=format:...`, `--format`,
  and Git date formatting, plus `a`/`d`/`r`/`x`/`s` keys to toggle author,
  date, refs, hash, and subject together with their associated punctuation.
  Dates default to local `YYYY-MM-DD HH:MM`, respecting Git's `log.date`
  setting and explicit date options. Dates, authors, and collaborator badges
  are visible by default; `--oneline` keeps the compact hash/refs/subject view.
  Display-only options, including date formatting, preserve working-tree entries.
  Multiline Git dates are rejected explicitly instead of hiding commits.

- Added search history recall with Up/Down while entering `/` or `?` searches,
  allowing previous queries to be edited and reused across Log and Show.

- Added `glog diff` and `glog diff --cached` to open unstaged or staged changes
  directly, exiting successfully when the requested changes are empty.
- Added `glog show [commit] [-- pathspec...]` to open directly in Show, with
  history loaded when navigating, pathspecs applied to both committed and
  working-tree patches, and `glog log` as an explicit Log command.

## 0.1.3 - 2026-09-10

### Fixed

- Made folded files in the last screenful of Show keyboard-accessible by adding
  a visible cursor independent of the scroll position.
- Made mouse-wheel scrolling in Show move the viewport immediately while keeping
  the cursor visible.
- Made Show page-navigation keys scroll the viewport by the visible page height.

## 0.1.2 - 2026-09-06

### Fixed

- Made watch mode fingerprint untracked files from metadata instead of rereading
  their complete contents every second.
- Prevented unstaged views with thousands of untracked files from appearing to
  hang by folding each file individually and loading and formatting its patch
  only when expanded.

## 0.1.1 - 2026-09-06

### Fixed

- Prevented large diffs formatted by delta from hanging when delta's output
  exceeded the operating system pipe buffer.

### Documentation

- Documented the `glog` alias conflict in Oh My Zsh's optional Git plugin and
  how to invoke or unalias the installed executable.

## 0.1.0 - 2026-09-03

- Initial release of the interactive `git log` and `git show` browser.

[Unreleased]: https://github.com/yairchu/glog/compare/v1.10.0...HEAD
[1.10.0]: https://github.com/yairchu/glog/compare/v1.9.0...v1.10.0
[1.9.0]: https://github.com/yairchu/glog/compare/v1.8.0...v1.9.0
[1.8.0]: https://github.com/yairchu/glog/compare/v1.7.0...v1.8.0
[1.7.0]: https://github.com/yairchu/glog/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/yairchu/glog/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/yairchu/glog/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/yairchu/glog/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/yairchu/glog/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/yairchu/glog/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/yairchu/glog/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/yairchu/glog/compare/v0.12.3...v1.0.0
[0.12.3]: https://github.com/yairchu/glog/compare/v0.12.2...v0.12.3
[0.12.2]: https://github.com/yairchu/glog/compare/v0.12.1...v0.12.2
[0.12.1]: https://github.com/yairchu/glog/compare/v0.12.0...v0.12.1
[0.12.0]: https://github.com/yairchu/glog/compare/v0.11.3...v0.12.0
[0.11.3]: https://github.com/yairchu/glog/compare/v0.11.2...v0.11.3
[0.11.2]: https://github.com/yairchu/glog/compare/v0.11.1...v0.11.2
[0.11.1]: https://github.com/yairchu/glog/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/yairchu/glog/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/yairchu/glog/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/yairchu/glog/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/yairchu/glog/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/yairchu/glog/compare/v0.7.2...v0.8.0
[0.7.2]: https://github.com/yairchu/glog/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/yairchu/glog/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/yairchu/glog/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/yairchu/glog/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/yairchu/glog/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/yairchu/glog/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/yairchu/glog/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/yairchu/glog/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/yairchu/glog/compare/v0.3.2...v0.4.0
[0.3.2]: https://github.com/yairchu/glog/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/yairchu/glog/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/yairchu/glog/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/yairchu/glog/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/yairchu/glog/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/yairchu/glog/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/yairchu/glog/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/yairchu/glog/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/yairchu/glog/releases/tag/v0.1.0

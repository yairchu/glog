# glog

`glog` — an interactive browser for Git history and working-tree changes.

It is a small, strictly read-only terminal UI for exploring Git history. Git remains responsible for revision parsing, pathspecs, traversal, decorations, and patch generation; `glog` adds selection, scrolling, search, and Log and detail views.

With no arguments, `glog` shows committed history, loaded once, without inspecting working-tree changes. Use `glog --watch` for a live view: a single `Working tree` item appears ahead of `HEAD`. Open it to inspect grouped staged, unstaged, untracked, and conflicting files. The item remains available as `Working tree · clean` when there are no changes.

## Install and run

Requires the latest stable Rust toolchain and an installed `git` executable.

```bash
cargo build --release
./target/release/glog
```

Or install from a checkout with `cargo install --path .`.

Install the `glog-tui` package from crates.io; the executable is named `glog`:

```bash
cargo install glog-tui
```

Use `glog --help` for an overview, `glog <command> --help` for command details,
and `glog --version` to print the installed version.

### Oh My Zsh

Oh My Zsh's optional `git` plugin defines `glog` as an alias for
`git log --oneline --decorate --graph`. A shell alias takes precedence over the
installed executable, so affected users may appear to get the old command after
installing glog. Check with:

```zsh
type -a glog
```

Run glog once without expanding the alias using `\glog`. To make glog the
default permanently, add `unalias glog` to `~/.zshrc` after Oh My Zsh is
loaded:

```zsh
source $ZSH/oh-my-zsh.sh
unalias glog
```

Restart the shell or run `source ~/.zshrc`. This also allows glog's Zsh
completion adapter to take effect.

### Zsh completion

The included completion adapter reuses Zsh's `git log` completer, including branches, tags, revisions, paths, and Git log options. Explicit `log`, `show`,
`diff`, `range-diff`, `grep`, `reflog`, `blame`, and `stash` commands select the corresponding Git completer. From a checkout, install it with:

```zsh
mkdir -p ~/.cargo/share/zsh/site-functions
cp completions/_glog ~/.cargo/share/zsh/site-functions/_glog
```

Add the completion directory before `compinit` in `~/.zshrc`:

```zsh
fpath=(~/.cargo/share/zsh/site-functions $fpath)
autoload -Uz compinit
compinit
```

Restart Zsh or run those three lines in the current shell. `glog ma<Tab>` should then complete branch names just like `git log ma<Tab>`.

Arguments are passed through to `git log`, including revision ranges, traversal options, filters, and pathspecs:

```bash
glog
glog A...B
glog --all
glog --first-parent main
glog --since="2 weeks ago"
glog main -- src/
```

Log, Branches, Reflog, and Stashes print as plain text when piped or redirected,
as in `glog -n 20 > log.txt`. Use `glog --no-pager` to print them in the terminal:

```bash
glog --no-pager -n 20
glog --no-pager branch
```

Press `V` to switch between Status and Log, Branches, Stashes, Reflog, and
Files. Each view keeps your place, so you can check branches and return to your
review.
The last three commands typed at the `:` prompt are listed there too, until
Escape closes them.

### Branches

Run `glog branch` to browse local branches as a graph of branch tips and
their shared ancestors, alongside the remote default branch such as
`origin/main`. Enter or click a branch to see its commits since the shared
ancestor; Backspace or Escape returns to the graph.
Use `glog branch --watch`, or press `W` in the picker, to refresh it as you
clean up branches in another terminal. `W` toggles watching off again.
After quitting, the full branch graph stays in the terminal so you can copy branch names.

With GitHub CLI (`gh`) authenticated, PR badges show each branch's PR number and
state. Click a badge or press `e` to open its PR on GitHub.

Branches also summarize equivalent patches on other shown branches, recognizing
rebased or cherry-picked changes without counting shared ancestry.

Press `r` or click **Range-diff with origin/…** to compare a branch with its
stored remote counterpart. Each side uses its own resolved branching point;
Escape or Backspace returns to Branches. In Log, the `.` menu offers it at a
branch's tip and where the branch leaves the history.

Press `.` or right-click a branch for a menu of its actions. Press `y` to copy
its name.

### Folding merge histories

In Log, select a merge and press `z` to collapse or expand the commits it brought
in. From a commit inside a merged branch, `z` collapses its innermost enclosing
merge and selects that merge if the original commit becomes hidden. On the log's
first-parent trunk, `z` only acts on merge commits. Enter still opens the merge's
Show view. A collapsed merge displays a `▶` and the number of folded commits;
its first-parent history remains visible.
Commits that another shown branch still reaches stay visible, so a merge whose
branch continued past it may have nothing to fold and shows no marker.
Nested merges can be folded independently. Press `Z` to fold all merge histories,
or expand them when all are folded. If folding hides the selected commit, selection
moves to its containing merge.

Start with merges folded using:

```bash
glog --fold-merges
glog --watch --fold-merges
glog --fold-merges --all
```

Navigation skips folded commits, including Shift-Left/Right in Show. Searching Log
still searches the full loaded history and expands folds containing a match.
Watch refreshes preserve fold choices and the selected commit; new merges start
folded when `--fold-merges` is enabled. The graph is redrawn around hidden commits.
Folding respects the loaded revision, path, and count filters: it does not fetch
or load excluded commits. In particular, `--first-parent` omits side history,
so use `--fold-merges` instead when you want to expand that history later.
When a filter such as `--grep` omits commits, glog reads how the loaded commits
connect through them, without loading them, before it hides anything. Until
then, a merge whose side branch starts in omitted history shows no `▼`, though
`z` still folds it. `Z` and `--fold-merges` read this ancestry only when some
merge's side branch was loaded, so under `--first-parent` they stop without
walking the side history.

### Show and Diff

Open directly in Show with `glog show`, optionally naming a commit (hash, branch,
tag, or revision expression):

```bash
glog show                 # HEAD, even with a dirty working tree
glog show --stat main~3    # expandable file summary
glog show v0.1.0 -- src/
glog log show             # log for a branch named "show"
glog log --all
glog status               # live working-tree overview
```

Show accepts one commit and optional pathspecs after `--`. Pathspecs filter both
the patches and the Log history. Show initially opens the requested commit even
if it has no matching changes; switching to Log selects the latest matching
commit. With an explicit commit, history remains rooted at that commit. With no
commit argument, Log shows committed history and keeps HEAD selected. History
loads on first switching to Log with `Escape` (or cycling tabs) or navigating
with the arrow keys; `q` quits directly. The existing folding, search, and file
navigation work as usual. `glog log` explicitly selects Log mode and otherwise accepts the same
arguments as the shorthand `glog` invocation.

To read a complete text file at a revision, use `glog show REV:path`:

```bash
glog show HEAD:src/main.rs
glog show v0.4.0:src/main.rs
```

This opens a file view with line numbers and syntax highlighting, without
computing blame. Configured Git textconv filters are honored, including for
binary files that convert to text. Press `B` to turn the view into a
[blame](#blame) and back; attribution loads then and is reused. The view keeps
the original revision even if a branch moves while it is open.

To read a file as it is on disk, type its path at the `:` prompt, such as
`:src/main.rs` or `:src/main.rs:120`. A symlink shows where it points; press
Enter to open its target.

Paths are relative to the repository root; use `REV:./file` or `REV:../file`
for paths relative to the current directory. `REV:path` reads the entire file,
while `REV -- path` shows its changes in that commit.

Open working-tree changes or revision comparisons directly in Show:

```bash
glog diff                 # unstaged changes, including untracked files
glog diff --cached        # staged changes
glog diff --cached --stat # staged file summary
glog diff A..             # A to HEAD
glog diff ..A             # HEAD to A
glog diff A..B            # A to B (also: glog diff A B)
glog diff A...B           # merge base of A and B to B
glog diff A               # A to the working tree
glog diff --cached A      # A to the index
glog diff A..B --stat -- src/ # comparison summary limited to src/
glog log diff             # log for a branch named "diff"
```

Revision comparisons follow Git’s diff semantics; omitted range endpoints use
HEAD. Use `-- pathspec...` to limit any diff to selected paths; as with
`git diff`, the `--` may be omitted when the paths exist. Only plain
`glog diff` (optionally with path filters) includes untracked files.

If the requested changes are empty, glog prints a brief message and exits
successfully without opening the terminal UI. Every `diff` opens a standalone
view with the command shown as a context header, without tabs or
adjacent-commit navigation; use `glog --watch` or `glog status` to move between
working-tree changes and history.
The `diff` commands work without watch mode. Changes are read when opened and
untracked-file contents are read when expanded; this is not a session-wide
snapshot and does not refresh automatically. The `diff` command accepts only
the optional `--cached` and `--stat` flags.

Use `--stat` with `show` or `diff` to start with the commit message (if any)
and compact per-file summaries showing additions and deletions. Each file starts
collapsed; `Enter`/`z` expands its patch beneath the summary and collapses it again.
Binary files are labeled, and lazy untracked files show “contents not loaded”
until expanded. Search reveals matches inside collapsed patches already loaded.

Committed submodule pointer changes start collapsed, showing the old and new
commit IDs. Press `Enter`/`z` to load nested file summaries, then expand each file
with the same keys. This uses the recorded commits, independent of the submodule's
checkout, and requires an initialized submodule with both commits available locally.
Missing history is reported without fetching. Dirty working-tree contents and
submodule additions/deletions are not expanded. Combined merge diffs are expandable
when all parents record the same submodule commit.

Status labels submodules with modified or untracked contents as dirty. Press
`Enter`/`z` to expand their live Staged, Unstaged, and Untracked sections, then
expand individual files with the same keys. Nested changes refresh along with
Status, preserving expanded files. Diff summaries retain the dirty indicator;
their expansion still compares the recorded commits.

Merge commits with combined diffs also have expandable summaries; their counts
count each displayed changed line once across all parents.

In Show, press `s` to switch between the file summary and patch views. Collapsing
selects the current file; switching back restores the line you were reading.
This is an interactive presentation option, so the full patch remains available.
The default Show presentation is unchanged, including for large commits.

Use watch mode to refresh the default `HEAD` view when commits, branches, tags,
remote-tracking refs, staged changes, unstaged changes, or untracked files
change:

```bash
glog --watch
```

Press `W` in Log or Show to toggle watching during a session. Revision and
path arguments are preserved when watching a scoped Log; Logs that name no
revision or path also include the `Working tree` item.

### Comparing versions of a branch

Use `glog range-diff` to review how a commit series changed after a rebase
or rewrite:

```bash
glog range-diff main topic@{1} topic      # since topic's last update, such as a rebase
glog range-diff main origin/topic topic   # since topic was pushed
```

At the `:` prompt, Tab after `range-diff` suggests comparing the current
branch to what it was before its latest rebases, amends, and resets.

Click a commit, or press Enter on it or its changes, to show it. Clicking the
old hash shows the old version, which the `.` menu also offers. Escape or
Backspace returns to the comparison. Press `z` to fold a commit's changes, or
`Z` to fold them all for an overview, and `Shift-←/→` to move between commits.

Scroll Git's colored comparison with the mouse wheel or paging keys, and
search with `/` or `?`. Git's other range-diff forms and options work too.

### Browsing tracked files

Run `glog ls-files` or type `:ls-files` to browse tracked files. Add a pathspec,
such as `glog ls-files -- src/`, to narrow the list. Search paths with `/`,
open a file with Enter, or press `B` for Blame or `e` to edit. Press `H` for the
history of a file or folder, or `.` or right-click for a menu of these actions.
Press `y` to copy the path.
Add `--watch`, or press `W`, to update the list as files are added and removed.

### Searching files

Use `glog grep` to browse matching lines. The full path appears beside its
first match, with later matches aligned below:

```bash
glog grep -i needle
glog grep -F needle HEAD -- src/
```

Click a path to focus it, then click it again or press `z` to fold the file or
folder. Use `Z` to fold or expand all; Left/Right choose which folder in the
path to fold. Enter opens the file at a match, `B` opens it in [Blame](#blame),
and Backspace returns to the results. Press `H` for the history of a file or
folder, or `.` or right-click for a menu of the row's actions, including copying
its path with the line number. Press `t` to hide the selected file's extension,
`T` to clear filters, or click the extension buttons. `/` and `?` search within
the results, including inside folds.

Search GitHub with `glog gh search code needle --repo owner/repo`, using your
GitHub CLI authentication. Results group by repository, folder, and file.
Enter opens a remote file without a checkout; `e` opens the result or selected
file line on GitHub. Escape or Backspace returns to the results.

## Reflog

Browse the local history of ref updates:

```bash
glog reflog                      # HEAD updates
glog reflog main                 # updates to a branch
glog reflog --all                # entries from all available reflogs
glog reflog -n 50 --date=relative
```

Each row shows the commit hash, ref-update time, person who updated the ref,
and action (such as commit, checkout, or reset). Ref names appear only when
the results contain multiple refs. The time is when the ref was updated, not
the commit's author or committer date. Dates default to `YYYY-MM-DD HH:MM:SS`
in your local timezone, including seconds to distinguish updates close
together. Git's `log.date` configuration is respected. `--date=STYLE`
overrides the display format.

Enter opens the selected commit. Tab or Escape returns to the reflog, and
Shift-Left/Right in Show moves between reflog entries. Search matches the displayed
event text or commit hash. Repeated visits to the same commit remain separate
entries. Finished or aborted rebases start folded at their final entry.
Consecutive rebases of the same branch also fold into a chain when their
targets advance along an ancestry path. At the chain's newest entry, `z`
cycles through individual rebases, the newest rebase's steps, and the folded
chain. Older rebases expand independently.
Consecutive amendments start folded at their newest version, including the
adjacent original commit when available. Press `z` to expand or fold either
group; search reveals matching entries. This view is read-only and loaded
once; Log's ancestry graph, merge folds, type filters, field toggles, and
watch mode do not apply.

Reflogs belong to the local repository and may have expired entries. They show
the retained update history, not a complete record of activity on other clones.

## Blame

See which commit last changed each line of a file:

```bash
glog blame src/main.rs           # the working tree version
glog blame v1.0 -- src/main.rs   # the file as of a revision
glog blame -L 120 src/main.rs    # open at line 120
```

Each run of lines from the same commit starts with its hash, author date, and
author, with the same coauthor badges as Log; the first line on screen names
its commit too. As in Log, `x`, `d`, and `a` hide or show the hash, date, and
author columns, leaving more room for code. `B` hides them all, leaving a plain
file view, and shows them again. The code is syntax-highlighted when
[`delta`](#delta-and-color) is available. Dates default to `YYYY-MM-DD` in your local timezone. Git's
`log.date` configuration is respected, and `--date=STYLE` overrides it.

To open a blame, file, or commit linked from GitHub in your local clone, pass
its URL: `glog https://github.com/OWNER/REPO/blame/main/src/main.rs#L120`.

Enter opens the selected line's commit at the blamed file. Tab or Escape
returns to the blame, and Shift-Left/Right move between runs of lines from
different commits, in both views. Lines not committed yet open the working-tree status.

Press `p` to blame the file as it was just before the selected line's commit,
following renames. The parent's version of the line stays at the same height
on screen; for a line the commit added, the line before it is selected.
`Backspace` returns to the previous blame, as many steps back as you went.
Press `H` for the file's history, or `.` or right-click a line for a menu of
these actions.
Git's `blame.ignoreRevsFile` configuration applies.

## Stashes

Browse saved work and inspect its changes:

```bash
glog stash                      # browse the stash list
glog stash list -n 10            # the ten newest entries
glog stash show                  # open the latest stash
glog stash show 1                # open stash@{1}
glog stash show --stat 'stash@{2}'
```

Each row shows the stash selector, date, author, and message. `a` and `d` toggle
the author and date columns. Enter opens separate staged, unstaged, and
saved untracked patches, preserving staged content even when it was later
overwritten in the working tree. Shift-Left/Right
move between stashes in either view; Tab or Escape returns to the list.
Search, file folding, and `s` for the file summary work as in Show.

`stash list --date=STYLE` overrides Git's `log.date` setting. `stash show`
also accepts a stash commit hash. Browsing loads a snapshot of the stash list;
it never creates, applies, or drops stashes. Opening a stash requires Git 2.32
or later.

## Working-tree status

`glog status` opens the live **Status** view directly. It shows the current branch,
upstream ahead/behind counts when available, and a clean-tree message or
expandable **Staged**, **Unstaged**, and **Untracked** sections. **Conflicts**
appear first when present. Renames show both paths; files with staged and
unstaged edits appear in both sections. It also works before the first commit
and in detached HEAD state.

Sections and patches start open, while untracked files start folded.
`Enter`/`z` toggles sections and individual files. Use Up/Down or j/k,
Page Up/Down, Home/End (or `g`/`G`, `<`/`>`), and the mouse to navigate. Shift-Left/Right navigates
history, just like Show: Shift-Right opens the newest commit, and Shift-Left from
that commit returns to Working tree. Left/Right pan long lines in Status.
Status refreshes once per second while visible, preserving expanded files and
the reading position where possible. File statistics always show additions in
green and deletions in red. Press `s` to switch between patches and collapsed
summaries; Enter/z expands a summary, and toggling back restores the reading
line. Summary mode carries between Status and Show.
Press `A` to blame a file or patch line, `H` for a file's history, or `.` or
right-click for a menu of the row's actions. Press `y` to copy its path.
Everything remains read-only: staging, unstaging, and conflict resolution happen
outside glog. Status currently accepts no command-line options.

Log and its detail view are the two navigation tabs. Opening a commit shows
**Show**; opening **Working tree** shows **Status**. `Tab` switches between Log
and the selected item's detail view, and `Escape` returns to Log. Both tabs are
clickable. `glog status` starts a watch session; returning to Log selects the
Working tree item. Ordinary `glog` remains committed-history-only.
Use `glog log status` to browse a branch named `status`.

## Log row format

Choose a Git-style format without requiring aligned columns:

```bash
glog --pretty=format:"%h %ad %an %s" --date=short
glog --format="%h [%ad] (%an) %s" --date=relative
glog --oneline
```

Supported placeholders are `%h` (short hash), `%H` (full hash), `%ad` (author
date), `%an` (author name), `%ae` (author email), `%d` (refs with parentheses),
`%D` (bare refs), `%s` (subject), and `%%` (literal percent). `--pretty` and
`--format` accept either `=VALUE` or a separate value, with optional `format:`
or `tformat:` prefixes. Other placeholders, named presets other than `oneline`,
and multiline formats are rejected. Git handles `--date`, including
`--date=format:...`; choose a date format that fits on one line. Dates containing
newlines or carriage returns are rejected with an error, including those from
Git's `log.date` setting; use `--date=short` to override that setting in Log.

Dates default to `YYYY-MM-DD HH:MM` in your local timezone, without seconds
or a timezone suffix. An explicit `--date` (or `--relative-date`) takes
precedence over Git's `log.date` setting, which takes precedence over glog's
fallback (`format-local:%Y-%m-%d %H:%M`).

In Log, press `a`, `d`, `r`, `x`, or `s` to toggle author, date, refs, hash, or
subject. Fields keep their position, punctuation, and color when restored.
For example, hiding author changes `%h [%ad] (%an) %s` into `%h [%ad] %s`.
All occurrences of the toggled field change together, including both author
name and email. A field absent from a custom format is inserted before the
subject, or at the end if there is no subject.

Literal labels, opening punctuation, and spaces before a placeholder belong
to that field; closing brackets/quotes and immediately following punctuation
belong to the preceding field. A final literal belongs to the last field.
Use wrappers around individual fields, such as ` (author: %an)` or ` [%ad]`,
for predictable toggling. Empty fields also omit their punctuation.

The default layout shows hash, date, author (with collaborator badges), refs,
and subject. Press `d` or `a` to hide date or author, or use `--oneline` for
the compact hash/refs/subject view. Hashes are yellow, dates gray, authors cyan, and refs
green. Search follows the currently rendered fields. Toggles last for the
session and survive switching views and watch refreshes. Synthetic working-tree
entries retain their identifying hash and subject regardless of format.

A collaborator badge appears once after the last visible author name/email field.
A single coauthor uses `꩜` for Codex in the terminal foreground color, `❋` for
Claude Code in warm terracotta, `✦` for Gemini in blue, or a gray `1` for an
unrecognized coauthor.
Two or more coauthors always use a gray total count. The badge has a medium gray
`+` separator: `Alice+❋`, `Alice+1`, or
`Alice+2`. The separator has its own color, independent of the icon or count.
They are static and follow the author toggle. Credits come only from
`Co-authored-by` trailers: `codex@openai.com` and `noreply@openai.com` identify
Codex; `noreply@anthropic.com` identifies Claude Code, including model-specific
names. Gemini CLI and Gemini Code Assist's known coauthor emails identify Gemini.
Other identities use the generic badge. Emails are deduplicated without regard
to case, and the primary author is excluded. Full credits remain in Show, where
recognized agent trailers carry the same icons before their names.

## Commit filters

Log can hide commits by Conventional Commit type, merge commits, or both.
Start with filters enabled:

```bash
glog --hide-types=test,refactor,docs
glog --hide-merges
glog --watch --hide-types=test,chore --hide-merges
```

`--hide-types TYPES` also works, and repeated `--hide-types` options combine.
Type matching is case-insensitive. These are reversible view filters: use the
top-bar buttons, `t`, `M`, or `T` to change them after launch. Revision and
path arguments still select which history Git loads.

### Commit types

In Log, press `t` or click **[t hide TYPE]** in the top bar to hide the
selected commit's type. For example, on `test(failing): reproduce crash`, this
hides `test` commits except those labelled with refs (branches, remote
branches, tags, or `HEAD`) and branch points where shown branches fork, which
stay visible as context. Branch points include connections through
intermediate commits omitted by Git. Merges whose merged commits are all hidden
are hidden too, unless their own subjects have a shown type.
Scopes and breaking-change markers (`feat!:`,
`feat(api)!:`) are supported, as are custom types and issue-number
extensions such as `test #234(failing):`, `docs #290(manual):`, and
`fix #233 #234:`.

Aliases share one filter: `doc`/`docs` → `docs`, `tests`/`test` → `test`, and
`feature`/`feat` → `feat`. Buttons and `--hide-types` use these canonical
names; commit subjects keep their original spelling. Other custom types stay
separate. Only the subject is examined, so untyped commits and the working-tree
entry remain visible.

### Merge commits

Press `M` or click **[M hide merges]** to hide all merge commits, regardless of
their subjects. The button appears when a merge is selected or while the filter
is enabled; `M` works anywhere in Log. The merges' branch commits stay visible.
Press `M` again or click **[M show merges]** to restore merges while keeping
type filters. This differs from `Z` / `z`, which fold the branch history
beneath merge commits; existing merge folds stay folded.

### Behavior

While any filter is active, the top bar shows **Hiding N commits** and a button
for each hidden type. Click a type to restore it, or press `T` / click
**[T show all]** to clear both type and merge filters. The count includes
matching commits inside merge folds, and commits matching both filters count
once. The controls stay on one line; `t`, `M`, and `T` work even when the
terminal is too narrow to show the buttons.

Filters last for the current session and survive watch refreshes. Navigation
and Log search skip hidden commits. A folded merge stays shown even when a
filter matches it, since it stands in for its hidden history; expanding it
applies the filter.

Hidden merges keep their graph lines so branch structure stays visible; these
graph-only rows cannot be selected. Other hidden commits are omitted entirely,
so graph edges may span them.

## Keys

| Key | Log | Show |
| --- | --- | --- |
| `Tab` | open selected item | return to Log |
| `Escape` | — | return to Log |
| `↑` / `k`, `↓` / `j` | select commit | move patch cursor |
| `Page Up`, `Page Down` / `Space` / `f` | move by page | scroll by page |
| `b` | move up by page | scroll up by page |
| `B` | — | blame the selected line; deleted lines use the parent version |
| `F` | — | open the committed file at the selected line without blame columns |
| `.` / right-click | open a menu of the commit's actions and the branches leaving there | open a menu of the selected row's actions |
| `y` | copy the commit's hash | copy the commit's hash |
| `H` | — | history of the selected file or folder, up to the shown commit |
| `Backspace` | return to the previous view | return to the previous view |
| `a`, `d`, `r`, `x`, `s` | toggle author/date/refs/hash/subject | — |
| `Shift-←`, `Shift-→` | select previous/newer or next/older commit | previous/newer or next/older commit |
| `[`, `]` | — | previous/next changed file |
| `+`, `-` | — | show more/fewer context lines |
| `←`, `→` | — | choose an inline folder or file in summaries |
| `Enter` | open selected commit | expand/fold current folded file |
| `z` | expand/fold selected merge history | expand/fold current folded file |
| `e` | — | open working file at the selected line in your editor |
| `O` | open commit on GitHub | open commit on GitHub at the selected file/line |
| `W` | toggle watch | toggle watch for the current Log |
| `Z` | expand/fold all merge histories | — |
| `M` | hide/show merge commits | — |
| `t`, `T` | hide selected commit type / clear filters | hide focused file category or folder / clear filters |
| `s` | toggle subject | toggle file summary / patch |
| `g` / `<` / `Home`, `G` / `>` / `End` | first/last commit | top/bottom |
| `/`, `?`, `n`, `N` | search forward/backward; repeat/opposite | search forward/backward; repeat/opposite |
| `h` | toggle key help | toggle key help |
| `Ctrl-L` | redraw the screen | redraw the screen |
| header click | switch tabs | switch tabs |
| log-row click | select; click again or double-click to open | — |
| mouse wheel | move selection | scroll patch |
| `q`, `Ctrl-C` | quit | quit |

These are the default keys. To change one, press `h`, select it with the
arrows, press `Enter`, and then the new key. `?` explains what the selected
action does. Changes are saved in `~/.config/glog/keys.json`, or
`%APPDATA%\glog\keys.json` on Windows.

Searches ignore case unless the pattern has an uppercase letter. While
entering a `/` or `?` search, press Ctrl-R to use a regular expression, `↑` to
recall earlier searches for editing, and `↓` to move forward again. Moving past
the newest search restores what you were typing. Search history is shared between Log and Show for the
current session; only submitted, nonempty queries are saved.

Log annotates `fixup!`, `squash!`, and `amend!` subjects with the target's hash
when they name an older commit in the loaded history the way autosquash does:
by its subject, a hash or other revision, or a subject prefix.
Selecting either commit highlights the related hashes. Click the target hash to
jump to it, opening folds and temporarily clearing filters that hide it;
Backspace returns to the fixup and restores those filters.
Several matching commits are marked ambiguous; targets outside the loaded
history are marked missing.

The selected Log commit is the one displayed by Show. Show output is loaded lazily and a small cache keeps recently viewed patches.

Show highlights the current patch row. Navigation and search move this cursor,
and `Enter`/`z` acts on the file beneath it even when the cursor is in the last
screenful.

After opening Blame with `B`, press `Escape` or `Backspace` to return to the
review position. Each key first steps back through any parent blame views.

Press `e` in Show, Diff, or Status to open the working file in `$VISUAL`
(falling back to `$EDITOR`). Selecting a patch line opens that position;
staged and historical positions are adjusted for subsequent edits. Deleted
lines use the nearest surviving line. Use `EDITOR=code` for VS Code or
`EDITOR=xed` for Xcode on macOS. Add `--wait` to return to glog after closing
the file.

Use the header's file filters in Show and Diff to hide extensions, Go tests
(`*_test.go`), or lockfiles, which start hidden. Press `t` to hide the selected
file's category and `T` to show all files. Summary totals count only visible files, and filters persist
while browsing commits. The `.go` filter includes all Go files; Go tests can
also be hidden separately. Summary paths use Grep's compact folder controls:
click a folder component to focus it, then click again to fold its files into
one aggregate row, or use Left/Right and Enter/z. Expanded folders add no
rows. Press `t` on a focused folder to hide its subtree; folding keeps it in totals.

New untracked files start folded individually, keeping large generated
trees navigable while allowing each file to be expanded independently. Their
contents are loaded and formatted only when expanded, so repositories with
many untracked artifacts still open quickly.

## Inline image previews

Binary PNG, JPEG, GIF, BMP, ICO, and WebP changes show labeled Before/After
previews inside expanded diffs in Show, Diff, and Status. Added files show only
After; deleted files show only Before. Merge commits show each parent's image
and the result. Previews scroll and fold with the patch,
preserve aspect ratio, and load in the background when visible. Animated images
show a still frame. Corrupt, unsupported, or oversized images keep the binary
notice and show an unavailable-preview message.

Previews use the Kitty graphics protocol's Unicode placeholders. They are
enabled automatically in Kitty and Ghostty outside tmux. Other terminals keep
the ordinary binary-file notice. To explicitly enable or disable previews:

```bash
GLOG_IMAGES=kitty glog diff
GLOG_IMAGES=off glog
```

For tmux, explicitly enable previews and enable tmux's `allow-passthrough`
setting; both tmux and the outer terminal must support Unicode placeholders.
Previews occupy up to 64 columns and 12 rows per image. Files larger than 16 MiB
or images exceeding 16 million pixels / 8192 pixels on either axis are skipped.
SVG rendering and pixel-difference overlays are not currently supported.

## Delta and color

Patches distinguish moved code blocks with zebra colors by default. Your Git
`diff.colorMoved` and `diff.colorMovedWS` preferences take precedence.

`glog` automatically tries [`delta`](https://github.com/dandavison/delta) when it is on `PATH`. Delta is run with paging disabled; if it is absent or fails, ordinary colored `git show` output is used. Blame also uses delta to syntax-highlight the file, in the same theme as Show, and shows plain text without it. ANSI colors from either program are rendered in the TUI.

Set `GLOG_DELTA=0` to always use plain Git output:

```bash
GLOG_DELTA=0 glog --all
```

`glog` never invokes commands that modify repository state.

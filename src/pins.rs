//! Revisions that build manifests pin Git dependencies to, such as `commit:`
//! in stack.yaml or `GIT_TAG` in CMake. Self-contained, so it can become a
//! crate of its own.
//!
//! Each format has a small purpose-built reader rather than a full parser:
//! only the dependency entries matter, and their exact text positions are
//! what callers need.

use std::{collections::HashMap, ops::Range};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    /// The repository URL, with shorthands such as `gh:owner/repo` expanded.
    pub repository: String,
    /// The commit or tag to check out.
    pub revision: String,
    /// The dependency's name in the manifest, which tells apart entries of
    /// one repository. None where the format names none.
    pub name: Option<String>,
    /// The Cargo table containing the dependency.
    table: Option<String>,
    /// The zero-based line holding the revision's text.
    pub line: usize,
    /// The byte range of the revision's text within its line. Shorthands such
    /// as CPM's `VERSION 1.2` for tag `v1.2` cover the written text.
    pub columns: Range<usize>,
}

/// A dependency whose pinned revision differs between two versions of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub old: Pin,
    pub new: Pin,
}

#[derive(Clone, Copy)]
enum Format {
    Stack,
    CMake,
    CargoManifest,
    CargoLock,
    FlakeLock,
}

fn format(path: &str) -> Option<Format> {
    let name = path.rsplit('/').next().unwrap_or(path);
    Some(match name {
        "CMakeLists.txt" => Format::CMake,
        "Cargo.toml" => Format::CargoManifest,
        "Cargo.lock" => Format::CargoLock,
        "flake.lock" => Format::FlakeLock,
        _ if name.ends_with(".cmake") => Format::CMake,
        _ if name.starts_with("stack") && name.ends_with(".yaml") => Format::Stack,
        _ => return None,
    })
}

/// Whether `path`, separated by `/`, names a supported manifest.
pub fn supports(path: &str) -> bool {
    format(path).is_some()
}

/// The dependency pins in `text`, the contents of the manifest at `path`.
pub fn pins(path: &str, text: &str) -> Vec<Pin> {
    let Some(format) = format(path) else {
        return Vec::new();
    };
    let pins = match format {
        Format::Stack => stack(text),
        Format::CMake => cmake(text),
        Format::CargoManifest => cargo_manifest(text),
        Format::CargoLock => cargo_lock(text),
        Format::FlakeLock => flake_lock(text),
    };
    // Revisions computed at build time cannot be compared.
    pins.into_iter()
        .filter(|pin| !pin.revision.is_empty() && !pin.revision.contains('$'))
        .collect()
}

/// The pins of `path` whose revision differs between its `old` and `new`
/// contents. Named pins pair by repository and name, in order.
pub fn changes(path: &str, old: &str, new: &str) -> Vec<Change> {
    let (old, new) = (pins(path, old), pins(path, new));
    if matches!(format(path), Some(Format::Stack)) {
        return stack_changes(old, new);
    }
    let key = |pin: &Pin| {
        (
            repository_key(&pin.repository),
            pin.name.clone(),
            pin.table.clone(),
        )
    };
    let mut old: Vec<_> = old.into_iter().map(Some).collect();
    new.into_iter()
        .filter_map(|new| {
            let wanted = key(&new);
            let old = old
                .iter_mut()
                .find(|old| old.as_ref().is_some_and(|old| key(old) == wanted))?
                .take()?;
            (old.revision != new.revision).then_some(Change { old, new })
        })
        .collect()
}

/// Stack entries can share a repository without a package name. Pair
/// unchanged revisions first, then compare only a single remaining pair.
fn stack_changes(old: Vec<Pin>, new: Vec<Pin>) -> Vec<Change> {
    let mut repositories = HashMap::<_, (Vec<Pin>, Vec<Pin>)>::new();
    for pin in old {
        repositories
            .entry(repository_key(&pin.repository))
            .or_default()
            .0
            .push(pin);
    }
    for pin in new {
        repositories
            .entry(repository_key(&pin.repository))
            .or_default()
            .1
            .push(pin);
    }

    let mut changes = Vec::new();
    for (mut old, mut new) in repositories.into_values() {
        new.retain(|pin| {
            let Some(index) = old.iter().position(|old| old.revision == pin.revision) else {
                return true;
            };
            old.swap_remove(index);
            false
        });
        if old.len() == 1 && new.len() == 1 {
            changes.push(Change {
                old: old.remove(0),
                new: new.remove(0),
            });
        }
    }
    changes.sort_by_key(|change| (change.new.line, change.new.columns.start));
    changes
}

fn repository_key(repository: &str) -> String {
    match github(repository) {
        Some(repository) => repository.to_ascii_lowercase(),
        None => repository.to_owned(),
    }
}

/// The `OWNER/REPO` of a GitHub repository URL.
pub fn github(url: &str) -> Option<String> {
    let url = url.strip_prefix("git+").unwrap_or(url);
    let path = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?.split(':').next()?;
        host.eq_ignore_ascii_case("github.com").then_some(path)?
    } else {
        let (authority, path) = url.split_once(':')?;
        let host = authority.rsplit('@').next()?;
        host.eq_ignore_ascii_case("github.com").then_some(path)?
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    (valid(owner) && valid(repo)).then(|| format!("{owner}/{repo}"))
}

impl Pin {
    fn named(self, name: Option<String>) -> Self {
        Self { name, ..self }
    }
}

/// A value's text and where it was written.
#[derive(Clone, Debug)]
struct Value {
    text: String,
    line: usize,
    columns: Range<usize>,
}

impl Value {
    fn pin(&self, repository: String) -> Pin {
        Pin {
            repository,
            revision: self.text.clone(),
            name: None,
            table: None,
            line: self.line,
            columns: self.columns.clone(),
        }
    }

    /// The pin of the part of this value at `range`, relative to its text.
    fn part(&self, repository: String, range: Range<usize>) -> Pin {
        let start = self.columns.start;
        Pin {
            repository,
            revision: self.text[range.clone()].to_owned(),
            name: None,
            table: None,
            line: self.line,
            columns: start + range.start..start + range.end,
        }
    }
}

/// A scalar starting at byte `start` of `line`, unquoted, ending at an
/// unquoted `terminator` if given.
fn scalar(line: &str, start: usize, number: usize, terminators: &[char]) -> (Value, usize) {
    let rest = &line[start..];
    let skipped = rest.len() - rest.trim_start().len();
    let start = start + skipped;
    let rest = &line[start..];
    let (columns, end) = match rest.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let close = rest[1..].find(quote).map_or(rest.len(), |close| close + 1);
            (
                start + 1..start + close,
                start + (close + 1).min(rest.len()),
            )
        }
        _ => {
            let end = rest.find(terminators).unwrap_or(rest.len());
            let text = rest[..end].trim_end();
            (start..start + text.len(), start + end)
        }
    };
    (
        Value {
            text: line[columns.clone()].to_owned(),
            line: number,
            columns,
        },
        end,
    )
}

/// Each `key SEPARATOR value` in `line` from byte `start`, either one pair
/// or a `{...}` inline table of comma-separated pairs.
fn pairs(line: &str, start: usize, number: usize, separator: char) -> Vec<(String, Value)> {
    let rest = &line[start..];
    let skipped = rest.len() - rest.trim_start().len();
    let mut position = start + skipped;
    let inline = line[position..].starts_with('{');
    if inline {
        position += 1;
    }
    let terminators: &[char] = if inline { &[',', '}'] } else { &[] };
    let mut pairs = Vec::new();
    loop {
        let rest = &line[position..];
        let Some(at) = rest.find(separator) else {
            break;
        };
        // The last word before the separator, past any array value that
        // the scan split at its commas.
        let key = rest[..at]
            .trim_end()
            .rsplit([',', '{', '[', ' ', '\t'])
            .next()
            .unwrap_or_default()
            .trim_matches(['"', '\''])
            .to_owned();
        let (value, end) = scalar(line, position + at + 1, number, terminators);
        pairs.push((key, value));
        if !inline {
            break;
        }
        match line[end..].find([',', '}']) {
            Some(next) if line[end + next..].starts_with(',') => position = end + next + 1,
            _ => break,
        }
    }
    pairs
}

/// The line without a `#` comment that starts it or follows whitespace.
fn without_comment(line: &str) -> &str {
    let end = line
        .char_indices()
        .find(|&(index, c)| {
            c == '#' && (index == 0 || line[..index].ends_with(char::is_whitespace))
        })
        .map_or(line.len(), |(index, _)| index);
    &line[..end]
}

/// Stack's `extra-deps` entries with `git:` or `github:` and `commit:`, or a
/// GitHub archive `url:`.
fn stack(text: &str) -> Vec<Pin> {
    #[derive(Default)]
    struct Entry {
        git: Option<String>,
        commit: Option<Value>,
        url: Option<Value>,
    }
    fn finish(entry: Entry, pins: &mut Vec<Pin>) {
        if let Some((git, commit)) = entry.git.zip(entry.commit) {
            pins.push(commit.pin(git));
        } else if let Some(url) = entry.url {
            // https://github.com/OWNER/REPO/archive/REVISION.tar.gz
            let Some(rest) = url.text.strip_prefix("https://github.com/") else {
                return;
            };
            let mut parts = rest.splitn(4, '/');
            let (Some(owner), Some(repo), Some("archive"), Some(archive)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return;
            };
            let Some(revision) = [".tar.gz", ".zip"]
                .iter()
                .find_map(|extension| archive.strip_suffix(extension))
            else {
                return;
            };
            let start = url.text.len() - archive.len();
            pins.push(url.part(
                format!("https://github.com/{owner}/{repo}"),
                start..start + revision.len(),
            ));
        }
    }
    let mut pins = Vec::new();
    // The indentation of the current entry's dash.
    let mut entry: Option<(usize, Entry)> = None;
    for (number, line) in text.lines().enumerate() {
        let line = without_comment(line);
        let content = line.trim_start();
        if content.is_empty() {
            continue;
        }
        let indent = line.len() - content.len();
        if entry.as_ref().is_some_and(|(dash, _)| indent <= *dash) {
            finish(entry.take().unwrap().1, &mut pins);
        }
        let mut start = indent;
        if entry.is_none() {
            let Some(item) = content.strip_prefix('-') else {
                continue;
            };
            if !(item.is_empty() || item.starts_with(char::is_whitespace)) {
                continue;
            }
            entry = Some((indent, Entry::default()));
            start += 1;
        }
        let fields = &mut entry.as_mut().unwrap().1;
        for (key, value) in pairs(line, start, number, ':') {
            match key.as_str() {
                "git" => fields.git = Some(value.text),
                "github" => fields.git = Some(format!("https://github.com/{}", value.text)),
                "commit" => fields.commit = Some(value),
                "url" => fields.url = Some(value),
                _ => {}
            }
        }
    }
    if let Some((_, entry)) = entry {
        finish(entry, &mut pins);
    }
    pins
}

/// CPM's `CPMAddPackage` and its relatives, and `FetchContent_Declare`.
fn cmake(text: &str) -> Vec<Pin> {
    let tokens = cmake_tokens(text);
    let mut pins = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        index += 1;
        let cpm = match token.kind {
            Token::Word => match token.value.text.to_ascii_lowercase().as_str() {
                "cpmaddpackage" | "cpmdeclarepackage" | "cpmfindpackage" => true,
                "fetchcontent_declare" => false,
                _ => continue,
            },
            _ => continue,
        };
        if tokens.get(index).map(|token| token.kind) != Some(Token::Open) {
            continue;
        }
        let mut depth = 0;
        let mut arguments = Vec::new();
        for token in &tokens[index..] {
            index += 1;
            match token.kind {
                Token::Open => depth += 1,
                Token::Close => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Token::Word | Token::Quoted => arguments.push(&token.value),
            }
        }
        pins.extend(cmake_package(&arguments, cpm));
    }
    pins
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Token {
    Word,
    Quoted,
    Open,
    Close,
}

struct CMakeToken {
    kind: Token,
    value: Value,
}

fn cmake_tokens(text: &str) -> Vec<CMakeToken> {
    let mut tokens = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let mut position = 0;
        while let Some(c) = line[position..].chars().next() {
            let token = |kind, columns: Range<usize>| CMakeToken {
                kind,
                value: Value {
                    text: line[columns.clone()].to_owned(),
                    line: number,
                    columns,
                },
            };
            match c {
                '#' => break,
                '(' | ')' => {
                    let kind = if c == '(' { Token::Open } else { Token::Close };
                    tokens.push(token(kind, position..position + 1));
                    position += 1;
                }
                '"' => {
                    // Multi-line strings never hold a pin; read their lines as text.
                    let close = line[position + 1..]
                        .find('"')
                        .map_or(line.len(), |close| position + 1 + close);
                    tokens.push(token(Token::Quoted, position + 1..close));
                    position = (close + 1).min(line.len());
                }
                _ if c.is_whitespace() => position += c.len_utf8(),
                _ => {
                    let end = line[position..]
                        .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"' | '#'))
                        .map_or(line.len(), |end| position + end);
                    tokens.push(token(Token::Word, position..end));
                    position = end;
                }
            }
        }
    }
    tokens
}

fn cmake_package(arguments: &[&Value], cpm: bool) -> Option<Pin> {
    if cpm && arguments.len() == 1 {
        return cpm_uri(arguments[0]);
    }
    let name = if cpm {
        arguments
            .windows(2)
            .find(|pair| pair[0].text == "NAME")
            .map(|pair| pair[1].text.clone())
    } else {
        arguments.first().map(|name| name.text.clone())
    };
    cmake_options(arguments, cpm).map(|pin| pin.named(name))
}

fn cmake_options(arguments: &[&Value], cpm: bool) -> Option<Pin> {
    let mut repository = None;
    let mut tag = None;
    let mut version = None;
    let mut uri = None;
    for pair in arguments.windows(2) {
        let value = pair[1];
        match pair[0].text.as_str() {
            "GITHUB_REPOSITORY" => repository = Some(format!("https://github.com/{}", value.text)),
            "GITLAB_REPOSITORY" => repository = Some(format!("https://gitlab.com/{}", value.text)),
            "BITBUCKET_REPOSITORY" => {
                repository = Some(format!("https://bitbucket.org/{}", value.text))
            }
            "GIT_REPOSITORY" => repository = Some(value.text.clone()),
            "GIT_TAG" => tag = Some(value),
            "VERSION" if cpm => version = Some(value),
            "URI" if cpm => uri = Some(value),
            _ => {}
        }
    }
    if let Some(tag) = tag {
        let repository = repository.or_else(|| Some(cpm_uri(uri?)?.repository))?;
        return Some(tag.pin(repository));
    }
    if let Some(uri) = uri {
        return cpm_uri(uri);
    }
    // CPM checks out tag vVERSION unless given another.
    let mut pin = version?.pin(repository?);
    pin.revision.insert(0, 'v');
    Some(pin)
}

/// A CPM package URI such as `gh:owner/repo@1.2.3` or `URL#REVISION`.
fn cpm_uri(uri: &Value) -> Option<Pin> {
    let text = &uri.text;
    let (base, revision) = match text.rfind('#') {
        Some(hash) => (&text[..hash], Some(hash + 1..text.len())),
        None => (text.as_str(), None),
    };
    // An `@` in the URL's authority, as in git@github.com:..., is no version.
    let version = base
        .rfind('@')
        .filter(|&at| !base[at..].contains(['/', ':']) && at > 0);
    let address = &base[..version.unwrap_or(base.len())];
    let repository = [
        ("gh:", "https://github.com/"),
        ("gl:", "https://gitlab.com/"),
        ("bb:", "https://bitbucket.org/"),
    ]
    .iter()
    .find_map(|(prefix, host)| Some(format!("{host}{}", address.strip_prefix(prefix)?)))
    .unwrap_or_else(|| address.to_owned());
    if let Some(revision) = revision {
        return Some(uri.part(repository, revision));
    }
    let at = version?;
    let mut pin = uri.part(repository, at + 1..base.len());
    pin.revision.insert(0, 'v');
    Some(pin)
}

/// Dependencies with `git` and `rev` or `tag`, inline or as tables.
fn cargo_manifest(text: &str) -> Vec<Pin> {
    fn finish(
        table: &str,
        name: &str,
        git: &mut Option<String>,
        revision: &mut Option<Value>,
        pins: &mut Vec<Pin>,
    ) {
        if let Some((git, revision)) = git.take().zip(revision.take()) {
            let mut pin = revision.pin(git).named(Some(name.to_owned()));
            pin.table = Some(table.to_owned());
            pins.push(pin);
        }
    }
    let unquoted = |key: &str| key.trim().trim_matches(['"', '\'']).to_owned();
    let mut pins = Vec::new();
    // Keys of a `[dependencies.NAME]` style table.
    let (mut table, mut git, mut revision) = ("", None, None);
    let finish_table = |table: &str, git: &mut _, revision: &mut _, pins: &mut _| {
        let (scope, name) = table.rsplit_once('.').unwrap_or(("", table));
        finish(scope, &unquoted(name), git, revision, pins);
    };
    for (number, line) in text.lines().enumerate() {
        let line = without_comment(line);
        if let Some(header) = line.trim_start().strip_prefix('[') {
            finish_table(table, &mut git, &mut revision, &mut pins);
            table = header.trim_end().trim_end_matches(']').trim();
            continue;
        }
        let Some(equals) = line.find('=') else {
            continue;
        };
        if line[equals + 1..].trim_start().starts_with('{') {
            let name = unquoted(&line[..equals]);
            let (mut git, mut revision) = (None, None);
            for (key, value) in pairs(line, equals + 1, number, '=') {
                match key.as_str() {
                    "git" => git = Some(value.text),
                    "rev" | "tag" => revision = Some(value),
                    _ => {}
                }
            }
            finish(table, &name, &mut git, &mut revision, &mut pins);
        } else if let Some((key, value)) = pairs(line, 0, number, '=').pop() {
            match key.as_str() {
                "git" => git = Some(value.text),
                "rev" | "tag" => revision = Some(value),
                _ => {}
            }
        }
    }
    finish_table(table, &mut git, &mut revision, &mut pins);
    pins
}

/// Packages from Git, with sources like `git+URL?rev=main#COMMIT`.
fn cargo_lock(text: &str) -> Vec<Pin> {
    // The name of the current `[[package]]`, which precedes its source.
    let mut name = None;
    text.lines()
        .enumerate()
        .filter_map(|(number, line)| {
            if line.trim_start().starts_with('[') {
                name = None;
            }
            let (key, value) = pairs(line, 0, number, '=').into_iter().next()?;
            if key == "name" {
                name = Some(value.text);
                return None;
            }
            if key != "source" {
                return None;
            }
            let source = value.text.strip_prefix("git+")?;
            let hash = source.rfind('#')?;
            let url = &source[..source.find('?').unwrap_or(hash).min(hash)];
            let start = "git+".len() + hash + 1;
            Some(
                value
                    .part(url.to_owned(), start..value.text.len())
                    .named(name.clone()),
            )
        })
        .collect()
}

/// The `locked` revisions of GitHub, GitLab, and Git inputs.
fn flake_lock(text: &str) -> Vec<Pin> {
    let mut pins = Vec::new();
    // The keys of the objects enclosing the current line, by indentation.
    let mut objects: Vec<(usize, String)> = Vec::new();
    /// The name of a `locked` object's node, and the fields read so far.
    type Locked = (Option<String>, Vec<(String, Value)>);
    let mut locked: Option<Locked> = None;
    for (number, line) in text.lines().enumerate() {
        let content = line.trim();
        if let Some((_, fields)) = &mut locked {
            if content.starts_with('}') {
                let (name, fields) = locked.take().unwrap();
                let field = |name: &str| {
                    fields
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value)
                };
                let repository = match field("type").map(|value| value.text.as_str()) {
                    Some(kind @ ("github" | "gitlab")) => {
                        let host = field("host").map_or(
                            if kind == "github" {
                                "github.com"
                            } else {
                                "gitlab.com"
                            },
                            |host| host.text.as_str(),
                        );
                        field("owner").zip(field("repo")).map(|(owner, repo)| {
                            format!("https://{host}/{}/{}", owner.text, repo.text)
                        })
                    }
                    Some("git") => field("url").map(|url| url.text.clone()),
                    _ => None,
                };
                if let Some((repository, revision)) = repository.zip(field("rev")) {
                    pins.push(revision.pin(repository).named(name));
                }
            } else {
                fields.extend(pairs(line, 0, number, ':'));
            }
        } else if let Some(key) = content
            .strip_suffix('{')
            .and_then(|content| content.trim_end().strip_suffix(':'))
        {
            let indent = line.len() - line.trim_start().len();
            while objects.last().is_some_and(|(outer, _)| *outer >= indent) {
                objects.pop();
            }
            if key.trim() == "\"locked\"" {
                locked = Some((objects.last().map(|(_, node)| node.clone()), Vec::new()));
            } else {
                objects.push((indent, key.trim().trim_matches('"').to_owned()));
            }
        }
    }
    pins
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "0123456789abcdef0123456789abcdef01234567";
    const NEW: &str = "fedcba9876543210fedcba9876543210fedcba98";

    /// Each pin as `repository revision`, checking that its columns cover
    /// the revision's text (or its `v`-less version).
    fn summary(path: &str, text: &str) -> Vec<String> {
        let lines: Vec<_> = text.lines().collect();
        pins(path, text)
            .into_iter()
            .map(|pin| {
                let written = &lines[pin.line][pin.columns.clone()];
                assert!(
                    pin.revision.trim_start_matches('v') == written.trim_start_matches('v'),
                    "{written} is not {}",
                    pin.revision
                );
                format!("{} {}", pin.repository, pin.revision)
            })
            .collect()
    }

    fn names(path: &str, text: &str) -> Vec<Option<String>> {
        pins(path, text).into_iter().map(|pin| pin.name).collect()
    }

    #[test]
    fn stack_entries() {
        let text = format!(
            "resolver: lts-22.0
packages:
- .
extra-deps:
- acme-1.0
- git: https://github.com/a/one.git # fork
  commit: {OLD}
  subdirs:
  - core
  - extra
- github: b/two
  commit: \"{NEW}\"
-   commit: {OLD}
    git: git@github.com:c/three
- {{git: https://example.com/four, commit: {NEW}}}
- url: https://github.com/e/five/archive/{OLD}.tar.gz
flags: {{}}
"
        );
        assert_eq!(
            summary("sub/stack.yaml", &text),
            [
                format!("https://github.com/a/one.git {OLD}"),
                format!("https://github.com/b/two {NEW}"),
                format!("git@github.com:c/three {OLD}"),
                format!("https://example.com/four {NEW}"),
                format!("https://github.com/e/five {OLD}"),
            ]
        );
    }

    #[test]
    fn cmake_packages() {
        let text = format!(
            "CPMAddPackage(\"gh:a/one#{OLD}\")
CPMAddPackage(\"gh:b/two@1.2.3\")
cpmaddpackage(
  NAME three # a comment
  GITHUB_REPOSITORY c/three
  GIT_TAG {NEW}
)
CPMAddPackage(NAME four VERSION 2.0 GITHUB_REPOSITORY d/four)
CPMAddPackage(NAME five GITHUB_REPOSITORY e/five GIT_TAG ${{FIVE_TAG}})
FetchContent_Declare(six
  GIT_REPOSITORY https://github.com/f/six.git
  GIT_TAG        v6.0
)
CPMAddPackage(\"https://example.com/seven.git#{OLD}\")
CPMAddPackage(URI \"gh:h/eight@3.1\" OPTIONS \"X ON\")
"
        );
        assert_eq!(
            summary("cmake/deps.cmake", &text),
            [
                format!("https://github.com/a/one {OLD}"),
                "https://github.com/b/two v1.2.3".into(),
                format!("https://github.com/c/three {NEW}"),
                "https://github.com/d/four v2.0".into(),
                "https://github.com/f/six.git v6.0".into(),
                format!("https://example.com/seven.git {OLD}"),
                "https://github.com/h/eight v3.1".into(),
            ]
        );
        assert_eq!(
            names("cmake/deps.cmake", &text),
            [
                None,
                None,
                Some("three"),
                Some("four"),
                Some("six"),
                None,
                None
            ]
            .map(|name| name.map(str::to_owned))
        );
    }

    #[test]
    fn cargo_dependencies() {
        let text = format!(
            "[dependencies]
one = {{ git = \"https://github.com/a/one\", rev = \"{OLD}\" }}
two = {{ git = 'https://github.com/b/two', branch = 'main' }}
serde = \"1\"

[target.'cfg(unix)'.dependencies.three]
git = \"https://github.com/c/three\"
tag = \"v3.0\" # released
features = [\"x\"]

[patch.crates-io]
four = {{ version = \"1\", features = [\"a\", \"b\"], tag = \"v4\", git = \"https://github.com/d/four\" }}
"
        );
        assert_eq!(
            summary("Cargo.toml", &text),
            [
                format!("https://github.com/a/one {OLD}"),
                "https://github.com/c/three v3.0".into(),
                "https://github.com/d/four v4".into(),
            ]
        );
        assert_eq!(
            names("Cargo.toml", &text),
            ["one", "three", "four"].map(|name| Some(name.to_owned()))
        );
        let lock = format!(
            "[[package]]
name = \"one\"
version = \"0.1.0\"
source = \"git+https://github.com/a/one?branch=main#{NEW}\"

[[package]]
name = \"serde\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
"
        );
        assert_eq!(
            summary("Cargo.lock", &lock),
            [format!("https://github.com/a/one {NEW}")]
        );
        assert_eq!(names("Cargo.lock", &lock), [Some("one".to_owned())]);
    }

    #[test]
    fn cargo_changes_distinguish_dependency_tables() {
        let dependency = |revision| {
            format!("foo = {{ git = \"https://github.com/a/foo\", rev = \"{revision}\" }}\n")
        };
        let regular = format!("[dependencies]\n{}", dependency(OLD));
        let development = format!("[dev-dependencies]\n{}", dependency(NEW));
        assert!(changes(
            "Cargo.toml",
            &format!("{regular}{development}"),
            &development,
        )
        .is_empty());
    }

    #[test]
    fn flake_inputs() {
        let text = format!(
            r#"{{
  "nodes": {{
    "nixpkgs": {{
      "locked": {{
        "lastModified": 1700000000,
        "narHash": "sha256-x",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "{OLD}",
        "type": "github"
      }},
      "original": {{
        "owner": "NixOS",
        "ref": "nixos-unstable",
        "repo": "nixpkgs",
        "type": "github"
      }}
    }},
    "tool": {{
      "locked": {{
        "rev": "{NEW}",
        "type": "git",
        "url": "https://example.com/tool"
      }}
    }},
    "local": {{
      "locked": {{
        "path": "/x",
        "type": "path"
      }}
    }}
  }}
}}
"#
        );
        assert_eq!(
            summary("flake.lock", &text),
            [
                format!("https://github.com/NixOS/nixpkgs {OLD}"),
                format!("https://example.com/tool {NEW}"),
            ]
        );
        assert_eq!(
            names("flake.lock", &text),
            ["nixpkgs", "tool"].map(|name| Some(name.to_owned()))
        );
    }

    #[test]
    fn changes_pair_pins_by_repository() {
        let old = format!(
            "- git: https://github.com/a/one\n  commit: {OLD}\n- git: https://github.com/b/two\n  commit: {OLD}\n"
        );
        let new = format!(
            "- git: https://github.com/A/one.git\n  commit: {NEW}\n- git: https://github.com/b/two\n  commit: {OLD}\n- git: https://github.com/c/three\n  commit: {NEW}\n"
        );
        let changes = changes("stack.yaml", &old, &new);
        assert_eq!(changes.len(), 1);
        assert_eq!((changes[0].old.line, changes[0].new.line), (1, 1));
        assert_eq!(
            (&*changes[0].old.revision, &*changes[0].new.revision),
            (OLD, NEW)
        );
    }

    #[test]
    fn stack_comparisons_skip_insertions_and_ambiguous_replacements() {
        let stack = |entries: &[(&str, &str)]| {
            let mut text = "extra-deps:\n".to_owned();
            for (revision, subdir) in entries {
                text.push_str(&format!(
                    "- git: https://github.com/a/one\n  commit: {revision}\n  subdirs: [{subdir}]\n"
                ));
            }
            text
        };
        for (old, new, expected) in [
            (
                &[("v1", "core")][..],
                &[("v2", "extra"), ("v1", "core")][..],
                &[][..],
            ),
            (&[("v2", "extra"), ("v1", "core")], &[("v1", "core")], &[]),
            (
                &[("v1", "core"), ("v2", "extra")],
                &[("v2", "extra"), ("v1", "core")],
                &[],
            ),
            (
                &[("v1", "core"), ("v2", "extra")],
                &[("v2", "extra"), ("v3", "core")],
                &[("v1", "v3")],
            ),
            (
                &[("v1", "core"), ("v2", "extra")],
                &[("v3", "other"), ("v4", "more")],
                &[],
            ),
        ] {
            let changes = changes("stack.yaml", &stack(old), &stack(new));
            let pairs: Vec<_> = changes
                .iter()
                .map(|change| (change.old.revision.as_str(), change.new.revision.as_str()))
                .collect();
            assert_eq!(pairs, expected, "{old:?} -> {new:?}");
        }
    }

    #[test]
    fn changes_pair_pins_of_one_repository_by_name() {
        let lock = |nodes: &[(&str, &str)]| {
            let nodes: Vec<_> = nodes
                .iter()
                .map(|(name, rev)| {
                    format!(
                        r#"    "{name}": {{
      "inputs": {{
        "systems": "systems"
      }},
      "locked": {{
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "{rev}",
        "type": "github"
      }}
    }}"#
                    )
                })
                .collect();
            format!("{{\n  \"nodes\": {{\n{}\n  }}\n}}\n", nodes.join(",\n"))
        };
        const ADDED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let old = lock(&[("nixpkgs", OLD), ("nixpkgs_2", NEW)]);
        let new = lock(&[("nixos", ADDED), ("nixpkgs", OLD), ("nixpkgs_2", ADDED)]);
        let changes = changes("flake.lock", &old, &new);
        let pairs: Vec<_> = changes
            .iter()
            .map(|change| {
                (
                    change.old.name.as_deref(),
                    &*change.old.revision,
                    &*change.new.revision,
                )
            })
            .collect();
        assert_eq!(pairs, [(Some("nixpkgs_2"), NEW, ADDED)]);
    }

    #[test]
    fn github_repositories() {
        assert_eq!(github("https://github.com/a/b.git").as_deref(), Some("a/b"));
        assert_eq!(github("git@github.com:a/b").as_deref(), Some("a/b"));
        assert_eq!(
            github("git+ssh://git@github.com/a/b").as_deref(),
            Some("a/b")
        );
        assert_eq!(github("https://gitlab.com/a/b"), None);
    }
}

//! Reads a command line: the program behind its wrappers, the resources it needs, whether it may start twice.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::model::{CommandKey, GroupKey, ResourceName};

/// The file system, as far as this module looks at it. Tests pass a map.
pub trait Files {
    fn is_dir(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    /// Whether a search of the PATH stops at this file.
    fn is_executable(&self, path: &Path) -> bool;
    /// The first `limit` bytes of a regular file.
    fn head(&self, path: &Path, limit: usize) -> Option<Vec<u8>>;
}

pub const SCRIPT_BYTES: usize = 256 << 10;
const DIRECTIVE: &[u8] = b"heavy: resource=";
/// Options of the built-in wrappers whose next word is their value, not the program.
const OPTIONS_WITH_A_VALUE: [&str; 6] = ["-u", "-C", "-P", "-n", "-k", "-s"];

/// Whether this is the option of `env` whose value is a command line of its own, which is not taken apart here. Short
/// options can be joined, as in `-iS`.
fn holds_a_command(option: &str) -> bool {
    option.starts_with("--split-string")
        || (option.starts_with('-') && !option.starts_with("--") && option.contains('S'))
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_duration(word: &str) -> bool {
    let number = word.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(word);
    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The index of the first word that is not a wrapper, an option of one, or an assignment.
///
/// ```
/// let words: Vec<String> = "env A=1 timeout -k 5 600 go test".split(' ').map(String::from).collect();
/// let wrappers = ["env".to_string(), "timeout".to_string()];
/// assert_eq!(heavy::classify::program_index(&words, &wrappers), 6);
/// ```
pub fn program_index(words: &[String], wrappers: &[String]) -> usize {
    let mut at = 0;
    let mut last_command = 0;
    loop {
        while words.get(at).is_some_and(|word| is_assignment(word)) {
            at += 1;
        }
        let Some(word) = words.get(at) else { return last_command };
        last_command = at;
        if !wrappers.iter().any(|wrapper| wrapper == base_name(word)) {
            return at;
        }
        at += 1;
        while let Some(word) = words.get(at) {
            if holds_a_command(word) {
                return last_command;
            }
            if OPTIONS_WITH_A_VALUE.contains(&word.as_str()) {
                at += 2;
            } else if (word.starts_with('-') && word.len() > 1) || is_duration(word) {
                at += 1;
            } else {
                break;
            }
        }
    }
}

pub fn lossy_words(argv: &[OsString]) -> Vec<String> {
    argv.iter().map(|word| word.to_string_lossy().into_owned()).collect()
}

/// The text of the script a command runs: the program itself when it starts with `#!`, else its first file argument.
pub fn script_text(
    argv: &[OsString],
    program_at: usize,
    path_var: Option<&OsStr>,
    files: &dyn Files,
) -> Option<Vec<u8>> {
    let program = argv.get(program_at)?;
    let resolved = if program.as_bytes().contains(&b'/') {
        Some(PathBuf::from(program))
    } else {
        std::env::split_paths(path_var?)
            .map(|directory| directory.join(program))
            .find(|candidate| files.is_executable(candidate))
    };
    if let Some(path) = resolved.filter(|path| files.head(path, 2).as_deref() == Some(b"#!")) {
        return files.head(&path, SCRIPT_BYTES);
    }
    let argument = argv[program_at + 1..]
        .iter()
        .find(|word| !word.as_bytes().starts_with(b"-") && files.is_file(Path::new(word)))?;
    // A binary is not a script, and a zero byte tells the two apart.
    files.head(Path::new(argument), SCRIPT_BYTES).filter(|text| !text.contains(&0))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// The resources a job needs: named by `--resource`, by a `match` string in its command line or in its script, or by a
/// `heavy: resource=<name>` line in its script.
pub fn needs(
    argv: &[OsString],
    script: Option<&[u8]>,
    explicit: &[ResourceName],
    resources: &BTreeMap<ResourceName, Vec<String>>,
) -> BTreeSet<ResourceName> {
    let words: Vec<&[u8]> = argv.iter().map(|word| word.as_bytes()).collect();
    let mut texts = vec![words.join(&b' ').to_ascii_lowercase()];
    texts.extend(script.map(<[u8]>::to_ascii_lowercase));
    let mut needs: BTreeSet<ResourceName> = explicit.iter().cloned().collect();
    for (name, matches) in resources {
        if matches.iter().any(|mark| texts.iter().any(|text| contains(text, mark.as_bytes()))) {
            needs.insert(name.clone());
        }
    }
    let mut rest = script.unwrap_or_default();
    while let Some(found) = rest.windows(DIRECTIVE.len()).position(|window| window == DIRECTIVE) {
        rest = &rest[found + DIRECTIVE.len()..];
        let end = rest.iter().position(u8::is_ascii_whitespace).unwrap_or(rest.len());
        needs.extend(std::str::from_utf8(&rest[..end]).ok().and_then(|name| ResourceName::parse(name).ok()));
    }
    needs
}

// The path helpers below work on bytes and keep the quirks of the first version of heavy, written in Python:
// a command must get the same key from every version, or its history is lost when the versions change.

fn parent(path: &[u8]) -> &[u8] {
    let head = &path[..path.iter().rposition(|b| *b == b'/').map_or(0, |at| at + 1)];
    let trimmed = head.iter().rposition(|b| *b != b'/').map_or(head, |at| &head[..=at]);
    if head.iter().all(|b| *b == b'/') { head } else { trimmed }
}

fn join(base: &[u8], more: &[u8]) -> Vec<u8> {
    if more.starts_with(b"/") {
        return more.to_vec();
    }
    let mut joined = base.to_vec();
    if !base.is_empty() && !base.ends_with(b"/") {
        joined.push(b'/');
    }
    joined.extend_from_slice(more);
    joined
}

fn normal_parts(path: &[u8]) -> Vec<&[u8]> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." if path.starts_with(b"/") || parts.last().is_some_and(|last| *last != b"..") => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts
}

fn normal(path: &[u8]) -> Vec<u8> {
    let joined = normal_parts(path).join(&b'/');
    let slashes: &[u8] = match path {
        [b'/', b'/', rest @ ..] if !rest.starts_with(b"/") => b"//",
        [b'/', ..] => b"/",
        _ => b"",
    };
    if slashes.is_empty() && joined.is_empty() { b".".to_vec() } else { [slashes, &joined].concat() }
}

fn relative(path: &[u8], start: &[u8]) -> Vec<u8> {
    let (path, start) = (normal_parts(path), normal_parts(start));
    let shared = path.iter().zip(&start).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&[u8]> = vec![b".."; start.len() - shared];
    parts.extend(&path[shared..]);
    if parts.is_empty() { b".".to_vec() } else { parts.join(&b'/') }
}

struct Checkout {
    root: Vec<u8>,
    /// The same for every worktree of a repository.
    repository: Vec<u8>,
}

fn checkout_of(path: &[u8], files: &dyn Files) -> Option<Checkout> {
    let mut root = path;
    loop {
        let marker = join(root, b".git");
        let marker_path = PathBuf::from(OsString::from_vec(marker.clone()));
        if files.is_dir(&marker_path) {
            return Some(Checkout { root: root.to_vec(), repository: marker });
        }
        if files.is_file(&marker_path) {
            let text = files.head(&marker_path, 4096).unwrap_or_default();
            let text = text.trim_ascii();
            let git_dir = text.strip_prefix(b"gitdir: ").unwrap_or(text);
            let shared =
                git_dir.windows(11).rposition(|window| window == b"/worktrees/").map_or(git_dir, |at| &git_dir[..at]);
            return Some(Checkout { root: root.to_vec(), repository: normal(&join(root, shared)) });
        }
        if parent(root) == root {
            return None;
        }
        root = parent(root);
    }
}

/// What names this command in the log: a short hash, the same in every worktree of one repository.
pub fn command_key(directory: &Path, argv: &[OsString], files: &dyn Files) -> CommandKey {
    let mut hash = Sha256::new();
    for (index, word) in std::iter::once(directory.as_os_str()).chain(argv.iter().map(OsString::as_os_str)).enumerate()
    {
        let word = word.as_bytes();
        if index > 0 {
            hash.update(b"\0");
        }
        match checkout_of(word, files).filter(|_| word.starts_with(b"/")) {
            Some(checkout) => hash.update(join(&checkout.repository, &relative(word, &checkout.root))),
            None => hash.update(word),
        }
    }
    let digest = hash.finalize();
    CommandKey([digest[0], digest[1], digest[2], digest[3]])
}

/// What tells the runs of one program in one directory of a repository from all others.
pub fn group_key(directory: &Path, program: &str, files: &dyn Files) -> GroupKey {
    let directory = directory.as_os_str().as_bytes();
    let place = match checkout_of(directory, files) {
        Some(checkout) => join(&checkout.repository, &relative(directory, &checkout.root)),
        None => directory.to_vec(),
    };
    GroupKey(crc32fast::hash(&[place.as_slice(), program.as_bytes()].join(&0)))
}

/// Whether a stopped run of this command can start again: a configured check, with no database in reach.
pub fn is_restartable<'a>(
    argv: &[OsString],
    mut env_names: impl Iterator<Item = &'a str>,
    config: &Config,
    files: &dyn Files,
) -> bool {
    let words: Vec<String> = argv
        .iter()
        .map(|word| {
            let bytes = word.as_bytes();
            let in_checkout = if bytes.starts_with(b"/") { checkout_of(bytes, files) } else { None };
            match in_checkout {
                Some(checkout) => String::from_utf8_lossy(&relative(bytes, &checkout.root)).into_owned(),
                None => String::from_utf8_lossy(bytes.strip_prefix(b"./").unwrap_or(bytes)).into_owned(),
            }
        })
        .collect();
    let mut assigned = words.iter().filter_map(|word| word.split_once('=').map(|(name, _)| name));
    let must_not_restart = |name: &str| config.never_restart_env.is_match(name);
    if env_names.any(must_not_restart) || assigned.any(must_not_restart) {
        return false;
    }
    let command = words[program_index(&words, &config.wrappers)..].join(" ");
    config.restartable.iter().any(|check| {
        check.run.find(&command).is_some_and(|found| {
            // A whole word: `pytest` must not match `pytest-deploy`.
            let ends_a_word = command[found.end()..].chars().next().is_none_or(char::is_whitespace);
            found.start() == 0 && ends_a_word && !check.unless.as_ref().is_some_and(|unless| unless.is_match(&command))
        })
    })
}

/// The real file system.
pub struct Disk;

impl Files for Disk {
    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_executable(&self, path: &Path) -> bool {
        path.metadata().is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
    }

    fn head(&self, path: &Path, limit: usize) -> Option<Vec<u8>> {
        // Opening a named pipe would wait for a writer.
        if !path.is_file() {
            return None;
        }
        let mut text = Vec::new();
        std::fs::File::open(path).ok()?.take(limit as u64).read_to_end(&mut text).ok()?;
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    #[derive(Default)]
    struct Fake {
        directories: Vec<&'static str>,
        files: Vec<(&'static str, &'static [u8])>,
    }

    impl Files for Fake {
        fn is_dir(&self, path: &Path) -> bool {
            self.directories.iter().any(|directory| Path::new(directory) == path)
        }
        fn is_file(&self, path: &Path) -> bool {
            self.files.iter().any(|(file, _)| Path::new(file) == path)
        }
        fn is_executable(&self, path: &Path) -> bool {
            self.is_file(path)
        }
        fn head(&self, path: &Path, limit: usize) -> Option<Vec<u8>> {
            let (_, text) = self.files.iter().find(|(file, _)| Path::new(file) == path)?;
            Some(text[..text.len().min(limit)].to_vec())
        }
    }

    fn argv(command: &str) -> Vec<OsString> {
        command.split(' ').map(OsString::from).collect()
    }

    fn defaults() -> Config {
        config::load(None, |_| None, 4).config
    }

    fn program(command: &str) -> String {
        let words = lossy_words(&argv(command));
        words[program_index(&words, &defaults().wrappers)].clone()
    }

    #[test]
    fn the_program_is_the_first_word_that_is_no_wrapper() {
        for (command, expected) in [
            ("go test ./...", "go"),
            ("env go test", "go"),
            ("/usr/bin/env -u HOME A=1 B=2 nice -n 5 timeout -k 10 -s KILL 900 ./run.sh x", "./run.sh"),
            ("gtimeout 1.5h cargo test", "cargo"),
            ("A=1 make", "make"),
            ("env -i sh -c true", "sh"),
            ("timeout 5", "timeout"),
            ("env", "env"),
        ] {
            assert_eq!(program(command), expected, "{command}");
        }
    }

    fn unity() -> BTreeMap<ResourceName, Vec<String>> {
        defaults().resources
    }

    fn names(found: &BTreeSet<ResourceName>) -> Vec<&str> {
        found.iter().map(ResourceName::as_str).collect()
    }

    #[test]
    fn a_match_string_in_any_argument_names_the_resource_whatever_its_case() {
        assert_eq!(names(&needs(&argv("sh -c x Unity -batchMode"), None, &[], &unity())), ["unity"]);
        assert_eq!(names(&needs(&argv("sh run.sh --flags=-quit,-BATCHMODE"), None, &[], &unity())), ["unity"]);
        assert!(needs(&argv("go test ./batchmode"), None, &[], &unity()).is_empty());
    }

    #[test]
    fn a_match_string_can_span_words() {
        let simulator =
            BTreeMap::from([(ResourceName::parse("simulator").unwrap(), vec!["xcodebuild test".to_owned()])]);
        assert_eq!(names(&needs(&argv("env A=1 xcodebuild test -scheme App"), None, &[], &simulator)), ["simulator"]);
        assert!(needs(&argv("xcodebuild build -scheme test"), None, &[], &simulator).is_empty());
    }

    #[test]
    fn a_script_names_resources_by_a_match_string_or_by_a_line_for_heavy() {
        let script =
            b"#!/bin/sh\n# heavy: resource=ios-simulator\n# heavy: resource=Bad\nexec Unity -batchmode \"$@\"\n";
        let explicit = [ResourceName::parse("gpu").unwrap()];
        assert_eq!(
            names(&needs(&argv("./build.sh"), Some(script), &explicit, &unity())),
            ["gpu", "ios-simulator", "unity"]
        );
    }

    #[test]
    fn the_script_is_the_program_with_a_shebang_or_the_first_file_argument() {
        let files = Fake {
            files: vec![
                ("/bin/tool", b"#!/bin/sh\ntool body\n"),
                ("/bin/sh", b"\xcf\xfa\xed\xfe\0\0binary"),
                ("run.sh", b"script body\n"),
                ("data.bin", b"\0\x01\x02"),
            ],
            ..Fake::default()
        };
        let path = OsString::from("/nowhere:/bin");
        let text = |command: &str| {
            script_text(&argv(command), 0, Some(&path), &files).map(|text| String::from_utf8_lossy(&text).into_owned())
        };
        assert_eq!(text("tool run.sh").as_deref(), Some("#!/bin/sh\ntool body\n"));
        assert_eq!(text("sh -x run.sh later.sh").as_deref(), Some("script body\n"));
        assert_eq!(text("sh -c true"), None);
        assert_eq!(text("sh data.bin"), None);
        assert_eq!(text("missing run.sh").as_deref(), Some("script body\n"));
    }

    #[test]
    fn paths_keep_the_quirks_every_version_must_share() {
        assert_eq!(parent(b"/a/b"), b"/a");
        assert_eq!(parent(b"/a/b/"), b"/a/b");
        assert_eq!(parent(b"/a"), b"/");
        assert_eq!(parent(b"/"), b"/");
        assert_eq!(parent(b"a"), b"");
        assert_eq!(normal(b"/a//b/./c/../d/"), b"/a/b/d");
        assert_eq!(normal(b"//a"), b"//a");
        assert_eq!(normal(b"///a"), b"/a");
        assert_eq!(normal(b"a/../.."), b"..");
        assert_eq!(normal(b""), b".");
        assert_eq!(relative(b"/r/one/svc", b"/r/one"), b"svc");
        assert_eq!(relative(b"/r/one", b"/r/one/"), b".");
        assert_eq!(join(b"/r/one/.git", b"."), b"/r/one/.git/.");
        assert_eq!(join(b"/r", b"/abs"), b"/abs");
    }

    fn worktrees() -> Fake {
        Fake {
            directories: vec!["/r/one/.git", "/r/other/.git"],
            files: vec![
                ("/r/two/.git", b"gitdir: /r/one/.git/worktrees/two\n"),
                ("/r/rel/.git", b"gitdir: ../one/.git/worktrees/rel\n"),
                ("/worktrees/app/two/.git", b"gitdir: /home/worktrees/app/.git/worktrees/two\n"),
                ("/worktrees/web/two/.git", b"gitdir: /home/worktrees/web/.git/worktrees/two\n"),
            ],
        }
    }

    #[test]
    fn worktrees_of_one_repository_share_a_key_and_another_repository_has_its_own() {
        let files = worktrees();
        let key =
            |directory: &str, command: &str| command_key(Path::new(directory), &argv(command), &files).to_string();
        assert_eq!(key("/r/one", "go vet ./..."), key("/r/two", "go vet ./..."));
        assert_eq!(key("/r/one/svc", "go vet ./..."), key("/r/rel/svc", "go vet ./..."));
        assert_eq!(key("/r", "go -C /r/one/svc test"), key("/r", "go -C /r/two/svc test"));
        assert_ne!(key("/r/one", "go vet ./..."), key("/r/other", "go vet ./..."));
        assert_ne!(key("/r/one", "go vet ./..."), key("/r/one", "go vet ./a"));
        assert_ne!(key("/worktrees/app/two", "go vet"), key("/worktrees/web/two", "go vet"));
    }

    #[test]
    fn a_program_has_one_group_per_directory_of_a_repository_whatever_its_arguments() {
        let files = worktrees();
        let group = |directory: &str, program: &str| group_key(Path::new(directory), program, &files);
        assert_eq!(group("/r/one/svc", "go"), group("/r/two/svc", "go"));
        assert_ne!(group("/r/one/svc", "go"), group("/r/one/web", "go"));
        assert_ne!(group("/r/one/svc", "go"), group("/r/one/svc", "cargo"));
        assert_ne!(group("/r/one/svc", "go"), group("/r/other/svc", "go"));
    }

    #[test]
    fn the_key_of_a_command_outside_any_checkout_is_the_hash_every_version_writes() {
        // sha256 of "/work/app\0go\0test\0./...", first 8 hex digits.
        assert_eq!(
            command_key(Path::new("/work/app"), &argv("go test ./..."), &Fake::default()).to_string(),
            "cc44126a"
        );
    }

    fn restartable(command: &str, env: &[&str]) -> bool {
        is_restartable(&argv(command), env.iter().copied(), &defaults(), &worktrees())
    }

    #[test]
    fn built_in_checks_may_start_again() {
        for command in [
            "go test ./...",
            "go -C /r/one/svc vet ./...",
            "env GOFLAGS=-count=1 timeout 600 go build ./...",
            "cargo nextest run",
            "npx tsc --noEmit",
            "pnpm -C web exec vitest run",
            "python3 -m pytest -q",
            "ruff check .",
            "swift test",
            "golangci-lint run",
        ] {
            assert!(restartable(command, &["PATH", "HOME"]), "{command}");
        }
    }

    #[test]
    fn a_command_that_writes_more_than_caches_does_not() {
        for command in [
            "go run ./seed",
            "go test -fuzz FuzzParse ./a",
            "go test -test.fuzz=FuzzParse ./a",
            "go test --fuzz=FuzzParse ./a",
            "cargo clippy --fix",
            "biome check --write",
            "ruff check --add-noqa .",
            "vitest",
            "sh -c go test",
            "make test",
            "pytest-deploy",
            "env -S ./deploy go test",
            "env -iS./deploy go test",
            "env --split-string=./deploy go test",
            "go test-and-publish",
            "env REQUIRE_INTEGRATION=1 go test ./db",
        ] {
            assert!(!restartable(command, &["PATH"]), "{command}");
        }
        assert!(!restartable("go test ./db", &["PATH", "APP_DSN"]));
        assert!(!restartable("go test ./db", &["DATABASE_URL"]));
    }
}

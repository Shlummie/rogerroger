//! A read-only look into a project folder (an omp session's cwd): git status, diff, recent
//! commits, the file list, one file's text and a search, for the interpreter; and the project's
//! words (file names, identifiers) as recognition hotwords ([`vocabulary`]).
//!
//! Nothing here writes. Only git runs: windowless, stdin null, 5 s limit, no pager, and
//! `GIT_OPTIONAL_LOCKS=0` so `git status` never refreshes the index. Every path stays inside the
//! project root (no `..`, absolute paths, or links and junctions leading out), and secret-looking
//! files ([`is_secret`]) are only ever named, never read, searched or diffed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;

use crate::child::{Job, Priority, read_capped, resume_threads, start_in_job};

/// How long one git call may take before it is stopped.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the output pipes may stay open after git exits.
const PIPE_GRACE: Duration = Duration::from_secs(1);
/// Most bytes of git output kept; the rest is read and dropped.
const OUT_CAP: usize = 16 << 20;
/// `-c` settings for every git call: plain paths, no fsmonitor hook program, no colors, no
/// signature checks (gpg), and `git diff` doesn't refresh (rewrite) the index the way it
/// otherwise does when files were touched but not changed. Filter programs are switched off per
/// project ([`Project::open`]).
const GIT_CONFIG: &[&str] = &[
    "core.quotepath=off",
    "core.fsmonitor=false",
    "color.ui=never",
    "log.showSignature=false",
    "diff.autoRefreshIndex=false",
];

/// Most changed files a status or diff lists (`total` counts all of them).
const MAX_FILES: usize = 200;
/// Most untracked files a diff names.
const MAX_UNTRACKED: usize = 100;
/// Most commits [`Project::log`] returns.
const MAX_LOG: usize = 100;
/// Most characters of one matching line in a search result.
const MATCH_CHARS: usize = 200;
/// Most characters of `:(literal)path` arguments for one `git diff` (the command line limit is
/// 32 767); files beyond it are left out of the patch.
const PATHSPEC_BUDGET: usize = 20_000;
/// Bytes looked at for a NUL to call a file binary (as git does).
const BINARY_SNIFF: usize = 8000;
/// [`Project::read`] reads at most this many bytes of a file (lines past it can't be read, and
/// the line count is unknown), and keeps at most `LINE_BYTES` of one line.
const COUNT_LIMIT: usize = 8 << 20;
const LINE_BYTES: usize = 16 << 10;
/// Most entries visited when listing a folder that isn't a git repository.
const WALK_MAX: usize = 20_000;

/// Defaults for the interpreter's tool.
pub const DIFF_CHARS: usize = 6000;
pub const READ_CHARS: usize = 6000;
pub const LIST_MAX: usize = 100;
pub const SEARCH_MAX: usize = 50;
pub const LOG_COUNT: usize = 10;
pub const VOCAB_MAX: usize = 60;

/// Names of files that hold secrets, matched without case against every part of a path:
/// such files (and everything in such folders) are named but never read, searched or diffed.
pub const SECRET_NAMES: &[&str] = &[
    ".env*",
    "*.env",
    ".dev.vars",
    "*.pem",
    "*.key",
    "*.pfx",
    "*.p12",
    "*.p8",
    "*.ppk",
    "*.jks",
    "*.keystore",
    "*.asc",
    "*.gpg",
    "secring.*",
    "id_rsa*",
    "id_ed25519*",
    "id_ecdsa*",
    "id_dsa*",
    ".git-credentials",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    "auth.json",
    ".htpasswd",
    "serviceAccountKey.json",
    "service-account*.json",
    "*.ovpn",
    "*.tfstate",
    "*.tfstate.*",
    "*.tfvars",
    "passwords.*",
    "passwd",
    "*.kdbx",
];

/// Folders whose whole content is secret (keys, cloud and tool logins), matched without case
/// anywhere in a path; `/` separates parts.
pub const SECRET_DIRS: &[&str] = &[".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker", ".config/gh"];

/// Looser names that are secret too unless the file is source code or docs
/// ([`CODE_OR_DOCS`]): `credentials.json`, `secrets.yaml`, `api_token.txt` and `.token` are,
/// `tokenize.rs` and `secret_manager.py` aren't.
pub const SECRET_WORDS: &[&str] = &["*credential*", "*secret*", "*token*"];

/// Extensions of source code and docs, which [`SECRET_WORDS`] don't apply to. Not `txt`: a
/// `token.txt` is a secret more often than not; not scripts (`sh`, `ps1`, `bat`, `cmd`) or
/// `sql`, which often set or hold them.
pub const CODE_OR_DOCS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "py", "go", "java", "kt", "cs", "cpp", "c", "h", "hpp", "swift", "rb",
    "php", "lua", "html", "css", "md",
];

/// Why a secret-looking file's content isn't shown, for replies.
pub const SECRET_WHY: &str =
    "it looks like a secrets file (keys, passwords or tokens), so its content is never read, searched or shown";

/// A project folder opened for looking.
#[derive(Debug, Clone)]
pub struct Project {
    /// The root, canonical (`\\?\C:\…`): paths are checked against it.
    canon: PathBuf,
    /// The root as git and people write it (`C:\…`).
    shown: PathBuf,
    /// Git's folders when the root is a repository.
    git: Option<GitDirs>,
    /// Config for every git call here ([`filter_overrides`]).
    overrides: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
struct GitDirs {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

/// `git status`: the branch and the changed files.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// None when HEAD is detached.
    pub branch: Option<String>,
    /// HEAD's short hash; None before the first commit.
    pub commit: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    /// Changed, staged and untracked files (at most 200).
    pub files: Vec<Change>,
    /// All of them.
    pub total: usize,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub path: String,
    /// The old path of a rename or copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// What is staged (in the index) for this file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged: Option<Kind>,
    /// What changed in the working tree since the index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unstaged: Option<Kind>,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Untracked,
    Conflicted,
}

/// The working tree (staged changes included) against HEAD.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Diff {
    /// Changed tracked files with their line counts (at most 200).
    pub files: Vec<DiffFile>,
    pub total: usize,
    /// The unified patch, secret-looking and binary files left out.
    pub patch: String,
    /// The patch was cut at the character limit or left files out.
    pub truncated: bool,
    /// New files git doesn't track yet (named only; at most 100).
    pub untracked: Vec<String>,
    /// Changed secret-looking files whose content isn't shown.
    pub withheld: Vec<String>,
    /// Why `withheld` files aren't shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiffFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Lines added and deleted; None for a binary file.
    pub added: Option<u64>,
    pub deleted: Option<u64>,
    pub binary: bool,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    pub hash: String,
    pub subject: String,
    /// "2 hours ago"
    pub ago: String,
    /// ISO 8601 commit time.
    pub time: String,
    pub author: String,
}

/// Files in the project: tracked and untracked ones not ignored by git.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub files: Vec<String>,
    /// All matching files, also those beyond the cap.
    pub total: usize,
    /// A folder that isn't a repository had more entries than are looked at.
    pub incomplete: bool,
}

/// Part of one text file.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileText {
    pub path: String,
    pub text: String,
    /// The first and last line in `text` (1-based).
    pub from: usize,
    pub to: usize,
    /// The file's line count; None for a file too big to count.
    pub lines: Option<usize>,
    /// `text` was cut at the character limit.
    pub truncated: bool,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Search {
    pub matches: Vec<Match>,
    /// There were more matches than returned.
    pub truncated: bool,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Match {
    pub path: String,
    pub line: usize,
    pub text: String,
}

impl Project {
    /// Opens `folder`: the root is the git top level when it is inside a repository, else the
    /// folder itself.
    pub fn open(folder: &Path) -> Result<Project> {
        let canon = fs::canonicalize(folder).with_context(|| format!("can't open {}", folder.display()))?;
        ensure!(canon.is_dir(), "{} isn't a folder", folder.display());
        let shown = plain(&canon);
        let out = run_git(
            &shown,
            &[],
            &["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-dir", "--git-common-dir"],
            GIT_TIMEOUT,
        )?;
        if out.code != Some(0) {
            ensure!(
                out.stderr.contains("not a git repository"),
                "git can't look at {}: {}",
                shown.display(),
                out.stderr
            );
            let overrides = filter_overrides(&shown)?;
            return Ok(Project { canon, shown, git: None, overrides });
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines().map(str::trim);
        let (Some(top), Some(git_dir), Some(common_dir)) = (lines.next(), lines.next(), lines.next()) else {
            bail!("git rev-parse said {text:?}");
        };
        let root = fs::canonicalize(top).with_context(|| format!("can't open {top}"))?;
        let git = GitDirs { git_dir: PathBuf::from(git_dir), common_dir: PathBuf::from(common_dir) };
        let shown = plain(&root);
        let overrides = filter_overrides(&shown)?;
        Ok(Project { canon: root, shown, git: Some(git), overrides })
    }

    /// The project root (`C:\…`).
    pub fn root(&self) -> &Path {
        &self.shown
    }

    pub fn is_repo(&self) -> bool {
        self.git.is_some()
    }

    /// The branch, its upstream and the changed, staged and untracked files.
    pub fn status(&self) -> Result<Status> {
        self.need_repo("status")?;
        let out = self.git_ok(&["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all"])?;
        Ok(parse_status(&out))
    }

    /// The working tree (staged changes included) against HEAD: the changed files with line
    /// counts, the patch up to `max_chars` characters (secret-looking and binary files left
    /// out) and the untracked files by name. `path` limits it to a file or folder.
    pub fn diff(&self, path: Option<&str>, max_chars: usize) -> Result<Diff> {
        self.need_repo("diff")?;
        let spec = self.pathspec(path)?;
        let base = self.base()?;
        let mut args = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-M", "--numstat", "-z", base.as_str(), "--"];
        args.extend(spec.as_deref());
        let all = parse_numstat(&self.git_ok(&args)?);

        let mut diff = Diff { total: all.len(), ..Diff::default() };
        let mut specs = Vec::new();
        let mut budget = PATHSPEC_BUDGET;
        for f in &all {
            if is_secret(&f.path) || f.from.as_deref().is_some_and(is_secret) {
                diff.withheld.push(f.path.clone());
                continue;
            }
            if f.binary {
                continue;
            }
            let names = [Some(&f.path), f.from.as_ref()];
            let need: usize = names.iter().flatten().map(|p| p.len() + 12).sum();
            if need > budget {
                diff.truncated = true;
                continue;
            }
            budget -= need;
            specs.extend(names.into_iter().flatten().map(|p| format!(":(literal){p}")));
        }
        diff.files = all.into_iter().take(MAX_FILES).collect();

        if !specs.is_empty() {
            let mut args = vec![
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "-M",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                &base,
                "--",
            ];
            args.extend(specs.iter().map(String::as_str));
            let out = self.git(&args)?;
            ensure!(out.code == Some(0), "git diff failed: {}", out.stderr);
            diff.patch = String::from_utf8_lossy(&out.stdout).into_owned();
            diff.truncated |= out.overflow | cut(&mut diff.patch, max_chars);
        }

        let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
        args.extend(spec.as_deref());
        diff.untracked = nul_list(&self.git_ok(&args)?).into_iter().take(MAX_UNTRACKED).collect();
        if !diff.withheld.is_empty() {
            diff.note = Some(format!("{} not shown: {SECRET_WHY}", diff.withheld.join(", ")));
        }
        Ok(diff)
    }

    /// The last `count` commits (at most 100), newest first; none before the first commit.
    pub fn log(&self, count: usize) -> Result<Vec<Commit>> {
        self.need_repo("history")?;
        if !self.has_head()? {
            return Ok(Vec::new());
        }
        let n = format!("-n{}", count.clamp(1, MAX_LOG));
        let out = self.git_ok(&["log", n.as_str(), "--no-color", "--format=%h%x1f%s%x1f%cr%x1f%cI%x1f%an%x1e"])?;
        let text = String::from_utf8_lossy(&out);
        Ok(text
            .split('\x1e')
            .filter_map(|rec| {
                let mut f = rec.trim_matches('\n').split('\x1f').map(str::to_string);
                Some(Commit { hash: f.next()?, subject: f.next()?, ago: f.next()?, time: f.next()?, author: f.next()? })
            })
            .collect())
    }

    /// Tracked files and untracked ones git doesn't ignore (every file below the folder when
    /// it isn't a repository), sorted; `under` limits it to a folder, `name` to file names
    /// containing it (or matching it, with `*` and `?`). At most `max` files.
    pub fn list(&self, under: Option<&str>, name: Option<&str>, max: usize) -> Result<Listing> {
        let (mut files, incomplete) = if self.is_repo() {
            let spec = self.pathspec(under)?;
            let mut args = vec!["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--deduplicate", "--"];
            args.extend(spec.as_deref());
            let out = self.git(&args)?;
            ensure!(out.code == Some(0), "git ls-files failed: {}", out.stderr);
            paths_of(&out)
        } else {
            let start = self.resolve(under.unwrap_or(""))?;
            let (found, incomplete) = walk(&self.canon, &start, WALK_MAX, |_| false);
            (found.into_iter().map(|f| f.path).collect(), incomplete)
        };
        if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
            files.retain(|f| name_matches(f, name));
        }
        files.sort();
        let total = files.len();
        files.truncate(max);
        Ok(Listing { files, total, incomplete })
    }

    /// Lines `from..=to` (1-based; all when None) of one text file, at most `max_chars`
    /// characters. Refuses folders, binary files and secret-looking files.
    pub fn read(&self, path: &str, lines: Option<(usize, usize)>, max_chars: usize) -> Result<FileText> {
        let rel = self.resolve(path)?;
        if is_secret(&rel) || is_secret(path) {
            bail!("won't read {}: {SECRET_WHY}", if rel.is_empty() { path } else { rel.as_str() });
        }
        let full = self.full(&rel);
        ensure!(!rel.is_empty() && !full.is_dir(), "{} is a folder: list it instead", if rel.is_empty() { "." } else { rel.as_str() });
        ensure!(full.is_file(), "there's no file {rel} in {}", self.shown.display());

        let mut file = fs::File::open(&full).with_context(|| format!("can't open {rel}"))?;
        let mut head = Vec::new();
        (&mut file).take(BINARY_SNIFF as u64).read_to_end(&mut head).with_context(|| format!("can't read {rel}"))?;
        ensure!(!head.contains(&0), "{rel} is a binary file, so it isn't read as text");
        let mut reader = BufReader::new(Cursor::new(head).chain(file));

        let (from, to) = lines.map_or((1, usize::MAX), |(a, b)| (a.max(1), b.max(a.max(1))));
        let (mut text, mut chars, mut last) = (String::new(), 0, from - 1);
        // `full`: the character cap is reached; `truncated`: something in the range is left out.
        let (mut full, mut truncated) = (false, false);
        let (mut n, mut bytes, mut total) = (0, 0, None);
        let mut buf = Vec::new();
        while bytes <= COUNT_LIMIT {
            let (got, cut_line) = read_line_capped(&mut reader, &mut buf, LINE_BYTES, COUNT_LIMIT + 1 - bytes)
                .with_context(|| format!("can't read {rel}"))?;
            if got == 0 {
                total = Some(n);
                break;
            }
            n += 1;
            bytes += got;
            if (from..=to).contains(&n) && !full {
                let mut line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                if cut_line {
                    line.push('…');
                    truncated = true;
                }
                let room = max_chars.saturating_sub(chars);
                let len = line.chars().count() + 1;
                if room == 0 {
                    (full, truncated) = (true, true);
                } else if len > room {
                    text.extend(line.chars().take(room));
                    (chars, last, full, truncated) = (max_chars, n, true, true);
                } else {
                    text.push_str(&line);
                    text.push('\n');
                    (chars, last) = (chars + len, n);
                }
            }
        }
        match total {
            Some(total) => ensure!(from <= total.max(1), "{rel} has only {total} lines"),
            None => {
                // Stopped at COUNT_LIMIT.
                ensure!(n >= from, "{rel} is too big: only lines in its first {} MB can be read", COUNT_LIMIT >> 20);
                truncated |= last < to;
            }
        }
        Ok(FileText { path: rel, text, from, to: last, lines: total, truncated })
    }

    /// Lines containing `query` in tracked files (in every file when the folder isn't a
    /// repository), case ignored; `regex` reads it as an extended regular expression. `under`
    /// limits it to a file or folder. Secret-looking and binary files aren't searched. At most
    /// `max` matches.
    pub fn search(&self, query: &str, regex: bool, under: Option<&str>, max: usize) -> Result<Search> {
        ensure!(!query.trim().is_empty(), "nothing to search for");
        ensure!(!query.contains(['\n', '\r', '\0']), "the search must be one line");
        let spec = self.pathspec(under)?;
        // One more than wanted per file, so a cut list is noticed.
        let per_file = format!("-m{}", max + 1);
        let mut args = vec!["grep"];
        if !self.is_repo() {
            args.extend(["--no-index", "--exclude-standard"]);
        }
        args.extend(["-n", "-z", "-I", "-i", "--no-color", per_file.as_str(), if regex { "-E" } else { "-F" }, "-e", query, "--"]);
        args.extend(spec.as_deref());
        let excludes = secret_excludes();
        args.extend(excludes.iter().map(String::as_str));
        let out = self.git(&args)?;
        match out.code {
            Some(0) => {}
            Some(1) if out.stderr.is_empty() => return Ok(Search::default()),
            _ => bail!("the search failed: {}", out.stderr),
        }

        let text = String::from_utf8_lossy(&out.stdout);
        let mut search = Search { truncated: out.overflow, ..Search::default() };
        let mut checked: HashMap<&str, bool> = HashMap::new();
        for rec in text.split('\n') {
            let mut f = rec.splitn(3, '\0');
            let (Some(path), Some(line), Some(found)) = (f.next(), f.next(), f.next()) else { continue };
            let Ok(line) = line.parse() else { continue };
            let ok = *checked.entry(path).or_insert_with(|| !is_secret(path) && self.inside(path));
            if !ok {
                continue;
            }
            if search.matches.len() == max {
                search.truncated = true;
                break;
            }
            let mut found = found.trim().to_string();
            if cut(&mut found, MATCH_CHARS) {
                found.push('…');
            }
            search.matches.push(Match { path: path.to_string(), line, text: found });
        }
        Ok(search)
    }

    fn need_repo(&self, what: &str) -> Result<()> {
        ensure!(self.is_repo(), "{} isn't a git repository, so it has no {what}", self.shown.display());
        Ok(())
    }

    /// Runs git in the root.
    fn git(&self, args: &[&str]) -> Result<GitOut> {
        run_git(&self.shown, &self.overrides, args, GIT_TIMEOUT)
    }

    /// [`Project::git`]'s output; a non-zero exit is an error with git's message.
    fn git_ok(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.git(args)?;
        ensure!(out.code == Some(0), "git {} failed: {}", args.first().copied().unwrap_or(""), out.stderr);
        Ok(out.stdout)
    }

    fn has_head(&self) -> Result<bool> {
        Ok(self.git(&["rev-parse", "--verify", "-q", "HEAD^{commit}"])?.code == Some(0))
    }

    /// What the working tree is compared with: HEAD, or the empty tree before the first commit.
    fn base(&self) -> Result<String> {
        if self.has_head()? {
            return Ok("HEAD".into());
        }
        let format = self.git_ok(&["rev-parse", "--show-object-format"])?;
        Ok(if format.starts_with(b"sha256") {
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        } else {
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        }
        .into())
    }

    /// `path` as a literal git pathspec (None for none or the root).
    fn pathspec(&self, path: Option<&str>) -> Result<Option<String>> {
        let Some(path) = path.filter(|p| !p.trim().is_empty()) else { return Ok(None) };
        let rel = self.resolve(path)?;
        Ok((!rel.is_empty()).then(|| format!(":(literal){rel}")))
    }

    /// `given` (a path inside the project, `/` or `\` between parts) relative to the root with
    /// `/`, "" for the root itself, named as it is on disk as far as it exists. Refuses absolute
    /// paths, drive letters, streams, `..`, git's own folder, and anything that leads out of the
    /// root through a link or junction.
    fn resolve(&self, given: &str) -> Result<String> {
        let given = given.trim();
        let outside = || anyhow!("{given:?} isn't a path inside the project ({})", self.shown.display());
        if given.contains([':', '\0']) || given.starts_with(['/', '\\']) {
            return Err(outside());
        }
        let mut parts = Vec::new();
        for part in given.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." => return Err(outside()),
                _ => parts.push(part),
            }
        }
        // The longest existing part, links and junctions followed, must stay inside.
        let mut n = parts.len();
        let base = loop {
            let p = parts[..n].iter().fold(self.canon.clone(), |p, c| p.join(c));
            match fs::canonicalize(&p) {
                Ok(c) => break c,
                Err(_) if n > 0 => n -= 1,
                Err(e) => return Err(e).with_context(|| format!("can't open {}", self.shown.display())),
            }
        };
        let inside = base.strip_prefix(&self.canon).map_err(|_| outside())?;
        let mut rel: Vec<String> = inside.iter().map(|c| c.to_string_lossy().into_owned()).collect();
        rel.extend(parts[n..].iter().map(|p| p.to_string()));
        if rel.iter().any(|p| p.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git")) {
            bail!("{given:?} is in git's own folder, which isn't looked at");
        }
        Ok(rel.join("/"))
    }

    /// `rel` (from [`Project::resolve`] or git) as a full path.
    fn full(&self, rel: &str) -> PathBuf {
        rel.split('/').filter(|p| !p.is_empty()).fold(self.canon.clone(), |p, c| p.join(c))
    }

    /// Whether `rel` exists and, links and junctions followed, is inside the root.
    fn inside(&self, rel: &str) -> bool {
        fs::canonicalize(self.full(rel)).is_ok_and(|c| c.starts_with(&self.canon))
    }
}

/// Whether `path` (`/` or `\` between parts) looks like a secrets file or is in a secrets folder:
/// a part matches [`SECRET_NAMES`], it is inside one of [`SECRET_DIRS`], or, unless the file is
/// code or docs ([`CODE_OR_DOCS`]), a part matches [`SECRET_WORDS`].
pub fn is_secret(path: &str) -> bool {
    let parts: Vec<&str> =
        path.split(['/', '\\']).map(|part| part.trim_end_matches(['.', ' '])).filter(|part| !part.is_empty()).collect();
    let in_dir = SECRET_DIRS.iter().any(|dir| {
        let dir: Vec<&str> = dir.split('/').collect();
        parts.windows(dir.len()).any(|w| w.iter().zip(&dir).all(|(a, b)| a.eq_ignore_ascii_case(b)))
    });
    let code = parts
        .last()
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(stem, ext)| !stem.is_empty() && CODE_OR_DOCS.iter().any(|c| c.eq_ignore_ascii_case(ext)));
    let names: &[&str] = if code { &[] } else { SECRET_WORDS };
    in_dir || parts.iter().any(|part| SECRET_NAMES.iter().chain(names).any(|p| glob(p, part)))
}

/// Git pathspecs leaving out files with secret names and everything in such folders and in
/// [`SECRET_DIRS`]. (Git can't tell code from other files, so [`SECRET_WORDS`] are left to
/// [`is_secret`].)
fn secret_excludes() -> Vec<String> {
    SECRET_NAMES
        .iter()
        .chain(SECRET_DIRS)
        .flat_map(|p| [format!(":(exclude,icase,glob)**/{p}"), format!(":(exclude,icase,glob)**/{p}/**")])
        .collect()
}

/// `*` and `?` matching without case.
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    while j < t.len() {
        if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
            (i, j) = (i + 1, j + 1);
        } else if i < p.len() && p[i] == '*' {
            (star, mark, i) = (Some(i), j, i + 1);
        } else if let Some(s) = star {
            (i, mark) = (s + 1, mark + 1);
            j = mark;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}

/// Whether the file name in `path` contains `filter` (without case), or matches it when it has
/// `*` or `?`.
fn name_matches(path: &str, filter: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    if filter.contains(['*', '?']) {
        glob(filter, name)
    } else {
        name.to_lowercase().contains(&filter.to_lowercase())
    }
}

/// Cuts `s` to `max` characters; whether it was longer.
fn cut(s: &mut String, max: usize) -> bool {
    match s.char_indices().nth(max) {
        Some((at, _)) => {
            s.truncate(at);
            true
        }
        None => false,
    }
}

/// `p` without the `\\?\` prefix canonical paths have.
fn plain(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// NUL-separated paths.
fn nul_list(out: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(out).split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect()
}

/// The NUL-separated paths git printed, without the cut last one when the output was longer
/// than [`OUT_CAP`]; and whether it was.
fn paths_of(out: &GitOut) -> (Vec<String>, bool) {
    let mut paths = nul_list(&out.stdout);
    if out.overflow {
        paths.pop();
    }
    (paths, out.overflow)
}

/// Reads one line (through its `\n`) from `r` into `buf`, keeping at most `keep` bytes of it and
/// reading at most `budget` bytes. Returns the bytes read and whether some of the line was
/// dropped.
fn read_line_capped(r: &mut impl BufRead, buf: &mut Vec<u8>, keep: usize, budget: usize) -> std::io::Result<(usize, bool)> {
    buf.clear();
    let (mut used, mut cut) = (0, false);
    while used < budget {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let end = chunk.iter().position(|&b| b == b'\n').map(|i| i + 1);
        let part = &chunk[..end.unwrap_or(chunk.len()).min(budget - used)];
        let room = keep.saturating_sub(buf.len());
        cut |= part.len() > room;
        buf.extend_from_slice(&part[..part.len().min(room)]);
        let len = part.len();
        r.consume(len);
        used += len;
        if end.is_some_and(|e| e == len) {
            break;
        }
    }
    Ok((used, cut))
}

/// Config switching off every filter driver git knows of in `dir` (`filter.<name>.*` from the
/// system, global and repository config), so no clean, smudge or process program runs, git LFS
/// included: an empty command is no filter, and none is required.
fn filter_overrides(dir: &Path) -> Result<Vec<(String, String)>> {
    let out = run_git(dir, &[], &["config", "--null", "--get-regexp", r"^filter\."], GIT_TIMEOUT)?;
    match out.code {
        Some(0) => {}
        Some(1) => return Ok(Vec::new()),
        _ => bail!("git can't read its filter settings in {}: {}", dir.display(), out.stderr),
    }
    let mut drivers: Vec<String> = Vec::new();
    for entry in String::from_utf8_lossy(&out.stdout).split('\0') {
        let key = entry.split('\n').next().unwrap_or_default();
        let Some((driver, _)) = key.strip_prefix("filter.").and_then(|k| k.rsplit_once('.')) else { continue };
        if !drivers.iter().any(|d| d == driver) {
            drivers.push(driver.to_string());
        }
    }
    Ok(drivers
        .iter()
        .flat_map(|d| {
            [("process", ""), ("clean", ""), ("smudge", ""), ("required", "false")]
                .map(|(k, v)| (format!("filter.{d}.{k}"), v.to_string()))
        })
        .collect())
}

/// `git status --porcelain=v2 --branch -z`.
fn parse_status(out: &[u8]) -> Status {
    let text = String::from_utf8_lossy(out);
    let mut st = Status::default();
    let mut recs = text.split('\0');
    while let Some(rec) = recs.next() {
        if let Some(header) = rec.strip_prefix("# ") {
            let (key, value) = header.split_once(' ').unwrap_or((header, ""));
            match key {
                "branch.oid" => st.commit = (value != "(initial)").then(|| value.chars().take(7).collect()),
                "branch.head" => st.branch = (value != "(detached)").then(|| value.to_string()),
                "branch.upstream" => st.upstream = Some(value.to_string()),
                "branch.ab" => {
                    for n in value.split(' ') {
                        if let Some(a) = n.strip_prefix('+') {
                            st.ahead = a.parse().unwrap_or(0);
                        } else if let Some(b) = n.strip_prefix('-') {
                            st.behind = b.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let fields: Vec<&str> = match rec.as_bytes().first() {
            Some(b'1') => rec.splitn(9, ' ').collect(),
            Some(b'2') => rec.splitn(10, ' ').collect(),
            Some(b'u') => rec.splitn(11, ' ').collect(),
            Some(b'?') => rec.splitn(2, ' ').collect(),
            _ => continue,
        };
        let Some(&path) = fields.last() else { continue };
        let xy: Vec<char> = fields.get(1).map(|f| f.chars().collect()).unwrap_or_default();
        let change = match fields[0] {
            "?" => Change { path: path.to_string(), from: None, staged: None, unstaged: Some(Kind::Untracked) },
            "u" => Change {
                path: path.to_string(),
                from: None,
                staged: Some(Kind::Conflicted),
                unstaged: Some(Kind::Conflicted),
            },
            kind => Change {
                path: path.to_string(),
                from: if kind == "2" { recs.next().map(str::to_string) } else { None },
                staged: xy.first().and_then(|&c| kind_of(c)),
                unstaged: xy.get(1).and_then(|&c| kind_of(c)),
            },
        };
        st.total += 1;
        if st.files.len() < MAX_FILES {
            st.files.push(change);
        }
    }
    st
}

fn kind_of(c: char) -> Option<Kind> {
    Some(match c {
        'A' => Kind::Added,
        'M' => Kind::Modified,
        'D' => Kind::Deleted,
        'R' => Kind::Renamed,
        'C' => Kind::Copied,
        'T' => Kind::TypeChanged,
        'U' => Kind::Conflicted,
        _ => return None,
    })
}

/// `git diff --numstat -z`: `added\tdeleted\tpath\0`, or for a rename
/// `added\tdeleted\t\0old\0new\0`; `-` counts for a binary file.
fn parse_numstat(out: &[u8]) -> Vec<DiffFile> {
    let text = String::from_utf8_lossy(out);
    let mut recs = text.split('\0');
    let mut files = Vec::new();
    while let Some(rec) = recs.next() {
        let mut f = rec.trim_start_matches('\n').splitn(3, '\t');
        let (Some(a), Some(d), Some(p)) = (f.next(), f.next(), f.next()) else { continue };
        let (path, from) = if p.is_empty() {
            let (Some(old), Some(new)) = (recs.next(), recs.next()) else { break };
            (new.to_string(), Some(old.to_string()))
        } else {
            (p.to_string(), None)
        };
        files.push(DiffFile { path, from, added: a.parse().ok(), deleted: d.parse().ok(), binary: a == "-" });
    }
    files
}

/// A file found by [`walk`].
struct Found {
    path: String,
    modified: Option<SystemTime>,
}

/// The files below `root`/`start` (relative, `/`), sorted per folder, without following links
/// or junctions and skipping `.git` and folders `skip` names; at most `max` entries looked at
/// (then also true).
fn walk(root: &Path, start: &str, max: usize, skip: impl Fn(&str) -> bool) -> (Vec<Found>, bool) {
    let mut found = Vec::new();
    let mut seen = 0;
    let mut todo = vec![start.to_string()];
    while let Some(dir) = todo.pop() {
        let full = dir.split('/').filter(|p| !p.is_empty()).fold(root.to_path_buf(), |p, c| p.join(c));
        let Ok(entries) = fs::read_dir(&full) else { continue };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for e in entries {
            seen += 1;
            if seen > max {
                return (found, true);
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let path = if dir.is_empty() { name.clone() } else { format!("{dir}/{name}") };
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if !name.eq_ignore_ascii_case(".git") && !skip(&name) {
                    subdirs.push(path);
                }
            } else {
                found.push(Found { path, modified: e.metadata().ok().and_then(|m| m.modified().ok()) });
            }
        }
        todo.extend(subdirs.into_iter().rev());
    }
    (found, false)
}

/// What a finished git printed.
#[derive(Debug)]
struct GitOut {
    code: Option<i32>,
    stdout: Vec<u8>,
    /// stdout was longer than [`OUT_CAP`] and was cut.
    overflow: bool,
    stderr: String,
}

/// Runs `git ARGS` in `dir` with `overrides` as extra config: no window, stdin null, inherited
/// `GIT_*` settings dropped, `GIT_OPTIONAL_LOCKS=0`, no pager. It runs in its own job object, so
/// after `timeout` git and everything it started (the real git behind Git for Windows'
/// launcher, filters, sub-gits) are stopped, as is anything still running when it exits.
fn run_git(dir: &Path, overrides: &[(String, String)], args: &[&str], timeout: Duration) -> Result<GitOut> {
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::WaitForSingleObject;

    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|n| n.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("GIT_"))) {
            cmd.env_remove(&name);
        }
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0").arg("--no-pager");
    if !overrides.is_empty() {
        cmd.env("GIT_CONFIG_COUNT", overrides.len().to_string());
        for (i, (key, value)) in overrides.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key).env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
    }
    for c in GIT_CONFIG {
        cmd.args(["-c", c]);
    }
    cmd.args(args).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let verb = args.first().copied().unwrap_or("");
    let job = Job::new(Priority::Normal)?;
    let mut child = start_in_job(&mut cmd, &job, resume_threads).context("starting git (is Git for Windows installed?)")?;
    let stdout = child.stdout.take().map(|p| read_capped(p, OUT_CAP));
    let stderr = child.stderr.take().map(|p| read_capped(p, 64 << 10));

    let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1).min(u32::MAX - 1);
    // SAFETY: the handle belongs to `child`, which is alive for the whole call.
    let waited = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms) };
    if waited != WAIT_OBJECT_0 {
        job.kill();
        let _ = child.wait();
        bail!("`git {verb}` didn't finish within {} s and was stopped", timeout.as_secs());
    }
    let status = child.wait().with_context(|| format!("waiting for `git {verb}`"))?;
    let take = |rx: Option<mpsc::Receiver<(Vec<u8>, bool)>>| rx.and_then(|rx| rx.recv_timeout(PIPE_GRACE).ok()).unwrap_or_default();
    let (stdout, overflow) = take(stdout);
    let (stderr, _) = take(stderr);
    Ok(GitOut {
        code: status.code(),
        stdout,
        overflow,
        stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
    })
}

// ---------------------------------------------------------------------------------------------
// Vocabulary

/// A project's words are rebuilt after this long (or when HEAD moves).
const VOCAB_AGE: Duration = Duration::from_secs(300);
/// How long the first [`vocabulary`] call for a folder waits for the words.
const VOCAB_FIRST_WAIT: Duration = Duration::from_secs(1);
/// Words kept per project.
const VOCAB_KEEP: usize = 200;
/// Most file paths looked at, and most recently changed files read for identifiers.
const VOCAB_PATHS: usize = 20_000;
const VOCAB_RECENT: usize = 20;
/// Files bigger than this aren't read for identifiers.
const VOCAB_FILE_BYTES: u64 = 256 << 10;

/// One folder's words, built in the background.
#[derive(Default)]
struct Slot {
    words: Option<Vec<String>>,
    built: Option<Instant>,
    /// HEAD when they were built ([`head_marker`]).
    head: Option<String>,
    dirs: Option<GitDirs>,
    building: bool,
}

type Shared = Arc<(Mutex<Slot>, Condvar)>;

static VOCAB: LazyLock<Mutex<HashMap<PathBuf, Shared>>> = LazyLock::new(Default::default);

/// Words someone may say about the project in `folder`, as speech-to-text hotwords: its name,
/// its file and folder names, and identifiers in recently changed files, split into words
/// (snake_case, kebab-case, camelCase, dots), lowercase, without very common English and code
/// words or pieces under 3 letters; the most frequent first, at most `max`.
///
/// Cached per folder and rebuilt in the background after 5 minutes or when HEAD moves; the
/// cached answer takes well under 5 ms. The first call for a folder waits up to 1 s for git and
/// returns nothing if that isn't enough (the words come with a later call).
pub fn vocabulary(folder: &Path, max: usize) -> Vec<String> {
    vocabulary_aged(folder, max, VOCAB_AGE, VOCAB_FIRST_WAIT)
}

fn vocabulary_aged(folder: &Path, max: usize, max_age: Duration, first_wait: Duration) -> Vec<String> {
    let Ok(key) = fs::canonicalize(folder) else { return Vec::new() };
    let shared = VOCAB.lock().unwrap_or_else(PoisonError::into_inner).entry(key.clone()).or_default().clone();
    let (lock, ready) = &*shared;
    let mut slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let stale = slot.built.is_none_or(|at| at.elapsed() >= max_age) || slot.dirs.as_ref().and_then(head_marker) != slot.head;
    if stale && !slot.building {
        slot.building = true;
        let shared = shared.clone();
        std::thread::spawn(move || rebuild(&key, &shared));
    }
    if slot.words.is_none() {
        slot = ready.wait_timeout_while(slot, first_wait, |s| s.words.is_none()).unwrap_or_else(PoisonError::into_inner).0;
    }
    slot.words.as_ref().map(|w| w.iter().take(max).cloned().collect()).unwrap_or_default()
}

/// Builds `folder`'s words into its slot (none when that fails: tried again after
/// [`VOCAB_AGE`] or when HEAD moves).
fn rebuild(folder: &Path, shared: &Shared) {
    let built = std::panic::catch_unwind(|| build_vocab(folder)).ok().and_then(Result::ok);
    let (words, dirs, head) = built.unwrap_or_default();
    let (lock, ready) = &**shared;
    let mut slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
    *slot = Slot { words: Some(words), built: Some(Instant::now()), head, dirs, building: false };
    ready.notify_all();
}

type Built = (Vec<String>, Option<GitDirs>, Option<String>);

fn build_vocab(folder: &Path) -> Result<Built> {
    let p = Project::open(folder)?;
    let head = p.git.as_ref().and_then(head_marker);
    let mut score: HashMap<String, u32> = HashMap::new();
    let mut add = |text: &str, weight: u32| {
        for w in split_words(text).into_iter().filter(|w| keep(w)) {
            *score.entry(w).or_default() += weight;
        }
    };

    // The project's own name comes first: whole ("rogerroger") and in pieces.
    let mut first = Vec::new();
    if let Some(name) = p.shown.file_name() {
        let name = name.to_string_lossy();
        let whole = name.to_lowercase();
        if whole.chars().all(char::is_alphabetic) && keep(&whole) {
            first.push(whole);
        }
        for w in split_words(&name).into_iter().filter(|w| keep(w)) {
            if !first.contains(&w) {
                first.push(w);
            }
        }
    }

    let (paths, recent) = if p.is_repo() {
        let paths = nul_list(&p.git_ok(&["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--deduplicate"])?);
        let mut recent: Vec<String> = p.status()?.files.into_iter().map(|c| c.path).collect();
        if p.has_head()? {
            recent.extend(nul_list(&p.git_ok(&["log", "-n10", "--no-renames", "--name-only", "--format=", "-z"])?));
        }
        (paths, recent)
    } else {
        let skip = |n: &str| n.starts_with('.') || ["node_modules", "target", "__pycache__", "venv"].contains(&n);
        let (mut found, _) = walk(&p.canon, "", VOCAB_PATHS, skip);
        found.sort_by_key(|f| std::cmp::Reverse(f.modified));
        let recent = found.iter().take(VOCAB_RECENT).map(|f| f.path.clone()).collect();
        (found.into_iter().map(|f| f.path).collect(), recent)
    };

    let mut folders = HashSet::new();
    for path in paths.iter().take(VOCAB_PATHS) {
        let mut parts: Vec<&str> = path.split('/').collect();
        let file = parts.pop().unwrap_or_default();
        add(file, 1);
        for i in 1..=parts.len() {
            if folders.insert(parts[..i].join("/")) {
                add(parts[i - 1], 1);
            }
        }
    }

    let mut read = HashSet::new();
    for path in recent {
        if read.len() == VOCAB_RECENT {
            break;
        }
        if is_secret(&path) || !read.insert(path.clone()) {
            continue;
        }
        add(&path, 3);
        let full = p.full(&path);
        let small = fs::metadata(&full).is_ok_and(|m| m.is_file() && m.len() <= VOCAB_FILE_BYTES);
        let Some(bytes) = small.then(|| fs::read(&full).ok()).flatten() else { continue };
        if bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0) || !p.inside(&path) {
            continue;
        }
        // Each word once per file: spread over files and names counts, not repetition.
        let mut words: HashMap<String, u32> = HashMap::new();
        for token in String::from_utf8_lossy(&bytes).split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if token.len() >= 3 && token.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                let pieces = split_words(token);
                let weight = if pieces.len() > 1 { 2 } else { 1 };
                for w in pieces.into_iter().filter(|w| keep(w)) {
                    let e = words.entry(w).or_default();
                    *e = (*e).max(weight);
                }
            }
        }
        for (w, weight) in words {
            add(&w, weight);
        }
    }

    let mut ranked: Vec<(String, u32)> = score.into_iter().filter(|(w, _)| !first.contains(w)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    first.extend(ranked.into_iter().map(|(w, _)| w));
    first.truncate(VOCAB_KEEP);
    Ok((first, p.git, head))
}

/// What HEAD points at, from git's files (no git run): the HEAD line and its branch's commit.
fn head_marker(d: &GitDirs) -> Option<String> {
    let head = fs::read_to_string(d.git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let Some(name) = head.strip_prefix("ref: ") else { return Some(head.to_string()) };
    let file = |dir: &Path| fs::read_to_string(name.split('/').fold(dir.to_path_buf(), |p, c| p.join(c))).ok();
    let target = file(&d.git_dir).or_else(|| file(&d.common_dir)).unwrap_or_else(|| {
        // The branch is only in packed-refs: its size and time stand in for it.
        fs::metadata(d.common_dir.join("packed-refs")).map(|m| format!("{} {:?}", m.len(), m.modified().ok())).unwrap_or_default()
    });
    Some(format!("{name} {}", target.trim()))
}

/// `text` split into lowercase words: at anything not a letter or digit, between a lowercase and
/// an uppercase letter, before the last capital of a run followed by lowercase (`HTTPServer`),
/// and between letters and digits.
fn split_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for run in text.split(|c: char| !c.is_alphanumeric()) {
        let chars: Vec<char> = run.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let (a, b) = (chars[i - 1], chars[i]);
            let boundary = (a.is_lowercase() && b.is_uppercase())
                || a.is_alphabetic() != b.is_alphabetic()
                || (a.is_uppercase() && b.is_uppercase() && chars.get(i + 1).is_some_and(|c| c.is_lowercase()));
            if boundary {
                out.push(chars[start..i].iter().collect::<String>().to_lowercase());
                start = i;
            }
        }
        if start < chars.len() {
            out.push(chars[start..].iter().collect::<String>().to_lowercase());
        }
    }
    out
}

/// Whether a word from [`split_words`] is worth a hotword: 3 to 24 letters with a vowel, and not
/// a common English or code word ([`common`]).
fn keep(word: &str) -> bool {
    let n = word.chars().count();
    (3..=24).contains(&n)
        && word.chars().all(char::is_alphabetic)
        && word.contains(['a', 'e', 'i', 'o', 'u', 'y'])
        && !common(word)
}

/// Whether `word` or its stem (without a plural, -ing or -ed ending) is in [`STOP_WORDS`].
fn common(word: &str) -> bool {
    let stem = |end: &str, add: &str| {
        word.strip_suffix(end).is_some_and(|s| s.len() >= 2 && STOP.contains(format!("{s}{add}").as_str()))
    };
    STOP.contains(word)
        || stem("s", "")
        || stem("es", "")
        || stem("ies", "y")
        || stem("ing", "")
        || stem("ing", "e")
        || stem("ed", "")
        || stem("d", "")
        || stem("er", "")
        || stem("ers", "")
}

static STOP: LazyLock<HashSet<&'static str>> = LazyLock::new(|| STOP_WORDS.split_whitespace().collect());

/// About the thousand most common English words, then words most codebases have: speech-to-text
/// knows them already, and boosting them only makes it hear them where they weren't said.
const STOP_WORDS: &str = "
    able about above across act action active actually add address after again against age ago
    agree ahead air all allow almost alone along already also although always among amount and
    animal another answer any anyone anything appear apply approach area argue arm around arrive
    art article ask attack attention available avoid away baby back bad bag ball bank bar base
    beat beautiful because become bed been before begin behavior behind being believe below
    benefit best better between beyond big bill bit black blood blue board body book born both box
    boy break bring brother budget build building business but buy call camera campaign can
    cancer candidate capital car card care career carry case catch cause cell center central
    century certain certainly chair challenge chance change character charge check child choice
    choose church citizen city civil claim class clear clearly close coach cold collection college
    color come commercial common community company compare computer concern condition conference
    consider consumer contain continue control cost could country couple course court cover
    create crime cultural culture cup current customer cut dark data daughter day dead deal death
    debate decade decide decision deep defense degree describe design despite detail determine
    develop development did die difference different difficult dinner direction director
    discover discuss discussion disease does doctor dog done door down draw dream drive drop drug
    during each early east easy eat economic economy edge education effect effort eight either
    election else employee end energy enjoy enough enter entire environment environmental
    especially establish etc even evening event ever every everybody everyone everything evidence
    exactly example executive exist expect experience expert explain eye face fact factor fail
    fall false family far fast father fear federal feel feeling few field fight figure fill film
    final finally financial find fine finger finish fire firm first fish five floor fly focus
    follow food foot for force foreign forget form former forward four free friend from front
    full fund future game garden gas general generation get girl give glass goal goes going gone
    good got government great green ground group grow growth guess gun guy had hair half hand hang
    happen happy hard has have head health hear heart heat heavy help her here herself high him
    himself his history hit hold home hope hospital hot hotel hour house how however huge human
    hundred husband idea identify image imagine impact important improve include including
    increase indeed indicate individual industry information inside instead institution interest
    interesting international interview into investment involve issue item its itself job join
    just keep key kid kill kind kitchen know knowledge land language large last late later laugh
    law lawyer lay lead leader learn least leave left leg legal less let letter level lie life
    light like likely line list listen little live local long look lose loss lot love low machine
    made magazine main maintain major majority make man manage management manager many market
    marriage material matter may maybe mean measure media medical meet meeting member memory
    mention message method middle might military million mind minute miss mission model modern
    moment money month more morning most mother mouth move movement movie much music must myself
    name nation national natural nature near nearly necessary need neither network never new news
    newspaper next nice night none nor north not note nothing notice now number occur off offer
    office officer official often okay old once one only onto open operation opportunity option
    order organization other others our out outside over own owner page pain painting paper
    parent part participant particular particularly partner party pass past patient pattern pay
    peace people per perform performance perhaps period person personal phone physical pick
    picture piece place plan plant play player please point police policy political politics poor
    popular population position positive possible power practice prepare present president
    pressure pretty prevent price private probably problem process produce product production
    professional professor program project property protect prove provide public pull purpose
    push put quality question quickly quite race radio raise range rate rather reach read ready
    real reality realize really reason receive recent recently recognize record red reduce
    reflect region relate relationship religious remain remember remove report represent require
    research resource respond response responsibility rest result return reveal rich right rise
    risk road rock role room rule run running safe said same save say scene school science
    scientist score sea season seat second section security see seek seem sell send senior sense
    series serious serve service set seven several shake share she shoot short shot should
    shoulder show side sign significant similar simple simply since sing single sister sit site
    situation six size skill skin small smile social society soldier some somebody someone
    something sometimes son song soon sort sound source south southern space speak special
    specific speech spend sport spring staff stage stand standard star start state statement
    station stay step still stock stop store story strategy street strong structure student
    study stuff style subject success successful such suddenly suffer suggest summer support sure
    surface system table take taken talk task tax teach teacher team technology television tell
    ten tend term test than thank thanks that the their them themselves then theory there these
    they thing think third this those though thought thousand threat three through throughout
    throw thus time today together tonight too took top total tough toward town trade traditional
    training travel treat treatment tree trial trip trouble true truth try turn two type under
    understand unit until upon use used using usually value various very via victim view violence
    visit voice vote wait walk wall want war was watch water way weapon wear week weight well
    went were west western what whatever when where whether which while white who whole whom
    whose why wide wife will win wind window wish with within without woman wonder word work
    worker world worry would write writer wrong yard yeah year yes yet you young your yourself
    zero
    abs api app arc args argv arg array assert async auth await backend bin bool boolean box
    buffer byte bytes cache callback cargo catch cfg char chars child client clone cmd code com
    config console const content context copy count crate ctx debug def default delete deny
    derive dict dir directory display div doc docs double dyn edit editor elif element empty entry
    enum env equal err error eq exit export extends fake field file filter finally fixme flag
    float format frontend func function handle handler hash header helper host html http https
    impl implements import index info init inline input install instance int integer interface
    iter json lambda len lib license link load lock log loop map match max meta min mock mod
    module mut native nil node null num object org output package panel param params parse path
    pending port print printf println process prompt props protected pub python query queue
    reader readme ref regex reply request reset resolve router runtime script search select self
    serde server session setting settings setup src static str stream string struct sub sum
    super sync tab tag target temp text thread throws timeout timer title tmp todo toml tool trait
    tui undefined update url user util utils var vec version void warn web www yield
    are isn aren wasn doesn didn hasn haven couldn shouldn wouldn found enable enabled unwrap deref
    trim buf secs utf row length split rename replace folder duration atomic partial inner
";

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    /// A fresh folder under the temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "roger-project-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(plain(&fs::canonicalize(&dir).unwrap()))
        }

        fn write(&self, rel: &str, text: &str) {
            let path = rel.split('/').fold(self.0.clone(), |p, c| p.join(c));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        /// Runs git here (writing: test setup only), windowless.
        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
                .args(["-c", "core.autocrlf=false", "-c", "init.defaultBranch=main"])
                .args(args)
                .current_dir(&self.0)
                .stdin(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW.0)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        fn commit(&self, message: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--no-verify", "-m", message]);
        }

        fn project(&self) -> Project {
            Project::open(&self.0).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A repo with one commit: a source file, a README, a nested folder and an ignored folder.
    fn repo() -> TempDir {
        let t = TempDir::new();
        t.git(&["init", "-q"]);
        t.write("src/main.rs", "fn main() {\n    let parakeet_model = load();\n}\n");
        t.write("README.md", "# Demo\nhello world\n");
        t.write("docs/guide/intro.md", "Intro to the WakeWord spotter.\n");
        t.write(".gitignore", "target/\n");
        t.write("target/out.txt", "build output\n");
        t.commit("first commit");
        t
    }

    /// A junction `link` in `t` pointing at `target` (cmd's mklink, windowless).
    fn junction(t: &TempDir, link: &str, target: &Path) {
        let ok = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(t.0.join(link))
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .status()
            .unwrap()
            .success();
        assert!(ok, "mklink /J failed");
    }

    #[test]
    fn open_finds_the_repo_root_from_a_subfolder() {
        let t = repo();
        let p = Project::open(&t.0.join("docs").join("guide")).unwrap();
        assert!(p.is_repo());
        assert_eq!(p.canon, fs::canonicalize(&t.0).unwrap());
        assert!(!p.root().to_string_lossy().starts_with(r"\\?\"));
        assert!(Project::open(&t.0.join("missing")).is_err());
    }

    #[test]
    fn status_names_branch_upstream_and_every_kind_of_change() {
        let t = repo();
        t.git(&["branch", "base"]);
        t.write("README.md", "# Demo\nhello again\n");
        t.write("new.txt", "new\n");
        t.commit("second");
        t.git(&["branch", "--set-upstream-to=base"]);
        t.write("src/main.rs", "fn main() {}\n");
        t.write("staged.txt", "staged\n");
        t.git(&["add", "staged.txt"]);
        t.git(&["mv", "docs/guide/intro.md", "docs/guide/start.md"]);
        fs::remove_file(t.0.join("new.txt")).unwrap();
        t.write("notes/todo.txt", "untracked\n");

        let s = t.project().status().unwrap();
        assert_eq!(s.branch.as_deref(), Some("main"));
        assert_eq!(s.upstream.as_deref(), Some("base"));
        assert_eq!((s.ahead, s.behind), (1, 0));
        assert_eq!(s.commit.as_ref().map(String::len), Some(7));
        let find = |p: &str| s.files.iter().find(|c| c.path == p).unwrap_or_else(|| panic!("{p} in {s:?}"));
        assert_eq!(find("src/main.rs").unstaged, Some(Kind::Modified));
        assert_eq!(find("src/main.rs").staged, None);
        assert_eq!(find("staged.txt").staged, Some(Kind::Added));
        assert_eq!(find("new.txt").unstaged, Some(Kind::Deleted));
        let moved = find("docs/guide/start.md");
        assert_eq!((moved.staged, moved.from.as_deref()), (Some(Kind::Renamed), Some("docs/guide/intro.md")));
        assert_eq!(find("notes/todo.txt").unstaged, Some(Kind::Untracked));
        assert_eq!(s.total, 5);
        assert!(!s.files.iter().any(|c| c.path.starts_with("target/")));
    }

    #[test]
    fn status_never_writes_the_index() {
        let t = repo();
        let index = t.0.join(".git").join("index");
        // A touched file makes a normal `git status` refresh (rewrite) the index.
        std::thread::sleep(Duration::from_millis(1100));
        t.write("README.md", "# Demo\nhello world\n");
        let before = fs::metadata(&index).unwrap().modified().unwrap();
        t.project().status().unwrap();
        assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), before);
        assert!(!t.0.join(".git").join("index.lock").exists());
    }

    #[test]
    fn diff_never_writes_the_index() {
        let t = repo();
        let index = t.0.join(".git").join("index");
        // A touched file makes a normal `git diff HEAD` refresh (rewrite) the index.
        std::thread::sleep(Duration::from_millis(1100));
        t.write("README.md", "# Demo\nhello world\n");
        let before = fs::metadata(&index).unwrap().modified().unwrap();
        let d = t.project().diff(None, DIFF_CHARS).unwrap();
        assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), before);
        assert!(!t.0.join(".git").join("index.lock").exists());
        // The touched file isn't a change.
        assert!(d.files.is_empty() && d.patch.is_empty(), "{d:?}");

        // A new empty file is one, with nothing added or deleted.
        t.write("empty.txt", "");
        t.git(&["add", "empty.txt"]);
        let d = t.project().diff(None, DIFF_CHARS).unwrap();
        assert_eq!(d.files.iter().map(|f| (f.path.as_str(), f.added)).collect::<Vec<_>>(), [("empty.txt", Some(0))]);
    }

    #[test]
    fn filter_programs_never_run() {
        let t = repo();
        t.write(".gitattributes", "*.txt filter=marker\n");
        t.write("notes.txt", "one\n");
        t.commit("attributes");
        // A repository's own clean filter, required, that leaves a marker when it runs.
        t.git(&["config", "filter.marker.clean", "touch filter-ran.marker; cat"]);
        t.git(&["config", "filter.marker.required", "true"]);
        t.write("notes.txt", "two\n");
        let marker = t.0.join("filter-ran.marker");

        let p = t.project();
        assert!(p.overrides.iter().any(|(k, v)| k == "filter.marker.clean" && v.is_empty()), "{:?}", p.overrides);
        let s = p.status().unwrap();
        assert!(s.files.iter().any(|c| c.path == "notes.txt"));
        let d = p.diff(None, DIFF_CHARS).unwrap();
        assert!(d.patch.contains("+two"), "{}", d.patch);
        p.search("two", false, None, SEARCH_MAX).unwrap();
        assert!(!marker.exists(), "a filter ran");

        // The filter is real: plain git runs it.
        t.git(&["diff", "HEAD"]);
        assert!(marker.exists());
    }

    #[test]
    fn a_git_that_runs_too_long_is_stopped_with_everything_it_started() {
        let t = TempDir::new();
        // An alias runs through sh: git (behind Git for Windows' launcher) → sh → sleep.
        let alias = |name: &str, cmd: &str| format!("alias.{name}=!{cmd}");
        let quick = alias("quick", "echo done > quick.txt");
        run_git(&t.0, &[], &["-c", &quick, "quick"], GIT_TIMEOUT).unwrap();
        assert!(t.0.join("quick.txt").exists(), "the alias doesn't work");

        let hang = alias("hang", "sleep 3; echo done > hung.txt");
        let at = Instant::now();
        let err = run_git(&t.0, &[], &["-c", &hang, "hang"], Duration::from_secs(1)).unwrap_err();
        assert!(err.to_string().contains("didn't finish"), "{err}");
        assert!(at.elapsed() < Duration::from_secs(3));
        // Had sh or sleep survived, it would write this.
        std::thread::sleep(Duration::from_secs(4));
        assert!(!t.0.join("hung.txt").exists(), "a process git started kept running");
    }

    #[test]
    fn status_parses_detached_initial_and_conflicts() {
        let s = parse_status(b"# branch.oid (initial)\0# branch.head (detached)\0u UU N... 100644 100644 100644 100644 a b c both me.txt\0");
        assert_eq!((s.branch, s.commit, s.upstream), (None, None, None));
        assert_eq!(s.files[0].path, "both me.txt");
        assert_eq!(s.files[0].staged, Some(Kind::Conflicted));
    }

    #[test]
    fn diff_shows_staged_and_unstaged_changes_and_names_the_rest() {
        let t = repo();
        t.write("src/main.rs", "fn main() {\n    let parakeet_model = load_fast();\n}\n");
        t.write("added.txt", "brand new line\n");
        t.git(&["add", "added.txt"]);
        t.write("untracked.txt", "not added\n");
        t.write(".env", "API_KEY=supersecretvalue\n");
        t.write("config/app.secret.json", "{\"pw\": \"hunter2\"}\n");
        t.git(&["add", "-f", ".env", "config/app.secret.json"]);
        fs::write(t.0.join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
        t.git(&["add", "blob.bin"]);

        let d = t.project().diff(None, DIFF_CHARS).unwrap();
        assert!(d.patch.contains("+    let parakeet_model = load_fast();"), "{}", d.patch);
        assert!(d.patch.contains("+brand new line"));
        assert!(!d.patch.contains("supersecretvalue") && !d.patch.contains("hunter2"), "{}", d.patch);
        assert!(!d.patch.contains("blob.bin"));
        assert_eq!(d.withheld, [".env", "config/app.secret.json"]);
        assert!(d.note.as_deref().unwrap().contains("secrets file"));
        assert_eq!(d.untracked, ["untracked.txt"]);
        assert_eq!(d.total, 5);
        let main = d.files.iter().find(|f| f.path == "src/main.rs").unwrap();
        assert_eq!((main.added, main.deleted, main.binary), (Some(1), Some(1), false));
        assert!(d.files.iter().find(|f| f.path == "blob.bin").unwrap().binary);
        assert!(!d.truncated);
    }

    #[test]
    fn diff_limits_to_a_path_and_cuts_at_the_character_cap() {
        let t = repo();
        t.write("src/main.rs", &"changed line\n".repeat(200));
        t.write("README.md", "# Other\n");
        t.write("src/extra.txt", "untracked\n");
        let p = t.project();

        let d = p.diff(Some("src"), DIFF_CHARS).unwrap();
        assert_eq!(d.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["src/main.rs"]);
        assert_eq!(d.untracked, ["src/extra.txt"]);

        let d = p.diff(Some("src\\main.rs"), 100).unwrap();
        assert!(d.truncated);
        assert_eq!(d.patch.chars().count(), 100);
        assert!(p.diff(Some("../x"), DIFF_CHARS).is_err());
    }

    #[test]
    fn diff_and_log_work_before_the_first_commit() {
        let t = TempDir::new();
        t.git(&["init", "-q"]);
        t.write("a.txt", "first\n");
        t.git(&["add", "a.txt"]);
        let p = t.project();
        assert!(p.diff(None, DIFF_CHARS).unwrap().patch.contains("+first"));
        assert!(p.log(5).unwrap().is_empty());
        assert_eq!(p.status().unwrap().commit, None);
    }

    #[test]
    fn log_lists_recent_commits_newest_first() {
        let t = repo();
        t.write("b.txt", "b\n");
        t.commit("add b: with a colon");
        let log = t.project().log(1).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].subject, "add b: with a colon");
        assert_eq!(log[0].author, "Test");
        assert!(log[0].ago.contains("ago"), "{}", log[0].ago);
        assert!(log[0].time.starts_with("20"), "{}", log[0].time);
        assert_eq!(t.project().log(50).unwrap().len(), 2);
    }

    #[test]
    fn list_has_tracked_and_untracked_files_but_not_ignored_ones() {
        let t = repo();
        t.write("notes.txt", "untracked\n");
        let p = t.project();
        let all = p.list(None, None, LIST_MAX).unwrap();
        assert_eq!(all.files, [".gitignore", "README.md", "docs/guide/intro.md", "notes.txt", "src/main.rs"]);
        assert_eq!(all.total, 5);

        assert_eq!(p.list(Some("docs"), None, LIST_MAX).unwrap().files, ["docs/guide/intro.md"]);
        assert_eq!(p.list(None, Some("MAIN"), LIST_MAX).unwrap().files, ["src/main.rs"]);
        assert_eq!(p.list(None, Some("*.md"), LIST_MAX).unwrap().files, ["README.md", "docs/guide/intro.md"]);
        let capped = p.list(None, None, 2).unwrap();
        assert_eq!((capped.files.len(), capped.total), (2, 5));
        assert!(p.list(Some(".git"), None, LIST_MAX).is_err());
    }

    #[test]
    fn read_returns_a_line_range_up_to_the_cap() {
        let t = repo();
        t.write("lines.txt", &(1..=10).map(|i| format!("line {i}\r\n")).collect::<String>());
        let p = t.project();

        let r = p.read("lines.txt", Some((3, 4)), READ_CHARS).unwrap();
        assert_eq!(r.text, "line 3\nline 4\n");
        assert_eq!((r.from, r.to, r.lines, r.truncated), (3, 4, Some(10), false));

        let r = p.read("./lines.txt", None, 10).unwrap();
        assert_eq!(r.text, "line 1\nlin");
        assert_eq!((r.from, r.to, r.truncated), (1, 2, true));

        let r = p.read("lines.txt", Some((9, 99)), READ_CHARS).unwrap();
        assert_eq!((r.from, r.to), (9, 10));
        assert!(p.read("lines.txt", Some((20, 30)), READ_CHARS).unwrap_err().to_string().contains("only 10 lines"));
    }

    #[test]
    fn read_refuses_binary_files_folders_and_missing_files() {
        let t = repo();
        fs::write(t.0.join("img.png"), [137u8, 80, 78, 71, 0, 0]).unwrap();
        let p = t.project();
        assert!(p.read("img.png", None, READ_CHARS).unwrap_err().to_string().contains("binary"));
        assert!(p.read("src", None, READ_CHARS).unwrap_err().to_string().contains("folder"));
        assert!(p.read("nope.txt", None, READ_CHARS).is_err());
    }

    #[test]
    fn secret_files_are_never_read() {
        let t = repo();
        for name in [".env", ".ENV.local", "keys/server.pem", "id_rsa", "my_secrets/plain.txt", "auth_token.json", ".npmrc",
            "credentials.json", "config/secrets.yaml", "api_token.txt", ".token"] {
            t.write(name, "hunter2\n");
            let err = t.project().read(name, None, READ_CHARS).unwrap_err().to_string();
            assert!(err.contains("secrets file"), "{name}: {err}");
        }
        // Source code and docs named like that are fine.
        for name in ["src/tokenize.rs", "secret_manager.py", "docs/credentials.md"] {
            t.write(name, "fine\n");
            assert_eq!(t.project().read(name, None, READ_CHARS).unwrap().text, "fine\n", "{name}");
        }
    }

    #[test]
    fn secret_names_match_the_patterns() {
        for yes in [".env", ".env.production", "a/b/.Env", "server.PEM", "x.key", "c.pfx", "c.p12", "id_rsa.pub",
            "id_ed25519", ".git-credentials", ".npmrc", ".pypirc", "aws_credentials", "client_secret.json",
            "vault.kdbx", "secrets/a.txt", "x.pem.", "x.pem ", "credentials.json", "secrets.yaml", "token.txt",
            ".token", "api_token.txt", "src/.env.rs", "keys/deploy.key", ".env/notes.md",
            // Keys, logins and state files.
            "id_ecdsa", "id_dsa.pub", "putty.ppk", "AuthKey_X.p8", "release.jks", "app.keystore", "pub.asc",
            "backup.gpg", "secring.gpg", ".netrc", "_netrc", ".pgpass", ".yarnrc.yml", "composer/auth.json",
            ".htpasswd", "serviceAccountKey.json", "service-account-prod.json", "office.ovpn", "prod.env",
            "worker/.dev.vars", "terraform.tfstate", "terraform.tfstate.backup", "prod.tfvars", "passwords.txt",
            "etc/passwd",
            // Everything in login folders, code included.
            ".ssh/known_hosts", "home/.aws/config", ".AZURE/x.json", ".kube/config", ".docker/config.json",
            ".gnupg/pubring.kbx", ".config/gh/hosts.yml", ".ssh/helper.py",
            // Scripts and SQL aren't exempt from the looser names.
            "secrets.sh", "set_tokens.ps1", "credentials.sql", "deploy_secret.bat", "token.cmd"] {
            assert!(is_secret(yes), "{yes}");
        }
        for no in ["main.rs", "environment.md", "keyboard.rs", "docs/pem-notes.md", "src/env.rs", "monkey.txt",
            "tokenize.rs", "secret_manager.py", "src/secrets/store.ts", "TokenStream.JAVA", "credentials.md",
            ".config/other/x.yml", "gh/hosts.yml", "docker/compose.yml", "aws/main.rs", "environment.ts"] {
            assert!(!is_secret(no), "{no}");
        }
    }

    #[test]
    fn search_finds_tracked_lines_with_numbers() {
        let t = repo();
        t.write("src/lib.rs", "pub fn helper() {}\n// call HELPER(x) here\nlet y = helper_two();\n");
        t.write(".env", "helper=secret\n");
        t.write("keys/x.txt", "helper\n");
        t.write("my_secrets/a.txt", "helper\n");
        t.write("credentials.json", "{\"helper\": 1}\n");
        t.write("secret_store.py", "helper\n");
        t.git(&["add", "-f", "src/lib.rs", ".env", "my_secrets/a.txt", "credentials.json", "secret_store.py"]);
        t.write("untracked.rs", "helper\n");
        let p = t.project();

        let s = p.search("helper(", false, None, SEARCH_MAX).unwrap();
        let hits: Vec<_> = s.matches.iter().map(|m| (m.path.as_str(), m.line)).collect();
        assert_eq!(hits, [("src/lib.rs", 1), ("src/lib.rs", 2)]);
        assert_eq!(s.matches[1].text, "// call HELPER(x) here");

        // Secret-looking and untracked files aren't searched; code named like a secret is.
        let s = p.search("helper", false, None, SEARCH_MAX).unwrap();
        let hits: Vec<_> = s.matches.iter().map(|m| (m.path.as_str(), m.line)).collect();
        assert_eq!(hits, [("secret_store.py", 1), ("src/lib.rs", 1), ("src/lib.rs", 2), ("src/lib.rs", 3)]);

        let s = p.search(r"helper(_[a-z]+)?\(\)", true, None, SEARCH_MAX).unwrap();
        assert_eq!(s.matches.iter().map(|m| m.line).collect::<Vec<_>>(), [1, 3]);

        let s = p.search("helper", false, None, 1).unwrap();
        assert_eq!((s.matches.len(), s.truncated), (1, true));
        assert!(p.search("parakeet", false, Some("docs"), SEARCH_MAX).unwrap().matches.is_empty());
        assert_eq!(p.search("parakeet", false, Some("src"), SEARCH_MAX).unwrap().matches.len(), 1);
        assert!(p.search("nothing like this", false, None, SEARCH_MAX).unwrap().matches.is_empty());
        assert!(p.search("bad(", true, None, SEARCH_MAX).is_err());
        assert!(p.search("  ", false, None, SEARCH_MAX).is_err());
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let t = repo();
        let outside = TempDir::new();
        outside.write("private.txt", "outside text\n");
        junction(&t, "escape", &outside.0);
        let p = t.project();
        for bad in ["..", "../x", "src/../../x", "C:\\Windows\\win.ini", "C:/Windows", "/etc/passwd", "\\\\server\\share",
            "c:x", "README.md:stream", ".git/config", ".GIT/HEAD", "escape/private.txt", "escape"] {
            assert!(p.read(bad, None, READ_CHARS).is_err(), "read {bad}");
            assert!(p.list(Some(bad), None, LIST_MAX).is_err(), "list {bad}");
            assert!(p.diff(Some(bad), DIFF_CHARS).is_err(), "diff {bad}");
            assert!(p.search("x", false, Some(bad), SEARCH_MAX).is_err(), "search {bad}");
        }
        assert_eq!(p.resolve("src/./main.rs").unwrap(), "src/main.rs");
        assert_eq!(p.resolve("SRC\\Main.RS").unwrap(), "src/main.rs");
        assert_eq!(p.resolve("src/gone/file.rs").unwrap(), "src/gone/file.rs");
        assert_eq!(p.resolve(".").unwrap(), "");
    }

    #[test]
    fn a_folder_that_isnt_a_repo_can_be_listed_read_and_searched() {
        let t = TempDir::new();
        t.write("notes/plan.txt", "the plan: ship it\n");
        t.write("a.txt", "plan b\n");
        t.write(".env", "plan=secret\n");
        t.write(".ssh/id_ecdsa", "plan key\n");
        t.write(".config/gh/hosts.yml", "oauth_token: plan\n");
        let outside = TempDir::new();
        outside.write("far.txt", "plan far away\n");
        junction(&t, "link", &outside.0);
        let p = t.project();
        assert!(!p.is_repo());
        assert_eq!(p.canon, fs::canonicalize(&t.0).unwrap());
        for err in [p.status().unwrap_err(), p.diff(None, DIFF_CHARS).unwrap_err(), p.log(3).unwrap_err()] {
            assert!(err.to_string().contains("isn't a git repository"), "{err}");
        }
        let all = p.list(None, None, LIST_MAX).unwrap().files;
        assert_eq!(all, [".config/gh/hosts.yml", ".env", ".ssh/id_ecdsa", "a.txt", "notes/plan.txt"]);
        for secret in [".ssh/id_ecdsa", ".config/gh/hosts.yml", ".SSH\\id_ecdsa"] {
            assert!(p.read(secret, None, READ_CHARS).unwrap_err().to_string().contains("secrets file"), "{secret}");
        }
        assert_eq!(p.list(Some("notes"), None, LIST_MAX).unwrap().files, ["notes/plan.txt"]);
        assert_eq!(p.read("notes/plan.txt", None, READ_CHARS).unwrap().text, "the plan: ship it\n");
        assert!(p.read("link/far.txt", None, READ_CHARS).is_err());
        let s = p.search("plan", false, None, SEARCH_MAX).unwrap();
        let mut paths: Vec<_> = s.matches.iter().map(|m| m.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["a.txt", "notes/plan.txt"]);
    }

    #[test]
    fn read_stops_at_long_lines_and_far_lines() {
        let t = repo();
        let p = t.project();
        // A minified file: one 3 MB line, then a short one.
        t.write("min.js", &format!("{}\nshort\n", "x".repeat(3 << 20)));
        let r = p.read("min.js", None, READ_CHARS).unwrap();
        assert_eq!((r.text.chars().count(), r.truncated, r.lines), (READ_CHARS, true, Some(2)));
        let r = p.read("min.js", Some((2, 2)), READ_CHARS).unwrap();
        assert_eq!((r.text.as_str(), r.truncated), ("short\n", false));

        // A line longer than LINE_BYTES is cut there, even under a big character cap.
        t.write("wide.txt", &format!("{}\nnext\n", "a".repeat(LINE_BYTES * 2)));
        let r = p.read("wide.txt", None, LINE_BYTES * 4).unwrap();
        assert_eq!(r.text, format!("{}…\nnext\n", "a".repeat(LINE_BYTES)));
        assert!(r.truncated);

        // Past COUNT_LIMIT nothing is read.
        t.write("big.log", &"line\n".repeat(COUNT_LIMIT / 5 + 1000));
        let err = p.read("big.log", Some((COUNT_LIMIT, COUNT_LIMIT + 1)), READ_CHARS).unwrap_err();
        assert!(err.to_string().contains("too big"), "{err}");
        let r = p.read("big.log", Some((1, 1)), READ_CHARS).unwrap();
        assert_eq!((r.text.as_str(), r.lines, r.truncated), ("line\n", None, false));
        let r = p.read("big.log", None, usize::MAX).unwrap();
        assert!(r.truncated && r.lines.is_none());
        assert!(r.text.len() <= COUNT_LIMIT + 5);
    }

    #[test]
    fn a_listing_cut_by_the_output_cap_is_incomplete() {
        let out = |overflow| GitOut { code: Some(0), stdout: b"a\0b\0par".to_vec(), overflow, stderr: String::new() };
        assert_eq!(paths_of(&out(true)), (vec!["a".to_string(), "b".to_string()], true));
        assert_eq!(paths_of(&out(false)).0, ["a", "b", "par"]);
    }

    #[test]
    fn walk_stops_at_its_cap() {
        let t = TempDir::new();
        for i in 0..5 {
            t.write(&format!("f{i}.txt"), "x");
        }
        let (found, incomplete) = walk(&t.0, "", 3, |_| false);
        assert_eq!((found.len(), incomplete), (3, true));
    }

    #[test]
    fn words_split_at_case_separators_and_digits() {
        assert_eq!(split_words("voice_dictate-omp.rs"), ["voice", "dictate", "omp", "rs"]);
        assert_eq!(split_words("TernClient"), ["tern", "client"]);
        assert_eq!(split_words("HTTPServer"), ["http", "server"]);
        assert_eq!(split_words("utf8Decoder"), ["utf", "8", "decoder"]);
        assert_eq!(split_words("WAKE_WORD"), ["wake", "word"]);
        let kept: Vec<_> = split_words("the_ParakeetModel id fn src3 Vec loadSherpa").into_iter().filter(|w| keep(w)).collect();
        assert_eq!(kept, ["parakeet", "sherpa"]);
        for w in ["models", "settings", "thinking", "closed", "stories", "used", "boxes"] {
            assert!(!keep(w), "{w}");
        }
        for w in ["parakeet", "tern", "omp", "hotword", "silero"] {
            assert!(keep(w), "{w}");
        }
    }

    #[test]
    fn vocabulary_has_distinctive_project_words_deduped_and_capped() {
        let t = repo();
        t.write("crates/kws_spotter/sherpa_bridge.rs", "struct SherpaBridge { wake_window: u32 }\nfn spin_parakeet() {}\n");
        t.write(".env", "zanzibar_password=1\n");
        let words = vocabulary_aged(&t.0, VOCAB_MAX, VOCAB_AGE, Duration::from_secs(20));
        for w in ["parakeet", "sherpa", "bridge", "spotter", "wake", "guide", "intro"] {
            assert!(words.iter().any(|x| x == w), "{w} in {words:?}");
        }
        for w in ["the", "src", "fn", "rs", "md", "zanzibar", "password"] {
            assert!(!words.iter().any(|x| x == w), "{w} in {words:?}");
        }
        assert_eq!(words.iter().collect::<HashSet<_>>().len(), words.len());
        // Named in a changed file's path and its identifiers: ahead of a word said once.
        let at = |w: &str| words.iter().position(|x| x == w).unwrap_or_else(|| panic!("{w} in {words:?}"));
        // The project's name first; then words named in a changed file's path and in its
        // identifiers, ahead of one said once.
        assert_eq!(words[0], "roger");
        assert!(at("sherpa") < at("spin"), "{words:?}");
        assert_eq!(vocabulary_aged(&t.0, 3, VOCAB_AGE, Duration::ZERO).len(), 3);
    }

    #[test]
    fn vocabulary_is_cached_and_rebuilt_when_head_moves() {
        let t = repo();
        let first = vocabulary_aged(&t.0, VOCAB_MAX, VOCAB_AGE, Duration::from_secs(20));
        assert!(!first.is_empty());
        let fastest = (0..5)
            .map(|_| {
                let at = Instant::now();
                assert_eq!(vocabulary(&t.0, VOCAB_MAX), first);
                at.elapsed()
            })
            .min()
            .unwrap();
        assert!(fastest < Duration::from_millis(5), "{fastest:?}");

        t.write("quokka_tracker.rs", "fn quokka() {}\n");
        t.commit("quokka");
        // The cached words come back at once while the new ones are built.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !vocabulary(&t.0, VOCAB_MAX).iter().any(|w| w == "quokka") {
            assert!(Instant::now() < deadline, "never rebuilt");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn vocabulary_is_rebuilt_when_old_and_works_without_git() {
        let t = TempDir::new();
        t.write("wombat_notes/koala.txt", "x");
        let words = vocabulary_aged(&t.0, VOCAB_MAX, VOCAB_AGE, Duration::from_secs(20));
        assert!(words.iter().any(|w| w == "wombat") && words.iter().any(|w| w == "koala"), "{words:?}");
        t.write("platypus.txt", "x");
        assert!(!vocabulary(&t.0, VOCAB_MAX).iter().any(|w| w == "platypus"));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !vocabulary_aged(&t.0, VOCAB_MAX, Duration::ZERO, Duration::ZERO).iter().any(|w| w == "platypus") {
            assert!(Instant::now() < deadline, "never rebuilt");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(vocabulary(Path::new(r"C:\no\such\folder\here"), VOCAB_MAX).is_empty());
    }
}

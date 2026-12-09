//! Hidden PowerShell commands for the interpreter: run one, wait a little for it, and let it go
//! on in the background when it takes longer (list, read its output, stop it, hear when it ends).
//!
//! Every command runs in pwsh (when on PATH) or Windows PowerShell, with no console window, no
//! profile, stdin null, below-normal CPU priority, stdout and stderr in one pipe (the last
//! [`OUTPUT_CAP`] bytes are kept), in its own job object: a stop or a timeout kills it with
//! everything it started, and whatever it started is also killed when the shell itself exits.
//! Variables that tie a process to a Tern pane, an omp session or this app
//! ([`crate::child::hidden_var`]) are dropped; git and Git Credential Manager never prompt, and
//! Python writes UTF-8.
//!
//! "No window" covers the shell and console programs sharing its hidden console, nothing more.
//! GUI programs, `Start-Process` without `-NoNewWindow` (or `cmd /c start`), documents, URLs and
//! settings pages handed to the shell, the UAC prompt and credential dialogs can still show, and
//! a program that reads the console directly waits unseen until its time limit. Saying yes to a
//! command is what guards against those.
//!
//! [`Commands::run`] refuses commands that reach this app's own files or drive omp or Tern
//! ([`check_reach`]). That catches honest mistakes; it is not a security boundary: any command
//! runs as the user and can, for one, read the bridge tokens in the omp session files.
//!
//! The command travels base64-encoded (UTF-16LE), so no quoting can break it, but through
//! `-Command` and a short decoder ([`BOOTSTRAP`]) rather than `-EncodedCommand`: with
//! `-EncodedCommand` Windows PowerShell writes its errors as CLIXML (`#< CLIXML <Objs …>`), even
//! with `-OutputFormat Text`.

use std::ffi::OsString;
use std::io::Read;
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForSingleObject;

use crate::child::{Job, Priority, hidden_var, resume_threads, start_in_job};
use crate::paths;

/// A command's time limit when none is given.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// The longest time limit a command can have.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// Most commands running at once; one more is refused.
pub const MAX_RUNNING: usize = 4;
/// Most bytes of output kept (the end of it).
pub const OUTPUT_CAP: usize = 256 << 10;
/// Most characters in a command (its encoded form must fit on a command line).
pub const MAX_COMMAND: usize = 8000;
/// Most characters in a command's summary.
pub const MAX_SUMMARY: usize = 120;
/// How long a finished command is kept for [`Commands::list`] and [`Commands::output`].
const KEEP_FOR: Duration = Duration::from_secs(60 * 60);
/// Most finished commands kept.
const KEEP_MAX: usize = 20;
/// How long the output pipe may stay open after the command's processes are gone.
const PIPE_GRACE: Duration = Duration::from_secs(1);
/// How long [`Commands::stop`] waits for a killed command to be recorded.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// Set for every command: git and Git Credential Manager fail instead of prompting (a prompt
/// would wait unseen or open a window); Python writes UTF-8 like everything else here.
const SET_VARS: [(&str, &str); 3] = [("GIT_TERMINAL_PROMPT", "0"), ("GCM_INTERACTIVE", "never"), ("PYTHONUTF8", "1")];
/// Program names a command must not run: omp and Tern have their own tools.
const OWN_TOOLS: [&str; 7] = ["omp", "omp.exe", "omp.cmd", "omp.ps1", "tern", "tern.com", "tern.exe"];
/// The refusal for a command that reaches this app's files.
const OWN_FILES_REFUSAL: &str = "change this app's settings with the settings tool, not a command";
/// The refusal for a command that runs omp or Tern.
const OWN_TOOLS_REFUSAL: &str = "use the omp and Tern tools, not a command";
/// Runs before every command: UTF-8 output, no progress bars.
const PRELUDE: &str = "$ProgressPreference = 'SilentlyContinue'\n\
    try { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) } catch {}\n\
    $OutputEncoding = [Text.UTF8Encoding]::new($false)\n";
/// The `-Command` text: decodes and runs the script (`{script}`: base64 of its UTF-16LE). The exit
/// code is the script's own `exit N`, else 1 after an error that stopped it, else the last native
/// program's exit code (0 when none ran).
const BOOTSTRAP: &str = "$global:LASTEXITCODE = 0; \
    & ([scriptblock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{script}')))); \
    if (-not $?) { exit 1 }; exit $global:LASTEXITCODE";

/// A command to run.
#[derive(Debug, Clone, Default)]
pub struct CommandSpec {
    /// PowerShell text.
    pub command: String,
    /// What it does in short plain English (one line, at most [`MAX_SUMMARY`] characters), for
    /// the yes question and the announcement ("The command to <summary> finished").
    pub summary: String,
    /// The folder it runs in (must exist); the user's home when `None`, relative to it when
    /// relative.
    pub cwd: Option<PathBuf>,
    /// Its time limit: [`DEFAULT_TIMEOUT`] when `None`, at most [`MAX_TIMEOUT`].
    pub timeout: Option<Duration>,
}

/// What [`Commands::run`] gives back.
#[derive(Debug, Clone, PartialEq)]
pub enum Run {
    /// It ended within the wait.
    Finished(Finished),
    /// It is still running in the background as command `id`.
    Running { id: u32 },
}

/// A command that ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub id: u32,
    pub command: String,
    pub summary: String,
    /// `None` when it was stopped or timed out. See [`BOOTSTRAP`] for what it means otherwise.
    pub exit_code: Option<i32>,
    /// The end of stdout and stderr together, newlines as `\n`, trailing whitespace trimmed.
    pub output: String,
    /// The output was longer than [`OUTPUT_CAP`] and only its end is kept.
    pub truncated: bool,
    pub duration: Duration,
    pub timed_out: bool,
    /// Stopped by [`Commands::stop`] (or by dropping [`Commands`]) while it ran.
    pub stopped: bool,
}

/// One command, running or ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub id: u32,
    pub command: String,
    pub summary: String,
    pub started: SystemTime,
    pub running: bool,
    /// The exit code once it ended by itself.
    pub exit: Option<i32>,
}

/// The commands started in this app. Keep one for the app's whole life: dropping it stops the
/// ones still running, unannounced.
pub struct Commands {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    /// Signalled whenever a command ends.
    ended: Condvar,
}

#[derive(Default)]
struct State {
    last_id: u32,
    entries: Vec<Entry>,
    /// Background commands that ended since the last [`Commands::ended`].
    ended: Vec<Finished>,
}

struct Entry {
    id: u32,
    command: String,
    summary: String,
    started: SystemTime,
    tail: Arc<Mutex<Tail>>,
    /// The command's job while it runs.
    job: Option<Arc<Job>>,
    /// The shell's process while it runs, to tell whether it already exited.
    process: Option<OwnedHandle>,
    /// [`Commands::run`] stopped waiting: its end is announced through [`Commands::ended`].
    background: bool,
    /// [`Commands::stop`] killed it.
    stopping: bool,
    /// How it ended, and when.
    done: Option<(Finished, Instant)>,
}

impl Default for Commands {
    fn default() -> Self {
        Self::new()
    }
}

impl Commands {
    pub fn new() -> Commands {
        Commands { shared: Arc::new(Shared { state: Mutex::new(State::default()), ended: Condvar::new() }) }
    }

    /// Starts `spec` and waits up to `wait` for it. A command that takes longer keeps running in
    /// the background ([`Run::Running`]); its end shows up in [`Commands::ended`]. Refused when
    /// the command is empty or too long, the summary is missing, too long or not one line, the
    /// command reaches this app's files or runs omp or Tern ([`check_reach`]), the folder doesn't
    /// exist, or [`MAX_RUNNING`] commands are already running.
    pub fn run(&self, spec: CommandSpec, wait: Duration) -> Result<Run> {
        let command = spec.command.trim().to_string();
        ensure!(!command.is_empty(), "the command is empty");
        ensure!(
            command.encode_utf16().count() <= MAX_COMMAND,
            "the command is longer than {MAX_COMMAND} characters"
        );
        let summary = spec.summary.trim().to_string();
        ensure!(!summary.is_empty(), "the command needs a summary: what it does in a few plain words");
        ensure!(!summary.contains(['\r', '\n']), "the summary must be one line");
        ensure!(
            summary.chars().count() <= MAX_SUMMARY,
            "the summary is longer than {MAX_SUMMARY} characters"
        );
        check_reach(&command)?;
        let cwd = match spec.cwd {
            Some(dir) if dir.is_relative() => home()?.join(dir),
            Some(dir) => dir,
            None => home()?,
        };
        ensure!(cwd.is_dir(), "the folder {} doesn't exist", cwd.display());
        let timeout = time_limit(spec.timeout);

        let (id, rx) = {
            let mut state = self.lock();
            state.prune(Instant::now());
            let running = state.entries.iter().filter(|e| e.done.is_none()).count();
            ensure!(running < MAX_RUNNING, "{running} commands are already running; stop one first");
            let started = Started::spawn(&command, &cwd)?;
            state.last_id += 1;
            let id = state.last_id;
            let (tx, rx) = mpsc::channel();
            state.entries.push(Entry {
                id,
                command,
                summary,
                started: SystemTime::now(),
                tail: started.tail.clone(),
                job: Some(started.job.clone()),
                process: started.child.as_handle().try_clone_to_owned().ok(),
                background: false,
                stopping: false,
                done: None,
            });
            let shared = self.shared.clone();
            std::thread::spawn(move || watch(&shared, id, started, timeout, &tx));
            (id, rx)
        };

        if let Ok(finished) = rx.recv_timeout(wait) {
            return Ok(Run::Finished(finished));
        }
        let mut state = self.lock();
        match state.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if e.done.is_none() => {
                e.background = true;
                Ok(Run::Running { id })
            }
            // It ended while the wait ran out: still a foreground result.
            _ => rx.try_recv().map(Run::Finished).map_err(|_| anyhow!("command {id} disappeared")),
        }
    }

    /// Every command still kept, oldest first.
    pub fn list(&self) -> Vec<Status> {
        let mut state = self.lock();
        state.prune(Instant::now());
        state
            .entries
            .iter()
            .map(|e| Status {
                id: e.id,
                command: e.command.clone(),
                summary: e.summary.clone(),
                started: e.started,
                running: e.done.is_none(),
                exit: e.done.as_ref().and_then(|(f, _)| f.exit_code),
            })
            .collect()
    }

    /// The end of command `id`'s output so far (all of it once it ended); `None` for an unknown
    /// or forgotten id.
    pub fn output(&self, id: u32) -> Option<String> {
        let state = self.lock();
        let e = state.entries.iter().find(|e| e.id == id)?;
        Some(match &e.done {
            Some((f, _)) => f.output.clone(),
            None => e.tail.lock().unwrap_or_else(PoisonError::into_inner).text().0,
        })
    }

    /// Kills command `id` with everything it started, and gives back how it ended. It is not
    /// announced through [`Commands::ended`]. A command whose shell already exited keeps its own
    /// exit (not `stopped`). If it isn't recorded within [`STOP_WAIT`] the error says so, and its
    /// end is announced later instead.
    pub fn stop(&self, id: u32) -> Result<Finished> {
        let mut state = self.lock();
        let e = state.entries.iter_mut().find(|e| e.id == id).ok_or_else(|| anyhow!("there is no command {id}"))?;
        ensure!(e.done.is_none(), "command {id} already ended");
        // SAFETY: the handle is owned by the entry, which the lock keeps alive.
        let exited = e.process.as_ref().is_some_and(|p| unsafe { WaitForSingleObject(HANDLE(p.as_raw_handle()), 0) } == WAIT_OBJECT_0);
        if exited {
            // Ending by itself; this call reports it.
            e.background = false;
        } else {
            e.stopping = true;
            if let Some(job) = &e.job {
                job.kill();
            }
        }
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            let e = state.entries.iter_mut().find(|e| e.id == id);
            if let Some((f, _)) = e.as_ref().and_then(|e| e.done.as_ref()) {
                return Ok(f.clone());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if let Some(e) = e {
                    e.stopping = false;
                    e.background = true;
                }
                bail!("command {id} didn't stop within {} s; its end will be announced", STOP_WAIT.as_secs());
            }
            state = self.shared.ended.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Background commands that ended since the last call (not the stopped ones), oldest first.
    pub fn ended(&self) -> Vec<Finished> {
        std::mem::take(&mut self.lock().ended)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        let mut state = self.lock();
        for e in state.entries.iter_mut().filter(|e| e.done.is_none()) {
            e.stopping = true;
            if let Some(job) = &e.job {
                job.kill();
            }
        }
    }
}

impl State {
    /// Forgets ended commands older than [`KEEP_FOR`], and the oldest beyond [`KEEP_MAX`].
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|e| e.done.as_ref().is_none_or(|(_, at)| now.saturating_duration_since(*at) < KEEP_FOR));
        let mut extra = self.entries.iter().filter(|e| e.done.is_some()).count().saturating_sub(KEEP_MAX);
        self.entries.retain(|e| {
            let drop = extra > 0 && e.done.is_some();
            extra -= usize::from(drop);
            !drop
        });
        let extra = self.ended.len().saturating_sub(KEEP_MAX);
        self.ended.drain(..extra);
    }
}

/// A command's time limit: `given` or [`DEFAULT_TIMEOUT`], at most [`MAX_TIMEOUT`].
fn time_limit(given: Option<Duration>) -> Duration {
    given.unwrap_or(DEFAULT_TIMEOUT).min(MAX_TIMEOUT)
}

/// Refuses a command that names this app's folders or files, or runs omp or Tern as a pipeline
/// element's command. Case-insensitive, on the text as written: a guard against mistakes, which a
/// command built to get around it gets around.
pub fn check_reach(command: &str) -> Result<()> {
    let text = command.to_lowercase();
    let folders = [paths::config_dir(), paths::data_dir(), paths::omp_sessions_dir()];
    let own_files = text.contains("rogerroger")
        || text.contains("omp-sessions")
        || folders.iter().any(|f| text.contains(&f.to_string_lossy().to_lowercase()));
    ensure!(!own_files, OWN_FILES_REFUSAL);
    ensure!(!command_words(&text).any(|w| OWN_TOOLS.contains(&w)), OWN_TOOLS_REFUSAL);
    Ok(())
}

/// The program name each pipeline element of `text` starts with (after `&`, `.` or `$x =`,
/// without quotes or folders). Elements are split at `|`, `;`, `&`, brackets and line ends.
fn command_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(['|', ';', '&', '(', ')', '{', '}', '\n', '\r']).filter_map(|element| {
        let mut words = element.split_whitespace().peekable();
        let mut word = words.next()?;
        if word == "." {
            word = words.next()?;
        }
        if word.starts_with('$') && words.peek().is_some_and(|op| op.ends_with('=')) {
            words.next();
            word = words.next()?;
        }
        word.trim_matches(['\'', '"']).rsplit(['\\', '/']).next()
    })
}

/// The user's home folder.
fn home() -> Result<PathBuf> {
    match std::env::var_os("USERPROFILE") {
        Some(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => bail!("the home folder isn't known (USERPROFILE is empty)"),
    }
}

/// pwsh.exe when it is on PATH, else Windows PowerShell.
fn shell() -> PathBuf {
    shell_from(std::env::var_os("PATH"), std::env::var_os("SystemRoot"))
}

/// [`shell`] given PATH and SystemRoot. Relative PATH entries are skipped: they would resolve
/// against this app's working folder.
fn shell_from(path: Option<OsString>, system_root: Option<OsString>) -> PathBuf {
    let on_path = path.and_then(|path| {
        std::env::split_paths(&path).filter(|dir| dir.is_absolute()).map(|dir| dir.join("pwsh.exe")).find(|p| p.is_file())
    });
    on_path.unwrap_or_else(|| {
        let root = system_root.map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
    })
}

/// The shell command line for `command` in `cwd`, writing to `out`.
fn shell_command(command: &str, cwd: &Path, out: std::io::PipeWriter) -> Result<Command> {
    let script = format!("{PRELUDE}{command}");
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut cmd = Command::new(shell());
    cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(BOOTSTRAP.replace("{script}", &base64(&utf16)))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(out.try_clone().context("sharing the output pipe")?)
        .stderr(out);
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(hidden_var) {
            cmd.env_remove(&name);
        }
    }
    cmd.envs(SET_VARS);
    Ok(cmd)
}

/// A started command: its shell, its job, and its output so far.
struct Started {
    child: Child,
    job: Arc<Job>,
    tail: Arc<Mutex<Tail>>,
    /// Disconnects when the output pipe reached its end.
    read_all: mpsc::Receiver<()>,
    at: Instant,
}

impl Started {
    fn spawn(command: &str, cwd: &Path) -> Result<Started> {
        let (mut pipe, out) = std::io::pipe().context("making an output pipe")?;
        let job = Job::new(Priority::BelowNormal)?;
        let mut cmd = shell_command(command, cwd, out)?;
        let child = start_in_job(&mut cmd, &job, resume_threads)?;
        // Our copies of the pipe's write end go with `cmd`, so the reader sees the end once
        // every process holding it is gone.
        drop(cmd);
        let at = Instant::now();
        let tail = Arc::new(Mutex::new(Tail::default()));
        let (done, read_all) = mpsc::channel();
        let kept = tail.clone();
        std::thread::spawn(move || {
            let _done = done;
            let mut chunk = vec![0; 64 << 10];
            while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                kept.lock().unwrap_or_else(PoisonError::into_inner).push(&chunk[..n]);
            }
        });
        Ok(Started { child, job: Arc::new(job), tail, read_all, at })
    }
}

/// Waits for command `id` to end (killing it after `timeout`), kills whatever it left running,
/// and records how it ended.
fn watch(shared: &Shared, id: u32, started: Started, timeout: Duration, tx: &mpsc::Sender<Finished>) {
    let Started { mut child, job, tail, read_all, at } = started;
    let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1).min(u32::MAX - 1);
    // SAFETY: the handle belongs to `child`, which is alive for the whole call.
    let timed_out = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms) } != WAIT_OBJECT_0;
    job.kill();
    let exit_code = child.wait().ok().and_then(|s| s.code());
    let _ = read_all.recv_timeout(PIPE_GRACE);
    let duration = at.elapsed();
    let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
    let (output, truncated) = tail.text();
    // The text is all that's needed from now on.
    *tail = Tail::default();
    drop(tail);
    record(shared, id, Outcome { exit_code, output, truncated, duration, timed_out }, tx);
}

/// How a command's shell ended, before it is recorded.
struct Outcome {
    exit_code: Option<i32>,
    output: String,
    truncated: bool,
    duration: Duration,
    timed_out: bool,
}

/// Records how command `id` ended, queues its announcement when it ran in the background and
/// wasn't stopped, and sends it to `tx`.
fn record(shared: &Shared, id: u32, outcome: Outcome, tx: &mpsc::Sender<Finished>) {
    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(e) = state.entries.iter_mut().find(|e| e.id == id) else { return };
    let stopped = e.stopping;
    let finished = Finished {
        id,
        command: e.command.clone(),
        summary: e.summary.clone(),
        exit_code: if outcome.timed_out || stopped { None } else { outcome.exit_code },
        output: outcome.output,
        truncated: outcome.truncated,
        duration: outcome.duration,
        timed_out: outcome.timed_out,
        stopped,
    };
    e.done = Some((finished.clone(), Instant::now()));
    e.job = None;
    e.process = None;
    if e.background && !stopped {
        state.ended.push(finished.clone());
    }
    let _ = tx.send(finished);
    shared.ended.notify_all();
}

/// The end of a command's output.
#[derive(Default)]
struct Tail {
    kept: Vec<u8>,
    /// Every byte ever written.
    total: u64,
}

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        self.kept.extend_from_slice(&bytes[bytes.len().saturating_sub(OUTPUT_CAP)..]);
        if self.kept.len() > 2 * OUTPUT_CAP {
            self.kept.drain(..self.kept.len() - OUTPUT_CAP);
        }
    }

    /// The kept text (newlines as `\n`, trailing whitespace trimmed) and whether some was cut.
    fn text(&self) -> (String, bool) {
        let mut kept = &self.kept[self.kept.len().saturating_sub(OUTPUT_CAP)..];
        let truncated = self.total > kept.len() as u64;
        if truncated {
            // Don't start in the middle of a character.
            while kept.first().is_some_and(|b| b & 0xC0 == 0x80) {
                kept = &kept[1..];
            }
        }
        (String::from_utf8_lossy(kept).replace("\r\n", "\n").trim_end().to_string(), truncated)
    }
}

/// Standard base64 with padding (what `[Convert]::FromBase64String` reads).
fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { char::from(DIGITS[(n >> (18 - 6 * i) & 63) as usize]) } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    const LONG: Duration = Duration::from_secs(60);

    fn spec(command: &str) -> CommandSpec {
        CommandSpec { command: command.into(), summary: "run a test command".into(), ..CommandSpec::default() }
    }

    /// A running entry that no real process backs.
    fn fake(id: u32) -> Entry {
        Entry {
            id,
            command: format!("c{id}"),
            summary: format!("do thing {id}"),
            started: SystemTime::now(),
            tail: Arc::default(),
            job: None,
            process: None,
            background: false,
            stopping: false,
            done: None,
        }
    }

    fn outcome(exit_code: i32) -> Outcome {
        Outcome { exit_code: Some(exit_code), output: "done".into(), truncated: false, duration: Duration::from_secs(1), timed_out: false }
    }

    fn finished(run: Run) -> Finished {
        match run {
            Run::Finished(f) => f,
            Run::Running { id } => panic!("command {id} is still running"),
        }
    }

    fn running(run: Run) -> u32 {
        match run {
            Run::Running { id } => id,
            Run::Finished(f) => panic!("it ended already: {f:?}"),
        }
    }

    /// Starts `ping -n 30 127.0.0.1` from the command (a grandchild) and prints its process id.
    const PING: &str = "$p = Start-Process ping -ArgumentList '-n','30','127.0.0.1' -NoNewWindow -PassThru\n\
        Write-Output \"pid=$($p.Id)\"\n$p.WaitForExit()";

    /// The grandchild's process id once the command printed it.
    fn ping_pid(c: &Commands, id: u32) -> u32 {
        let at = Instant::now();
        loop {
            let out = c.output(id).unwrap();
            if let Some(pid) = out.lines().find_map(|l| l.strip_prefix("pid=")) {
                return pid.trim().parse().unwrap();
            }
            assert!(at.elapsed() < LONG, "no pid in {out:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether process `pid` is gone (within a second).
    fn gone(pid: u32) -> bool {
        // SAFETY: plain Win32 calls on a handle opened and closed here.
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else { return true };
            let ended = WaitForSingleObject(h, 1000) == WAIT_OBJECT_0;
            let _ = CloseHandle(h);
            ended
        }
    }

    #[test]
    fn output_and_exit_code_come_back() {
        let c = Commands::new();
        let f = finished(c.run(spec("Write-Output hello\nWrite-Output 'second line'\nexit 3"), LONG).unwrap());
        assert_eq!(f.output, "hello\nsecond line");
        assert_eq!((f.exit_code, f.timed_out, f.stopped, f.truncated), (Some(3), false, false, false));
        assert_eq!(f.id, 1);
        assert_eq!(f.summary, "run a test command");
        // Only the text is kept once it ended.
        assert_eq!(c.lock().entries[0].tail.lock().unwrap().kept.capacity(), 0);
        let ok = finished(c.run(spec("Write-Output fine"), LONG).unwrap());
        assert_eq!((ok.id, ok.exit_code), (2, Some(0)));
        // Foreground results aren't announced again.
        assert!(c.ended().is_empty());
    }

    #[test]
    fn commands_run_below_normal_priority_with_prompts_off() {
        let c = Commands::new();
        let f = finished(
            c.run(
                spec(
                    "(Get-Process -Id $PID).PriorityClass\n\
                     $p = Start-Process ping -ArgumentList '-n','3','127.0.0.1' -NoNewWindow -PassThru\n\
                     \"child=$((Get-Process -Id $p.Id).PriorityClass)\"\n$p.WaitForExit()\n\
                     \"env=$env:GIT_TERMINAL_PROMPT,$env:GCM_INTERACTIVE,$env:PYTHONUTF8\"",
                ),
                LONG,
            )
            .unwrap(),
        );
        assert_eq!(f.output.lines().next(), Some("BelowNormal"), "{}", f.output);
        assert!(f.output.contains("child=BelowNormal"), "{}", f.output);
        assert!(f.output.ends_with("env=0,never,1"), "{}", f.output);
    }

    #[test]
    fn stderr_is_captured_as_plain_text() {
        let c = Commands::new();
        let f = finished(
            c.run(spec("[Console]::Error.WriteLine('raw err')\nWrite-Error 'it broke'\nWrite-Output after"), LONG).unwrap(),
        );
        assert!(f.output.contains("raw err"), "{}", f.output);
        assert!(f.output.contains("it broke"), "{}", f.output);
        assert!(f.output.contains("after"), "{}", f.output);
        assert!(!f.output.contains("CLIXML"), "{}", f.output);
    }

    #[test]
    fn exit_codes_follow_native_programs_and_stopping_errors() {
        let c = Commands::new();
        let code = |command: &str| finished(c.run(spec(command), LONG).unwrap()).exit_code;
        assert_eq!(code("cmd /c exit 5"), Some(5));
        assert_eq!(code("cmd /c exit 5\ncmd /c exit 0"), Some(0));
        assert_eq!(code("throw 'stopped here'"), Some(1));
        // A non-stopping error leaves the code alone (its text is in the output).
        assert_eq!(code("Get-Item C:\\roger-no-such-path\nWrite-Output fine"), Some(0));
        let f = finished(c.run(spec("Write-Output 'x' |"), LONG).unwrap());
        assert_eq!(f.exit_code, Some(1));
        assert!(f.output.contains("An empty pipe element is not allowed"), "{}", f.output);
    }

    #[test]
    fn unicode_survives_both_ways() {
        let c = Commands::new();
        let f = finished(c.run(spec("Write-Output 'héllo ✓ 日本語 — ünïcode'"), LONG).unwrap());
        assert_eq!(f.output, "héllo ✓ 日本語 — ünïcode");
    }

    #[test]
    fn long_output_keeps_its_end() {
        let c = Commands::new();
        let f = finished(c.run(spec("Write-Output ('é' * 200000)\nWrite-Output END"), LONG).unwrap());
        assert!(f.truncated);
        assert!(f.output.ends_with("é\nEND"), "{}", &f.output[f.output.len() - 20..]);
        assert!(f.output.len() <= OUTPUT_CAP);
        assert!(f.output.starts_with('é'), "cut inside a character");
    }

    #[test]
    fn a_slow_command_goes_on_in_the_background_and_is_announced() {
        let c = Commands::new();
        let id = running(c.run(spec("Write-Output started\nStart-Sleep -Seconds 3\nWrite-Output done"), Duration::from_millis(300)).unwrap());
        let listed = c.list();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].running && listed[0].id == id && listed[0].exit.is_none());
        assert!(listed[0].command.starts_with("Write-Output started"));
        assert_eq!(listed[0].summary, "run a test command");
        assert!(c.ended().is_empty());

        let at = Instant::now();
        let ended = loop {
            let ended = c.ended();
            if !ended.is_empty() {
                break ended;
            }
            assert!(at.elapsed() < LONG, "never ended");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(ended.len(), 1);
        assert_eq!((ended[0].id, ended[0].exit_code), (id, Some(0)));
        assert_eq!(ended[0].output, "started\ndone");
        assert_eq!(ended[0].summary, "run a test command");
        assert!(ended[0].duration >= Duration::from_secs(3));
        assert!(c.ended().is_empty(), "announced twice");
        assert_eq!(c.output(id).unwrap(), "started\ndone");
        let listed = c.list();
        assert!(!listed[0].running && listed[0].exit == Some(0));
    }

    #[test]
    fn stop_kills_the_command_and_what_it_started() {
        let c = Commands::new();
        let id = running(c.run(spec(PING), Duration::ZERO).unwrap());
        let pid = ping_pid(&c, id);
        assert!(!gone(pid), "ping isn't running");
        let at = Instant::now();
        let f = c.stop(id).unwrap();
        assert!(at.elapsed() < STOP_WAIT);
        assert!(f.stopped && !f.timed_out && f.exit_code.is_none());
        assert!(f.output.contains("pid="), "{}", f.output);
        assert!(gone(pid), "ping kept running");
        assert!(c.ended().is_empty(), "a stopped command is announced");
        assert!(c.stop(id).unwrap_err().to_string().contains("already ended"));
        assert!(c.stop(99).unwrap_err().to_string().contains("no command 99"));
        assert!(!c.list()[0].running);
    }

    #[test]
    fn stopping_a_command_whose_shell_already_exited_keeps_its_own_exit() {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;

        let c = Commands::new();
        let mut shell = Command::new("cmd")
            .args(["/c", "exit", "7"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .unwrap();
        shell.wait().unwrap();
        let mut e = fake(1);
        e.process = Some(shell.as_handle().try_clone_to_owned().unwrap());
        e.background = true;
        c.lock().entries.push(e);
        // The watcher records it a little later, as when stop() lands while it collects output.
        let shared = c.shared.clone();
        let watcher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            record(&shared, 1, outcome(7), &mpsc::channel().0);
        });
        let f = c.stop(1).unwrap();
        watcher.join().unwrap();
        assert!(!f.stopped, "{f:?}");
        assert_eq!(f.exit_code, Some(7));
        assert!(c.ended().is_empty(), "reported by stop() and announced too");
    }

    #[test]
    fn a_stop_that_gives_up_leaves_the_end_to_be_announced() {
        let c = Commands::new();
        c.lock().entries.push(fake(1));
        let err = c.stop(1).unwrap_err();
        assert!(err.to_string().contains("didn't stop within 5 s"), "{err}");
        {
            let state = c.lock();
            assert!(!state.entries[0].stopping && state.entries[0].background);
        }
        record(&c.shared, 1, outcome(1), &mpsc::channel().0);
        let ended = c.ended();
        assert_eq!(ended.len(), 1);
        assert!(!ended[0].stopped && ended[0].exit_code == Some(1));
        assert_eq!(ended[0].summary, "do thing 1");
    }

    #[test]
    fn a_command_past_its_time_limit_is_killed_with_what_it_started() {
        let c = Commands::new();
        let mut s = spec(PING);
        s.timeout = Some(Duration::from_secs(3));
        let id = running(c.run(s, Duration::ZERO).unwrap());
        let pid = ping_pid(&c, id);
        let at = Instant::now();
        let ended = loop {
            let ended = c.ended();
            if !ended.is_empty() {
                break ended;
            }
            assert!(at.elapsed() < LONG, "never ended");
            std::thread::sleep(Duration::from_millis(100));
        };
        let f = &ended[0];
        assert!(f.timed_out && !f.stopped && f.exit_code.is_none(), "{f:?}");
        assert!(f.duration < Duration::from_secs(15), "{:?}", f.duration);
        assert!(gone(pid), "ping kept running");
    }

    #[test]
    fn whatever_a_finished_command_left_running_is_killed() {
        let c = Commands::new();
        let f = finished(
            c.run(spec("$p = Start-Process ping -ArgumentList '-n','30','127.0.0.1' -NoNewWindow -PassThru\nWrite-Output \"pid=$($p.Id)\""), LONG)
                .unwrap(),
        );
        let pid: u32 = f.output.lines().find_map(|l| l.strip_prefix("pid=")).unwrap().trim().parse().unwrap();
        assert_eq!(f.exit_code, Some(0));
        assert!(f.duration < Duration::from_secs(20));
        assert!(gone(pid), "ping kept running");
    }

    #[test]
    fn a_fifth_running_command_is_refused() {
        let c = Commands::new();
        let ids: Vec<u32> = (0..MAX_RUNNING).map(|_| running(c.run(spec("Start-Sleep -Seconds 60"), Duration::ZERO).unwrap())).collect();
        let err = c.run(spec("Write-Output no"), Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        assert_eq!(c.list().len(), MAX_RUNNING);
        c.stop(ids[0]).unwrap();
        let f = finished(c.run(spec("Write-Output yes"), LONG).unwrap());
        assert_eq!(f.output, "yes");
        for id in &ids[1..] {
            c.stop(*id).unwrap();
        }
        assert!(c.list().iter().all(|s| !s.running));
    }

    #[test]
    fn dropping_commands_stops_the_running_ones() {
        let c = Commands::new();
        let id = running(c.run(spec(PING), Duration::ZERO).unwrap());
        let pid = ping_pid(&c, id);
        drop(c);
        assert!(gone(pid), "ping kept running");
    }

    #[test]
    fn the_folder_must_exist_and_defaults_to_home() {
        let c = Commands::new();
        let mut s = spec("Write-Output hi");
        s.cwd = Some(std::env::temp_dir().join("roger-commands-no-such-folder"));
        let err = c.run(s, LONG).unwrap_err();
        assert!(err.to_string().contains("doesn't exist"), "{err}");
        assert!(c.list().is_empty());

        let f = finished(c.run(spec("(Get-Location).Path"), LONG).unwrap());
        assert_eq!(f.output, home().unwrap().to_string_lossy());
        let mut s = spec("(Get-Location).Path");
        let temp = std::env::temp_dir();
        s.cwd = Some(temp.clone());
        let f = finished(c.run(s, LONG).unwrap());
        assert_eq!(f.output.trim_end_matches('\\'), temp.to_string_lossy().trim_end_matches('\\'));

        // A relative folder is under the home folder, not this app's working folder.
        let mut s = spec("(Get-Location).Path");
        s.cwd = Some(PathBuf::from("AppData"));
        let f = finished(c.run(s, LONG).unwrap());
        assert_eq!(f.output, home().unwrap().join("AppData").to_string_lossy());
    }

    #[test]
    fn a_summary_is_required_short_and_one_line() {
        let c = Commands::new();
        let with = |summary: &str| CommandSpec { summary: summary.into(), ..spec("Write-Output hi") };
        assert!(c.run(with("  "), LONG).unwrap_err().to_string().contains("needs a summary"));
        assert!(c.run(with("say hi\nthen more"), LONG).unwrap_err().to_string().contains("one line"));
        assert!(c.run(with(&"x".repeat(MAX_SUMMARY + 1)), LONG).unwrap_err().to_string().contains("longer than 120"));
        assert!(c.list().is_empty());
        let f = finished(c.run(with(&format!(" {} \n", "y".repeat(MAX_SUMMARY))), LONG).unwrap());
        assert_eq!(f.summary, "y".repeat(MAX_SUMMARY));
    }

    #[test]
    fn commands_that_reach_this_app_or_drive_omp_or_tern_are_refused() {
        let sessions = format!("dir '{}'", paths::omp_sessions_dir().display());
        for command in [
            "Get-Content $env:APPDATA\\rogerroger\\settings.json",
            "dir C:\\Users\\x\\AppData\\Local\\RogerRoger",
            "ls ~/omp-sessions",
            sessions.as_str(),
        ] {
            assert_eq!(check_reach(command).unwrap_err().to_string(), OWN_FILES_REFUSAL, "{command}");
        }
        for command in [
            "tern ls",
            "OMP --version",
            "Get-Date; omp",
            "& 'C:\\tools\\tern.com' inspect",
            ". omp.exe",
            "$x = omp -p hi",
            "Write-Output a | tern.com send",
            "if ($true) { tern ls }",
            "./omp.ps1",
            "Get-Date\r\n\"C:\\bin\\tern.exe\" capture",
        ] {
            assert_eq!(check_reach(command).unwrap_err().to_string(), OWN_TOOLS_REFUSAL, "{command}");
        }
        for command in [
            "Get-Process omp",
            "Write-Output tern",
            "git log --format=omp",
            "Get-ChildItem C:\\tern-notes",
            "Get-Item ~/.omp/agent",
            "ipconfig | Select-String IPv4",
        ] {
            check_reach(command).unwrap();
        }
        let c = Commands::new();
        assert_eq!(c.run(spec("tern ls"), LONG).unwrap_err().to_string(), OWN_TOOLS_REFUSAL);
        assert!(c.list().is_empty());
    }

    #[test]
    fn the_shell_on_path_must_be_an_absolute_entry() {
        let dir = std::env::temp_dir().join(format!("roger-commands-shell-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pwsh.exe"), b"").unwrap();
        let fallback = PathBuf::from(r"D:\Win\System32\WindowsPowerShell\v1.0\powershell.exe");
        let root = || Some(OsString::from(r"D:\Win"));
        assert_eq!(shell_from(Some(dir.clone().into_os_string()), root()), dir.join("pwsh.exe"));
        assert_eq!(shell_from(None, root()), fallback);

        // The same folder written relative to this process's working folder is skipped.
        let cwd = std::env::current_dir().unwrap();
        let normal = |p: &Path| p.components().filter(|c| matches!(c, std::path::Component::Normal(_))).count();
        let mut relative: PathBuf = std::iter::repeat_n("..", normal(&cwd)).collect();
        relative.extend(dir.components().filter(|c| matches!(c, std::path::Component::Normal(_))));
        assert!(relative.join("pwsh.exe").is_file(), "{}", relative.display());
        let path = std::env::join_paths([relative, PathBuf::from(r"C:\roger-no-such-dir")]).unwrap();
        assert_eq!(shell_from(Some(path), root()), fallback);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_and_huge_commands_are_refused() {
        let c = Commands::new();
        assert!(c.run(spec("  \n "), LONG).unwrap_err().to_string().contains("empty"));
        let huge = format!("Write-Output '{}'", "x".repeat(MAX_COMMAND));
        assert!(c.run(spec(&huge), LONG).unwrap_err().to_string().contains("longer than"));
        assert!(c.list().is_empty());
    }

    #[test]
    fn the_shell_runs_hidden_without_profile_or_session_variables() {
        let (_, out) = std::io::pipe().unwrap();
        let cmd = shell_command("Write-Output hi", Path::new("C:\\"), out).unwrap();
        let program = cmd.get_program().to_string_lossy().to_lowercase();
        assert!(program.ends_with("pwsh.exe") || program.ends_with("powershell.exe"), "{program}");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args[..4], ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().to_uppercase(), v.map(|v| v.to_string_lossy().into_owned())))
            .collect();
        for (name, _) in std::env::vars_os() {
            if let Some(name) = name.to_str().filter(|n| hidden_var(n)) {
                assert!(envs.contains(&(name.to_uppercase(), None)), "{name} is passed on");
            }
        }
        for (name, value) in SET_VARS {
            assert!(envs.contains(&(name.to_string(), Some(value.to_string()))), "{name} isn't set");
        }
        // The encoded script is the prelude then the command, in UTF-16LE.
        let expected: Vec<u8> = format!("{PRELUDE}Write-Output hi").encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(args[4], BOOTSTRAP.replace("{script}", &base64(&expected)));
        assert_eq!(args.len(), 5);
    }

    #[test]
    fn time_limits_default_and_cap() {
        assert_eq!(time_limit(None), DEFAULT_TIMEOUT);
        assert_eq!(time_limit(Some(Duration::from_secs(5))), Duration::from_secs(5));
        assert_eq!(time_limit(Some(Duration::from_secs(24 * 3600))), MAX_TIMEOUT);
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xFF, 0xFE, 0x00]), "//4A");
    }

    #[test]
    fn the_tail_keeps_the_last_bytes_on_character_boundaries() {
        let mut t = Tail::default();
        t.push(b"line\r\nnext\r\n");
        assert_eq!(t.text(), ("line\nnext".to_string(), false));
        let mut t = Tail::default();
        for _ in 0..3 * OUTPUT_CAP / 2 {
            t.push("é".as_bytes());
        }
        t.push(b"!");
        let (text, truncated) = t.text();
        assert!(truncated && text.ends_with("é!") && text.starts_with('é') && text.len() <= OUTPUT_CAP);
        assert!(t.kept.len() <= 2 * OUTPUT_CAP);
    }

    #[test]
    fn old_and_extra_finished_commands_are_forgotten() {
        let now = Instant::now();
        let entry = |id: u32, ended: Option<Duration>| Entry {
            done: ended.map(|ago| {
                let f = Finished {
                    id,
                    command: String::new(),
                    summary: String::new(),
                    exit_code: Some(0),
                    output: String::new(),
                    truncated: false,
                    duration: Duration::ZERO,
                    timed_out: false,
                    stopped: false,
                };
                (f, now - ago)
            }),
            ..fake(id)
        };
        let mut state = State::default();
        state.entries.push(entry(1, Some(KEEP_FOR + Duration::from_secs(1))));
        state.entries.push(entry(2, None));
        for id in 3..=24 {
            state.entries.push(entry(id, Some(Duration::from_secs(10))));
        }
        state.prune(now);
        let ids: Vec<u32> = state.entries.iter().map(|e| e.id).collect();
        // 1 is too old; of 3..=24 (22 ended) the two oldest go; the running one stays.
        assert_eq!(ids, [2].into_iter().chain(5..=24).collect::<Vec<_>>());
    }
}

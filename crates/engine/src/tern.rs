//! Tern adapter: Tern is reached only through `tern.com`, its console CLI, run
//! hidden with `--window KEY`, a time limit and redirected handles. Blocks are addressed by id,
//! never by focus, except `tern ctl` commands, which act on the window's focused pane or active
//! tab. A block that runs omp is never typed into: voice reaches omp through the bridge instead.
//!
//! Game mode refuses the calls whose doc comment says **may bring Tern to the
//! front**: `new_tab`, `new_session`, `split`, `move_block`, `pip`, `dock` and `session` with
//! `SessionOp::New`. None was watched doing it; they open or rearrange blocks, so they get the
//! caution the design gives `new`, `split` and `move`. Tern's browser automation (`tern browser`) isn't
//! used: on Windows every op answers `no_window` ("browser automation needs Tern on macOS or Linux").
//!
//! Syntax checked 2026-11-11 against Tern 0.9.7: each verb's `--help`, `tern help dev`,
//! docs.stencil.so/tern/scripts/*.md, every argument list in the tests through `tern.com`'s own
//! parser (pointed at an empty daemon socket: a usage error exits 2 before the daemon is asked,
//! a good line exits 1 with "no Tern is running"), and every `ctl` command on a headless
//! `tern serve`. A positional starting with `--` is read as an option (`send B paste --x`:
//! "unknown flag"), so names and text starting with `--` are refused.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::router::{MAX_SCROLL_LINES, Scroll};

const TIMEOUT: Duration = Duration::from_secs(20);
/// `ctl` commands wait up to 20 s on Tern's side (prompts, settling) and then answer.
const CTL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long past its own `--timeout` a `tern wait` may run before it is stopped.
const WAIT_MARGIN: Duration = Duration::from_secs(10);
/// How long to wait for the output pipes after `tern.com` exits (a daemon it starts could
/// inherit them and keep them open).
const PIPE_GRACE: Duration = Duration::from_secs(1);

/// One terminal block (pane) in the Tern window.
#[derive(Clone, Debug)]
pub struct Block {
    pub id: String,
    pub title: String,
    pub program: String,
    pub cwd: String,
    /// The block has focus in the shown tab of the shown session.
    pub focused: bool,
    /// omp runs in it (Tern reports an omp session file, or omp is the program or command).
    pub is_omp: bool,
    /// Its tab's number (1 = first), if Tern reports one.
    pub tab: Option<u32>,
    /// Its tab's name ("" if none).
    pub tab_name: String,
    /// The omp session file of the omp running in it (`inspect` panes only).
    pub omp_session_file: Option<String>,
    /// Its session is the one the window shows.
    pub session_shown: bool,
    /// The block has focus within its own tab (shown or not).
    pub tab_focused: bool,
}

/// Set to a `tern serve --control EP` endpoint, every call goes to a headless Tern instead of a
/// window: `ctl` through `--control EP`, the other verbs to the first window's key `""` on the
/// daemon of `TERN_DAEMON_SOCKET`. For live checks on a sandbox; the user's own Tern is never touched.
pub const CONTROL_ENV: &str = "ROGERROGER_TERN_CONTROL";

/// `tern.com` and the window key every call uses. `Send + Sync`: calls may run on any thread.
#[derive(Clone)]
pub struct Tern {
    exe: PathBuf,
    window: String,
    /// `ctl --control EP` instead of a pane's route to the window ([`CONTROL_ENV`]).
    control: Option<String>,
}

/// What a new block runs: `LAUNCH` = `[--cwd DIR] [--keep-open] [-- COMMAND...]`. No command:
/// the default shell. A block whose program succeeds closes unless kept open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Launch {
    pub cwd: Option<String>,
    pub keep_open: bool,
    /// The program and its arguments, one each, after `--` (so their own flags reach them).
    pub command: Vec<String>,
}

/// Where `split` puts the new block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitSide {
    Right,
    Down,
}

/// Where `move_block` puts a block.
#[derive(Clone, Copy, Debug)]
pub enum MoveTo<'a> {
    Below(&'a Block),
    Above(&'a Block),
    LeftOf(&'a Block),
    RightOf(&'a Block),
    /// Tab number `n` (1 = first) of the block's session.
    Tab(u32),
    NewTab,
}

/// A picture in picture's corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corner {
    Tl,
    Tr,
    Bl,
    Br,
}

/// The side `dock` puts a picture in picture back on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Up,
    Down,
}

/// What `wait` waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Until {
    /// The program exits.
    Exit,
    /// The shell shows its prompt again.
    Prompt,
    /// No output for this many milliseconds.
    Idle(u32),
}

/// How a `wait` ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// Done; the program's exit status (0 when the wait was for a prompt or idleness and it
    /// came).
    Done(i32),
    /// Its `--timeout` ran out (exit 124).
    TimedOut,
}

/// Where `ctl focus` moves the focus: towards a side, or along reading order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
    Next,
    Prev,
}

/// The tab `ctl tab` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabTo {
    Next,
    Prev,
    /// Tab number `n` (1 = first); past the last tab Tern answers ok and nothing changes.
    Number(u32),
}

/// The appearance a theme is kept for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    Dark,
    Light,
}

/// A `ctl session` command (Tern sessions, not omp ones).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOp<'a> {
    /// Switches to the first session of that name (ASCII case ignored).
    Switch(&'a str),
    /// Creates a session, switches to it and opens its first tab; no name: a random one.
    New(Option<&'a str>),
    /// Renames the current session.
    Rename(&'a str),
}

/// The window layout (`ctl layout`; Tern takes the names in lower case only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Rail,
    Float,
    Tiles,
    Studio,
}

impl Tern {
    /// Finds `tern.com` (`PATH`, else `%LOCALAPPDATA%\Programs\Tern`) and the window key:
    /// `"auto"` is the newest Tern window from `inspect --json`; anything else is used as is.
    /// With [`CONTROL_ENV`] set, the headless Tern on that endpoint instead.
    pub fn find(window: &str) -> Result<Tern> {
        let exe = locate().ok_or_else(|| anyhow!("tern.com not found on PATH or in %LOCALAPPDATA%\\Programs\\Tern"))?;
        let control = std::env::var(CONTROL_ENV).ok().filter(|ep| !ep.trim().is_empty());
        let window = if control.is_some() {
            String::new()
        } else if window.trim().eq_ignore_ascii_case("auto") {
            // The key isn't known yet; the client list covers every window.
            let out = call(&exe, &["inspect".to_string(), "--json".to_string()])?;
            let v: Value = serde_json::from_str(&out).context("reading `tern inspect --json`")?;
            newest_window(&v).ok_or_else(|| anyhow!("no Tern window is open"))?
        } else {
            window.to_string()
        };
        Ok(Tern { exe, window, control })
    }

    /// The window's blocks, with omp detection. One `inspect --json` call: it lists the same
    /// sessions as `ls --json` plus the panes with their omp session files.
    pub fn blocks(&self) -> Result<Vec<Block>> {
        Ok(parse_blocks(&self.inspect()?))
    }

    /// `inspect --json` as Tern answers it: every Tern session with its tabs and blocks, the
    /// panes (omp session file, `quiet_ms`, `working`) and the clients. Only reads.
    pub fn inspect(&self) -> Result<Value> {
        let out = self.call(&["inspect", "--json"])?;
        serde_json::from_str(&out).context("reading `tern inspect --json`")
    }

    /// Types `command` and Enter into the block.
    pub fn run(&self, block: &Block, command: &str) -> Result<()> {
        let args = run_args(&block.id, command)?;
        self.send_to(block, &args)
    }

    /// Types `text` into the block (no Enter).
    pub fn send_text(&self, block: &Block, text: &str) -> Result<()> {
        let args = send_text_args(&block.id, text)?;
        self.send_to(block, &args)
    }

    /// Presses key combos in the block, e.g. `["ctrl+c"]` or `["enter"]`.
    pub fn send_keys(&self, block: &Block, keys: &[String]) -> Result<()> {
        let args = send_keys_args(&block.id, keys)?;
        self.send_to(block, &args)
    }

    /// Pastes `text` into the block as a paste, not typed keys (`send BLOCK paste TEXT`).
    /// Refused for omp blocks, as `run` and `send_text` are.
    pub fn paste(&self, block: &Block, text: &str) -> Result<()> {
        let args = paste_args(&block.id, text)?;
        self.send_to(block, &args)
    }

    /// Makes the window show the block's tab (`tern focus`). Allowed for omp blocks: it types
    /// nothing. Checked 2026-11-10 with another app in front and Windows' foreground lock off
    /// (ForegroundLockTimeout 0): Tern switched the tab in the background, the foreground and
    /// Tern's place in the window order stayed the same, and no input was injected.
    pub fn show(&self, block: &Block) -> Result<()> {
        self.call(&["focus", &block.id]).map(|_| ())
    }

    /// The text of the block (`capture BLOCK [--scrollback]`): the screen, or with `scrollback`
    /// the scrollback too. Any block: it only reads.
    pub fn capture(&self, block: &Block, scrollback: bool) -> Result<String> {
        self.call_args(&capture_args(&block.id, scrollback))
    }

    /// Closes the block (`tern close`), ending what runs in it. omp blocks too: nothing is
    /// typed, and the caller asks for a spoken "yes" first.
    pub fn close(&self, block: &Block) -> Result<()> {
        self.call(&["close", &block.id]).map(|_| ())
    }

    /// A new tab (`new tab [SESSION] [LAUNCH]`) in `session`, else in the session shown. Returns
    /// its block, found by comparing the block lists before and after (`None` if it is already
    /// gone): the answer's own JSON isn't documented and couldn't be seen without changing
    /// the user's Tern. **May bring Tern to the front.**
    pub fn new_tab(&self, session: Option<&str>, launch: &Launch) -> Result<Option<Block>> {
        self.create(&new_tab_args(session, launch)?)
    }

    /// A new session with one tab (`new session NAME [LAUNCH]`); its block as `new_tab` finds
    /// it. **May bring Tern to the front.**
    pub fn new_session(&self, name: &str, launch: &Launch) -> Result<Option<Block>> {
        self.create(&new_session_args(name, launch)?)
    }

    /// A new block beside `block` (`split BLOCK right|down [LAUNCH]`); found as `new_tab` finds
    /// it. **May bring Tern to the front.**
    pub fn split(&self, block: &Block, side: SplitSide, launch: &Launch) -> Result<Option<Block>> {
        self.create(&split_args(&block.id, side, launch)?)
    }

    /// Moves the block (`move BLOCK below|above|left-of|right-of BLOCK`, `move BLOCK tab N|new-tab`).
    /// Types nothing, so omp blocks too. **May bring Tern to the front.**
    pub fn move_block(&self, block: &Block, to: MoveTo<'_>) -> Result<()> {
        self.call_args(&move_args(&block.id, to)?).map(|_| ())
    }

    /// Floats a block of a split as a picture in picture (`pip BLOCK [--over BLOCK] [--corner
    /// tl|tr|bl|br]`), by default over the block taking its place, in the corner nearest it; or
    /// places a floating one again. **May bring Tern to the front.**
    pub fn pip(&self, block: &Block, over: Option<&Block>, corner: Option<Corner>) -> Result<()> {
        self.call_args(&pip_args(&block.id, over.map(|b| b.id.as_str()), corner)).map(|_| ())
    }

    /// Puts a picture in picture back into the split (`dock BLOCK [left|right|up|down]`); no side:
    /// where it floated from. **May bring Tern to the front.**
    pub fn dock(&self, block: &Block, side: Option<Side>) -> Result<()> {
        self.call_args(&dock_args(&block.id, side)).map(|_| ())
    }

    /// Renames a session, or a block's tab (`rename SESSION|BLOCK NAME`): `target` is a session
    /// name or a block id.
    pub fn rename(&self, target: &str, name: &str) -> Result<()> {
        self.call_args(&rename_args(target, name)?).map(|_| ())
    }

    /// Keeps the block open after its program succeeds, or not (`keep-open BLOCK on|off`).
    pub fn keep_open(&self, block: &Block, on: bool) -> Result<()> {
        self.call_args(&keep_open_args(&block.id, on)).map(|_| ())
    }

    /// Ends a Tern session and every program in it, omp ones too (`kill session SESSION`). The
    /// caller asks for a spoken "yes" first.
    pub fn kill_session(&self, session: &str) -> Result<()> {
        self.call_args(&kill_session_args(session)?).map(|_| ())
    }

    /// Waits until the block's program exits, its shell shows a prompt, or it is idle (`wait
    /// BLOCK --until exit|prompt|idle=MS --timeout SECONDS`): Tern exits with the program's
    /// status, 124 when the time runs out. Waiting for a prompt exits 0 whatever the last command
    /// returned (checked 2026-11-11 on a headless daemon: `cmd /c exit 3`, then 0). Its own time
    /// limit is `timeout_s` plus a margin, not the 20 s other calls get, so run it on a thread of
    /// its own. Setting `cancel` stops it (the `tern wait` process is ended): `None`. Only reads.
    pub fn wait(&self, block: &Block, until: Until, timeout_s: u32, cancel: &AtomicBool) -> Result<Option<WaitOutcome>> {
        let args = wait_args(&block.id, until, timeout_s)?;
        let mut cmd = Command::new(&self.exe);
        cmd.args(command_line(&args.iter().map(String::as_str).collect::<Vec<_>>(), &self.window));
        let limit = Duration::from_secs(u64::from(timeout_s)) + WAIT_MARGIN;
        spawn_hidden_until(cmd, "wait", limit, Some(cancel))?.map(|out| wait_outcome(&out)).transpose()
    }

    /// Scrolls the pane the window shows focused (`tern ctl scroll N`): Tern's view only, nothing
    /// reaches the program, so omp panes too. A page is the pane's rows less 2, from
    /// `ctl state`; the top and bottom are `MAX_SCROLL_LINES` away. Checked 2026-11-10 (Tern
    /// 0.9.7) on an omp pane with a game in front: the view moved by the lines asked, ±30000
    /// came back cleanly, the foreground stayed the game's. ±1,000,000 broke that pane's
    /// scrolling until its "Back to the live screen" button was pressed, hence the cap.
    pub fn scroll(&self, by: Scroll) -> Result<()> {
        let lines = match by {
            Scroll::Lines(n) => n,
            Scroll::PageUp => self.page()?,
            Scroll::PageDown => -self.page()?,
            Scroll::Top => MAX_SCROLL_LINES,
            Scroll::Bottom => -MAX_SCROLL_LINES,
        };
        self.ctl(&["scroll", &lines.clamp(-MAX_SCROLL_LINES, MAX_SCROLL_LINES).to_string()]).map(|_| ())
    }

    /// Toggles zoom on the focused pane (`ctl zoom`).
    pub fn zoom(&self) -> Result<()> {
        self.ctl_do(Ctl::Zoom)
    }

    /// Whether the active tab is zoomed: its `zoomed` in `ctl state`.
    pub fn zoomed(&self) -> Result<bool> {
        active_zoomed(&self.ctl(&["state"])?).ok_or_else(|| anyhow!("Tern didn't say whether the tab is zoomed"))
    }

    /// Evens out the active tab's splits (`ctl equalize`).
    pub fn equalize(&self) -> Result<()> {
        self.ctl_do(Ctl::Equalize)
    }

    /// Moves the focus to a neighbouring pane, or the next or previous one (`ctl focus
    /// left|right|up|down|next|prev`).
    pub fn focus_pane(&self, to: Direction) -> Result<()> {
        self.ctl_do(Ctl::Focus(to))
    }

    /// Shows the next, previous or `n`th tab (`ctl tab next|prev|<n>`).
    pub fn tab(&self, to: TabTo) -> Result<()> {
        self.ctl_do(Ctl::Tab(to))
    }

    /// Opens search in the focused pane's scrollback (`ctl find "<query>"`); Tern's `find` state
    /// then holds the query and its hit count.
    pub fn find_text(&self, query: &str) -> Result<()> {
        self.ctl_do(Ctl::Find(query))
    }

    /// Sets the terminal font size (`ctl font <px>`); Tern clamps it (13 → 32 at most when 999
    /// was asked), and an interface following it follows.
    pub fn set_font(&self, px: u16) -> Result<()> {
        self.ctl_do(Ctl::Font(px))
    }

    /// The terminal font size in px: `font` in `ctl state`.
    pub fn font_size(&self) -> Result<u32> {
        font_px(&self.ctl(&["state"])?).ok_or_else(|| anyhow!("Tern didn't say its font size"))
    }

    /// The window's view (`ctl state`): its focused pane, the shown session's tabs (active,
    /// zoomed, busy), the Tern sessions, layout, theme, font sizes and floating panes. Only reads.
    pub fn view(&self) -> Result<Value> {
        self.ctl(&["state"])
    }

    /// Keeps the named theme for its own appearance, or for `appearance` (`ctl theme
    /// [dark|light] "<name>"`); an unknown name is refused.
    pub fn set_theme(&self, appearance: Option<Appearance>, name: &str) -> Result<()> {
        self.ctl_do(Ctl::Theme(appearance, name))
    }

    /// Switches to, creates or renames a Tern session (`ctl session switch|new|rename "<name>"`).
    /// `SessionOp::New` opens a tab: **may bring Tern to the front.**
    pub fn session(&self, op: SessionOp<'_>) -> Result<()> {
        self.ctl_do(Ctl::Session(op))
    }

    /// Copies the focused pane's selection (`ctl copy`; nothing without a selection). Tern
    /// writes the clipboard itself.
    pub fn copy(&self) -> Result<()> {
        self.ctl_do(Ctl::Copy)
    }

    /// Switches the window layout (`ctl layout rail|float|tiles|studio`).
    pub fn set_layout(&self, layout: Layout) -> Result<()> {
        self.ctl_do(Ctl::Layout(layout))
    }

    /// A screenful of the focused pane, in lines.
    fn page(&self) -> Result<i32> {
        let state = self.ctl(&["state"])?;
        page_lines(&state).ok_or_else(|| anyhow!("Tern didn't say how tall the pane on screen is"))
    }

    fn ctl_do(&self, cmd: Ctl<'_>) -> Result<()> {
        let words = cmd.words()?;
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        self.ctl(&refs).map(|_| ())
    }

    /// `tern ctl …` for this window. `ctl` reaches a window only from inside a pane, through the
    /// pane's socket and window key, so both are given as a pane has them (and `TERN_PANE` is
    /// dropped: the app may have been started from a pane). The socket is `TERN_DAEMON_SOCKET`,
    /// else `\\.\pipe\tern-<user name>`, as panes see it. A refusal is `{"ok": false, "error"}`,
    /// with exit 0 through a pane and exit 1 from a control endpoint (`tern serve`), so the
    /// reply is read whatever the exit code.
    fn ctl(&self, args: &[&str]) -> Result<Value> {
        ctl_output(&self.ctl_spawn(args)?)
    }

    /// Runs `tern ctl ARGS…` as a pane would (see `ctl`); the output whatever the exit code.
    fn ctl_spawn(&self, args: &[&str]) -> Result<Output> {
        spawn_hidden(self.ctl_command(args)?, "ctl", CTL_TIMEOUT)
    }

    /// `tern ctl ARGS…` with a pane's socket and window key, or `--control EP` without them.
    fn ctl_command(&self, args: &[&str]) -> Result<Command> {
        let mut cmd = Command::new(&self.exe);
        cmd.arg("ctl");
        if let Some(ep) = &self.control {
            cmd.arg("--control").arg(ep).args(args);
            cmd.env_remove("TERN_PANE_SOCKET").env_remove("TERN_WINDOW_KEY").env_remove("TERN_PANE");
            return Ok(cmd);
        }
        let socket = pane_socket().ok_or_else(|| anyhow!("can't tell Tern's pipe: USERNAME isn't set"))?;
        cmd.args(args);
        cmd.env("TERN_PANE_SOCKET", socket).env("TERN_WINDOW_KEY", &self.window).env_remove("TERN_PANE");
        Ok(cmd)
    }

    /// Refuses omp blocks, checked on the block given and again on a fresh block list
    /// (omp may have started in it since the list was read).
    fn send_to(&self, block: &Block, args: &[String]) -> Result<()> {
        refuse_omp(block)?;
        let now = self.blocks()?;
        let current = now
            .iter()
            .find(|b| b.id == block.id)
            .ok_or_else(|| anyhow!("terminal block \"{}\" is gone", block.title))?;
        refuse_omp(current)?;
        self.call_args(args).map(|_| ())
    }

    /// Runs a verb that opens a block and returns the block that wasn't there before.
    fn create(&self, args: &[String]) -> Result<Option<Block>> {
        let before: HashSet<String> = self.blocks()?.into_iter().map(|b| b.id).collect();
        self.call_args(args)?;
        Ok(self.blocks()?.into_iter().find(|b| !before.contains(&b.id)))
    }

    fn call(&self, args: &[&str]) -> Result<String> {
        call(&self.exe, &command_line(args, &self.window))
    }

    fn call_args(&self, args: &[String]) -> Result<String> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.call(&refs)
    }
}

/// The block with id `last` if it is still there and not omp, else the focused non-omp block.
pub fn pick_block<'a>(blocks: &'a [Block], last: Option<&str>) -> Option<&'a Block> {
    last.and_then(|id| blocks.iter().find(|b| b.id == id && !b.is_omp))
        .or_else(|| blocks.iter().find(|b| b.focused && !b.is_omp))
}

/// The block to show for "tab `n`": in the shown session, tab number `n`, the block that has
/// focus in that tab (else its first block).
pub fn tab_block(blocks: &[Block], n: u32) -> Option<&Block> {
    let mut in_tab = blocks.iter().filter(|b| b.session_shown && b.tab == Some(n)).peekable();
    let first = *in_tab.peek()?;
    Some(in_tab.find(|b| b.tab_focused).unwrap_or(first))
}

/// Every block of tab `n` in the shown session.
pub fn tab_blocks(blocks: &[Block], n: u32) -> Vec<&Block> {
    blocks.iter().filter(|b| b.session_shown && b.tab == Some(n)).collect()
}

fn refuse_omp(block: &Block) -> Result<()> {
    if block.is_omp {
        bail!("terminal block \"{}\" runs omp; voice never types into it", block.title);
    }
    Ok(())
}

/// `tern.com` arguments: the verb, then `--window KEY`, then the rest. The flag goes before the
/// positionals so a variadic `COMMAND...` can never take it as text to type.
pub(crate) fn command_line(args: &[&str], window: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    if let Some((verb, rest)) = args.split_first() {
        out.push(verb.to_string());
        out.push("--window".to_string());
        out.push(window.to_string());
        out.extend(rest.iter().map(|a| a.to_string()));
    }
    out
}

/// `run BLOCK COMMAND`: the command is one argument, so its own flags (`cargo --version`)
/// reach the shell instead of Tern.
fn run_args(id: &str, command: &str) -> Result<Vec<String>> {
    let command = command.trim();
    if command.is_empty() {
        bail!("no command to run");
    }
    Ok(vec!["run".into(), id.into(), command.into()])
}

fn send_text_args(id: &str, text: &str) -> Result<Vec<String>> {
    if text.is_empty() {
        bail!("no text to type");
    }
    Ok(vec!["send".into(), id.into(), "text".into(), text.into()])
}

fn send_keys_args(id: &str, keys: &[String]) -> Result<Vec<String>> {
    let combos: Vec<String> = keys
        .iter()
        .map(|k| k.trim().to_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    if combos.is_empty() {
        bail!("no keys to press");
    }
    let mut args = vec!["send".to_string(), id.to_string(), "keys".to_string()];
    args.extend(combos);
    Ok(args)
}

/// `send BLOCK paste TEXT`, the text as it is (one argument).
fn paste_args(id: &str, text: &str) -> Result<Vec<String>> {
    if text.trim().is_empty() {
        bail!("no text to paste");
    }
    if text.starts_with("--") {
        bail!("Tern would read text starting with \"--\" as an option");
    }
    Ok(vec!["send".into(), id.into(), "paste".into(), text.into()])
}

/// A name for a positional argument: trimmed, not empty, not starting with `--` (Tern reads
/// that as an option; `--` before it isn't taken by `rename`, `new session` or `kill`).
fn positional(what: &str, text: &str) -> Result<String> {
    let t = text.trim();
    if t.is_empty() {
        bail!("no {what}");
    }
    if t.starts_with("--") {
        bail!("Tern would read the {what} \"{t}\" as an option");
    }
    Ok(t.to_string())
}

/// `[--cwd DIR] [--keep-open] [-- COMMAND...]`.
fn launch_args(launch: &Launch) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if let Some(cwd) = &launch.cwd {
        if cwd.trim().is_empty() {
            bail!("no folder to start in");
        }
        out.extend(["--cwd".to_string(), cwd.clone()]);
    }
    if launch.keep_open {
        out.push("--keep-open".into());
    }
    if let Some(program) = launch.command.first() {
        if program.trim().is_empty() {
            bail!("no program to run");
        }
        out.push("--".into());
        out.extend(launch.command.iter().cloned());
    }
    Ok(out)
}

/// `new tab [SESSION] [LAUNCH]`.
fn new_tab_args(session: Option<&str>, launch: &Launch) -> Result<Vec<String>> {
    let mut out = vec!["new".to_string(), "tab".to_string()];
    if let Some(session) = session {
        out.push(positional("session name", session)?);
    }
    out.extend(launch_args(launch)?);
    Ok(out)
}

/// `new session NAME [LAUNCH]`.
fn new_session_args(name: &str, launch: &Launch) -> Result<Vec<String>> {
    let mut out = vec!["new".to_string(), "session".to_string(), positional("session name", name)?];
    out.extend(launch_args(launch)?);
    Ok(out)
}

/// `split BLOCK right|down [LAUNCH]`.
fn split_args(id: &str, side: SplitSide, launch: &Launch) -> Result<Vec<String>> {
    let side = match side {
        SplitSide::Right => "right",
        SplitSide::Down => "down",
    };
    let mut out = vec!["split".to_string(), id.to_string(), side.to_string()];
    out.extend(launch_args(launch)?);
    Ok(out)
}

/// `move BLOCK below|above|left-of|right-of BLOCK`, `move BLOCK tab N|new-tab`.
fn move_args(id: &str, to: MoveTo<'_>) -> Result<Vec<String>> {
    let mut out = vec!["move".to_string(), id.to_string()];
    let beside = |word: &str, other: &Block| [word.to_string(), other.id.clone()];
    match to {
        MoveTo::Below(b) => out.extend(beside("below", b)),
        MoveTo::Above(b) => out.extend(beside("above", b)),
        MoveTo::LeftOf(b) => out.extend(beside("left-of", b)),
        MoveTo::RightOf(b) => out.extend(beside("right-of", b)),
        MoveTo::Tab(0) => bail!("tabs are numbered from 1"),
        MoveTo::Tab(n) => out.extend(["tab".to_string(), n.to_string()]),
        MoveTo::NewTab => out.push("new-tab".into()),
    }
    Ok(out)
}

/// `pip BLOCK [--over BLOCK] [--corner tl|tr|bl|br]`.
fn pip_args(id: &str, over: Option<&str>, corner: Option<Corner>) -> Vec<String> {
    let mut out = vec!["pip".to_string(), id.to_string()];
    if let Some(over) = over {
        out.extend(["--over".to_string(), over.to_string()]);
    }
    if let Some(corner) = corner {
        let word = match corner {
            Corner::Tl => "tl",
            Corner::Tr => "tr",
            Corner::Bl => "bl",
            Corner::Br => "br",
        };
        out.extend(["--corner".to_string(), word.to_string()]);
    }
    out
}

/// `dock BLOCK [left|right|up|down]`.
fn dock_args(id: &str, side: Option<Side>) -> Vec<String> {
    let mut out = vec!["dock".to_string(), id.to_string()];
    if let Some(side) = side {
        out.push(side_word(side).to_string());
    }
    out
}

fn side_word(side: Side) -> &'static str {
    match side {
        Side::Left => "left",
        Side::Right => "right",
        Side::Up => "up",
        Side::Down => "down",
    }
}

/// `rename SESSION|BLOCK NAME`: the name is one argument, spaces and all.
fn rename_args(target: &str, name: &str) -> Result<Vec<String>> {
    Ok(vec!["rename".into(), positional("session or block", target)?, positional("name", name)?])
}

/// `keep-open BLOCK on|off`.
fn keep_open_args(id: &str, on: bool) -> Vec<String> {
    vec!["keep-open".into(), id.into(), if on { "on" } else { "off" }.into()]
}

/// `kill session SESSION`.
fn kill_session_args(session: &str) -> Result<Vec<String>> {
    Ok(vec!["kill".into(), "session".into(), positional("session name", session)?])
}

/// `capture BLOCK [--scrollback]`.
fn capture_args(id: &str, scrollback: bool) -> Vec<String> {
    let mut out = vec!["capture".to_string(), id.to_string()];
    if scrollback {
        out.push("--scrollback".into());
    }
    out
}

/// `wait BLOCK --until exit|prompt|idle=MS --timeout SECONDS`.
fn wait_args(id: &str, until: Until, timeout_s: u32) -> Result<Vec<String>> {
    if timeout_s == 0 {
        bail!("a wait needs a time limit of at least 1 s");
    }
    let until = match until {
        Until::Exit => "exit".to_string(),
        Until::Prompt => "prompt".to_string(),
        Until::Idle(ms) => format!("idle={ms}"),
    };
    Ok(vec!["wait".into(), id.into(), "--until".into(), until, "--timeout".into(), timeout_s.to_string()])
}

/// A finished `tern wait`: 124 is the time running out; Tern's own failures (a usage error, no
/// such block, no Tern) come with a `tern wait: …` message on stderr; any other exit code is
/// the program's status.
fn wait_outcome(out: &Output) -> Result<WaitOutcome> {
    match out.code {
        Some(124) => Ok(WaitOutcome::TimedOut),
        Some(_) if out.stderr.trim_start().starts_with("tern wait:") => Err(out.failure("wait")),
        Some(code) => Ok(WaitOutcome::Done(code)),
        None => Err(out.failure("wait")),
    }
}

/// A `tern ctl` command for the window's focused pane or active tab. Its words are joined into
/// one line that Tern parses as a script line, so free text goes in as one quoted word.
enum Ctl<'a> {
    Zoom,
    Equalize,
    Focus(Direction),
    Tab(TabTo),
    Find(&'a str),
    Font(u16),
    Theme(Option<Appearance>, &'a str),
    Session(SessionOp<'a>),
    Copy,
    Layout(Layout),
}

impl Ctl<'_> {
    fn words(&self) -> Result<Vec<String>> {
        let words = |ws: &[&str]| ws.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        Ok(match self {
            Ctl::Zoom => words(&["zoom"]),
            Ctl::Equalize => words(&["equalize"]),
            Ctl::Focus(to) => {
                let to = match to {
                    Direction::Left => "left",
                    Direction::Right => "right",
                    Direction::Up => "up",
                    Direction::Down => "down",
                    Direction::Next => "next",
                    Direction::Prev => "prev",
                };
                words(&["focus", to])
            }
            Ctl::Tab(TabTo::Next) => words(&["tab", "next"]),
            Ctl::Tab(TabTo::Prev) => words(&["tab", "prev"]),
            Ctl::Tab(TabTo::Number(0)) => bail!("tabs are numbered from 1"),
            Ctl::Tab(TabTo::Number(n)) => vec!["tab".into(), n.to_string()],
            Ctl::Find(query) => vec!["find".into(), quoted(&script_text("search", query)?)],
            Ctl::Font(px) => vec!["font".into(), px.to_string()],
            Ctl::Theme(appearance, name) => {
                let mut out = vec!["theme".to_string()];
                match appearance {
                    Some(Appearance::Dark) => out.push("dark".into()),
                    Some(Appearance::Light) => out.push("light".into()),
                    None => {}
                }
                out.push(quoted(&script_text("theme name", name)?));
                out
            }
            Ctl::Session(SessionOp::Switch(name)) => {
                vec!["session".into(), "switch".into(), quoted(&script_text("session name", name)?)]
            }
            Ctl::Session(SessionOp::New(None)) => words(&["session", "new"]),
            Ctl::Session(SessionOp::New(Some(name))) => {
                vec!["session".into(), "new".into(), quoted(&script_text("session name", name)?)]
            }
            Ctl::Session(SessionOp::Rename(name)) => {
                vec!["session".into(), "rename".into(), quoted(&script_text("session name", name)?)]
            }
            Ctl::Copy => words(&["copy"]),
            Ctl::Layout(layout) => {
                let layout = match layout {
                    Layout::Rail => "rail",
                    Layout::Float => "float",
                    Layout::Tiles => "tiles",
                    Layout::Studio => "studio",
                };
                words(&["layout", layout])
            }
        })
    }
}

/// Free text for a `ctl` line: trimmed and not empty (Tern answers ok to `session rename ""`).
fn script_text(what: &str, text: &str) -> Result<String> {
    let t = text.trim();
    if t.is_empty() {
        bail!("no {what}");
    }
    Ok(t.to_string())
}

/// `text` as one quoted word of a Tern script line: `"…"` with `\"`, `\\`, `\n` and `\t`.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `tern.com` on `PATH` (absolute entries only), else the default install path.
fn locate() -> Option<PathBuf> {
    let on_path: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).map(|d| d.join("tern.com")).collect())
        .unwrap_or_default();
    let default = std::env::var_os("LOCALAPPDATA")
        .filter(|d| !d.is_empty())
        .map(|d| PathBuf::from(d).join("Programs").join("Tern").join("tern.com"));
    on_path.into_iter().chain(default).find(|p| p.is_file())
}

/// `tern.com ARGS…`, run as [`run`] does.
fn call(exe: &Path, args: &[String]) -> Result<String> {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    run(cmd, args.first().map(String::as_str).unwrap_or(""))
}

/// What a finished `tern.com` printed, and its exit code.
pub(crate) struct Output {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl Output {
    /// The error for a failed call, with Tern's message from stderr.
    pub(crate) fn failure(&self, verb: &str) -> anyhow::Error {
        let code = self.code.map_or_else(|| "?".to_string(), |c| c.to_string());
        anyhow!("`tern {verb}` failed (exit {code}): {}", self.stderr.trim())
    }
}

/// Runs `cmd` (`tern.com …`) as [`spawn_hidden`] does with a 20 s limit. A non-zero exit is an
/// error carrying stderr. Returns stdout.
fn run(cmd: Command, verb: &str) -> Result<String> {
    let out = spawn_hidden(cmd, verb, TIMEOUT)?;
    if out.code != Some(0) {
        return Err(out.failure(verb));
    }
    Ok(out.stdout)
}

/// Runs `cmd` (`tern.com …`) hidden: no window, stdin null, stdout and stderr read on their
/// own threads, killed after `timeout`.
fn spawn_hidden(cmd: Command, verb: &str, timeout: Duration) -> Result<Output> {
    spawn_hidden_until(cmd, verb, timeout, None)?.context("stopped")
}

/// [`spawn_hidden`], also killed once `cancel` is set (checked every 100 ms): `None` then.
fn spawn_hidden_until(mut cmd: Command, verb: &str, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Option<Output>> {
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .with_context(|| format!("starting {}", cmd.get_program().to_string_lossy()))?;

    let (tx, rx) = mpsc::channel::<(bool, Vec<u8>)>();
    if let Some(out) = child.stdout.take() {
        read_pipe(out, true, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        read_pipe(err, false, tx.clone());
    }
    drop(tx);

    // Waited in slices so `cancel` is seen; u32::MAX is INFINITE, so stay below it.
    let slice = if cancel.is_some() { Duration::from_millis(100) } else { timeout };
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let ms = u32::try_from(left.min(slice).as_millis()).unwrap_or(u32::MAX).min(u32::MAX - 1);
        // SAFETY: the handle belongs to `child`, which is alive for the whole call.
        let waited = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms) };
        if waited == WAIT_OBJECT_0 {
            break;
        }
        if left.is_zero() || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("`tern {verb}` didn't finish within {} s and was stopped", timeout.as_secs());
        }
    }
    let status = child.wait().with_context(|| format!("waiting for `tern {verb}`"))?;

    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    while let Ok((is_out, bytes)) = rx.recv_timeout(PIPE_GRACE) {
        if is_out { stdout = bytes } else { stderr = bytes }
    }
    Ok(Some(Output {
        code: status.code(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }))
}

fn read_pipe(mut pipe: impl Read + Send + 'static, is_out: bool, tx: mpsc::Sender<(bool, Vec<u8>)>) {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send((is_out, buf));
    });
}

/// The pipe a pane's `ctl` reaches its window through: `TERN_DAEMON_SOCKET`, else
/// `\\.\pipe\tern-<user name>` (the value Tern 0.9.7 gives its panes).
fn pane_socket() -> Option<String> {
    let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    set("TERN_DAEMON_SOCKET").or_else(|| set("USERNAME").map(|user| format!(r"\\.\pipe\tern-{user}")))
}

/// A finished `tern ctl`: its reply whatever the exit code; no reply is a failure.
fn ctl_output(out: &Output) -> Result<Value> {
    if out.stdout.trim().is_empty() {
        return Err(out.failure("ctl"));
    }
    ctl_reply(&out.stdout)
}

/// A `tern ctl` reply: the JSON when `ok` is true, else its `error` as the error.
fn ctl_reply(out: &str) -> Result<Value> {
    let v: Value = serde_json::from_str(out.trim()).context("reading Tern's reply")?;
    if v["ok"].as_bool() == Some(true) {
        return Ok(v);
    }
    bail!("{}", v["error"].as_str().unwrap_or("Tern refused"))
}

/// A screenful of the focused pane from `ctl state`: its rows less 2, kept on screen for
/// context (at least 1).
fn page_lines(state: &Value) -> Option<i32> {
    let focused = &state["focused"]["id"];
    let pane = state["panes"].as_array()?.iter().find(|p| &p["id"] == focused)?;
    let rows = i32::try_from(pane["rows"].as_u64()?).ok()?;
    Some((rows - 2).max(1))
}

/// The terminal font size (px) from `ctl state`: its `font` (13 by default).
fn font_px(state: &Value) -> Option<u32> {
    u32::try_from(state["font"].as_u64()?).ok()
}

/// Whether the active tab is zoomed, from `ctl state`: `zoomed` of the tab marked `active`.
fn active_zoomed(state: &Value) -> Option<bool> {
    state["tabs"].as_array()?.iter().find(|t| t["active"].as_bool() == Some(true))?["zoomed"].as_bool()
}

/// The `kind: "window"` client with the newest `since`, from `inspect --json`. The first
/// window's key is `""`.
fn newest_window(v: &Value) -> Option<String> {
    v["clients"]
        .as_array()?
        .iter()
        .filter(|c| c["kind"].as_str() == Some("window"))
        .filter_map(|c| {
            let key = match &c["window"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => return None,
            };
            Some((c["since"].as_f64().unwrap_or(0.0), key))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, key)| key)
}

/// Blocks from `ls --json` or `inspect --json` (sessions → tabs → blocks); `panes` (inspect
/// only) marks the omp blocks. Fields Tern drops or renames are read as empty.
fn parse_blocks(v: &Value) -> Vec<Block> {
    let omp_panes: HashMap<String, String> = v["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((id_text(&p["pane"])?, p["omp_session_file"].as_str()?.to_string())))
        .collect();
    let mut blocks = Vec::new();
    for session in v["sessions"].as_array().into_iter().flatten() {
        let session_shown = session["shown"].as_bool().unwrap_or(false);
        for tab in session["tabs"].as_array().into_iter().flatten() {
            let tab_shown = session_shown && tab["shown"].as_bool().unwrap_or(false);
            let number = tab["number"].as_u64().and_then(|n| u32::try_from(n).ok());
            let tab_name = tab["name"].as_str().unwrap_or("").to_string();
            for b in tab["blocks"].as_array().into_iter().flatten() {
                let Some(id) = id_text(&b["id"]) else { continue };
                let program = b["program"].as_str().unwrap_or("").to_string();
                let omp_session_file = omp_panes.get(&id).cloned();
                let is_omp = omp_session_file.is_some() || mentions_omp(&program) || command_mentions_omp(&b["command"]);
                let tab_focused = b["focused"].as_bool().unwrap_or(false);
                blocks.push(Block {
                    title: b["title"].as_str().unwrap_or("").to_string(),
                    cwd: b["cwd"].as_str().unwrap_or("").to_string(),
                    focused: tab_shown && tab_focused,
                    program,
                    is_omp,
                    tab: number,
                    tab_name: tab_name.clone(),
                    omp_session_file,
                    session_shown,
                    tab_focused,
                    id,
                });
            }
        }
    }
    blocks
}

/// Ids are JSON numbers today; strings are accepted too.
pub(crate) fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn command_mentions_omp(v: &Value) -> bool {
    match v {
        Value::String(s) => mentions_omp(s),
        Value::Array(items) => items.iter().any(command_mentions_omp),
        _ => false,
    }
}

/// `omp` as a word: `omp`, `omp.exe`, `C:\…\omp.exe --profile default`; not `compose`.
fn mentions_omp(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w.eq_ignore_ascii_case("omp"))
}

// ---- Tern's own window: accessibility tree, menus, palette, pickers, harness keys -------------
//
// Syntax and replies checked 2026-11-10 against Tern 0.9.7 (`tern help dev`,
// docs.stencil.so/tern/scripts/{control,harness,navigation,terminal}.md) on a hidden headless
// `tern serve`, and read-only (`a11y`, `menus`, `state`, `tree`, `dump`) on a live window:
// - `a11y` answers the tree rooted at the window: `{id, role, name?, description?, value?,
//   states?, bounds: [x, y, w, h], actions?, children?}`. Its ids aren't selectors; an action
//   takes a CSS selector (`a11y ACTION SEL [VALUE]`, SEL one quoted word). `dump` gives every
//   element's `path` (`main#panel>div.tn-stage>section.tn-pane.agent>…`), `nth`
//   (`main:nth-of-type(1)>…`, from `body`) and box, so a node's selector is the element with its box.
// - Tern performs an action an element doesn't offer as a click: `a11y expand` on the Split
//   right button split the pane. `ui_action` checks the element offers the action first.
// - omp panes are `section.tn-pane.agent` ("Agent block" in `a11y`); omp's own controls (Rewind,
//   Switch model, the input box) are in its `div.tn-body`. Nothing here acts there or types
//   there (hard rule 1): omp is reached through its bridge only.
// - `menus` lists native menus only (`bar`, `dock`, `tray`, `popup`; all null on Windows). Tern's
//   own popover menus (`state.menu` true) are `MenuItem`s in `a11y`, closed with Escape;
//   `menu-close` answers "menu-close: no open context menu" for them.
// - `palette [QUERY]` opens the command palette (state `palette` = its query); its rows are
//   `ListBoxOption`s of the "Command palette" dialog. `picker` drives the other pickers (Go to
//   directory, Insert path, interface style, a plugin's pick) and answers "no picker is open"
//   for the palette. Its count is unsigned (`down -1` is refused, although the docs allow it).

/// A checkable element's state (`checked`, `unchecked`, `mixed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    On,
    Off,
    Mixed,
}

/// One element of the Tern window a screen reader can act on (`ctl a11y`): it has a name and
/// an action besides scrolling it into view or opening its context menu.
#[derive(Clone, Debug, PartialEq)]
pub struct UiElement {
    /// The accessibility role: "Button", "Tab", "MenuItem", "ListBoxOption", "TextInput", …
    pub role: String,
    /// What a screen reader says: "Split right", "Paste Ctrl+Shift+V", "nui-tern".
    pub name: String,
    pub description: Option<String>,
    /// A field's text or a meter's reading.
    pub value: Option<String>,
    /// The selector for [`Tern::ui_action`] (`body>nav:nth-of-type(1)>…`): the on-screen element
    /// with the node's box. Good until the window changes (a menu opens, a tab switches); `None`
    /// when no element has that box.
    pub selector: Option<String>,
    pub enabled: bool,
    pub checked: Option<Check>,
    /// `Some(true)` expanded, `Some(false)` collapsed, `None` neither.
    pub expanded: Option<bool>,
    /// It says it opens a menu (`haspopup:menu`), as the pane's "Pane menu" button does on a click.
    pub popup: bool,
    pub selected: bool,
    pub focused: bool,
    /// Tern's names for what it offers: "click", "focus", "expand", "set-value", …
    pub actions: Vec<String>,
    /// Part of an omp pane's content (omp's own controls and input box): `ui_action` refuses it.
    pub omp: bool,
}

/// What [`Tern::ui_action`] asks of an element (`a11y ACTION SEL [VALUE]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction<'a> {
    Click,
    Focus,
    Blur,
    ScrollIntoView,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
    ShowContextMenu,
    Expand,
    Collapse,
    Increment,
    Decrement,
    /// Replaces a field's text (`""` clears it).
    SetValue(&'a str),
    ReplaceSelectedText(&'a str),
}

impl UiAction<'_> {
    /// Tern's name for it.
    pub fn name(self) -> &'static str {
        match self {
            UiAction::Click => "click",
            UiAction::Focus => "focus",
            UiAction::Blur => "blur",
            UiAction::ScrollIntoView => "scroll-into-view",
            UiAction::ScrollUp => "scroll-up",
            UiAction::ScrollDown => "scroll-down",
            UiAction::ScrollLeft => "scroll-left",
            UiAction::ScrollRight => "scroll-right",
            UiAction::ShowContextMenu => "show-context-menu",
            UiAction::Expand => "expand",
            UiAction::Collapse => "collapse",
            UiAction::Increment => "increment",
            UiAction::Decrement => "decrement",
            UiAction::SetValue(_) => "set-value",
            UiAction::ReplaceSelectedText(_) => "replace-selected-text",
        }
    }
}

/// A move in the open picker (`ctl picker up|down [N]|enter|split|esc`): Go to directory, Insert
/// path, Change interface style, a plugin's pick or prompt. The command palette isn't one: it
/// takes keys ([`Tern::key`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerOp {
    /// Moves the highlight up that many rows (wrapping).
    Up(u32),
    Down(u32),
    /// Chooses the highlighted row.
    Enter,
    /// Chooses it with the split action (Ctrl+Enter).
    Split,
    /// Cancels the picker.
    Esc,
}

/// One row of a native menu (`ctl menus`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    /// Which menu: "bar", "dock", "tray" or "popup" (an open context menu).
    pub menu: String,
    /// What [`Tern::choose_menu`] takes.
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub checked: Option<bool>,
    pub accelerator: Option<String>,
    /// The labels of the submenus it is in, outermost first.
    pub path: Vec<String>,
}

/// The command palette as shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Palette {
    pub query: String,
    /// The scope tab: "All", …
    pub scope: Option<String>,
    pub rows: Vec<PaletteRow>,
}

/// A row of the command palette; its name includes the shortcut ("Split right Ctrl Shift Enter").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteRow {
    pub name: String,
    /// The highlighted row: Enter chooses it.
    pub selected: bool,
}

/// The open picker (`picker` in `ctl state`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerState {
    /// "goto", "insert", "style", "pick" or "prompt".
    pub mode: String,
    pub query: String,
    pub dir: Option<String>,
    pub rows: u32,
    /// The highlighted row's text.
    pub selected: Option<String>,
}

/// What has the keyboard in the Tern window and which navigation UI is open (`ctl state`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiState {
    /// The focused element: "textarea.tv-input" (a pane's input), "input" (the palette's), …
    pub focused_element: Option<String>,
    /// The command palette's query while it is open.
    pub palette: Option<String>,
    pub palette_scope: Option<String>,
    /// One of Tern's own popover menus is open.
    pub menu_open: bool,
    pub picker: Option<PickerState>,
}

impl Tern {
    /// The Tern window as a screen reader sees it: every named element with an action, with a
    /// selector for [`Tern::ui_action`], its state, and whether it belongs to an omp pane. Reads
    /// `ctl a11y`, `ctl dump` (every element's path and box; ~6 MB with an omp pane), `ctl state`
    /// and `inspect`. Only reads.
    pub fn ui_tree(&self) -> Result<Vec<UiElement>> {
        let a11y = self.ctl(&["a11y"])?;
        let dump = self.dump(None)?;
        let omp_shown = self.omp_pane_shown()?;
        Ok(ui_elements(&a11y, &dump, omp_shown))
    }

    /// Performs a screen reader's action on the first element `selector` matches (`a11y ACTION
    /// SEL [VALUE]`), after checking it offers that action (Tern would click it otherwise) and
    /// isn't part of an omp pane's content (omp only through its bridge). In a shell pane's
    /// content it is refused too while an omp pane is shown: which pane holds the element can't
    /// be told. Doesn't take focus from other apps; what it does is what the element does.
    pub fn ui_action(&self, selector: &str, action: UiAction<'_>) -> Result<()> {
        let sel = selector_text(selector)?;
        let dump = self.dump(Some(&sel))?;
        let target = dump.first().ok_or_else(|| anyhow!("nothing in the Tern window matches `{sel}`"))?;
        let a11y = self.ctl(&["a11y"])?;
        check_ui_action(&a11y, target, action.name())?;
        if pane_content(&target.path) == Some(false) && self.omp_pane_shown()? {
            bail!("`{sel}` is in a pane while an omp pane is shown; voice never acts inside omp through Tern");
        }
        self.ctl_words(&a11y_words(&sel, action))
    }

    /// The native menus' rows (`ctl menus`: menu bar, Dock, tray, an open context menu). On
    /// Windows Tern has none (all four null, 2026-11-10); its own menus are in [`Tern::ui_tree`].
    /// The row shape comes from the docs (id, label, enabled, checked, accelerator, `items`).
    pub fn list_menus(&self) -> Result<Vec<MenuItem>> {
        Ok(menu_items(&self.ctl(&["menus"])?))
    }

    /// Chooses an enabled native menu row by its id (`menu ID`; an unknown or disabled one:
    /// "no enabled menu item `ID`"). It runs the row's action, it doesn't open a menu.
    pub fn choose_menu(&self, id: &str) -> Result<()> {
        let id = script_text("menu id", id)?;
        self.ctl_words(&["menu".to_string(), quoted(&id)])
    }

    /// Closes the open menu: a native context menu with `menu-close`, one of Tern's own popover
    /// menus with Escape (through [`Tern::key`], so never into an omp pane). Neither open: an error.
    pub fn close_menu(&self) -> Result<()> {
        if !self.ctl(&["menus"])?["popup"].is_null() {
            return self.ctl(&["menu-close"]).map(|_| ());
        }
        if self.ui_state()?.menu_open {
            return self.key("Escape");
        }
        bail!("no menu is open in Tern")
    }

    /// Opens the command palette (`palette ["QUERY"]`), the query typed into it, and reads it
    /// back: its query, scope and rows. Rows are chosen with keys (`key("ArrowDown")`,
    /// `key("Enter")`) or `ui_action` on a `ListBoxOption`; Escape closes it.
    pub fn palette(&self, query: Option<&str>) -> Result<Palette> {
        match query.map(str::trim).filter(|q| !q.is_empty()) {
            Some(q) => self.ctl_words(&["palette".to_string(), quoted(&script_text("palette query", q)?)])?,
            None => self.ctl(&["palette"]).map(|_| ())?,
        }
        let state = self.ui_state()?;
        let rows = palette_rows(&self.ctl(&["a11y"])?);
        Ok(Palette { query: state.palette.unwrap_or_default(), scope: state.palette_scope, rows })
    }

    /// Moves in, chooses from or cancels the open picker (`picker up|down [N]|enter|split|esc`);
    /// none open: "no picker is open". Choosing is refused while the focused pane runs omp: Go to
    /// directory runs `cd` in that pane and Insert path types the path into it (both seen on a
    /// sandbox, 2026-11-11).
    pub fn picker(&self, op: PickerOp) -> Result<()> {
        if matches!(op, PickerOp::Enter | PickerOp::Split) {
            let state = self.ctl(&["state"])?;
            let omp: HashSet<String> = self.blocks()?.into_iter().filter(|b| b.is_omp).map(|b| b.id).collect();
            picker_choice_allowed(&state, &omp)?;
        }
        self.ctl_words(&picker_words(op))
    }

    /// What has the keyboard and which palette, menu or picker is open (`ctl state`).
    pub fn ui_state(&self) -> Result<UiState> {
        Ok(ui_state_of(&self.ctl(&["state"])?))
    }

    /// Presses a key combo in the Tern window (harness `key COMBO`: `Escape`, `Enter`,
    /// `ArrowDown`, `Ctrl+Shift+P`, `F1`; Playwright names). Only while the focused element isn't
    /// in an omp pane (hard rule 1: Tern never types into omp): see `keyboard_allowed`. The
    /// check and the key are two calls, so focus moved by hand in between isn't seen.
    pub fn key(&self, combo: &str) -> Result<()> {
        let combo = key_combo(combo)?;
        self.keyboard_guard()?;
        self.ctl_words(&["key".to_string(), quoted(combo)])
    }

    /// Types text into the focused element (harness `type TEXT`), under the same rule as
    /// [`Tern::key`]. In a shell pane it reaches the shell as typed keys.
    pub fn type_text(&self, text: &str) -> Result<()> {
        if text.is_empty() {
            bail!("no text to type");
        }
        self.keyboard_guard()?;
        self.ctl_words(&["type".to_string(), quoted(text)])
    }

    /// Refuses when the keyboard focus is in an omp pane, or can't be told.
    fn keyboard_guard(&self) -> Result<()> {
        let state = self.ctl(&["state"])?;
        let tree = self.ctl(&["tree"])?;
        let omp: HashSet<String> = self.blocks()?.into_iter().filter(|b| b.is_omp).map(|b| b.id).collect();
        keyboard_allowed(&state, &tree, &omp)
    }

    /// Whether a pane of the active tab (`panes` of `ctl state`) runs omp.
    fn omp_pane_shown(&self) -> Result<bool> {
        let state = self.ctl(&["state"])?;
        let omp: HashSet<String> = self.blocks()?.into_iter().filter(|b| b.is_omp).map(|b| b.id).collect();
        Ok(state["panes"].as_array().into_iter().flatten().filter_map(|p| id_text(&p["id"])).any(|id| omp.contains(&id)))
    }

    /// `ctl dump [SEL]`: the elements (every one, or SEL's matches with a box), read without
    /// their styles. SEL is the rest of the line, unquoted.
    fn dump(&self, selector: Option<&str>) -> Result<Vec<DumpElement>> {
        let args: Vec<&str> = std::iter::once("dump").chain(selector).collect();
        let out = self.ctl_spawn(&args)?;
        if out.stdout.trim().is_empty() {
            return Err(out.failure("ctl"));
        }
        let reply: DumpReply = serde_json::from_str(out.stdout.trim()).context("reading Tern's dump")?;
        if !reply.ok {
            bail!("{}", reply.error.as_deref().unwrap_or("Tern refused"));
        }
        Ok(reply.elements)
    }

    fn ctl_words(&self, words: &[String]) -> Result<()> {
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        self.ctl(&refs).map(|_| ())
    }
}

/// `ctl dump`'s reply, as far as it is read.
#[derive(serde::Deserialize)]
struct DumpReply {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    elements: Vec<DumpElement>,
}

/// One element of `ctl dump`.
#[derive(Clone, Debug, serde::Deserialize)]
struct DumpElement {
    /// Tag, id and classes per level: `main#panel>div.tn-stage>section.tn-pane.agent>…`.
    path: String,
    /// From `body`: `main:nth-of-type(1)>div:nth-of-type(1)>…`.
    nth: String,
    rect: [f64; 4],
    #[serde(default)]
    visible: bool,
}

/// The actions that count an element as actionable (scrolling it into view and its context menu
/// are offered by every node).
const UI_ACTIONS: [&str; 9] = ["click", "focus", "blur", "expand", "collapse", "increment", "decrement", "set-value", "replace-selected-text"];

/// A node of `ctl a11y` with whether it is inside an omp pane ("Agent block").
struct A11yNode<'a> {
    node: &'a Value,
    in_agent: bool,
}

/// Every node of an `a11y` reply (the reply is the root), depth first.
fn a11y_nodes(root: &Value) -> Vec<A11yNode<'_>> {
    fn walk<'a>(n: &'a Value, in_agent: bool, out: &mut Vec<A11yNode<'a>>) {
        let in_agent = in_agent || (n["role"].as_str() == Some("Region") && n["name"].as_str() == Some("Agent block"));
        out.push(A11yNode { node: n, in_agent });
        for c in n["children"].as_array().into_iter().flatten() {
            walk(c, in_agent, out);
        }
    }
    let mut out = Vec::new();
    walk(root, false, &mut out);
    out
}

fn strings(v: &Value) -> impl Iterator<Item = &str> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str)
}

/// Same box, to a pixel (`a11y` rounds to 0.1 px, `dump` to 0.01).
fn same_box(a: &[f64], b: &Value) -> bool {
    let Some(b) = b.as_array() else { return false };
    a.len() == 4 && b.len() == 4 && a.iter().zip(b).all(|(x, y)| y.as_f64().is_some_and(|y| (x - y).abs() <= 1.0))
}

/// The element a node with box `bounds` stands for: a visible one with that box, a control
/// (`button`, `input`, `textarea`, `select`, `a`) first, then the outermost.
fn element_for<'a>(dump: &'a [DumpElement], bounds: &Value) -> Option<&'a DumpElement> {
    let control = |e: &DumpElement| {
        let last = e.path.rsplit('>').next().unwrap_or("");
        let tag = last.split(['.', '#']).next().unwrap_or("");
        matches!(tag, "button" | "input" | "textarea" | "select" | "a")
    };
    dump.iter()
        .filter(|e| e.visible && same_box(&e.rect, bounds))
        .min_by_key(|e| (!control(e), e.path.matches('>').count()))
}

/// The classes of one `dump` path level (`section.tn-pane.agent` → `tn-pane`, `agent`).
fn classes(level: &str) -> impl Iterator<Item = &str> {
    level.split('.').skip(1)
}

/// For an element inside a pane's content (`section.tn-pane` … `div.tn-body` …): whether that
/// pane is an omp one (`agent`). `None` outside pane content (the window's chrome, a pane's
/// header and grip).
fn pane_content(path: &str) -> Option<bool> {
    let mut levels = path.split('>');
    let section = levels.by_ref().find(|l| l.starts_with("section") && classes(l).any(|c| c == "tn-pane"))?;
    let agent = classes(section).any(|c| c == "agent");
    levels.any(|l| classes(l).any(|c| c == "tn-body")).then_some(agent)
}

/// The actionable named nodes of `a11y`, each with its element's selector; `omp_shown`: a pane
/// of the active tab runs omp (then a shell pane's content counts as omp too). Whether a node is
/// omp's comes from its element's path (an omp pane's grip is Tern's own); without an element,
/// from its `a11y` ancestors (inside an "Agent block").
fn ui_elements(a11y: &Value, dump: &[DumpElement], omp_shown: bool) -> Vec<UiElement> {
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    a11y_nodes(a11y)
        .into_iter()
        .filter_map(|A11yNode { node: n, in_agent }| {
            let name = text(&n["name"])?;
            let actions: Vec<String> = strings(&n["actions"]).map(str::to_string).collect();
            if !actions.iter().any(|a| UI_ACTIONS.contains(&a.as_str())) {
                return None;
            }
            let states: Vec<&str> = strings(&n["states"]).collect();
            let has = |s: &str| states.contains(&s);
            let element = element_for(dump, &n["bounds"]);
            let content = element.and_then(|e| pane_content(&e.path));
            Some(UiElement {
                role: n["role"].as_str().unwrap_or("").to_string(),
                name,
                description: text(&n["description"]),
                value: text(&n["value"]),
                selector: element.map(|e| format!("body>{}", e.nth)),
                enabled: !has("disabled"),
                checked: if has("mixed") {
                    Some(Check::Mixed)
                } else if has("checked") {
                    Some(Check::On)
                } else if has("unchecked") {
                    Some(Check::Off)
                } else {
                    None
                },
                expanded: if has("expanded") { Some(true) } else if has("collapsed") { Some(false) } else { None },
                popup: has("haspopup:menu"),
                selected: has("selected"),
                focused: has("focused"),
                actions,
                omp: match (element, content) {
                    (Some(_), Some(agent)) => agent || omp_shown,
                    (Some(_), None) => false,
                    (None, _) => in_agent,
                },
            })
        })
        .collect()
}

/// Refuses an action inside an omp pane (`section.tn-pane.agent` … `div.tn-body`), or one the
/// element `target` (the selector's first match) doesn't offer.
fn check_ui_action(a11y: &Value, target: &DumpElement, action: &str) -> Result<()> {
    if pane_content(&target.path) == Some(true) {
        bail!("that is part of an omp pane; voice never acts inside omp through Tern");
    }
    let nodes: Vec<A11yNode<'_>> = a11y_nodes(a11y).into_iter().filter(|n| same_box(&target.rect, &n.node["bounds"])).collect();
    if nodes.iter().any(|n| strings(&n.node["actions"]).any(|a| a == action)) {
        return Ok(());
    }
    let offered: Vec<&str> = nodes.iter().flat_map(|n| strings(&n.node["actions"])).collect();
    if offered.is_empty() {
        bail!("Tern exposes nothing to act on there");
    }
    bail!("that element doesn't take {action} (it takes {})", offered.join(", "))
}

/// `a11y ACTION "SEL" ["VALUE"]`: the selector and value as one quoted word each.
fn a11y_words(sel: &str, action: UiAction<'_>) -> Vec<String> {
    let mut words = vec!["a11y".to_string(), action.name().to_string(), quoted(sel)];
    if let UiAction::SetValue(v) | UiAction::ReplaceSelectedText(v) = action {
        words.push(quoted(v));
    }
    words
}

/// A harness key combo: one word (`Escape`, `Ctrl+Shift+P`).
fn key_combo(combo: &str) -> Result<&str> {
    let combo = combo.trim();
    if combo.is_empty() || combo.chars().any(char::is_whitespace) {
        bail!("a key combo is one word, e.g. Escape or Ctrl+Shift+P");
    }
    Ok(combo)
}

/// A selector for one `ctl` line: trimmed, not empty, one line.
fn selector_text(selector: &str) -> Result<String> {
    let s = selector.trim();
    if s.is_empty() || s.contains(['\r', '\n']) {
        bail!("a selector is one non-empty line");
    }
    Ok(s.to_string())
}

/// `picker up|down N`, `picker enter|split|esc`.
fn picker_words(op: PickerOp) -> Vec<String> {
    let mut words = vec!["picker".to_string()];
    match op {
        PickerOp::Up(n) => words.extend(["up".to_string(), n.to_string()]),
        PickerOp::Down(n) => words.extend(["down".to_string(), n.to_string()]),
        PickerOp::Enter => words.push("enter".into()),
        PickerOp::Split => words.push("split".into()),
        PickerOp::Esc => words.push("esc".into()),
    }
    words
}

/// The rows of `ctl menus` (`bar`, `dock`, `tray`, `popup`: each null, a list of rows, or an
/// object with `items`); rows without an id (separators) are left out, submenus are walked.
fn menu_items(menus: &Value) -> Vec<MenuItem> {
    fn rows(v: &Value) -> &[Value] {
        v.as_array().or_else(|| v["items"].as_array()).map_or(&[], Vec::as_slice)
    }
    fn walk(menu: &str, items: &[Value], path: &mut Vec<String>, out: &mut Vec<MenuItem>) {
        for item in items {
            let label = ["label", "title", "name"].iter().find_map(|k| item[*k].as_str()).unwrap_or("").to_string();
            if let Some(id) = id_text(&item["id"]) {
                out.push(MenuItem {
                    menu: menu.to_string(),
                    id,
                    label: label.clone(),
                    enabled: item["enabled"].as_bool().unwrap_or(true),
                    checked: item["checked"].as_bool(),
                    accelerator: item["accelerator"].as_str().filter(|a| !a.is_empty()).map(str::to_string),
                    path: path.clone(),
                });
            }
            let sub = rows(&item["items"]);
            if !sub.is_empty() {
                path.push(label);
                walk(menu, sub, path, out);
                path.pop();
            }
        }
    }
    let mut out = Vec::new();
    for menu in ["bar", "dock", "tray", "popup"] {
        walk(menu, rows(&menus[menu]), &mut Vec::new(), &mut out);
    }
    out
}

/// The command palette's rows from `a11y`: the `ListBoxOption`s of the "Command palette" dialog.
fn palette_rows(a11y: &Value) -> Vec<PaletteRow> {
    let nodes = a11y_nodes(a11y);
    let Some(dialog) = nodes.iter().find(|n| n.node["role"].as_str() == Some("Dialog") && n.node["name"].as_str() == Some("Command palette")) else {
        return Vec::new();
    };
    a11y_nodes(dialog.node)
        .into_iter()
        .filter(|n| n.node["role"].as_str() == Some("ListBoxOption"))
        .map(|n| PaletteRow {
            name: n.node["name"].as_str().unwrap_or("").to_string(),
            selected: strings(&n.node["states"]).any(|s| s == "selected"),
        })
        .collect()
}

fn ui_state_of(state: &Value) -> UiState {
    let text = |v: &Value| v.as_str().map(str::to_string);
    let p = &state["picker"];
    UiState {
        focused_element: text(&state["focused_element"]),
        palette: text(&state["palette"]),
        palette_scope: text(&state["palette_scope"]),
        menu_open: state["menu"].as_bool().unwrap_or(false),
        picker: p.is_object().then(|| PickerState {
            mode: p["mode"].as_str().unwrap_or("").to_string(),
            query: p["query"].as_str().unwrap_or("").to_string(),
            dir: text(&p["dir"]),
            rows: p["rows"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
            selected: text(&p["selected"]),
        }),
    }
}

/// The path from a `ctl tree` root to the innermost element marked `focused`.
fn focus_chain(tree: &Value) -> Option<Vec<&Value>> {
    fn walk<'a>(n: &'a Value, path: &mut Vec<&'a Value>) -> bool {
        path.push(n);
        if n["children"].as_array().into_iter().flatten().any(|c| walk(c, path)) {
            return true;
        }
        if n["focused"].as_bool() == Some(true) {
            return true;
        }
        path.pop();
        false
    }
    let mut path = Vec::new();
    tree["tree"].as_array()?.iter().any(|root| walk(root, &mut path)).then_some(path)
}

/// Refuses choosing in Tern's picker when what it chooses would land in an omp pane: the focused
/// pane (`focused` of `ctl state`) runs omp, or it can't be told while an omp pane is shown.
fn picker_choice_allowed(state: &Value, omp_blocks: &HashSet<String>) -> Result<()> {
    let focused = &state["focused"];
    let runs_omp = |f: &Value| f["running"].as_str().is_some_and(mentions_omp) || id_text(&f["id"]).is_some_and(|id| omp_blocks.contains(&id));
    if id_text(&focused["id"]).is_some() {
        if runs_omp(focused) {
            bail!("Tern's picker writes into the focused pane, and that pane runs omp; voice never types into omp");
        }
        return Ok(());
    }
    let shown = state["panes"].as_array().into_iter().flatten().filter_map(|p| id_text(&p["id"])).any(|id| omp_blocks.contains(&id));
    if shown {
        bail!("can't tell which pane Tern's picker writes into while an omp pane is shown");
    }
    Ok(())
}

/// Whether harness keys may go to what has the keyboard: refused when the focus is in an omp
/// pane's content (an `agent` pane, or a pane whose focused block runs omp: `focused.running`
/// names omp or its id is in `omp_blocks`), and when nothing is focused (keys would reach the
/// focused pane). The window's chrome (palette, pickers, menus, dialogs, buttons) is allowed.
fn keyboard_allowed(state: &Value, tree: &Value, omp_blocks: &HashSet<String>) -> Result<()> {
    let chain = focus_chain(tree).ok_or_else(|| anyhow!("can't tell what has the keyboard in Tern, so no keys are sent"))?;
    let has_class = |n: &Value, class: &str| n["class"].as_str().is_some_and(|c| c.split_whitespace().any(|x| x == class));
    let Some(at) = chain.iter().position(|n| n["tag"].as_str() == Some("section") && has_class(n, "tn-pane")) else {
        return Ok(());
    };
    if !chain[at..].iter().any(|n| has_class(n, "tn-body")) {
        return Ok(()); // the pane's header or grip
    }
    let refuse = || anyhow!("the keyboard is in an omp pane; voice never types into omp through Tern");
    if has_class(chain[at], "agent") {
        return Err(refuse());
    }
    let focused = &state["focused"];
    let id = id_text(&focused["id"]).ok_or_else(|| anyhow!("can't tell which pane has the keyboard in Tern, so no keys are sent"))?;
    if focused["running"].as_str().is_some_and(mentions_omp) || omp_blocks.contains(&id) {
        return Err(refuse());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LS: &str = include_str!("../../../fixtures/tern/ls.json");
    const INSPECT: &str = include_str!("../../../fixtures/tern/inspect.json");

    fn block(id: &str, focused: bool, is_omp: bool) -> Block {
        Block {
            id: id.into(),
            title: format!("block {id}"),
            program: "powershell.exe".into(),
            cwd: String::new(),
            focused,
            is_omp,
            tab: None,
            tab_name: String::new(),
            omp_session_file: None,
            session_shown: true,
            tab_focused: focused,
        }
    }

    fn ids(blocks: &[Block]) -> Vec<&str> {
        blocks.iter().map(|b| b.id.as_str()).collect()
    }

    #[test]
    fn parses_ls_fixture() {
        let blocks = parse_blocks(&serde_json::from_str(LS).unwrap());
        assert_eq!(ids(&blocks), ["3607772528717", "3607772528731", "3633542332513"]);
        let first = &blocks[0];
        assert_eq!(first.program, "powershell.exe");
        assert!(first.cwd.ends_with(r"\inspectionreport2"));
        assert!(first.title.ends_with("DOCS: Draft plan for the report export"));
        // Every block is focused in its own tab; only the shown tab's counts.
        assert_eq!(blocks.iter().filter(|b| b.focused).count(), 1);
        assert!(first.focused);
        // ls has no panes and the program is the shell, so nothing looks like omp.
        assert!(blocks.iter().all(|b| !b.is_omp));
        assert_eq!(pick_block(&blocks, None).map(|b| b.id.as_str()), Some("3607772528717"));
        assert_eq!(pick_block(&blocks, Some("3633542332513")).map(|b| b.id.as_str()), Some("3633542332513"));
    }

    #[test]
    fn parses_inspect_fixture() {
        let v: Value = serde_json::from_str(INSPECT).unwrap();
        let blocks = parse_blocks(&v);
        assert_eq!(ids(&blocks), ["3607772528717", "3607772528731", "3633542332513"]);
        // Each pane runs omp inside powershell: only `omp_session_file` shows it.
        assert!(blocks.iter().all(|b| b.is_omp && b.program == "powershell.exe"));
        assert!(blocks[0].omp_session_file.as_deref().is_some_and(|f| f.ends_with(".jsonl")));
        assert_eq!(blocks.iter().map(|b| b.tab_name.as_str()).collect::<Vec<_>>(), ["BUILDREP", "CLEAN", "dictate"]);
        assert!(pick_block(&blocks, None).is_none());
        assert!(pick_block(&blocks, Some("3607772528731")).is_none());
        assert_eq!(newest_window(&v).as_deref(), Some("3"));
    }

    #[test]
    fn tab_block_picks_the_focused_block_of_that_tab_in_the_shown_session() {
        // The fixture: one shown session, tabs 1–3, each with one block, all running omp.
        let blocks = parse_blocks(&serde_json::from_str(INSPECT).unwrap());
        assert_eq!(blocks.iter().map(|b| b.tab).collect::<Vec<_>>(), [Some(1), Some(2), Some(3)]);
        assert_eq!(tab_block(&blocks, 2).unwrap().id, "3607772528731");
        assert!(tab_block(&blocks, 4).is_none());
        let v = serde_json::json!({ "sessions": [
            { "shown": false, "tabs": [{ "number": 1, "blocks": [{ "id": 10, "focused": true }] }] },
            { "shown": true, "tabs": [
                { "number": 1, "shown": true, "blocks": [{ "id": 20, "focused": true }] },
                { "number": 2, "shown": false, "blocks": [
                    { "id": 21, "focused": false }, { "id": 22, "focused": true }] },
                { "number": 3, "shown": false, "blocks": [{ "id": 23 }, { "id": 24 }] },
            ]},
        ]});
        let blocks = parse_blocks(&v);
        // Tab 1 of the shown session, not of the hidden one.
        assert_eq!(tab_block(&blocks, 1).unwrap().id, "20");
        // The block that has focus in its (hidden) tab.
        assert_eq!(tab_block(&blocks, 2).unwrap().id, "22");
        // No focus reported: the tab's first block.
        assert_eq!(tab_block(&blocks, 3).unwrap().id, "23");
        assert!(tab_block(&blocks, 0).is_none());
    }

    #[test]
    fn newest_window_ignores_cli_clients() {
        let v = serde_json::json!({ "clients": [
            { "window": "", "kind": "window", "since": 100 },
            { "window": "2", "kind": "window", "since": 300 },
            { "window": "9", "kind": "cli", "since": 900 },
        ]});
        assert_eq!(newest_window(&v).as_deref(), Some("2"));
        assert_eq!(newest_window(&serde_json::json!({ "clients": [] })), None);
        assert_eq!(newest_window(&serde_json::json!({})), None);
        // The first window's key is empty, and it may be the newest.
        let first = serde_json::json!({ "clients": [
            { "window": "2", "kind": "window", "since": 100 },
            { "window": "", "kind": "window", "since": 300 },
        ]});
        assert_eq!(newest_window(&first).as_deref(), Some(""));
    }

    #[test]
    fn omp_from_program_or_command() {
        let v = serde_json::json!({ "sessions": [{ "shown": true, "tabs": [{ "shown": true, "blocks": [
            { "id": 1, "program": "omp.exe", "focused": true },
            { "id": 2, "program": "pwsh.exe", "command": ["C:\\bin\\omp.exe", "--profile", "default"] },
            { "id": 3, "program": "pwsh.exe", "command": "docker compose up" },
            { "id": "4", "program": "cmd.exe" },
            { "title": "no id" },
        ]}]}]});
        let blocks = parse_blocks(&v);
        assert_eq!(ids(&blocks), ["1", "2", "3", "4"]);
        let omp: Vec<bool> = blocks.iter().map(|b| b.is_omp).collect();
        assert_eq!(omp, [true, true, false, false]);
        // The focused block runs omp, so nothing is picked without a last block.
        assert!(pick_block(&blocks, None).is_none());
        assert_eq!(pick_block(&blocks, Some("3")).map(|b| b.id.as_str()), Some("3"));
    }

    #[test]
    fn missing_shown_means_not_focused() {
        let v = serde_json::json!({ "sessions": [{ "tabs": [{ "blocks": [{ "id": 5, "focused": true }] }] }] });
        let blocks = parse_blocks(&v);
        assert_eq!(ids(&blocks), ["5"]);
        assert!(!blocks[0].focused);
    }

    #[test]
    fn pick_block_order() {
        let blocks = vec![block("1", false, false), block("2", true, false), block("3", false, true)];
        assert_eq!(pick_block(&blocks, Some("1")).unwrap().id, "1");
        // Last block gone or running omp → the focused one.
        assert_eq!(pick_block(&blocks, Some("9")).unwrap().id, "2");
        assert_eq!(pick_block(&blocks, Some("3")).unwrap().id, "2");
        assert_eq!(pick_block(&blocks, None).unwrap().id, "2");
        assert!(pick_block(&[block("1", false, false)], None).is_none());
        assert!(pick_block(&[], Some("1")).is_none());
    }

    #[test]
    fn omp_guard() {
        assert!(refuse_omp(&block("1", true, false)).is_ok());
        let err = refuse_omp(&block("2", true, true)).unwrap_err().to_string();
        assert!(err.contains("runs omp"), "{err}");
    }

    #[test]
    fn mentions_omp_is_a_word_match() {
        for yes in ["omp", "OMP.EXE", r"C:\Users\x\.bun\bin\omp.exe", "omp --profile default"] {
            assert!(mentions_omp(yes), "{yes}");
        }
        for no in ["", "powershell.exe", "compose", "romp", "ompx"] {
            assert!(!mentions_omp(no), "{no}");
        }
    }

    #[test]
    fn builds_command_lines() {
        let run = run_args("42", "  cargo --version ").unwrap();
        assert_eq!(command_line(&run.iter().map(String::as_str).collect::<Vec<_>>(), "3"), [
            "run",
            "--window",
            "3",
            "42",
            "cargo --version"
        ]);
        let text = send_text_args("42", "hello world").unwrap();
        assert_eq!(text, ["send", "42", "text", "hello world"]);
        let keys = send_keys_args("42", &["Ctrl+C".into(), " ".into(), "enter".into()]).unwrap();
        assert_eq!(keys, ["send", "42", "keys", "ctrl+c", "enter"]);
        // The first window's key is empty and still passed.
        assert_eq!(command_line(&["inspect", "--json"], ""), ["inspect", "--window", "", "--json"]);
        assert!(command_line(&[], "3").is_empty());
    }

    #[test]
    fn refuses_empty_input() {
        assert!(run_args("1", "   ").is_err());
        assert!(send_text_args("1", "").is_err());
        assert!(send_keys_args("1", &[]).is_err());
        assert!(send_keys_args("1", &["  ".into()]).is_err());
    }

    #[test]
    fn a_ctl_refusal_is_an_error_even_with_exit_0() {
        assert!(ctl_reply("{\"ok\":true}\n").is_ok());
        let refused = ctl_reply(r#"{"ok":false,"error":"no Tern window on this machine shows this pane"}"#);
        assert_eq!(refused.unwrap_err().to_string(), "no Tern window on this machine shows this pane");
        assert!(ctl_reply("not json").is_err());
    }

    #[test]
    fn a_page_is_the_focused_panes_rows_less_two() {
        let state = json!({
            "focused": { "id": 7 },
            "panes": [{ "id": 5, "cols": 80, "rows": 20 }, { "id": 7, "cols": 154, "rows": 47 }],
        });
        assert_eq!(page_lines(&state), Some(45));
        let tiny = json!({ "focused": { "id": 1 }, "panes": [{ "id": 1, "rows": 2 }] });
        assert_eq!(page_lines(&tiny), Some(1));
        assert_eq!(page_lines(&json!({ "focused": { "id": 9 }, "panes": [{ "id": 1, "rows": 30 }] })), None);
    }

    const CTL_STATE: &str = include_str!("../../../fixtures/tern/ctl-state.json");

    fn output(code: Option<i32>, stdout: &str, stderr: &str) -> Output {
        Output { code, stdout: stdout.into(), stderr: stderr.into() }
    }

    #[test]
    fn launch_goldens() {
        assert!(launch_args(&Launch::default()).unwrap().is_empty());
        let full = Launch {
            cwd: Some(r"C:\x y".into()),
            keep_open: true,
            command: vec!["cmd".into(), "/k".into(), "echo hi".into()],
        };
        assert_eq!(launch_args(&full).unwrap(), ["--cwd", r"C:\x y", "--keep-open", "--", "cmd", "/k", "echo hi"]);
        // The program's own flags stay after `--`, where Tern leaves them alone.
        let flags = Launch { command: vec!["pwsh".into(), "-NoLogo".into(), "--version".into()], ..Launch::default() };
        assert_eq!(launch_args(&flags).unwrap(), ["--", "pwsh", "-NoLogo", "--version"]);
        assert!(launch_args(&Launch { cwd: Some(" ".into()), ..Launch::default() }).is_err());
        assert!(launch_args(&Launch { command: vec![String::new()], ..Launch::default() }).is_err());
    }

    #[test]
    fn block_verb_goldens() {
        let full = Launch { cwd: Some(r"C:\x".into()), keep_open: true, command: vec!["cmd".into()] };
        let none = Launch::default();
        assert_eq!(new_tab_args(None, &none).unwrap(), ["new", "tab"]);
        assert_eq!(new_tab_args(Some(" Default "), &full).unwrap(), [
            "new",
            "tab",
            "Default",
            "--cwd",
            r"C:\x",
            "--keep-open",
            "--",
            "cmd"
        ]);
        assert_eq!(new_session_args("my work", &none).unwrap(), ["new", "session", "my work"]);
        assert_eq!(new_session_args("w", &full).unwrap(), ["new", "session", "w", "--cwd", r"C:\x", "--keep-open", "--", "cmd"]);
        assert_eq!(split_args("42", SplitSide::Right, &none).unwrap(), ["split", "42", "right"]);
        assert_eq!(split_args("42", SplitSide::Down, &full).unwrap(), [
            "split",
            "42",
            "down",
            "--cwd",
            r"C:\x",
            "--keep-open",
            "--",
            "cmd"
        ]);

        let other = block("7", false, false);
        assert_eq!(move_args("42", MoveTo::Below(&other)).unwrap(), ["move", "42", "below", "7"]);
        assert_eq!(move_args("42", MoveTo::Above(&other)).unwrap(), ["move", "42", "above", "7"]);
        assert_eq!(move_args("42", MoveTo::LeftOf(&other)).unwrap(), ["move", "42", "left-of", "7"]);
        assert_eq!(move_args("42", MoveTo::RightOf(&other)).unwrap(), ["move", "42", "right-of", "7"]);
        assert_eq!(move_args("42", MoveTo::Tab(2)).unwrap(), ["move", "42", "tab", "2"]);
        assert_eq!(move_args("42", MoveTo::NewTab).unwrap(), ["move", "42", "new-tab"]);
        assert!(move_args("42", MoveTo::Tab(0)).is_err());

        assert_eq!(pip_args("42", None, None), ["pip", "42"]);
        assert_eq!(pip_args("42", Some("7"), Some(Corner::Tl)), ["pip", "42", "--over", "7", "--corner", "tl"]);
        assert_eq!(pip_args("42", None, Some(Corner::Tr)), ["pip", "42", "--corner", "tr"]);
        assert_eq!(pip_args("42", None, Some(Corner::Bl)), ["pip", "42", "--corner", "bl"]);
        assert_eq!(pip_args("42", Some("7"), Some(Corner::Br)), ["pip", "42", "--over", "7", "--corner", "br"]);

        assert_eq!(dock_args("42", None), ["dock", "42"]);
        let sides = [Side::Left, Side::Right, Side::Up, Side::Down].map(|s| dock_args("42", Some(s))[2].clone());
        assert_eq!(sides, ["left", "right", "up", "down"]);

        assert_eq!(rename_args("Default", " new name here ").unwrap(), ["rename", "Default", "new name here"]);
        assert_eq!(rename_args("42", "build").unwrap(), ["rename", "42", "build"]);
        assert_eq!(keep_open_args("42", true), ["keep-open", "42", "on"]);
        assert_eq!(keep_open_args("42", false), ["keep-open", "42", "off"]);
        assert_eq!(kill_session_args("scratch").unwrap(), ["kill", "session", "scratch"]);
        assert_eq!(capture_args("42", false), ["capture", "42"]);
        assert_eq!(capture_args("42", true), ["capture", "42", "--scrollback"]);
        assert_eq!(paste_args("42", "hello world\n").unwrap(), ["send", "42", "paste", "hello world\n"]);
        assert_eq!(wait_args("42", Until::Exit, 600).unwrap(), ["wait", "42", "--until", "exit", "--timeout", "600"]);
        assert_eq!(wait_args("42", Until::Prompt, 30).unwrap(), ["wait", "42", "--until", "prompt", "--timeout", "30"]);
        assert_eq!(wait_args("42", Until::Idle(500), 30).unwrap(), ["wait", "42", "--until", "idle=500", "--timeout", "30"]);
        assert!(wait_args("42", Until::Exit, 0).is_err());

        // `--window KEY` lands right after the verb, before the sub-verb and positionals.
        let new = new_tab_args(None, &full).unwrap();
        let refs: Vec<&str> = new.iter().map(String::as_str).collect();
        assert_eq!(command_line(&refs, "3")[..5], ["new", "--window", "3", "tab", "--cwd"]);
    }

    #[test]
    fn refuses_names_tern_would_read_as_options() {
        assert!(new_session_args("--x", &Launch::default()).is_err());
        assert!(new_session_args("  ", &Launch::default()).is_err());
        assert!(new_tab_args(Some("--window=4"), &Launch::default()).is_err());
        assert!(rename_args("Default", "--dash").is_err());
        assert!(rename_args("", "x").is_err());
        assert!(kill_session_args("--all").is_err());
        assert!(paste_args("42", "--version").is_err());
        assert!(paste_args("42", " \n").is_err());
        // One dash is a name (Tern takes `new session -x`).
        assert_eq!(new_session_args("-x", &Launch::default()).unwrap()[2], "-x");
        assert_eq!(paste_args("42", " --x").unwrap()[3], " --x");
    }

    #[test]
    fn wait_outcomes() {
        assert_eq!(wait_outcome(&output(Some(0), "", "")).unwrap(), WaitOutcome::Done(0));
        assert_eq!(wait_outcome(&output(Some(3), "", "")).unwrap(), WaitOutcome::Done(3));
        assert_eq!(wait_outcome(&output(Some(124), "", "")).unwrap(), WaitOutcome::TimedOut);
        let no_tern = "tern wait: no Tern is running (no session daemon on x); start Tern, or run this inside a Tern pane\n";
        let err = wait_outcome(&output(Some(1), "", no_tern)).unwrap_err().to_string();
        assert!(err.contains("exit 1") && err.contains("no Tern is running"), "{err}");
        let usage = "tern wait: --until is exit, prompt or idle=MS, not idle\n\ntern wait BLOCK …";
        assert!(wait_outcome(&output(Some(2), "", usage)).is_err());
        assert!(wait_outcome(&output(None, "", "")).is_err());
    }

    #[test]
    fn ctl_goldens() {
        let w = |c: Ctl| c.words().unwrap();
        assert_eq!(w(Ctl::Zoom), ["zoom"]);
        assert_eq!(w(Ctl::Equalize), ["equalize"]);
        let dirs = [Direction::Left, Direction::Right, Direction::Up, Direction::Down, Direction::Next, Direction::Prev];
        let dirs = dirs.map(|d| w(Ctl::Focus(d)).join(" "));
        assert_eq!(dirs, ["focus left", "focus right", "focus up", "focus down", "focus next", "focus prev"]);
        assert_eq!(w(Ctl::Tab(TabTo::Next)), ["tab", "next"]);
        assert_eq!(w(Ctl::Tab(TabTo::Prev)), ["tab", "prev"]);
        assert_eq!(w(Ctl::Tab(TabTo::Number(3))), ["tab", "3"]);
        assert!(Ctl::Tab(TabTo::Number(0)).words().is_err());
        // Tern joins ctl's words into one script line: text is one quoted word.
        assert_eq!(w(Ctl::Find(" hello world ")), ["find", "\"hello world\""]);
        assert_eq!(w(Ctl::Font(15)), ["font", "15"]);
        assert_eq!(w(Ctl::Theme(None, "titanium")), ["theme", "\"titanium\""]);
        assert_eq!(w(Ctl::Theme(Some(Appearance::Dark), "Tokyo Night")), ["theme", "dark", "\"Tokyo Night\""]);
        assert_eq!(w(Ctl::Theme(Some(Appearance::Light), "light")), ["theme", "light", "\"light\""]);
        assert_eq!(w(Ctl::Session(SessionOp::Switch("default"))), ["session", "switch", "\"default\""]);
        assert_eq!(w(Ctl::Session(SessionOp::New(None))), ["session", "new"]);
        assert_eq!(w(Ctl::Session(SessionOp::New(Some("my work")))), ["session", "new", "\"my work\""]);
        assert_eq!(w(Ctl::Session(SessionOp::Rename(r#"a "q" b\c"#))), ["session", "rename", r#""a \"q\" b\\c""#]);
        assert_eq!(w(Ctl::Copy), ["copy"]);
        let layouts = [Layout::Rail, Layout::Float, Layout::Tiles, Layout::Studio].map(|l| w(Ctl::Layout(l)).join(" "));
        assert_eq!(layouts, ["layout rail", "layout float", "layout tiles", "layout studio"]);
        assert!(Ctl::Find("  ").words().is_err());
        assert!(Ctl::Theme(None, "").words().is_err());
        assert!(Ctl::Session(SessionOp::Rename(" ")).words().is_err());
        assert!(Ctl::Session(SessionOp::Switch("")).words().is_err());
    }

    #[test]
    fn quotes_script_text() {
        assert_eq!(quoted("a\nb\tc"), r#""a\nb\tc""#);
        assert_eq!(quoted(""), r#""""#);
    }

    #[test]
    fn ctl_reply_is_read_whatever_the_exit_code() {
        // A control endpoint (`tern serve`) exits 1 on a refusal; through a pane it is 0.
        let refused = r#"{"ok":false,"error":"layout <layout>: expected rail, float, tiles or studio (got \"Tiles\")"}"#;
        let err = ctl_output(&output(Some(1), refused, "")).unwrap_err().to_string();
        assert!(err.starts_with("layout <layout>: expected rail"), "{err}");
        assert!(ctl_output(&output(Some(0), "{\"ok\":true}\n", "")).is_ok());
        let err = ctl_output(&output(Some(1), "", "tern: no endpoint")).unwrap_err().to_string();
        assert!(err.contains("exit 1") && err.contains("no endpoint"), "{err}");
    }

    #[test]
    fn reads_the_ctl_state_fixture() {
        // `tern ctl state` from Tern 0.9.7, trimmed to the fields the adapter reads.
        let state = ctl_reply(CTL_STATE).unwrap();
        assert_eq!(font_px(&state), Some(13));
        assert_eq!(page_lines(&state), Some(45));
        assert_eq!(state["focused"]["id"], 3607772528717_u64);
        assert_eq!(font_px(&json!({ "ok": true })), None);
        assert_eq!(active_zoomed(&state), Some(false));
        let zoomed = json!({ "tabs": [{ "active": false, "zoomed": false }, { "active": true, "zoomed": true }] });
        assert_eq!(active_zoomed(&zoomed), Some(true));
        assert_eq!(active_zoomed(&json!({ "tabs": [] })), None);
    }

    #[test]
    fn tern_can_be_used_from_any_thread() {
        fn check<T: Send + Sync>() {}
        check::<Tern>();
    }

    #[test]
    fn ctl_goes_to_a_pane_route_or_to_a_control_endpoint() {
        let words = |cmd: &Command| cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        let env = |cmd: &Command, key: &str| {
            cmd.get_envs().find(|(k, _)| *k == key).map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
        };
        let window = Tern { exe: "tern.com".into(), window: "3".into(), control: None };
        let cmd = window.ctl_command(&["state"]).unwrap();
        assert_eq!(words(&cmd), ["ctl", "state"]);
        assert_eq!(env(&cmd, "TERN_WINDOW_KEY"), Some(Some("3".into())));
        assert!(matches!(env(&cmd, "TERN_PANE_SOCKET"), Some(Some(_))));

        let sandbox = Tern { exe: "tern.com".into(), window: String::new(), control: Some(r"C:\t\ctl.sock".into()) };
        let cmd = sandbox.ctl_command(&["a11y"]).unwrap();
        assert_eq!(words(&cmd), ["ctl", "--control", r"C:\t\ctl.sock", "a11y"]);
        // Removed, so a pane's route can't take it to a window.
        assert_eq!(env(&cmd, "TERN_PANE_SOCKET"), Some(None));
        assert_eq!(env(&cmd, "TERN_WINDOW_KEY"), Some(None));
    }

    fn el(path: &str, nth: &str, rect: [f64; 4]) -> DumpElement {
        DumpElement { path: path.into(), nth: nth.into(), rect, visible: true }
    }

    /// The shapes `ctl a11y` and `ctl dump` gave on 2026-11-10: an omp pane ("Agent block") with
    /// its own controls, a shell pane, the tab bar and an open popover menu.
    fn window() -> (Value, Vec<DumpElement>) {
        let a11y = json!({ "ok": true, "id": 0, "role": "Window", "name": "Tern", "bounds": [0.0, 0.0, 1280.0, 800.0], "children": [
            { "id": 1, "role": "Main", "bounds": [3.0, 37.0, 1274.0, 760.0], "actions": ["scroll-into-view", "show-context-menu"], "children": [
                { "id": 2, "role": "Region", "name": "Agent block", "bounds": [3.0, 37.0, 600.0, 760.0], "actions": ["scroll-into-view"], "children": [
                    { "id": 3, "role": "Group", "name": "Rewind", "bounds": [20.0, 100.0, 16.0, 16.0], "actions": ["click"] },
                    { "id": 4, "role": "Button", "name": "Pane menu", "states": ["focusable", "haspopup:menu"], "bounds": [300.0, 43.0, 34.0, 16.0], "actions": ["click", "focus", "scroll-into-view"] }
                ]},
                { "id": 5, "role": "Region", "name": "Shell block", "bounds": [603.0, 37.0, 674.0, 760.0], "children": [
                    { "id": 6, "role": "MultilineTextInput", "name": "Terminal input", "states": ["focused", "focusable"], "bounds": [700.7, 50.0, 2.0, 16.0], "actions": ["focus", "set-value"] }
                ]}
            ]},
            { "id": 7, "role": "Navigation", "name": "Tabs", "bounds": [0.0, 0.0, 1280.0, 40.0], "actions": ["scroll-into-view"], "children": [
                { "id": 8, "role": "Tab", "name": "nui-tern", "description": "nui-tern Ctrl+Shift+1", "states": ["focusable", "selected"], "bounds": [99.5, 7.0, 84.1, 26.0], "actions": ["click", "focus"] },
                { "id": 9, "role": "Button", "name": "New tab", "states": ["focusable", "collapsed", "haspopup:menu"], "bounds": [187.7, 6.0, 28.0, 28.0], "actions": ["click", "focus", "expand"] },
                { "id": 10, "role": "Button", "name": "Files", "states": ["focusable", "unchecked", "disabled"], "bounds": [1088.0, 6.0, 28.0, 28.0], "actions": ["click"] },
                { "id": 11, "role": "GenericContainer", "bounds": [0.0, 0.0, 10.0, 10.0], "actions": ["click"] },
                { "id": 12, "role": "Region", "name": "Notifications", "bounds": [924.0, 50.0, 344.0, 0.0], "actions": ["scroll-into-view", "show-context-menu"] }
            ]},
            { "id": 13, "role": "Menu", "states": ["focused"], "bounds": [623.0, 63.0, 317.1, 365.0], "actions": ["click"], "children": [
                { "id": 14, "role": "MenuItem", "name": "Split right Ctrl+Shift+Enter", "states": ["focusable", "checked"], "bounds": [629.0, 112.0, 305.1, 32.0], "actions": ["click", "focus"] }
            ]}
        ]});
        let dump = vec![
            el("main#panel>div.tn-stage", "main:nth-of-type(1)>div:nth-of-type(1)", [3.0, 37.0, 1274.0, 760.0]),
            el(
                "main#panel>div.tn-stage>section.tn-pane.on.agent>div.tn-body>div.tv>span.sf.sf-icon.sf-act",
                "main:nth-of-type(1)>div:nth-of-type(1)>section:nth-of-type(1)>div:nth-of-type(1)>div:nth-of-type(1)>span:nth-of-type(1)",
                [20.0, 100.0, 16.0, 16.0],
            ),
            el("main#panel>div.tn-stage>section.tn-pane.on.agent>button.tn-grip", "main:nth-of-type(1)>div:nth-of-type(1)>section:nth-of-type(1)>button:nth-of-type(1)", [300.0, 43.0, 34.0, 16.0]),
            el(
                "main#panel>div.tn-stage>section.tn-pane.on>div.tn-body>div.tv>div.tv-grid>div.tv-cursor",
                "main:nth-of-type(1)>div:nth-of-type(1)>section:nth-of-type(2)>div:nth-of-type(1)>div:nth-of-type(1)>div:nth-of-type(1)>div:nth-of-type(6)",
                [700.70, 50.0, 2.0, 16.0],
            ),
            el(
                "main#panel>div.tn-stage>section.tn-pane.on>div.tn-body>div.tv>div.tv-grid>textarea.tv-input",
                "main:nth-of-type(1)>div:nth-of-type(1)>section:nth-of-type(2)>div:nth-of-type(1)>div:nth-of-type(1)>div:nth-of-type(1)>textarea:nth-of-type(1)",
                [700.703125, 50.0, 2.0, 16.0],
            ),
            el("nav#tabbar>div.tb-tabs>button.tt.on", "nav:nth-of-type(1)>div:nth-of-type(1)>div:nth-of-type(1)>button:nth-of-type(1)", [99.546875, 7.0, 84.140625, 26.0]),
            el("nav#tabbar>div>button.icon-btn.tb-add", "nav:nth-of-type(1)>div:nth-of-type(1)>button:nth-of-type(4)", [187.6875, 6.0, 28.0, 28.0]),
            // The menu row and its label share the box: the button is chosen.
            el("div.pop>button.mi>span.lbl", "div:nth-of-type(18)>button:nth-of-type(2)>span:nth-of-type(1)", [629.0, 112.0, 305.11, 32.0]),
            el("div.pop>button.mi", "div:nth-of-type(18)>button:nth-of-type(2)", [629.0, 112.0, 305.11, 32.0]),
        ];
        (a11y, dump)
    }

    #[test]
    fn ui_tree_lists_actionable_elements_with_selectors() {
        let (a11y, dump) = window();
        let ui = ui_elements(&a11y, &dump, false);
        let names: Vec<&str> = ui.iter().map(|e| e.name.as_str()).collect();
        // Nameless nodes, and nodes that only scroll or open a context menu, are left out.
        assert_eq!(names, ["Rewind", "Pane menu", "Terminal input", "nui-tern", "New tab", "Files", "Split right Ctrl+Shift+Enter"]);
        let by = |n: &str| ui.iter().find(|e| e.name == n).unwrap();

        // omp's own controls are marked; its pane's grip is Tern's.
        assert!(by("Rewind").omp && !by("Pane menu").omp);
        assert_eq!(by("Pane menu").selector.as_deref(), Some("body>main:nth-of-type(1)>div:nth-of-type(1)>section:nth-of-type(1)>button:nth-of-type(1)"));
        // It says it opens a menu (`haspopup:menu`), as New tab does; Files doesn't.
        assert!(by("Pane menu").popup && by("New tab").popup && !by("Files").popup);
        // A control wins over a sibling with the same box; a shell pane is only omp while an omp pane is shown.
        let input = by("Terminal input");
        assert!(input.selector.as_deref().unwrap().ends_with(">textarea:nth-of-type(1)"));
        assert!(!input.omp && input.focused);
        assert!(ui_elements(&a11y, &dump, true).iter().find(|e| e.name == "Terminal input").unwrap().omp);

        let tab = by("nui-tern");
        assert_eq!((tab.role.as_str(), tab.selected, tab.description.as_deref()), ("Tab", true, Some("nui-tern Ctrl+Shift+1")));
        assert_eq!((by("New tab").expanded, by("New tab").enabled), (Some(false), true));
        assert_eq!((by("Files").checked, by("Files").enabled), (Some(Check::Off), false));
        let row = by("Split right Ctrl+Shift+Enter");
        assert_eq!(row.selector.as_deref(), Some("body>div:nth-of-type(18)>button:nth-of-type(2)"));
        assert_eq!((row.checked, row.actions.as_slice()), (Some(Check::On), ["click".to_string(), "focus".to_string()].as_slice()));
        // No element with its box: no selector.
        let (a11y, _) = window();
        assert!(ui_elements(&a11y, &[], false).iter().all(|e| e.selector.is_none()));
    }

    #[test]
    fn the_picker_never_chooses_into_an_omp_pane() {
        let omp: HashSet<String> = ["7".to_string()].into();
        // Go to directory and Insert path write into the focused pane (`cd`, the path).
        let state = |focused: Value| json!({ "focused": focused, "panes": [{ "id": 3 }, { "id": 7 }] });
        assert!(picker_choice_allowed(&state(json!({ "id": 3, "running": null })), &omp).is_ok());
        let err = picker_choice_allowed(&state(json!({ "id": 7, "running": null })), &omp).unwrap_err();
        assert!(err.to_string().contains("runs omp"), "{err}");
        assert!(picker_choice_allowed(&state(json!({ "id": 9, "running": "omp" })), &omp).is_err());
        // Can't tell which pane: refused while an omp pane is shown, else allowed.
        assert!(picker_choice_allowed(&state(Value::Null), &omp).is_err());
        assert!(picker_choice_allowed(&json!({ "focused": null, "panes": [{ "id": 3 }] }), &omp).is_ok());
    }

    #[test]
    fn pane_content_tells_omp_panes() {
        assert_eq!(pane_content("main#panel>div.tn-stage>section.tn-pane.on.lone.agent>div.tn-body>div.tv>div.tv-grid>textarea.tv-input"), Some(true));
        assert_eq!(pane_content("main#panel>div.tn-stage>section.tn-pane.on.lone>div.tn-body>div.tv"), Some(false));
        assert_eq!(pane_content("main#panel>div.tn-stage>section.tn-pane.agent.on>button.tn-grip"), None);
        assert_eq!(pane_content("nav#tabbar>div.tb-tabs>button.tt.on"), None);
    }

    #[test]
    fn ui_action_needs_an_offered_action_outside_omp() {
        let (a11y, dump) = window();
        let at = |end: &str| dump.iter().find(|e| e.path.ends_with(end)).unwrap();
        assert!(check_ui_action(&a11y, at("button.tt.on"), "click").is_ok());
        assert!(check_ui_action(&a11y, at(".tb-add"), "expand").is_ok());
        // Tern would click instead: refused, naming what it takes.
        let err = check_ui_action(&a11y, at("button.tt.on"), "expand").unwrap_err().to_string();
        assert_eq!(err, "that element doesn't take expand (it takes click, focus)");
        let err = check_ui_action(&a11y, at("span.sf.sf-icon.sf-act"), "click").unwrap_err().to_string();
        assert!(err.contains("omp pane"), "{err}");
        // The grip of the omp pane is Tern's own.
        assert!(check_ui_action(&a11y, at("button.tn-grip"), "click").is_ok());
        let nothing = el("div.x", "div:nth-of-type(1)", [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(check_ui_action(&a11y, &nothing, "click").unwrap_err().to_string(), "Tern exposes nothing to act on there");
    }

    #[test]
    fn a11y_and_picker_goldens() {
        assert_eq!(a11y_words("[aria-label=\"Split right\"]", UiAction::Click), ["a11y", "click", r#""[aria-label=\"Split right\"]""#]);
        assert_eq!(a11y_words(".x", UiAction::SetValue("a b")), ["a11y", "set-value", "\".x\"", "\"a b\""]);
        assert_eq!(a11y_words(".x", UiAction::ReplaceSelectedText("")), ["a11y", "replace-selected-text", "\".x\"", "\"\""]);
        assert_eq!(UiAction::ScrollIntoView.name(), "scroll-into-view");
        assert_eq!(UiAction::ShowContextMenu.name(), "show-context-menu");
        assert_eq!(picker_words(PickerOp::Up(3)), ["picker", "up", "3"]);
        assert_eq!(picker_words(PickerOp::Down(1)), ["picker", "down", "1"]);
        assert_eq!(picker_words(PickerOp::Enter), ["picker", "enter"]);
        assert_eq!(picker_words(PickerOp::Split), ["picker", "split"]);
        assert_eq!(picker_words(PickerOp::Esc), ["picker", "esc"]);
        assert_eq!(selector_text("  .tb-cmdk ").unwrap(), ".tb-cmdk");
        assert!(selector_text(" ").is_err() && selector_text(".a\n.b").is_err());
        assert_eq!(key_combo(" Ctrl+Shift+P ").unwrap(), "Ctrl+Shift+P");
        assert!(key_combo("").is_err() && key_combo("Ctrl a").is_err());
    }

    /// A `ctl tree` whose focus is at `focused` (a class) inside the given section class.
    fn tree_with_focus(section: &str, inner: Value) -> Value {
        json!({ "ok": true, "tree": [
            { "tag": "main", "id": "panel", "children": [{ "tag": "div", "class": "tn-stage", "children": [
                { "tag": "section", "class": section, "children": [
                    { "tag": "button", "class": "tn-grip" },
                    { "tag": "div", "class": "tn-body", "children": [{ "tag": "div", "class": "tv", "children": [inner] }] }
                ]}
            ]}]},
            { "tag": "div", "id": "pal", "class": "tn-pal", "children": [{ "tag": "input" }] }
        ]})
    }

    #[test]
    fn keys_go_nowhere_near_omp() {
        let input = json!({ "tag": "textarea", "class": "tv-input", "focused": true });
        let shell = json!({ "focused": { "id": 2, "running": null } });
        let none = HashSet::new();
        // A shell pane's input takes keys.
        assert!(keyboard_allowed(&shell, &tree_with_focus("tn-pane on lone", input.clone()), &none).is_ok());
        // An omp pane: an agent block, a pane running omp, or a block known to run omp.
        let refused = |state: &Value, tree: &Value, omp: &HashSet<String>| keyboard_allowed(state, tree, omp).unwrap_err().to_string();
        assert!(refused(&shell, &tree_with_focus("tn-pane on lone agent", input.clone()), &none).contains("omp pane"));
        let running = json!({ "focused": { "id": 2, "running": "omp --restore 'C:\\x.jsonl'" } });
        assert!(refused(&running, &tree_with_focus("tn-pane on lone", input.clone()), &none).contains("omp pane"));
        let omp: HashSet<String> = ["2".to_string()].into();
        assert!(refused(&shell, &tree_with_focus("tn-pane on lone", input.clone()), &omp).contains("omp pane"));
        // No focused pane, or no focus at all: can't tell, so refused.
        assert!(refused(&json!({ "focused": null }), &tree_with_focus("tn-pane on", input), &none).contains("which pane"));
        let unfocused = tree_with_focus("tn-pane on agent", json!({ "tag": "div" }));
        assert!(refused(&running, &unfocused, &omp).contains("can't tell"));

        // The palette's input, or the pane's grip, isn't omp's even over an omp pane.
        let mut palette = tree_with_focus("tn-pane on agent", json!({ "tag": "div" }));
        palette["tree"][1]["children"][0]["focused"] = json!(true);
        assert!(keyboard_allowed(&running, &palette, &omp).is_ok());
        let mut grip = tree_with_focus("tn-pane on agent", json!({ "tag": "div" }));
        grip["tree"][0]["children"][0]["children"][0]["children"][0]["focused"] = json!(true);
        assert!(keyboard_allowed(&running, &grip, &omp).is_ok());
    }

    #[test]
    fn reads_menus_palette_and_ui_state() {
        // Windows: no native menus.
        assert!(menu_items(&json!({ "ok": true, "bar": null, "dock": null, "tray": null, "popup": null })).is_empty());
        // The documented row shape: ids, labels, enabled/checked, accelerators, submenus in `items`.
        let menus = json!({ "ok": true, "tray": [
            { "id": "show", "label": "Show Tern", "enabled": true, "accelerator": "Ctrl+Shift+Space" },
            { "label": "" },
            { "label": "Layout", "items": [{ "id": "layout.tiles", "label": "Tiles", "checked": true }, { "id": 7, "label": "Rail", "enabled": false, "checked": false }] }
        ], "popup": { "items": [{ "id": "copy", "label": "Copy" }] } });
        let items = menu_items(&menus);
        assert_eq!(items.iter().map(|i| (i.menu.as_str(), i.id.as_str())).collect::<Vec<_>>(), [("tray", "show"), ("tray", "layout.tiles"), ("tray", "7"), ("popup", "copy")]);
        assert_eq!(items[0].accelerator.as_deref(), Some("Ctrl+Shift+Space"));
        assert_eq!((items[1].path.as_slice(), items[1].checked), (["Layout".to_string()].as_slice(), Some(true)));
        assert!(!items[2].enabled && items[3].enabled);

        let a11y = json!({ "ok": true, "role": "Window", "children": [{ "role": "Dialog", "name": "Command palette", "children": [
            { "role": "TextInput", "name": "Search", "value": "split" },
            { "role": "ListBox", "children": [
                { "role": "ListBoxOption", "name": "Split right Ctrl Shift Enter", "states": ["selected"] },
                { "role": "ListBoxOption", "name": "Split down Ctrl Shift O" }
            ]}
        ]}]});
        assert_eq!(palette_rows(&a11y), [
            PaletteRow { name: "Split right Ctrl Shift Enter".into(), selected: true },
            PaletteRow { name: "Split down Ctrl Shift O".into(), selected: false },
        ]);
        assert!(palette_rows(&json!({ "role": "Window" })).is_empty());

        let state = json!({ "ok": true, "palette": "split", "palette_scope": "All", "menu": false, "focused_element": "input",
            "picker": { "mode": "goto", "query": "", "dir": "~/AppData\\Local\\Temp\\nui-tern", "rows": 2, "walked": 0, "selected": "Open here~/AppData\\Local\\Temp\\nui-tern" } });
        let ui = ui_state_of(&state);
        assert_eq!((ui.palette.as_deref(), ui.palette_scope.as_deref(), ui.menu_open, ui.focused_element.as_deref()), (Some("split"), Some("All"), false, Some("input")));
        let picker = ui.picker.unwrap();
        assert_eq!((picker.mode.as_str(), picker.rows, picker.selected.as_deref()), ("goto", 2, Some("Open here~/AppData\\Local\\Temp\\nui-tern")));
        // The live fixture: nothing open.
        let live = ui_state_of(&ctl_reply(CTL_STATE).unwrap());
        assert_eq!(live, UiState::default());
    }
}

//! omp client: finds live omp sessions through the bridge's session files, sends prompts,
//! aborts and dialog answers to them, reads and changes their model, thinking level, session
//! settings, modes and input box, runs their slash commands, asks side questions, reads and
//! operates what their TUI shows (pickers, dialogs, panels), and follows their events, all over
//! the bridge's HTTP protocol v1. Talks only to 127.0.0.1,
//! never through a proxy, with a small hand-written HTTP/1.1 client.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::dialog::{AskAnswer, Pending, PendingApproval, PendingAsk, PendingPlan};
use crate::paths;

const PROTOCOL: u32 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the watcher re-reads the session files.
const SCAN_INTERVAL: Duration = Duration::from_secs(2);
/// Event readers wake this often (at most) to notice `Watcher::stop`.
const EVENTS_READ_TICK: Duration = Duration::from_secs(2);
/// The bridge sends a keepalive every 15 s; this long without a byte means the stream is dead.
const EVENTS_STALE: Duration = Duration::from_secs(45);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 16 * 1024;
const MAX_EVENT: usize = 1024 * 1024;
/// `find_by_name` accepts a name at most this far from the spoken one (edit distance / length).
const MAX_NAME_DISTANCE: f64 = 0.34;

/// One omp session, read from `omp-sessions\<pid>-<port>.json`.
#[derive(Clone, Debug)]
pub struct Session {
    pub file: PathBuf,
    pub protocol: u32,
    pub port: u16,
    pub token: String,
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    pub folder: String,
    pub title: Option<String>,
    pub started: u64,
}

/// Reply of `GET /v1/status`.
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// `"idle"` or `"working"`.
    pub state: String,
    /// ms epoch of the last user input, turn start or voice prompt.
    pub last_active: u64,
    /// Dialogs open in the session.
    pub pending: Pending,
}

/// How the bridge delivered a prompt.
#[derive(Clone, Copy, Debug)]
pub enum Delivered {
    /// The session was idle; the prompt started a turn.
    Now,
    /// The session was busy; the prompt is queued as a follow-up.
    FollowUp,
    /// The session was busy; the prompt steers the running turn.
    Steer,
}

/// An event from one session's `GET /v1/events` stream, tagged with that session.
#[derive(Clone, Debug)]
pub enum BridgeEvent {
    /// The session became `"idle"` or `"working"`.
    State { session_id: String, folder: String, state: String },
    /// The agent finished a run.
    TurnEnd { session_id: String, folder: String },
    AskOpen { session_id: String, folder: String, ask: PendingAsk },
    AskClosed { session_id: String },
    PlanReviewOpen { session_id: String, folder: String, review: PendingPlan },
    PlanReviewClosed { session_id: String },
    ApprovalOpen { session_id: String, folder: String, tool_name: String },
    ApprovalClosed { session_id: String },
}

/// The session files in the sessions folder, checked with `GET /v1/status`.
#[derive(Clone, Debug, Default)]
pub struct Sessions {
    /// Sessions whose bridge answered.
    pub live: Vec<(Session, Status)>,
    /// Running sessions whose bridge didn't answer this time (a timeout, a 5xx such as 503
    /// while it starts, a reply that couldn't be read).
    pub skipped: Vec<Session>,
}

/// Every session in the sessions folder: live or skipped. Session files whose process has
/// exited, or whose bridge refuses the connection or the token (401/403), are stale and get
/// deleted.
pub fn sessions() -> Sessions {
    scan(&paths::omp_sessions_dir())
}

/// Every session whose bridge answers `GET /v1/status` (see [`sessions`]).
pub fn live_sessions() -> Vec<(Session, Status)> {
    sessions().live
}

fn scan(dir: &Path) -> Sessions {
    let mut found = Sessions::default();
    for session in read_sessions(dir) {
        let result = if process_gone(session.pid) { Check::Stale } else { check(&session) };
        match result {
            Check::Live(status) => found.live.push((session, status)),
            Check::Stale => {
                let _ = std::fs::remove_file(&session.file);
            }
            Check::Skip => found.skipped.push(session),
        }
    }
    found
}

/// What [`pick_target`] found.
#[derive(Debug)]
pub enum Pick<'a> {
    Live(&'a (Session, Status)),
    /// The session last used by voice is running, but its bridge didn't answer.
    NotAnswering(&'a Session),
    /// No live session.
    Missing,
}

/// The session last used by voice (`last_used`: its session file, which stays the same across
/// `/new`, `/resume` and `/fork`) if it is still live; else the most recently active one (ties:
/// the most recently started). A last-used session that didn't answer is reported as such
/// instead of falling back to another one.
pub fn pick_target<'a>(found: &'a Sessions, last_used: Option<&Path>) -> Pick<'a> {
    if let Some(file) = last_used {
        if let Some(pair) = found.live.iter().find(|(s, _)| s.file.as_path() == file) {
            return Pick::Live(pair);
        }
        if let Some(s) = found.skipped.iter().find(|s| s.file.as_path() == file) {
            return Pick::NotAnswering(s);
        }
    }
    found
        .live
        .iter()
        .max_by_key(|(s, st)| (st.last_active, s.started))
        .map_or(Pick::Missing, Pick::Live)
}

/// The session whose folder or title sounds like `spoken` ("inspection report two" finds
/// `inspectionreport2`): lower case, `-` `_` `.` as spaces, number words 0–99 as digits, compared
/// with and without spaces; the best normalized edit distance wins if it is at most 0.34. A name
/// whose digits differ from the spoken ones never matches ("inspection report one" doesn't find
/// `inspectionreport2`). Ties: the most recently active (then the most recently started).
pub fn find_by_name<'a>(live: &'a [(Session, Status)], spoken: &str) -> Option<&'a Session> {
    const EPS: f64 = 1e-9;
    let spoken = NameForms::new(spoken)?;
    let mut best: Option<(f64, &Session, &Status)> = None;
    for (s, st) in live {
        let Some(d) = std::iter::once(s.folder.as_str())
            .chain(s.title.as_deref())
            .filter_map(NameForms::new)
            .filter(|name| spoken.numbers_agree(name))
            .map(|name| spoken.distance(&name))
            .min_by(f64::total_cmp)
        else {
            continue;
        };
        if d > MAX_NAME_DISTANCE + EPS {
            continue;
        }
        let better = match best {
            None => true,
            Some((bd, bs, bst)) => {
                d < bd - EPS
                    || ((d - bd).abs() <= EPS && (st.last_active, s.started) > (bst.last_active, bs.started))
            }
        };
        if better {
            best = Some((d, s, st));
        }
    }
    best.map(|(_, s, _)| s)
}

/// How far `name` (a folder name, say) is from `spoken`, measured as [`find_by_name`] does;
/// `None` when it is too far, or the digits differ.
pub fn name_distance(spoken: &str, name: &str) -> Option<f64> {
    let (spoken, name) = (NameForms::new(spoken)?, NameForms::new(name)?);
    let d = spoken.distance(&name);
    (spoken.numbers_agree(&name) && d <= MAX_NAME_DISTANCE + 1e-9).then_some(d)
}

/// `GET /v1/status`.
pub fn status(s: &Session) -> Result<Status> {
    let resp = request(s.port, &s.token, "GET", "/v1/status", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its status", s.port, s.folder))?;
    if resp.status != 200 {
        return Err(bad_reply(s, &resp));
    }
    parse_status(&resp.body).ok_or_else(|| {
        anyhow!("unexpected status from the omp bridge: {}", String::from_utf8_lossy(&resp.body))
    })
}

/// `GET /v1/last`: the text of the session's last assistant message; `None` if there is none
/// or it is empty.
pub fn last(s: &Session) -> Result<Option<String>> {
    let resp = request(s.port, &s.token, "GET", "/v1/last", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its last reply", s.port, s.folder))?;
    if resp.status != 200 {
        return Err(bad_reply(s, &resp));
    }
    #[derive(Deserialize)]
    struct Reply {
        text: Option<String>,
    }
    let reply: Reply = serde_json::from_slice(&resp.body).with_context(|| {
        format!("unexpected reply from the omp bridge: {}", String::from_utf8_lossy(&resp.body))
    })?;
    Ok(reply.text.filter(|t| !t.trim().is_empty()))
}

/// The session's bridge predates the endpoint asked for (`GET /v1/suggestion`, `/v1/model`: it
/// answered 404); restarting the session loads the current one.
#[derive(Debug)]
pub struct BridgeTooOld;

impl std::fmt::Display for BridgeTooOld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this omp session's bridge is too old for that; restart the session")
    }
}

impl std::error::Error for BridgeTooOld {}

/// `GET /v1/suggestion`: omp's composer prediction (the grey suggested next prompt) as shown;
/// `None` when none is shown (the composer has text, omp is busy, or no prediction). A bridge
/// from before suggestions: [`BridgeTooOld`].
pub fn suggestion(s: &Session) -> Result<Option<String>> {
    let resp = request(s.port, &s.token, "GET", "/v1/suggestion", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its suggestion", s.port, s.folder))?;
    match resp.status {
        200 => {}
        404 => return Err(BridgeTooOld.into()),
        _ => return Err(bad_reply(s, &resp)),
    }
    #[derive(Deserialize)]
    struct Reply {
        text: Option<String>,
    }
    let reply: Reply = serde_json::from_slice(&resp.body).with_context(|| {
        format!("unexpected reply from the omp bridge: {}", String::from_utf8_lossy(&resp.body))
    })?;
    Ok(reply.text.filter(|t| !t.trim().is_empty()))
}

/// A model an omp session can use, as its bridge names it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: String,
    pub id: String,
    /// omp's display name, e.g. "Claude Opus 5.5".
    pub name: String,
}

/// An omp session's model and thinking level (`/v1/model`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ModelState {
    pub model: Option<ModelRef>,
    /// One of "off", "minimal", "low", "medium", "high", "xhigh", "max".
    pub thinking: String,
    /// The levels the model takes, lowest first; just "off" when it can't think.
    #[serde(default)]
    pub levels: Vec<String>,
    /// The models the session can switch to (they have an API key or login); `GET` only.
    #[serde(default)]
    pub models: Vec<ModelRef>,
}

/// `GET /v1/model`: the session's model, its thinking level and the models it can switch to. A
/// bridge from before model changes: [`BridgeTooOld`].
pub fn model(s: &Session) -> Result<ModelState> {
    let resp = request(s.port, &s.token, "GET", "/v1/model", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its model", s.port, s.folder))?;
    model_state(s, &resp)
}

/// `POST /v1/model`: switches to `model`, then sets the `thinking` level (omp clamps it to what
/// the model takes); the state after. A bridge from before model changes: [`BridgeTooOld`].
pub fn set_model(s: &Session, model: Option<&ModelRef>, thinking: Option<&str>) -> Result<ModelState> {
    let mut body = serde_json::json!({});
    if let Some(m) = model {
        body["provider"] = m.provider.as_str().into();
        body["id"] = m.id.as_str().into();
    }
    if let Some(level) = thinking {
        body["thinking"] = level.into();
    }
    let resp = post(s, "/v1/model", &body, "changing the model of")?;
    model_state(s, &resp)
}

fn model_state(s: &Session, resp: &Response) -> Result<ModelState> {
    match resp.status {
        200 => {}
        404 => return Err(BridgeTooOld.into()),
        _ => return Err(bad_reply(s, resp)),
    }
    serde_json::from_slice(&resp.body).with_context(|| {
        format!("unexpected reply from the omp bridge: {}", String::from_utf8_lossy(&resp.body))
    })
}

/// `POST /v1/prompt` with mode `auto`: starts a turn when idle, queues a follow-up when busy.
pub fn send_prompt(s: &Session, text: &str) -> Result<Delivered> {
    send_prompt_mode(s, text, "auto")
}

/// `POST /v1/prompt` with `mode` `"auto"`, `"steer"` or `"followUp"`. When idle the prompt
/// always starts a turn; when busy `steer` steers the running turn (and denies pending approvals).
pub fn send_prompt_mode(s: &Session, text: &str, mode: &str) -> Result<Delivered> {
    let body = serde_json::json!({ "text": text, "mode": mode });
    let resp = post(s, "/v1/prompt", &body, "sending the prompt to")?;
    if resp.status != 200 {
        return Err(bad_reply(s, &resp));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        delivered_as: String,
    }
    let reply: Reply = serde_json::from_slice(&resp.body).with_context(|| {
        format!("unexpected reply from the omp bridge: {}", String::from_utf8_lossy(&resp.body))
    })?;
    match reply.delivered_as.as_str() {
        "now" => Ok(Delivered::Now),
        "followUp" => Ok(Delivered::FollowUp),
        "steer" => Ok(Delivered::Steer),
        other => Err(anyhow!("unknown deliveredAs from the omp bridge: {other:?}")),
    }
}

/// `POST /v1/abort`: stops the running turn.
pub fn abort(s: &Session) -> Result<()> {
    let resp = post(s, "/v1/abort", &serde_json::json!({}), "aborting")?;
    if resp.status != 200 {
        return Err(bad_reply(s, &resp));
    }
    Ok(())
}

/// `POST /v1/ask/answer`. `Ok(false)` if that question is no longer open (409). A form ask (omp's
/// HTML-form `ask`) takes answers to some of its questions; the others keep their `defaults`.
pub fn answer_ask(s: &Session, call_id: &str, answers: &[AskAnswer]) -> Result<bool> {
    let body = serde_json::json!({ "callId": call_id, "answers": answers });
    let resp = post(s, "/v1/ask/answer", &body, "answering the question in")?;
    answered(s, &resp)
}

/// `POST /v1/plan-review/answer`; `choice` is "execute" | "compact" | "keep" | "refine" | "save"
/// (`refine` needs feedback). `Ok(false)` if that review is no longer open (409).
pub fn answer_plan_review(s: &Session, review_id: &str, choice: &str, feedback: Option<&str>) -> Result<bool> {
    let mut body = serde_json::json!({ "reviewId": review_id, "choice": choice });
    if let Some(f) = feedback {
        body["feedback"] = f.into();
    }
    let resp = post(s, "/v1/plan-review/answer", &body, "answering the plan review in")?;
    answered(s, &resp)
}

/// The bridge refused a request (a 4xx other than 404): the HTTP status and the reason it gave,
/// worded for people (e.g. 409 "the input box isn't empty", 422 "this model has no fast mode").
#[derive(Debug)]
pub struct BridgeRefused {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for BridgeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BridgeRefused {}

/// A built-in omp mode's state (an unknown one reads as inactive).
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ModeStatus {
    Active,
    Paused,
    #[default]
    #[serde(other)]
    Inactive,
}

/// omp's built-in modes (`modes` of `GET /v1/session`, the reply of `POST /v1/mode`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Modes {
    pub plan: ModeStatus,
    pub vibe: ModeStatus,
    pub goal: ModeStatus,
    #[serde(rename = "loop")]
    pub loop_mode: ModeStatus,
    /// The goal's objective while a goal is active or paused.
    pub objective: Option<String>,
}

/// How full the session's context window is.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ContextUsage {
    pub tokens: u64,
    pub window: u64,
    /// 0–100, one decimal.
    pub percent: f64,
}

/// A background job of the session (running ones first, then recent ones).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Job {
    pub id: String,
    pub label: String,
    /// omp's job status, e.g. "running", "completed", "failed".
    pub status: String,
}

/// `GET /v1/session` (also the reply of `POST /v1/session`). `None` parts aren't available in
/// that session (not the interactive TUI, or a model without a fast tier).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionState {
    pub name: Option<String>,
    pub context: Option<ContextUsage>,
    /// Total cost so far in USD.
    pub cost: Option<f64>,
    pub modes: Option<Modes>,
    /// The priority ("fast") service tier for the model's family.
    pub fast: Option<bool>,
    pub tools_expanded: Option<bool>,
    pub jobs: Vec<Job>,
    /// Prompts are queued behind the running turn.
    pub queued: bool,
}

/// `POST /v1/session`: only the parts that are `Some` change.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_expanded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    /// An omp theme name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

/// `GET /v1/session`. A bridge from before it: [`BridgeTooOld`].
pub fn session_state(s: &Session) -> Result<SessionState> {
    let resp = request(s.port, &s.token, "GET", "/v1/session", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its session state", s.port, s.folder))?;
    json_reply(s, &resp)
}

/// `POST /v1/session`: renames, expands tool output, turns fast mode on or off, or changes the
/// theme; the state after. 400 (a bad value, an unknown theme) and 422 (not available in that
/// session; nothing changed): [`BridgeRefused`].
pub fn set_session(s: &Session, change: &SessionChange) -> Result<SessionState> {
    let body = serde_json::to_value(change)?;
    let resp = post(s, "/v1/session", &body, "changing the session of")?;
    json_reply(s, &resp)
}

/// One of omp's built-in modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Plan,
    Vibe,
    Goal,
    Loop,
}

/// What to do with a mode: plan and vibe take enter and exit; goal enter, pause, resume and drop;
/// loop enter and exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModeAction {
    Enter,
    Exit,
    Pause,
    Resume,
    Drop,
}

/// `POST /v1/mode`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModeRequest {
    pub mode: Mode,
    pub action: ModeAction,
    /// Goal enter only (required there).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    /// Loop enter only: the text repeated after each turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// `POST /v1/mode`: the modes after. 409 (omp is busy, another mode blocks it), 400 (omp refuses
/// the request) and 422 (no mode control in that session): [`BridgeRefused`].
pub fn set_mode(s: &Session, request: &ModeRequest) -> Result<Modes> {
    #[derive(Deserialize)]
    struct Reply {
        modes: Modes,
    }
    let body = serde_json::to_value(request)?;
    let resp = post(s, "/v1/mode", &body, "changing a mode of")?;
    json_reply::<Reply>(s, &resp).map(|r| r.modes)
}

/// `POST /v1/compact`: returns once omp started compacting. 409 when it can't now (working,
/// already compacting, nothing to compact): [`BridgeRefused`].
pub fn compact(s: &Session, focus: Option<&str>) -> Result<()> {
    let mut body = serde_json::json!({});
    if let Some(f) = focus {
        body["focus"] = f.into();
    }
    let resp = post(s, "/v1/compact", &body, "compacting")?;
    json_reply::<serde_json::Value>(s, &resp).map(drop)
}

/// How long `btw` waits: the bridge gives up after 120 s and answers 504.
const BTW_TIMEOUT: Duration = Duration::from_secs(125);

/// `POST /v1/btw`: a side question answered from the session's context, without tools and
/// without adding to its history (omp's `/btw`). Blocks up to 125 s; call it off the UI thread.
pub fn btw(s: &Session, text: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Reply {
        text: String,
    }
    let body = serde_json::json!({ "text": text }).to_string();
    let resp = request_within(s.port, &s.token, "POST", "/v1/btw", Some(&body), BTW_TIMEOUT)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) a side question", s.port, s.folder))?;
    json_reply::<Reply>(s, &resp).map(|r| r.text)
}

/// The session's input box.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Composer {
    pub text: String,
    /// Pasted images waiting to be sent with it.
    pub images: u32,
}

/// `GET /v1/composer`. 422 without an interactive input box: [`BridgeRefused`].
pub fn composer(s: &Session) -> Result<Composer> {
    let resp = request(s.port, &s.token, "GET", "/v1/composer", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its input box", s.port, s.folder))?;
    json_reply(s, &resp)
}

/// What to do with the input box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerAction<'a> {
    /// Replace the text.
    Set(&'a str),
    /// Paste at the cursor (the end, unless the user moved it).
    Append(&'a str),
    Clear,
    /// What Enter does.
    Send,
}

/// `POST /v1/composer`: the text after. Send on an empty box 409, no box 422: [`BridgeRefused`].
pub fn edit_composer(s: &Session, action: ComposerAction<'_>) -> Result<String> {
    #[derive(Deserialize)]
    struct Reply {
        text: String,
    }
    let body = match action {
        ComposerAction::Set(t) => serde_json::json!({ "action": "set", "text": t }),
        ComposerAction::Append(t) => serde_json::json!({ "action": "append", "text": t }),
        ComposerAction::Clear => serde_json::json!({ "action": "clear" }),
        ComposerAction::Send => serde_json::json!({ "action": "send" }),
    };
    let resp = post(s, "/v1/composer", &body, "changing the input box of")?;
    json_reply::<Reply>(s, &resp).map(|r| r.text)
}

/// `POST /v1/command`: runs `text` ("/name args") through omp's own Enter handler. 409 "the input
/// box isn't empty" while the user has a draft there (it is left alone), 422 without an input
/// box: [`BridgeRefused`].
pub fn run_command(s: &Session, text: &str) -> Result<()> {
    let body = serde_json::json!({ "text": text });
    let resp = post(s, "/v1/command", &body, "running a command in")?;
    json_reply::<serde_json::Value>(s, &resp).map(drop)
}

/// A slash command a session takes.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Command {
    /// Without the leading "/".
    pub name: String,
    pub description: String,
    /// "builtin", "extension", "prompt", "skill" or "file".
    pub source: String,
    /// Other names it answers to.
    pub aliases: Vec<String>,
}

/// `GET /v1/commands` reads command files from disk; give it longer than the usual 3 s.
const COMMANDS_TIMEOUT: Duration = Duration::from_secs(10);

/// `GET /v1/commands`: every slash command the session takes, in omp's precedence.
pub fn commands(s: &Session) -> Result<Vec<Command>> {
    #[derive(Deserialize)]
    struct Reply {
        commands: Vec<Command>,
    }
    let resp = request_within(s.port, &s.token, "GET", "/v1/commands", None, COMMANDS_TIMEOUT)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its commands", s.port, s.folder))?;
    json_reply::<Reply>(s, &resp).map(|r| r.commands)
}

/// `POST /v1/quit`: omp shuts down right after answering.
pub fn quit(s: &Session) -> Result<()> {
    let resp = post(s, "/v1/quit", &serde_json::json!({}), "quitting")?;
    json_reply::<serde_json::Value>(s, &resp).map(drop)
}

/// `POST /v1/approval`: approves (once) or denies the tool call waiting for approval. 409 when
/// that approval isn't open or several are (the keyboard must choose): [`BridgeRefused`].
pub fn answer_approval(s: &Session, tool_call_id: &str, approve: bool) -> Result<()> {
    let body = serde_json::json!({ "toolCallId": tool_call_id, "decision": if approve { "approve" } else { "deny" } });
    let resp = post(s, "/v1/approval", &body, "answering the approval in")?;
    json_reply::<serde_json::Value>(s, &resp).map(drop)
}

/// What a component on omp's screen is (`GET /v1/screen`).
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScreenKind {
    /// The input box (the composer).
    Editor,
    /// A list to pick from: /model, /resume, /tree, /settings, an extension's `ui.select`.
    Select,
    /// The ask tool's form dialog.
    Form,
    /// A yes/no question.
    Confirm,
    /// A one-line text question (`ui.input`).
    Input,
    /// Something to read and close: /hotkeys, /context.
    Panel,
    /// Anything else (its class name and rendered lines tell what it is).
    #[default]
    #[serde(other)]
    Other,
}

/// One row of a list on omp's screen.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ScreenItem {
    pub label: String,
    pub description: Option<String>,
    /// The highlighted row (Enter or `select` without an index takes it).
    pub selected: bool,
}

/// One component with the keyboard (or an overlay over it), as far as it shows what it offers.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ScreenView {
    pub kind: ScreenKind,
    pub title: Option<String>,
    /// The rows a list offers (filtered as shown); `None` when it has none.
    pub items: Option<Vec<ScreenItem>>,
    /// The highlighted row's index in `items`.
    pub index: Option<u32>,
    /// The text typed into it (an editor, a filter, a text question).
    pub text: Option<String>,
    /// omp's class name for it ("ModelSelectorComponent").
    pub component: Option<String>,
    /// What it shows, trimmed (components that expose nothing else).
    pub lines: Option<Vec<String>>,
}

/// `GET /v1/screen`: what has the keyboard in omp's TUI and what lies over it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Screen {
    /// The component keys go to; `None` when nothing has focus.
    pub focus: Option<ScreenView>,
    /// Overlays shown above the editor, the topmost last.
    pub overlays: Vec<ScreenView>,
    /// The keys the focused component names ("↑↓ navigate · Enter select · Esc cancel").
    pub hint: Option<String>,
}

/// What `POST /v1/screen` does to the focused component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenAction<'a> {
    Up,
    Down,
    PageUp,
    PageDown,
    /// Picks the highlighted row.
    Select,
    /// Picks the row at this index of `items`.
    SelectIndex(u32),
    /// Picks the row that best matches this label (400 listing the close ones when none does).
    SelectLabel(&'a str),
    Enter,
    Escape,
    Tab,
    Backspace,
    /// Types text into it (a filter, a text question). Refused on the composer with a draft.
    Type(&'a str),
    /// Picks the row at `index` only while it is still the row named `label` (409 "the list
    /// changed; say it again" otherwise): what was asked about before a spoken "yes".
    Choose { index: u32, label: &'a str },
}

/// The row a `select` would choose (`resolve`), as the bridge matches it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ScreenRow {
    /// Its index in the list's `items`.
    pub index: u32,
    pub label: String,
    pub description: Option<String>,
}

/// `GET /v1/screen`. 422 without an interactive TUI: [`BridgeRefused`]; a bridge from before it:
/// [`BridgeTooOld`].
pub fn screen(s: &Session) -> Result<Screen> {
    let resp = request(s.port, &s.token, "GET", "/v1/screen", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) what is on its screen", s.port, s.folder))?;
    json_reply(s, &resp)
}

/// `POST /v1/screen`: operates the focused component through its own handlers or key path, in
/// omp's process; the screen after. 409 while omp waits on a question, plan review or approval,
/// for anything but paging while the composer has the keyboard, for typing while it holds a
/// draft, for Backspace in a list with an empty filter, and for a `Choose` whose row changed;
/// 400 for a label nothing matches (the close ones named) or an action the component doesn't
/// take; 422 without an interactive TUI: [`BridgeRefused`].
pub fn operate_screen(s: &Session, action: ScreenAction<'_>) -> Result<Screen> {
    let body = screen_body(action);
    let resp = post(s, "/v1/screen", &body, "operating the screen of")?;
    json_reply(s, &resp)
}

/// The row `select` (`Select`, `SelectIndex` or `SelectLabel`) would choose, nothing done
/// (`POST /v1/screen` with `resolve`); the bridge's refusals as for [`operate_screen`].
pub fn resolve_row(s: &Session, action: ScreenAction<'_>) -> Result<ScreenRow> {
    let mut body = screen_body(action);
    body["resolve"] = serde_json::Value::Bool(true);
    let resp = post(s, "/v1/screen", &body, "asking which row omp would choose in")?;
    json_reply(s, &resp)
}

fn screen_body(action: ScreenAction<'_>) -> serde_json::Value {
    use serde_json::json;
    match action {
        ScreenAction::Up => json!({ "action": "up" }),
        ScreenAction::Down => json!({ "action": "down" }),
        ScreenAction::PageUp => json!({ "action": "pageUp" }),
        ScreenAction::PageDown => json!({ "action": "pageDown" }),
        ScreenAction::Select => json!({ "action": "select" }),
        ScreenAction::SelectIndex(i) => json!({ "action": "select", "index": i }),
        ScreenAction::SelectLabel(l) => json!({ "action": "select", "label": l }),
        ScreenAction::Enter => json!({ "action": "enter" }),
        ScreenAction::Escape => json!({ "action": "escape" }),
        ScreenAction::Tab => json!({ "action": "tab" }),
        ScreenAction::Backspace => json!({ "action": "backspace" }),
        ScreenAction::Type(t) => json!({ "action": "type", "text": t }),
        ScreenAction::Choose { index, label } => json!({ "action": "select", "index": index, "expect": { "index": index, "label": label } }),
    }
}

/// How a queued prompt waits: a steer goes to the running turn at its next step, a follow-up
/// after the turn ends.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum QueueKind {
    Steer,
    #[default]
    FollowUp,
}

/// A prompt waiting in an omp session (`GET /v1/queue`), in the order omp delivers them.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QueuedPrompt {
    pub index: u32,
    pub text: String,
    pub kind: QueueKind,
    /// Images sent with it.
    pub images: u32,
}

/// A change to an omp session's queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueEdit<'a> {
    /// Drops the prompt at `index`, only while its text is still `text`.
    Remove { index: u32, text: &'a str },
    /// Drops every prompt still waiting.
    Clear,
}

#[derive(Deserialize)]
struct QueueReply {
    items: Vec<QueuedPrompt>,
}

/// `GET /v1/queue`: the prompts waiting in the session (steers first, then follow-ups, as omp
/// lists them above its input box). 422 without an interactive TUI: [`BridgeRefused`]; a bridge
/// from before it: [`BridgeTooOld`].
pub fn queue(s: &Session) -> Result<Vec<QueuedPrompt>> {
    let resp = request(s.port, &s.token, "GET", "/v1/queue", None)
        .with_context(|| format!("asking omp at 127.0.0.1:{} ({}) for its queued prompts", s.port, s.folder))?;
    json_reply::<QueueReply>(s, &resp).map(|r| r.items)
}

/// `POST /v1/queue`: the queue after. 409 "the queue changed" when the prompt at that index has
/// another text (or is gone), 409 for a steer omp already hands to the model; 422 without an
/// interactive TUI: [`BridgeRefused`]. The input box is never touched.
pub fn edit_queue(s: &Session, edit: QueueEdit<'_>) -> Result<Vec<QueuedPrompt>> {
    let body = match edit {
        QueueEdit::Remove { index, text } => serde_json::json!({ "action": "remove", "index": index, "text": text }),
        QueueEdit::Clear => serde_json::json!({ "action": "clear" }),
    };
    let resp = post(s, "/v1/queue", &body, "changing the queued prompts of")?;
    json_reply::<QueueReply>(s, &resp).map(|r| r.items)
}

/// A 200 reply as `T`; 404 is [`BridgeTooOld`], another 4xx [`BridgeRefused`] with the bridge's
/// reason, anything else an error with the status and body.
fn json_reply<T: serde::de::DeserializeOwned>(s: &Session, resp: &Response) -> Result<T> {
    match resp.status {
        200 => serde_json::from_slice(&resp.body).with_context(|| {
            format!("unexpected reply from the omp bridge: {}", String::from_utf8_lossy(&resp.body))
        }),
        404 => Err(BridgeTooOld.into()),
        400..=499 => {
            #[derive(Deserialize)]
            struct ErrorBody {
                error: String,
            }
            let message = serde_json::from_slice::<ErrorBody>(&resp.body)
                .map(|b| b.error)
                .unwrap_or_else(|_| String::from_utf8_lossy(&resp.body).trim().to_string());
            Err(BridgeRefused { status: resp.status, message }.into())
        }
        _ => Err(bad_reply(s, resp)),
    }
}

/// Follows the events of every live omp session on background threads and sends them to `tx`.
/// One thread re-reads the session files every 2 s and keeps one reader thread per file.
pub struct Watcher {
    signal: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    pub fn start(tx: Sender<BridgeEvent>) -> Watcher {
        Watcher::start_in(paths::omp_sessions_dir(), tx)
    }

    fn start_in(dir: PathBuf, tx: Sender<BridgeEvent>) -> Watcher {
        let signal = Arc::new(Flag::default());
        let flag = Arc::clone(&signal);
        let thread = thread::Builder::new()
            .name("omp-watcher".into())
            .spawn(move || watch(&dir, &flag, &tx))
            .ok();
        Watcher { signal, thread }
    }

    /// Stops every thread. Returns once the watcher thread has ended (at once); readers close
    /// their connections now and end within 2 s.
    pub fn stop(mut self) {
        self.signal.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.signal.stop();
    }
}

/// A stop signal that wakes waiters at once and shuts down the socket a reader is blocked on.
#[derive(Default)]
struct Flag {
    stopped: Mutex<bool>,
    wake: Condvar,
    socket: Mutex<Option<TcpStream>>,
}

impl Flag {
    fn stop(&self) {
        *lock(&self.stopped) = true;
        self.wake.notify_all();
        if let Some(sock) = lock(&self.socket).take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }

    fn is_stopped(&self) -> bool {
        *lock(&self.stopped)
    }

    /// Waits up to `d`; true if stopped.
    fn wait(&self, d: Duration) -> bool {
        let guard = lock(&self.stopped);
        let (guard, _) = self
            .wake
            .wait_timeout_while(guard, d, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }

    /// Keeps a handle to the reader's socket so `stop` can shut it down; false if already stopped.
    fn attach(&self, sock: TcpStream) -> bool {
        let mut slot = lock(&self.socket);
        if self.is_stopped() {
            return false;
        }
        *slot = Some(sock);
        true
    }

    fn detach(&self) {
        lock(&self.socket).take();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One event reader: the session as last read from its file, and its stop signal.
struct Reader {
    session: Arc<Mutex<Session>>,
    stop: Arc<Flag>,
}

fn watch(dir: &Path, stop: &Flag, tx: &Sender<BridgeEvent>) {
    let mut readers: HashMap<PathBuf, Reader> = HashMap::new();
    loop {
        let mut found: HashMap<PathBuf, Session> = read_sessions(dir)
            .into_iter()
            .filter(|s| !process_gone(s.pid))
            .map(|s| (s.file.clone(), s))
            .collect();
        // A file that is gone, or that now names another port or token, ends its reader.
        readers.retain(|path, r| {
            let keep = found.get(path).is_some_and(|s| {
                let cur = lock(&r.session);
                cur.port == s.port && cur.token == s.token
            });
            if !keep {
                r.stop.stop();
            }
            keep
        });
        for (path, s) in found.drain() {
            match readers.get(&path) {
                // Same bridge; the session id, folder or title may have changed.
                Some(r) => *lock(&r.session) = s,
                None => {
                    if let Some(r) = spawn_reader(s, tx.clone()) {
                        readers.insert(path, r);
                    }
                }
            }
        }
        if stop.wait(SCAN_INTERVAL) {
            break;
        }
    }
    for r in readers.values() {
        r.stop.stop();
    }
}

fn spawn_reader(s: Session, tx: Sender<BridgeEvent>) -> Option<Reader> {
    let session = Arc::new(Mutex::new(s));
    let stop = Arc::new(Flag::default());
    let (sess, flag) = (Arc::clone(&session), Arc::clone(&stop));
    thread::Builder::new()
        .name("omp-events".into())
        .spawn(move || read_loop(&sess, &flag, &tx))
        .ok()?;
    Some(Reader { session, stop })
}

/// Follows one session's events until stopped, reconnecting with backoff (1 s doubling to 30 s;
/// back to 1 s after the bridge accepted a connection).
fn read_loop(session: &Mutex<Session>, stop: &Flag, tx: &Sender<BridgeEvent>) {
    let mut backoff = BACKOFF_MIN;
    while !stop.is_stopped() {
        let s = lock(session).clone();
        let mut connected = false;
        let mut receiver_gone = false;
        let _ = stream_events(&s, stop, &mut connected, &mut |name, data| {
            let event = {
                let cur = lock(session);
                map_event(name, data, &cur.session_id, &cur.folder)
            };
            let Some(event) = event else { return true };
            if stop.is_stopped() {
                return false;
            }
            if tx.send(event).is_err() {
                receiver_gone = true;
                return false;
            }
            true
        });
        if receiver_gone {
            return;
        }
        if connected {
            backoff = BACKOFF_MIN;
        }
        if stop.wait(backoff) {
            return;
        }
        if !connected {
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }
}

/// Turns one SSE event into a `BridgeEvent`; `None` for unknown events or bad data.
fn map_event(name: &str, data: &str, session_id: &str, folder: &str) -> Option<BridgeEvent> {
    #[derive(Deserialize)]
    struct StateData {
        state: String,
    }
    let session_id = session_id.to_string();
    let folder = folder.to_string();
    Some(match name {
        "state" => {
            let state = serde_json::from_str::<StateData>(data).ok()?.state;
            BridgeEvent::State { session_id, folder, state }
        }
        "turn_end" => BridgeEvent::TurnEnd { session_id, folder },
        "ask_open" => {
            let ask: PendingAsk = serde_json::from_str(data).ok()?;
            if ask.call_id.is_empty() {
                return None;
            }
            BridgeEvent::AskOpen { session_id, folder, ask }
        }
        "ask_closed" => BridgeEvent::AskClosed { session_id },
        "plan_review_open" => {
            let review: PendingPlan = serde_json::from_str(data).ok()?;
            if review.review_id.is_empty() {
                return None;
            }
            BridgeEvent::PlanReviewOpen { session_id, folder, review }
        }
        "plan_review_closed" => BridgeEvent::PlanReviewClosed { session_id },
        "approval_open" => {
            let tool_name = serde_json::from_str::<PendingApproval>(data).ok()?.tool_name;
            BridgeEvent::ApprovalOpen { session_id, folder, tool_name }
        }
        "approval_closed" => BridgeEvent::ApprovalClosed { session_id },
        _ => return None,
    })
}

/// Reads `GET /v1/events` until the stream ends, `stop` fires, or `on_event(name, data)`
/// returns false. Sets `connected` once the bridge answered 200.
fn stream_events(
    s: &Session,
    stop: &Flag,
    connected: &mut bool,
    on_event: &mut dyn FnMut(&str, &str) -> bool,
) -> io::Result<()> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, s.port));
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(EVENTS_READ_TICK))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_nodelay(true)?;
    if !stop.attach(stream.try_clone()?) {
        return Ok(());
    }
    let result = read_events(&mut stream, s, stop, connected, on_event);
    stop.detach();
    result
}

fn read_events(
    stream: &mut TcpStream,
    s: &Session,
    stop: &Flag,
    connected: &mut bool,
    on_event: &mut dyn FnMut(&str, &str) -> bool,
) -> io::Result<()> {
    let req = format!(
        "GET /v1/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\n\r\n",
        s.port, s.token
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut head_buf = Vec::new();
    let mut body: Option<Body> = None;
    let mut sse = SseParser::default();
    let mut decoded = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut last_byte = Instant::now();
    while !stop.is_stopped() {
        let n = match stream.read(&mut chunk) {
            Ok(0) if body.is_none() => return Err(invalid("connection closed before the headers ended")),
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                let limit = if body.is_some() { EVENTS_STALE } else { IO_TIMEOUT };
                if last_byte.elapsed() >= limit {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "the omp bridge stopped sending events"));
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        last_byte = Instant::now();
        let more = match body.as_mut() {
            Some(b) => feed_body(b, &chunk[..n], &mut decoded, &mut sse, on_event)?,
            None => {
                head_buf.extend_from_slice(&chunk[..n]);
                let Some((head, len)) = parse_head(&head_buf)? else {
                    if head_buf.len() > MAX_HEAD {
                        return Err(invalid("headers too long"));
                    }
                    continue;
                };
                if head.status != 200 {
                    return Err(io::Error::other(format!("GET /v1/events answered {}", head.status)));
                }
                *connected = true;
                let b = body.insert(if head.chunked {
                    Body::Chunked(ChunkDecoder::default())
                } else if let Some(n) = head.content_length {
                    Body::Length(n)
                } else {
                    Body::UntilClose
                });
                let rest = head_buf.split_off(len);
                feed_body(b, &rest, &mut decoded, &mut sse, on_event)?
            }
        };
        if !more {
            return Ok(());
        }
    }
    Ok(())
}

/// How the body of the event stream is framed.
enum Body {
    Chunked(ChunkDecoder),
    /// Bytes left of a `Content-Length` body.
    Length(usize),
    UntilClose,
}

/// Passes received body bytes through the transfer decoding into the SSE parser.
/// `Ok(false)` when the stream is over (last chunk, all bytes, or `on_event` said stop).
fn feed_body(
    body: &mut Body,
    bytes: &[u8],
    decoded: &mut Vec<u8>,
    sse: &mut SseParser,
    on_event: &mut dyn FnMut(&str, &str) -> bool,
) -> io::Result<bool> {
    decoded.clear();
    let (data, more): (&[u8], bool) = match body {
        Body::Chunked(d) => {
            let done = d.feed(bytes, decoded)?;
            (decoded.as_slice(), !done)
        }
        Body::Length(left) => {
            let take = (*left).min(bytes.len());
            *left -= take;
            (&bytes[..take], *left > 0)
        }
        Body::UntilClose => (bytes, true),
    };
    Ok(sse.feed(data, on_event)? && more)
}

/// Incremental Server-Sent Events parser: lines end in LF, CRLF or CR; `event:` names the
/// event (default "message"), `data:` lines are joined with LF, a blank line dispatches,
/// lines starting with `:` are comments, other fields are ignored.
#[derive(Default)]
struct SseParser {
    line: Vec<u8>,
    after_cr: bool,
    event: String,
    data: String,
    has_data: bool,
}

impl SseParser {
    /// Feeds body bytes; calls `on_event(name, data)` for each complete event.
    /// `Ok(false)` as soon as `on_event` returns false.
    fn feed(&mut self, bytes: &[u8], on_event: &mut dyn FnMut(&str, &str) -> bool) -> io::Result<bool> {
        for &b in bytes {
            if std::mem::take(&mut self.after_cr) && b == b'\n' {
                continue;
            }
            if b == b'\n' || b == b'\r' {
                self.after_cr = b == b'\r';
                let line = std::mem::take(&mut self.line);
                let keep = self.line_done(&line, on_event)?;
                self.line = line;
                self.line.clear();
                if !keep {
                    return Ok(false);
                }
            } else {
                if self.line.len() >= MAX_EVENT {
                    return Err(invalid("event line too long"));
                }
                self.line.push(b);
            }
        }
        Ok(true)
    }

    fn line_done(&mut self, line: &[u8], on_event: &mut dyn FnMut(&str, &str) -> bool) -> io::Result<bool> {
        if line.is_empty() {
            let keep = if self.has_data {
                let name = if self.event.is_empty() { "message" } else { self.event.as_str() };
                on_event(name, &self.data)
            } else {
                true
            };
            self.event.clear();
            self.data.clear();
            self.has_data = false;
            return Ok(keep);
        }
        if line[0] == b':' {
            return Ok(true);
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (&*line, ""),
        };
        match field {
            "event" => {
                self.event.clear();
                self.event.push_str(value);
            }
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
                if self.data.len() > MAX_EVENT {
                    return Err(invalid("event too long"));
                }
            }
            _ => {}
        }
        Ok(true)
    }
}

/// The session file as the bridge writes it (camelCase JSON).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionFile {
    protocol: u32,
    port: u16,
    token: String,
    pid: u32,
    session_id: String,
    cwd: String,
    folder: String,
    #[serde(default)]
    title: Option<String>,
    started: u64,
}

/// Every valid session file in `dir` (`*.json`; the bridge's temp files are skipped).
fn read_sessions(dir: &Path) -> Vec<Session> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|e| !e.eq_ignore_ascii_case("json")) {
                return None;
            }
            let text = std::fs::read_to_string(&path).ok()?;
            parse_session(&text, &path)
        })
        .collect()
}

/// Parses a session file; `None` if it isn't valid, isn't protocol 1, or the token isn't hex
/// (the token goes into a header line, so it must not contain anything else).
fn parse_session(text: &str, file: &Path) -> Option<Session> {
    let f: SessionFile = serde_json::from_str(text).ok()?;
    if f.protocol != PROTOCOL || f.port == 0 {
        return None;
    }
    if f.token.is_empty() || !f.token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(Session {
        file: file.to_path_buf(),
        protocol: f.protocol,
        port: f.port,
        token: f.token,
        pid: f.pid,
        session_id: f.session_id,
        cwd: f.cwd,
        folder: f.folder,
        title: f.title,
        started: f.started,
    })
}

/// True only when `pid` is certainly not running: no such process, or it has exited.
/// Access denied (a process we may not query) counts as running.
fn process_gone(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: plain Win32 calls; the handle is closed before returning.
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(e) => return e.code() == windows::core::HRESULT::from(ERROR_INVALID_PARAMETER),
        };
        let mut code = 0u32;
        let exited = GetExitCodeProcess(handle, &mut code).is_ok() && code != STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(handle);
        exited
    }
}

enum Check {
    Live(Status),
    Stale,
    Skip,
}

fn check(s: &Session) -> Check {
    match request(s.port, &s.token, "GET", "/v1/status", None) {
        Ok(resp) if resp.status == 200 => match parse_status(&resp.body) {
            Some(st) => Check::Live(st),
            None => Check::Skip,
        },
        Ok(resp) if resp.status == 401 || resp.status == 403 => Check::Stale,
        Ok(_) => Check::Skip,
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Check::Stale,
        Err(_) => Check::Skip,
    }
}

fn parse_status(body: &[u8]) -> Option<Status> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        state: String,
        #[serde(default)]
        last_active: u64,
        #[serde(default)]
        pending: Option<Pending>,
    }
    let r: Reply = serde_json::from_slice(body).ok()?;
    Some(Status { state: r.state, last_active: r.last_active, pending: r.pending.unwrap_or_default() })
}

/// A spoken or written session name in the forms `find_by_name` compares.
struct NameForms {
    spaced: Vec<char>,
    compact: Vec<char>,
    /// Every digit in the name, in order ("pm 2 v12" → "212").
    digits: String,
}

impl NameForms {
    /// `None` if nothing is left after normalizing.
    fn new(name: &str) -> Option<NameForms> {
        let words = name_words(name);
        let compact: Vec<char> = words.iter().flat_map(|w| w.chars()).collect();
        if compact.is_empty() {
            return None;
        }
        let digits = compact.iter().filter(|c| c.is_ascii_digit()).collect();
        Some(NameForms { spaced: words.join(" ").chars().collect(), compact, digits })
    }

    fn distance(&self, other: &NameForms) -> f64 {
        normalized_distance(&self.spaced, &other.spaced).min(normalized_distance(&self.compact, &other.compact))
    }

    /// False when both names hold digits and they differ: a different number is another
    /// session, however close the rest sounds.
    fn numbers_agree(&self, other: &NameForms) -> bool {
        self.digits.is_empty() || other.digits.is_empty() || self.digits == other.digits
    }
}

/// Lower-cased words of a name: apostrophes dropped, anything else that isn't a letter or a
/// digit (`-`, `_`, `.`, spaces, …) separates words, and number words 0–99 become digits (a tens
/// word followed by a single digit is one number: "twenty one" → `21`).
pub(crate) fn name_words(name: &str) -> Vec<String> {
    const NUMBERS: [&str; 20] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
    ];
    const TENS: [&str; 8] = ["twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];
    let mut cleaned = String::with_capacity(name.len());
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            cleaned.push(c);
        } else if c != '\'' && c != '\u{2019}' {
            cleaned.push(' ');
        }
    }
    let mut out = Vec::new();
    let mut words = cleaned.split_whitespace().peekable();
    while let Some(w) = words.next() {
        if let Some(t) = TENS.iter().position(|n| *n == w) {
            let tens = (t + 2) * 10;
            let unit = words.peek().and_then(|next| NUMBERS[1..10].iter().position(|n| n == next));
            match unit {
                Some(u) => {
                    words.next();
                    out.push((tens + u + 1).to_string());
                }
                None => out.push(tens.to_string()),
            }
            continue;
        }
        out.push(match NUMBERS.iter().position(|n| *n == w) {
            Some(n) => n.to_string(),
            None => w.to_string(),
        });
    }
    out
}

/// Levenshtein distance divided by the longer length (0 = equal, 1 = nothing in common).
pub(crate) fn normalized_distance(a: &[char], b: &[char]) -> f64 {
    let longest = a.len().max(b.len());
    if longest == 0 {
        return 0.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()] as f64 / longest as f64
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Vec<u8>,
}

/// `POST path` with a JSON body; `what` completes "<what> omp at 127.0.0.1:<port> (<folder>)".
fn post(s: &Session, path: &str, body: &serde_json::Value, what: &str) -> Result<Response> {
    request(s.port, &s.token, "POST", path, Some(&body.to_string()))
        .with_context(|| format!("{what} omp at 127.0.0.1:{} ({})", s.port, s.folder))
}

/// 200 → true, 409 (no longer open) → false, anything else is an error.
fn answered(s: &Session, resp: &Response) -> Result<bool> {
    match resp.status {
        200 => Ok(true),
        409 => Ok(false),
        _ => Err(bad_reply(s, resp)),
    }
}

fn bad_reply(s: &Session, resp: &Response) -> anyhow::Error {
    anyhow!(
        "omp bridge at 127.0.0.1:{} answered {}: {}",
        s.port,
        resp.status,
        String::from_utf8_lossy(&resp.body)
    )
}

/// One HTTP/1.1 request to `127.0.0.1:<port>` with `Connection: close`.
fn request(port: u16, token: &str, method: &str, path: &str, body: Option<&str>) -> io::Result<Response> {
    request_within(port, token, method, path, body, IO_TIMEOUT)
}

/// `request` that waits up to `read_timeout` for the reply (each read; the reply is small).
fn request_within(
    port: u16,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    read_timeout: Duration,
) -> io::Result<Response> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(read_timeout))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_nodelay(true)?;

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n"
    );
    if let Some(b) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk)?;
        let eof = n == 0;
        buf.extend_from_slice(&chunk[..n]);
        if let Some(resp) = parse_response(&buf, eof)? {
            return Ok(resp);
        }
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("bad HTTP response: {msg}"))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Status line and the headers the client uses.
struct Head {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
}

/// Parses the status line and headers; `Ok(None)` until the blank line after them arrived.
/// Also returns the length of the head including that blank line.
fn parse_head(buf: &[u8]) -> io::Result<Option<(Head, usize)>> {
    let Some(head_end) = find(buf, b"\r\n\r\n") else { return Ok(None) };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| invalid("headers are not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(invalid("not HTTP/1.x"));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("no status code"))?;

    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.parse::<usize>().map_err(|_| invalid("bad Content-Length"))?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.split(',').any(|v| v.trim().eq_ignore_ascii_case("chunked"));
        }
    }
    Ok(Some((Head { status, content_length, chunked }, head_end + 4)))
}

/// Parses a response from the bytes read so far. `Ok(None)` means more bytes are needed;
/// `eof` says the server closed the connection (then an incomplete response is an error,
/// except a body without length, which runs to the end).
fn parse_response(buf: &[u8], eof: bool) -> io::Result<Option<Response>> {
    let Some((head, head_len)) = parse_head(buf)? else {
        return if eof { Err(invalid("connection closed before the headers ended")) } else { Ok(None) };
    };
    let status = head.status;
    let rest = &buf[head_len..];
    let body = if head.chunked {
        match decode_chunked(rest)? {
            Some(b) => b,
            None if eof => return Err(invalid("connection closed inside a chunked body")),
            None => return Ok(None),
        }
    } else if let Some(n) = head.content_length {
        if rest.len() >= n {
            rest[..n].to_vec()
        } else if eof {
            return Err(invalid("connection closed before Content-Length bytes arrived"));
        } else {
            return Ok(None);
        }
    } else if eof || status == 204 || status == 304 || (100..200).contains(&status) {
        rest.to_vec()
    } else {
        return Ok(None);
    };
    Ok(Some(Response { status, body }))
}

/// Decodes a whole chunked body; `Ok(None)` if it isn't complete yet. Trailers are ignored.
fn decode_chunked(data: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    let done = ChunkDecoder::default().feed(data, &mut body)?;
    Ok(done.then_some(body))
}

#[derive(Clone, Copy, Default)]
enum ChunkState {
    #[default]
    Size,
    /// Bytes left in the current chunk.
    Data(usize),
    /// The CRLF after a chunk's data.
    DataEnd,
    /// The last (zero-size) chunk has been read.
    Done,
}

/// Incremental decoder for `Transfer-Encoding: chunked`.
#[derive(Default)]
struct ChunkDecoder {
    state: ChunkState,
    pending: Vec<u8>,
}

impl ChunkDecoder {
    /// Takes the next received bytes and appends the chunk data in them to `out`.
    /// `Ok(true)` once the last chunk has been seen.
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> io::Result<bool> {
        self.pending.extend_from_slice(input);
        let mut pos = 0;
        let result = loop {
            let rest = &self.pending[pos..];
            match self.state {
                ChunkState::Done => break Ok(true),
                ChunkState::Size => {
                    let Some(end) = find(rest, b"\r\n") else {
                        if rest.len() > 1024 {
                            break Err(invalid("chunk size line too long"));
                        }
                        break Ok(false);
                    };
                    let Some(size) = std::str::from_utf8(&rest[..end])
                        .ok()
                        .and_then(|line| usize::from_str_radix(line.split(';').next().unwrap_or_default().trim(), 16).ok())
                        .filter(|size| size.checked_add(2).is_some())
                    else {
                        break Err(invalid("bad chunk size"));
                    };
                    pos += end + 2;
                    self.state = if size == 0 { ChunkState::Done } else { ChunkState::Data(size) };
                }
                ChunkState::Data(left) => {
                    if rest.is_empty() {
                        break Ok(false);
                    }
                    let take = left.min(rest.len());
                    out.extend_from_slice(&rest[..take]);
                    pos += take;
                    self.state = if take == left { ChunkState::DataEnd } else { ChunkState::Data(left - take) };
                }
                ChunkState::DataEnd => {
                    if rest.len() < 2 {
                        break Ok(false);
                    }
                    if &rest[..2] != b"\r\n" {
                        break Err(invalid("chunk not followed by CRLF"));
                    }
                    pos += 2;
                    self.state = ChunkState::Size;
                }
            }
        };
        self.pending.drain(..pos);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn session(id: &str, started: u64, port: u16) -> Session {
        Session {
            file: PathBuf::from(format!("{id}.json")),
            protocol: 1,
            port,
            token: TOKEN.to_string(),
            pid: 1,
            session_id: id.to_string(),
            cwd: "C:\\x".to_string(),
            folder: "x".to_string(),
            title: None,
            started,
        }
    }

    fn status_at(last_active: u64) -> Status {
        Status { state: "idle".to_string(), last_active, ..Default::default() }
    }

    #[test]
    fn parses_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ncontent-length: 5\r\n\r\nhelloEXTRA";
        let r = parse_response(raw, false).unwrap().unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
    }

    #[test]
    fn waits_for_full_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello";
        assert!(parse_response(raw, false).unwrap().is_none());
        assert!(parse_response(raw, true).is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Le", false).unwrap().is_none());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Le", true).is_err());
    }

    #[test]
    fn parses_chunked() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3;ext=1\r\n:1}\r\n0\r\n\r\n";
        let r = parse_response(raw, false).unwrap().unwrap();
        assert_eq!(r.body, b"{\"a\":1}");
        let partial = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a";
        assert!(parse_response(partial, false).unwrap().is_none());
        assert!(parse_response(partial, true).is_err());
    }

    #[test]
    fn rejects_huge_chunk_size() {
        let raw = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\nab\r\n0\r\n\r\n", usize::MAX);
        for eof in [false, true] {
            let err = parse_response(raw.as_bytes(), eof).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        let err = decode_chunked(b"ffffffffffffffff\r\nab\r\n").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn parses_missing_body() {
        let r = parse_response(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n", false)
            .unwrap()
            .unwrap();
        assert_eq!(r.status, 401);
        assert!(r.body.is_empty());
        let r = parse_response(b"HTTP/1.1 204 No Content\r\n\r\n", false).unwrap().unwrap();
        assert_eq!(r.status, 204);
        assert!(r.body.is_empty());
        let r = parse_response(b"HTTP/1.1 403 Forbidden\r\n\r\nno", true).unwrap().unwrap();
        assert_eq!((r.status, r.body.as_slice()), (403, b"no".as_slice()));
        assert!(parse_response(b"HTTP/1.1 403 Forbidden\r\n\r\nno", false).unwrap().is_none());
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_response(b"SSH-2.0-x\r\n\r\n", true).is_err());
        assert!(parse_response(b"HTTP/1.1 abc\r\n\r\n", true).is_err());
    }

    #[test]
    fn parses_session_file() {
        let text = format!(
            r#"{{"protocol":1,"bridgeVersion":"1.0.0","port":51234,"token":"{TOKEN}","pid":1234,
            "sessionId":"s-1","cwd":"C:\\code\\pm2","folder":"pm2","title":null,"profile":"default",
            "started":1794000000000}}"#
        );
        let s = parse_session(&text, Path::new("1234-51234.json")).unwrap();
        assert_eq!(s.port, 51234);
        assert_eq!(s.pid, 1234);
        assert_eq!(s.session_id, "s-1");
        assert_eq!(s.cwd, "C:\\code\\pm2");
        assert_eq!(s.folder, "pm2");
        assert_eq!(s.title, None);
        assert_eq!(s.started, 1_794_000_000_000);
        assert_eq!(s.file, PathBuf::from("1234-51234.json"));

        let titled = text.replace("\"title\":null", "\"title\":\"Fix it\"");
        assert_eq!(parse_session(&titled, Path::new("a")).unwrap().title.as_deref(), Some("Fix it"));
    }

    #[test]
    fn process_liveness() {
        assert!(!process_gone(std::process::id()));
        // Windows pids are multiples of 4, so 3 never names a process.
        assert!(process_gone(3));
    }

    #[test]
    fn rejects_bad_session_files() {
        let good = format!(
            r#"{{"protocol":1,"port":5,"token":"{TOKEN}","pid":1,"sessionId":"s","cwd":"c","folder":"f","title":null,"started":1}}"#
        );
        assert!(parse_session(&good, Path::new("a")).is_some());
        assert!(parse_session(&good.replace("\"protocol\":1", "\"protocol\":2"), Path::new("a")).is_none());
        assert!(parse_session(&good.replace(TOKEN, "abc\\r\\nX: y"), Path::new("a")).is_none());
        assert!(parse_session("{", Path::new("a")).is_none());
        assert!(parse_session(r#"{"protocol":1}"#, Path::new("a")).is_none());
    }

    #[test]
    fn picks_last_used_then_most_active_then_newest() {
        fn id(p: Pick<'_>) -> String {
            match p {
                Pick::Live((s, _)) => format!("live {}", s.session_id),
                Pick::NotAnswering(s) => format!("not answering {}", s.session_id),
                Pick::Missing => "missing".to_string(),
            }
        }
        assert_eq!(id(pick_target(&Sessions::default(), Some(Path::new("a.json")))), "missing");
        let mut found = Sessions {
            live: vec![
                (session("a", 10, 1), status_at(100)),
                (session("b", 20, 2), status_at(300)),
                (session("c", 30, 3), status_at(300)),
                (session("d", 40, 4), status_at(200)),
            ],
            skipped: vec![session("e", 50, 5)],
        };
        assert_eq!(id(pick_target(&found, Some(Path::new("a.json")))), "live a");
        assert_eq!(id(pick_target(&found, Some(Path::new("gone.json")))), "live c");
        assert_eq!(id(pick_target(&found, None)), "live c");
        // The last-used session didn't answer: reported, not replaced by another one.
        assert_eq!(id(pick_target(&found, Some(Path::new("e.json")))), "not answering e");
        // `/new` in the last-used session: same file, new session id.
        found.live[0].0.session_id = "a2".into();
        assert_eq!(id(pick_target(&found, Some(Path::new("a.json")))), "live a2");
    }

    #[test]
    fn scan_keeps_running_sessions_that_did_not_answer() {
        let dir = temp_dir("scan");
        let (live_port, live_bridge) = fake_bridge(json_reply("200 OK", r#"{"state":"idle","lastActive":7}"#));
        let (busy_port, busy_bridge) = fake_bridge("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
        let live_file = write_session_file(&dir, live_port);
        let busy_file = write_session_file(&dir, busy_port);
        let found = scan(&dir);
        live_bridge.join().unwrap();
        busy_bridge.join().unwrap();
        assert_eq!(found.live.len(), 1);
        assert_eq!(found.live[0].0.file, live_file);
        assert_eq!(found.live[0].1.last_active, 7);
        assert_eq!(found.skipped.len(), 1);
        assert_eq!(found.skipped[0].file, busy_file);
        // A skipped session's file stays.
        assert!(busy_file.is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A one-shot fake bridge on 127.0.0.1: returns the request it got and sends `reply`.
    fn fake_bridge(reply: impl Into<String>) -> (u16, thread::JoinHandle<String>) {
        let reply: String = reply.into();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = conn.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = find(&buf, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                    if buf.len() >= end + 4 + len || n == 0 {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            conn.write_all(reply.as_bytes()).unwrap();
            String::from_utf8(buf).unwrap()
        });
        (port, handle)
    }

    #[test]
    fn send_prompt_posts_json_and_maps_reply() {
        let (port, bridge) = fake_bridge(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n19\r\n{\"deliveredAs\":\"followUp\"\r\n1\r\n}\r\n0\r\n\r\n",
        );
        let delivered = send_prompt(&session("s", 1, port), "say \"hi\"").unwrap();
        assert!(matches!(delivered, Delivered::FollowUp));
        let req = bridge.join().unwrap();
        assert!(req.starts_with("POST /v1/prompt HTTP/1.1\r\n"));
        assert!(req.contains(&format!("\r\nHost: 127.0.0.1:{port}\r\n")));
        assert!(req.contains(&format!("\r\nAuthorization: Bearer {TOKEN}\r\n")));
        assert!(req.contains("\r\nContent-Type: application/json\r\n"));
        assert!(req.contains("\r\nConnection: close\r\n"));
        let body = &req[req.find("\r\n\r\n").unwrap() + 4..];
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v, serde_json::json!({ "text": "say \"hi\"", "mode": "auto" }));
    }

    #[test]
    fn send_prompt_reports_errors() {
        let (port, bridge) =
            fake_bridge("HTTP/1.1 413 Payload Too Large\r\nContent-Length: 13\r\n\r\nbody too long");
        let err = send_prompt(&session("s", 1, port), "x").unwrap_err().to_string();
        assert!(err.contains("413") && err.contains("body too long"), "{err}");
        bridge.join().unwrap();
    }

    #[test]
    fn status_check_classifies_replies() {
        let (port, bridge) = fake_bridge(
            "HTTP/1.1 200 OK\r\nContent-Length: 38\r\n\r\n{\"state\":\"working\",\"lastActive\":12345}",
        );
        match check(&session("s", 1, port)) {
            Check::Live(st) => assert_eq!((st.state.as_str(), st.last_active), ("working", 12345)),
            _ => panic!("expected live"),
        }
        assert!(bridge.join().unwrap().starts_with("GET /v1/status HTTP/1.1\r\n"));

        let (port, bridge) = fake_bridge("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
        assert!(matches!(check(&session("s", 1, port)), Check::Stale));
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge("HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n");
        assert!(matches!(check(&session("s", 1, port)), Check::Skip));
        bridge.join().unwrap();
    }

    fn json_reply(status_line: &str, body: &str) -> String {
        format!("HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    }

    fn request_body(req: &str) -> serde_json::Value {
        serde_json::from_str(&req[req.find("\r\n\r\n").unwrap() + 4..]).unwrap()
    }

    fn named(id: &str, folder: &str, title: Option<&str>, last_active: u64) -> (Session, Status) {
        let mut s = session(id, 1, 1);
        s.folder = folder.to_string();
        s.title = title.map(str::to_string);
        (s, status_at(last_active))
    }

    fn sse_events(input: &[u8], split: usize) -> Vec<(String, String)> {
        let mut p = SseParser::default();
        let mut out = Vec::new();
        for piece in input.chunks(split) {
            assert!(p.feed(piece, &mut |n, d| {
                out.push((n.to_string(), d.to_string()));
                true
            })
            .unwrap());
        }
        out
    }

    fn pair(n: &str, d: &str) -> (String, String) {
        (n.to_string(), d.to_string())
    }

    #[test]
    fn sse_parses_events_comments_and_line_endings() {
        let input = b": keepalive\n\nevent: state\ndata: {\"state\":\"working\"}\n\nevent:turn_end\r\ndata:{}\r\n\r\ndata: a\ndata:  b\nid: 7\nretry: 5\n\nevent: x\n\ndata: c\n\nevent: s\rdata: 1\r\r";
        let want = vec![
            pair("state", "{\"state\":\"working\"}"),
            pair("turn_end", "{}"),
            pair("message", "a\n b"),
            pair("message", "c"),
            pair("s", "1"),
        ];
        for split in [1, 2, 3, 7, input.len()] {
            assert_eq!(sse_events(input, split), want, "split {split}");
        }
    }

    #[test]
    fn sse_stops_when_asked_and_limits_size() {
        let mut p = SseParser::default();
        let mut seen = 0;
        let more = p
            .feed(b"data: 1\n\ndata: 2\n\n", &mut |_, _| {
                seen += 1;
                false
            })
            .unwrap();
        assert!(!more);
        assert_eq!(seen, 1);

        let mut p = SseParser::default();
        let long = vec![b'a'; MAX_EVENT + 1];
        assert!(p.feed(&long, &mut |_, _| true).is_err());
    }

    #[test]
    fn chunk_decoder_is_incremental() {
        let raw = b"4\r\nWiki\r\n5;x=1\r\npedia\r\n0\r\n\r\n";
        let mut d = ChunkDecoder::default();
        let mut out = Vec::new();
        let mut done = false;
        for b in raw {
            done = d.feed(&[*b], &mut out).unwrap();
        }
        assert!(done);
        assert_eq!(out, b"Wikipedia");

        let mut d = ChunkDecoder::default();
        assert!(d.feed(b"2\r\nabX\r\n", &mut Vec::new()).is_err());
        let mut d = ChunkDecoder::default();
        assert!(d.feed(b"zz\r\n", &mut Vec::new()).is_err());
    }

    #[test]
    fn maps_events() {
        let m = |name: &str, data: &str| map_event(name, data, "s-1", "pm2");
        assert!(matches!(
            m("state", r#"{"state":"working"}"#),
            Some(BridgeEvent::State { session_id, folder, state })
                if session_id == "s-1" && folder == "pm2" && state == "working"
        ));
        assert!(matches!(m("turn_end", "{}"), Some(BridgeEvent::TurnEnd { session_id, folder }) if session_id == "s-1" && folder == "pm2"));
        match m("ask_open", r#"{"callId":"c1","questions":[{"id":"q1","question":"Which?","options":["A","B"],"multi":true}]}"#) {
            Some(BridgeEvent::AskOpen { session_id, folder, ask }) => {
                assert_eq!((session_id.as_str(), folder.as_str()), ("s-1", "pm2"));
                assert_eq!(ask.call_id, "c1");
                assert_eq!(ask.questions.len(), 1);
                assert_eq!(ask.questions[0].options, ["A", "B"]);
                assert!(ask.questions[0].multi);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(m("ask_closed", r#"{"callId":"c1"}"#), Some(BridgeEvent::AskClosed { session_id }) if session_id == "s-1"));
        match m("plan_review_open", r#"{"reviewId":"r1","title":"The plan"}"#) {
            Some(BridgeEvent::PlanReviewOpen { review, .. }) => {
                assert_eq!(review.review_id, "r1");
                assert_eq!(review.title.as_deref(), Some("The plan"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(m("plan_review_open", r#"{"reviewId":"r1","title":null}"#), Some(BridgeEvent::PlanReviewOpen { review, .. }) if review.title.is_none()));
        assert!(matches!(m("plan_review_closed", r#"{"reviewId":"r1"}"#), Some(BridgeEvent::PlanReviewClosed { .. })));
        assert!(matches!(
            m("approval_open", r#"{"toolCallId":"t1","toolName":"bash"}"#),
            Some(BridgeEvent::ApprovalOpen { tool_name, folder, .. }) if tool_name == "bash" && folder == "pm2"
        ));
        assert!(matches!(m("approval_closed", r#"{"toolCallId":"t1"}"#), Some(BridgeEvent::ApprovalClosed { .. })));
        assert!(m("session", "{}").is_none());
        assert!(m("message", "{}").is_none());
        assert!(m("state", "not json").is_none());
        assert!(m("ask_open", "{}").is_none());
        assert!(m("plan_review_open", "{}").is_none());
    }

    #[test]
    fn normalizes_names() {
        assert_eq!(name_words("Inspection-Report_2.v"), ["inspection", "report", "2", "v"]);
        assert_eq!(name_words("Sam's  ops bot, twenty"), ["sams", "ops", "bot", "20"]);
        assert_eq!(name_words("twenty one"), ["21"]);
        assert_eq!(name_words("ninety nine bottles"), ["99", "bottles"]);
        assert_eq!(name_words("thirty ten"), ["30", "10"]);
        assert_eq!(name_words("twenty twenty"), ["20", "20"]);
        assert!(NameForms::new(" - _ . ").is_none());
    }

    #[test]
    fn different_numbers_never_match() {
        let live = vec![named("pm", "inspectionreport2", None, 1), named("p12", "inspection-report-12", None, 1)];
        let id = |spoken: &str| find_by_name(&live, spoken).map(|s| s.session_id.clone());
        assert_eq!(id("inspection report one"), None);
        assert_eq!(id("inspection report 3"), None);
        assert_eq!(id("inspection report twelve").as_deref(), Some("p12"));
        assert_eq!(id("inspection report 12").as_deref(), Some("p12"));
        assert_eq!(id("inspection report two").as_deref(), Some("pm"));
        // No number said: the closest name, as before.
        assert_eq!(id("inspection report").as_deref(), Some("pm"));
        let live = vec![named("a", "app-21", None, 1), named("b", "app-20", None, 1)];
        assert_eq!(find_by_name(&live, "app twenty one").unwrap().session_id, "a");
        assert_eq!(find_by_name(&live, "app twenty").unwrap().session_id, "b");
    }

    #[test]
    fn finds_sessions_by_spoken_name() {
        let live = vec![
            named("pm", "inspectionreport2", None, 1),
            named("ops", "ops-bot", None, 1),
            named("inst", "ops-bot-inst", None, 1),
            named("vdo", "voicedictateomp", Some("Voice features"), 1),
            named("p12", "inspection-report-12", None, 1),
        ];
        let id = |spoken: &str| find_by_name(&live, spoken).map(|s| s.session_id.clone());
        assert_eq!(id("inspection report two").as_deref(), Some("pm"));
        assert_eq!(id("Inspection-Report-2").as_deref(), Some("pm"));
        assert_eq!(id("inspectionreport2").as_deref(), Some("pm"));
        assert_eq!(id("inspection report twelve").as_deref(), Some("p12"));
        assert_eq!(id("ops bot").as_deref(), Some("ops"));
        assert_eq!(id("ops bots").as_deref(), Some("ops"));
        assert_eq!(id("ops bot inst").as_deref(), Some("inst"));
        assert_eq!(id("voice dictate omp").as_deref(), Some("vdo"));
        assert_eq!(id("voice features").as_deref(), Some("vdo"));
        assert_eq!(id("something else entirely"), None);
        assert_eq!(id(""), None);
        assert_eq!(find_by_name(&[], "ops bot").map(|s| s.session_id.clone()), None);
    }

    #[test]
    fn name_ties_go_to_the_most_recently_active() {
        let live = vec![named("old", "x-app", None, 5), named("new", "x_app", None, 9), named("mid", "x.app", None, 7)];
        assert_eq!(find_by_name(&live, "x app").unwrap().session_id, "new");
        // A closer name beats a more recent one.
        let live = vec![named("near", "web", None, 1), named("far", "webs", None, 9)];
        assert_eq!(find_by_name(&live, "web").unwrap().session_id, "near");
    }

    #[test]
    fn status_reads_pending_dialogs() {
        let body = r#"{"state":"working","turnSeq":3,"lastActive":5,"pending":{"ask":null,"planReview":{"reviewId":"r1","title":"Plan"},"approvals":[{"toolCallId":"t1","toolName":"bash"}]}}"#;
        let (port, bridge) = fake_bridge(json_reply("200 OK", body));
        let st = super::status(&session("s", 1, port)).unwrap();
        assert_eq!((st.state.as_str(), st.last_active), ("working", 5));
        assert!(st.pending.ask.is_none());
        assert_eq!(st.pending.plan_review.as_ref().unwrap().review_id, "r1");
        assert_eq!(st.pending.approvals[0].tool_name, "bash");
        assert!(bridge.join().unwrap().starts_with("GET /v1/status HTTP/1.1\r\n"));

        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"state":"idle"}"#));
        assert!(super::status(&session("s", 1, port)).unwrap().pending.is_empty());
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge(json_reply("500 Oops", "broken"));
        let err = super::status(&session("s", 1, port)).unwrap_err().to_string();
        assert!(err.contains("500") && err.contains("broken"), "{err}");
        bridge.join().unwrap();
    }

    #[test]
    fn send_prompt_mode_sends_the_mode() {
        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"deliveredAs":"steer"}"#));
        let delivered = send_prompt_mode(&session("s", 1, port), "deny: not that", "steer").unwrap();
        assert!(matches!(delivered, Delivered::Steer));
        let req = bridge.join().unwrap();
        assert!(req.starts_with("POST /v1/prompt HTTP/1.1\r\n"));
        assert_eq!(request_body(&req), serde_json::json!({ "text": "deny: not that", "mode": "steer" }));
    }

    #[test]
    fn abort_posts_json() {
        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"ok":true}"#));
        abort(&session("s", 1, port)).unwrap();
        let req = bridge.join().unwrap();
        assert!(req.starts_with("POST /v1/abort HTTP/1.1\r\n"));
        assert!(req.contains("\r\nContent-Type: application/json\r\n"));
        assert_eq!(request_body(&req), serde_json::json!({}));

        let (port, bridge) = fake_bridge(json_reply("403 Forbidden", "no"));
        assert!(abort(&session("s", 1, port)).is_err());
        bridge.join().unwrap();
    }

    #[test]
    fn last_reads_the_text() {
        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"text":"First.\n\nSecond."}"#));
        assert_eq!(last(&session("s", 1, port)).unwrap().as_deref(), Some("First.\n\nSecond."));
        let req = bridge.join().unwrap();
        assert!(req.starts_with("GET /v1/last HTTP/1.1\r\n"));
        assert!(req.contains(&format!("\r\nAuthorization: Bearer {TOKEN}\r\n")));

        for body in [r#"{"text":null}"#, r#"{"text":""}"#, r#"{"text":"  \n "}"#] {
            let (port, bridge) = fake_bridge(json_reply("200 OK", body));
            assert_eq!(last(&session("s", 1, port)).unwrap(), None, "{body}");
            bridge.join().unwrap();
        }

        let (port, bridge) = fake_bridge(json_reply("500 Internal Server Error", r#"{"error":"boom"}"#));
        let err = last(&session("s", 1, port)).unwrap_err().to_string();
        assert!(err.contains("500"), "{err}");
        bridge.join().unwrap();
    }

    #[test]
    fn suggestion_reads_the_prediction_and_spots_an_old_bridge() {
        let (port, bridge) =
            fake_bridge(json_reply("200 OK", r#"{"text":"Run the tests","choices":["Run the tests","Commit"]}"#));
        assert_eq!(suggestion(&session("s", 1, port)).unwrap().as_deref(), Some("Run the tests"));
        assert!(bridge.join().unwrap().starts_with("GET /v1/suggestion HTTP/1.1\r\n"));

        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"text":null,"choices":[]}"#));
        assert_eq!(suggestion(&session("s", 1, port)).unwrap(), None);
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge(json_reply("404 Not Found", r#"{"error":"not found"}"#));
        let err = suggestion(&session("s", 1, port)).unwrap_err();
        assert!(err.is::<BridgeTooOld>(), "{err:#}");
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge(json_reply("500 Internal Server Error", r#"{"error":"boom"}"#));
        let err = suggestion(&session("s", 1, port)).unwrap_err();
        assert!(!err.is::<BridgeTooOld>() && err.to_string().contains("500"), "{err:#}");
        bridge.join().unwrap();
    }

    #[test]
    fn model_reads_the_state_and_spots_an_old_bridge() {
        let body = r#"{"model":{"provider":"anthropic","id":"claude-opus-5-5","name":"Claude Opus 5.5"},"thinking":"high","levels":["off","low","medium","high","xhigh","max"],"models":[{"provider":"anthropic","id":"claude-opus-5-5","name":"Claude Opus 5.5"},{"provider":"openai-codex","id":"gpt-6-luna","name":"GPT-6 Luna"}]}"#;
        let (port, bridge) = fake_bridge(json_reply("200 OK", body));
        let state = model(&session("s", 1, port)).unwrap();
        assert!(bridge.join().unwrap().starts_with("GET /v1/model HTTP/1.1\r\n"));
        let opus = ModelRef { provider: "anthropic".into(), id: "claude-opus-5-5".into(), name: "Claude Opus 5.5".into() };
        assert_eq!(state.model.as_ref(), Some(&opus));
        assert_eq!(state.thinking, "high");
        assert_eq!(state.levels, ["off", "low", "medium", "high", "xhigh", "max"]);
        assert_eq!(state.models.len(), 2);
        assert_eq!(state.models[1].id, "gpt-6-luna");

        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"model":null,"thinking":"off","levels":["off"],"models":[]}"#));
        assert!(model(&session("s", 1, port)).unwrap().model.is_none());
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge(json_reply("404 Not Found", r#"{"error":"not found"}"#));
        assert!(model(&session("s", 1, port)).unwrap_err().is::<BridgeTooOld>());
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge(json_reply("200 OK", "not json"));
        assert!(model(&session("s", 1, port)).is_err());
        bridge.join().unwrap();
    }

    #[test]
    fn set_model_posts_the_change_and_reads_the_new_state() {
        let sonnet = ModelRef { provider: "anthropic".into(), id: "claude-sonnet-5-5".into(), name: "Claude Sonnet 5.5".into() };
        let reply = r#"{"model":{"provider":"anthropic","id":"claude-sonnet-5-5","name":"Claude Sonnet 5.5"},"thinking":"high","levels":["off","low","medium","high"]}"#;
        let (port, bridge) = fake_bridge(json_reply("200 OK", reply));
        let state = set_model(&session("s", 1, port), Some(&sonnet), Some("xhigh")).unwrap();
        let req = bridge.join().unwrap();
        assert!(req.starts_with("POST /v1/model HTTP/1.1\r\n"));
        assert_eq!(
            request_body(&req),
            serde_json::json!({ "provider": "anthropic", "id": "claude-sonnet-5-5", "thinking": "xhigh" })
        );
        // omp clamped the level; the reply says what it became. A POST reply lists no models.
        assert_eq!((state.model, state.thinking.as_str(), state.models.len()), (Some(sonnet.clone()), "high", 0));

        let (port, bridge) = fake_bridge(json_reply("200 OK", reply));
        set_model(&session("s", 1, port), None, Some("off")).unwrap();
        assert_eq!(request_body(&bridge.join().unwrap()), serde_json::json!({ "thinking": "off" }));

        let (port, bridge) = fake_bridge(json_reply("200 OK", reply));
        set_model(&session("s", 1, port), Some(&sonnet), None).unwrap();
        assert_eq!(request_body(&bridge.join().unwrap()), serde_json::json!({ "provider": "anthropic", "id": "claude-sonnet-5-5" }));

        let (port, bridge) = fake_bridge(json_reply("404 Not Found", r#"{"error":"not found"}"#));
        assert!(set_model(&session("s", 1, port), None, Some("high")).unwrap_err().is::<BridgeTooOld>());
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge(json_reply("422 Unprocessable Entity", r#"{"error":"no API key for openai/gpt-6"}"#));
        let err = set_model(&session("s", 1, port), Some(&sonnet), None).unwrap_err();
        assert!(!err.is::<BridgeTooOld>() && err.to_string().contains("no API key"), "{err:#}");
        bridge.join().unwrap();
    }

    #[test]
    fn answers_ask() {
        let answers = vec![
            AskAnswer { id: "q1".into(), selected: vec!["A".into(), "B".into()], custom: None },
            AskAnswer { id: "q2".into(), selected: vec![], custom: Some("my own".into()) },
        ];
        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"ok":true}"#));
        assert!(answer_ask(&session("s", 1, port), "c1", &answers).unwrap());
        let req = bridge.join().unwrap();
        assert!(req.starts_with("POST /v1/ask/answer HTTP/1.1\r\n"));
        assert_eq!(
            request_body(&req),
            serde_json::json!({ "callId": "c1", "answers": [
                { "id": "q1", "selected": ["A", "B"] },
                { "id": "q2", "selected": [], "custom": "my own" },
            ] })
        );

        let (port, bridge) = fake_bridge(json_reply("409 Conflict", r#"{"error":"not open"}"#));
        assert!(!answer_ask(&session("s", 1, port), "c1", &answers).unwrap());
        bridge.join().unwrap();

        let (port, bridge) = fake_bridge(json_reply("400 Bad Request", r#"{"error":"unknown label"}"#));
        let err = answer_ask(&session("s", 1, port), "c1", &answers).unwrap_err().to_string();
        assert!(err.contains("400") && err.contains("unknown label"), "{err}");
        bridge.join().unwrap();
    }

    #[test]
    fn answers_plan_review() {
        let (port, bridge) = fake_bridge(json_reply("200 OK", r#"{"ok":true}"#));
        assert!(answer_plan_review(&session("s", 1, port), "r1", "refine", Some("smaller steps")).unwrap());
        let req = bridge.join().unwrap();
        assert!(req.starts_with("POST /v1/plan-review/answer HTTP/1.1\r\n"));
        assert_eq!(
            request_body(&req),
            serde_json::json!({ "reviewId": "r1", "choice": "refine", "feedback": "smaller steps" })
        );

        let (port, bridge) = fake_bridge(json_reply("409 Conflict", "{}"));
        assert!(!answer_plan_review(&session("s", 1, port), "r1", "execute", None).unwrap());
        assert_eq!(request_body(&bridge.join().unwrap()), serde_json::json!({ "reviewId": "r1", "choice": "execute" }));
    }

    /// `body` as a chunked body cut into 7-byte chunks (no last chunk).
    fn chunked(body: &str) -> String {
        let mut out = String::new();
        for piece in body.as_bytes().chunks(7) {
            out.push_str(&format!("{:x}\r\n{}\r\n", piece.len(), std::str::from_utf8(piece).unwrap()));
        }
        out
    }

    const EVENTS: &str = ": keepalive\n\nevent: state\ndata: {\"state\":\"working\"}\n\nevent: ask_open\ndata: {\"callId\":\"c1\",\"questions\":[{\"id\":\"q1\",\"question\":\"Which?\",\"options\":[\"A\",\"B\"],\"multi\":false}]}\n\nevent: session\ndata: {}\n\nevent: turn_end\ndata: {}\n\n";
    const SSE_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";

    #[test]
    fn stream_events_reads_a_chunked_stream() {
        let (port, bridge) = fake_bridge(format!("{SSE_HEAD}{}0\r\n\r\n", chunked(EVENTS)));
        let mut connected = false;
        let mut got = Vec::new();
        stream_events(&session("s", 1, port), &Flag::default(), &mut connected, &mut |n, d| {
            got.push(pair(n, d));
            true
        })
        .unwrap();
        assert!(connected);
        let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["state", "ask_open", "session", "turn_end"]);
        let req = bridge.join().unwrap();
        assert!(req.starts_with("GET /v1/events HTTP/1.1\r\n"));
        assert!(req.contains(&format!("\r\nHost: 127.0.0.1:{port}\r\n")));
        assert!(req.contains(&format!("\r\nAuthorization: Bearer {TOKEN}\r\n")));
        assert!(req.contains("\r\nAccept: text/event-stream\r\n"));

        let (port, bridge) = fake_bridge("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
        let mut connected = false;
        assert!(stream_events(&session("s", 1, port), &Flag::default(), &mut connected, &mut |_, _| true).is_err());
        assert!(!connected);
        bridge.join().unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("roger-omp-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_session_file(dir: &Path, port: u16) -> PathBuf {
        let pid = std::process::id();
        let path = dir.join(format!("{pid}-{port}.json"));
        let text = format!(
            r#"{{"protocol":1,"port":{port},"token":"{TOKEN}","pid":{pid},"sessionId":"s-1","cwd":"C:\\code\\pm2","folder":"pm2","title":null,"started":1}}"#
        );
        std::fs::write(&path, text).unwrap();
        path
    }

    /// A fake bridge that answers one `GET /v1/events` with `EVENTS` and keeps the stream open.
    /// The receiver gets the request, then "closed" once the client hangs up ("timeout" after 20 s).
    fn fake_event_bridge() -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while find(&buf, b"\r\n\r\n").is_none() {
                let n = conn.read(&mut chunk).unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&chunk[..n]);
            }
            tx.send(String::from_utf8(buf).unwrap()).unwrap();
            conn.write_all(format!("{SSE_HEAD}{}", chunked(EVENTS)).as_bytes()).unwrap();
            let end = match conn.read(&mut chunk) {
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => "timeout",
                _ => "closed",
            };
            let _ = tx.send(end.to_string());
        });
        (port, rx)
    }

    const WAIT: Duration = Duration::from_secs(10);

    #[test]
    fn watcher_follows_events_and_stops_quickly() {
        let dir = temp_dir("follow");
        let (port, server) = fake_event_bridge();
        write_session_file(&dir, port);
        let (tx, rx) = mpsc::channel();
        let watcher = Watcher::start_in(dir.clone(), tx);

        let req = server.recv_timeout(WAIT).unwrap();
        assert!(req.starts_with("GET /v1/events HTTP/1.1\r\n"));
        assert!(matches!(
            rx.recv_timeout(WAIT).unwrap(),
            BridgeEvent::State { session_id, folder, state } if session_id == "s-1" && folder == "pm2" && state == "working"
        ));
        assert!(matches!(rx.recv_timeout(WAIT).unwrap(), BridgeEvent::AskOpen { ask, .. } if ask.call_id == "c1"));
        assert!(matches!(rx.recv_timeout(WAIT).unwrap(), BridgeEvent::TurnEnd { session_id, .. } if session_id == "s-1"));

        let t = Instant::now();
        watcher.stop();
        assert!(t.elapsed() < Duration::from_secs(1), "stop took {:?}", t.elapsed());
        assert_eq!(server.recv_timeout(WAIT).unwrap(), "closed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_ends_the_reader_when_the_file_goes() {
        let dir = temp_dir("gone");
        let (port, server) = fake_event_bridge();
        let file = write_session_file(&dir, port);
        let (tx, rx) = mpsc::channel();
        let watcher = Watcher::start_in(dir.clone(), tx);

        server.recv_timeout(WAIT).unwrap();
        rx.recv_timeout(WAIT).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(server.recv_timeout(WAIT).unwrap(), "closed");
        watcher.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The status and reason of a [`BridgeRefused`] error (panics on any other error).
    fn refused(err: anyhow::Error) -> (u16, String) {
        let r = err.downcast_ref::<BridgeRefused>().unwrap_or_else(|| panic!("not refused: {err:#}"));
        (r.status, r.message.clone())
    }

    /// Runs `f` against a fake bridge answering `reply`; returns its result and the request line + body.
    fn exchange<T>(reply: String, f: impl FnOnce(&Session) -> T) -> (T, String, Option<serde_json::Value>) {
        let (port, bridge) = fake_bridge(reply);
        let out = f(&session("s", 1, port));
        let req = bridge.join().unwrap();
        let line = req.lines().next().unwrap_or_default().to_string();
        let body = &req[req.find("\r\n\r\n").unwrap() + 4..];
        (out, line, (!body.is_empty()).then(|| serde_json::from_str(body).unwrap()))
    }

    #[test]
    fn session_state_reads_every_part_and_spots_an_old_bridge() {
        let body = r#"{"name":"voice work","context":{"tokens":12000,"window":200000,"percent":6},"cost":0.42,
            "modes":{"plan":"active","vibe":"inactive","goal":"paused","loop":"inactive","objective":"ship it"},
            "fast":true,"toolsExpanded":false,"jobs":[{"id":"bg-1","label":"cargo test","status":"running"}],"queued":true}"#;
        let (state, line, sent) = exchange(json_reply("200 OK", body), session_state);
        assert_eq!(line, "GET /v1/session HTTP/1.1");
        assert_eq!(sent, None);
        let state = state.unwrap();
        assert_eq!(state.name.as_deref(), Some("voice work"));
        assert_eq!(state.context, Some(ContextUsage { tokens: 12000, window: 200000, percent: 6.0 }));
        assert_eq!(state.cost, Some(0.42));
        let modes = state.modes.unwrap();
        assert_eq!((modes.plan, modes.goal, modes.loop_mode), (ModeStatus::Active, ModeStatus::Paused, ModeStatus::Inactive));
        assert_eq!(modes.objective.as_deref(), Some("ship it"));
        assert_eq!((state.fast, state.tools_expanded, state.queued), (Some(true), Some(false), true));
        assert_eq!(state.jobs, [Job { id: "bg-1".into(), label: "cargo test".into(), status: "running".into() }]);

        // Outside the TUI: nulls.
        let none = r#"{"name":null,"context":null,"cost":null,"modes":null,"fast":null,"toolsExpanded":null,"jobs":[],"queued":false}"#;
        assert_eq!(exchange(json_reply("200 OK", none), session_state).0.unwrap(), SessionState::default());

        let (err, ..) = exchange(json_reply("404 Not Found", r#"{"error":"not found"}"#), session_state);
        assert!(err.unwrap_err().is::<BridgeTooOld>());
    }

    #[test]
    fn set_session_sends_only_the_given_parts() {
        let change = SessionChange { name: Some("voice-test".into()), fast: Some(false), ..Default::default() };
        let (state, line, sent) = exchange(json_reply("200 OK", r#"{"name":"voice-test","fast":false}"#), |s| set_session(s, &change));
        assert_eq!(line, "POST /v1/session HTTP/1.1");
        assert_eq!(sent, Some(serde_json::json!({ "name": "voice-test", "fast": false })));
        assert_eq!(state.unwrap().name.as_deref(), Some("voice-test"));

        let change = SessionChange { tools_expanded: Some(true), theme: Some("light".into()), ..Default::default() };
        let (err, _, sent) = exchange(json_reply("422 Unprocessable Entity", r#"{"error":"this model has no fast mode"}"#), |s| set_session(s, &change));
        assert_eq!(sent, Some(serde_json::json!({ "toolsExpanded": true, "theme": "light" })));
        assert_eq!(refused(err.unwrap_err()), (422, "this model has no fast mode".into()));
    }

    #[test]
    fn set_mode_sends_the_request_and_reads_the_modes() {
        let request = ModeRequest { mode: Mode::Goal, action: ModeAction::Enter, objective: Some("ship it".into()), prompt: None };
        let reply = r#"{"modes":{"plan":"inactive","vibe":"inactive","goal":"active","loop":"someday","objective":"ship it"}}"#;
        let (modes, line, sent) = exchange(json_reply("200 OK", reply), |s| set_mode(s, &request));
        assert_eq!(line, "POST /v1/mode HTTP/1.1");
        assert_eq!(sent, Some(serde_json::json!({ "mode": "goal", "action": "enter", "objective": "ship it" })));
        let modes = modes.unwrap();
        // A status this client doesn't know reads as inactive.
        assert_eq!((modes.goal, modes.loop_mode), (ModeStatus::Active, ModeStatus::Inactive));

        let request = ModeRequest { mode: Mode::Loop, action: ModeAction::Exit, objective: None, prompt: None };
        let (err, _, sent) = exchange(json_reply("409 Conflict", r#"{"error":"Exit plan mode first."}"#), |s| set_mode(s, &request));
        assert_eq!(sent, Some(serde_json::json!({ "mode": "loop", "action": "exit" })));
        assert_eq!(refused(err.unwrap_err()), (409, "Exit plan mode first.".into()));
    }

    #[test]
    fn compact_sends_the_focus_and_reports_refusals() {
        let (out, line, sent) = exchange(json_reply("200 OK", r#"{"started":true}"#), |s| compact(s, Some("keep the plan")));
        out.unwrap();
        assert_eq!(line, "POST /v1/compact HTTP/1.1");
        assert_eq!(sent, Some(serde_json::json!({ "focus": "keep the plan" })));
        let (err, _, sent) = exchange(json_reply("409 Conflict", r#"{"error":"Nothing to compact (session too small)"}"#), |s| compact(s, None));
        assert_eq!(sent, Some(serde_json::json!({})));
        assert_eq!(refused(err.unwrap_err()), (409, "Nothing to compact (session too small)".into()));
    }

    #[test]
    fn btw_asks_and_reads_the_side_answer() {
        let (text, line, sent) = exchange(json_reply("200 OK", r#"{"text":"Four."}"#), |s| btw(s, "what is 2+2?"));
        assert_eq!(text.unwrap(), "Four.");
        assert_eq!(line, "POST /v1/btw HTTP/1.1");
        assert_eq!(sent, Some(serde_json::json!({ "text": "what is 2+2?" })));
        let (err, ..) = exchange(json_reply("504 Gateway Timeout", r#"{"error":"no answer within 120 s"}"#), |s| btw(s, "slow?"));
        let err = err.unwrap_err();
        assert!(!err.is::<BridgeRefused>() && err.to_string().contains("504"), "{err:#}");
    }

    #[test]
    fn composer_reads_and_edits_the_input_box() {
        let (state, line, _) = exchange(json_reply("200 OK", r#"{"text":"half","images":1}"#), composer);
        assert_eq!(line, "GET /v1/composer HTTP/1.1");
        assert_eq!(state.unwrap(), Composer { text: "half".into(), images: 1 });

        let cases = [
            (ComposerAction::Set("fix it"), serde_json::json!({ "action": "set", "text": "fix it" })),
            (ComposerAction::Append(" now"), serde_json::json!({ "action": "append", "text": " now" })),
            (ComposerAction::Clear, serde_json::json!({ "action": "clear" })),
            (ComposerAction::Send, serde_json::json!({ "action": "send" })),
        ];
        for (action, want) in cases {
            let (text, line, sent) = exchange(json_reply("200 OK", r#"{"text":"after"}"#), |s| edit_composer(s, action));
            assert_eq!(text.unwrap(), "after");
            assert_eq!(line, "POST /v1/composer HTTP/1.1");
            assert_eq!(sent, Some(want));
        }
        let (err, ..) = exchange(json_reply("409 Conflict", r#"{"error":"the input box is empty"}"#), |s| edit_composer(s, ComposerAction::Send));
        assert_eq!(refused(err.unwrap_err()), (409, "the input box is empty".into()));
        let (err, ..) = exchange(json_reply("422 Unprocessable Entity", "no box"), composer);
        assert_eq!(refused(err.unwrap_err()), (422, "no box".into()));
    }

    #[test]
    fn run_command_posts_the_text_and_keeps_the_draft_reason() {
        let (out, line, sent) = exchange(json_reply("200 OK", r#"{"ok":true}"#), |s| run_command(s, "/rename voice-test"));
        out.unwrap();
        assert_eq!(line, "POST /v1/command HTTP/1.1");
        assert_eq!(sent, Some(serde_json::json!({ "text": "/rename voice-test" })));
        let (err, ..) = exchange(json_reply("409 Conflict", r#"{"error":"the input box isn't empty"}"#), |s| run_command(s, "/context"));
        assert_eq!(refused(err.unwrap_err()), (409, "the input box isn't empty".into()));
        let (err, ..) = exchange(json_reply("404 Not Found", r#"{"error":"not found"}"#), |s| run_command(s, "/context"));
        assert!(err.unwrap_err().is::<BridgeTooOld>());
    }

    #[test]
    fn commands_lists_the_session_commands() {
        let body = r#"{"commands":[{"name":"model","description":"Switch model","source":"builtin","aliases":["models"]},{"name":"deploy","description":"Deploy","source":"file","aliases":[]}]}"#;
        let (list, line, _) = exchange(json_reply("200 OK", body), commands);
        assert_eq!(line, "GET /v1/commands HTTP/1.1");
        let list = list.unwrap();
        assert_eq!(list[0], Command { name: "model".into(), description: "Switch model".into(), source: "builtin".into(), aliases: vec!["models".into()] });
        assert_eq!(list[1].source, "file");
        let (err, ..) = exchange(json_reply("404 Not Found", "{}"), commands);
        assert!(err.unwrap_err().is::<BridgeTooOld>());
    }

    #[test]
    fn quit_and_answer_approval_post_json() {
        let (out, line, sent) = exchange(json_reply("200 OK", r#"{"ok":true}"#), quit);
        out.unwrap();
        assert_eq!((line.as_str(), sent), ("POST /v1/quit HTTP/1.1", Some(serde_json::json!({}))));

        let (out, line, sent) = exchange(json_reply("200 OK", r#"{"ok":true}"#), |s| answer_approval(s, "tc-1", true));
        out.unwrap();
        assert_eq!(line, "POST /v1/approval HTTP/1.1");
        assert_eq!(sent, Some(serde_json::json!({ "toolCallId": "tc-1", "decision": "approve" })));
        let (err, _, sent) = exchange(json_reply("409 Conflict", r#"{"error":"that approval is not open"}"#), |s| answer_approval(s, "tc-2", false));
        assert_eq!(sent, Some(serde_json::json!({ "toolCallId": "tc-2", "decision": "deny" })));
        assert_eq!(refused(err.unwrap_err()), (409, "that approval is not open".into()));
    }

    #[test]
    fn ask_questions_carry_defaults_and_required() {
        let data = r#"{"callId":"c1","questions":[{"id":"db","question":"Which?","options":["A","B"],"multi":false,"defaults":["B"],"required":true},{"id":"old","question":"Old bridge?","options":[],"multi":false}]}"#;
        let Some(BridgeEvent::AskOpen { ask, .. }) = map_event("ask_open", data, "s-1", "pm2") else { panic!("no ask") };
        assert_eq!((ask.questions[0].defaults.as_slice(), ask.questions[0].required), (["B".to_string()].as_slice(), true));
        // An older bridge sends neither: nothing preselected, nothing required.
        assert!(ask.questions[1].defaults.is_empty() && !ask.questions[1].required);
    }

    #[test]
    fn screen_reads_the_focus_and_overlays() {
        let body = r#"{"focus":{"kind":"select","title":"Select model","items":[{"label":"Claude Haiku 4.5","description":"anthropic","selected":true},{"label":"Claude Sonnet 4.6"}],"index":0,"text":"cla","component":"ModelSelectorComponent"},
            "overlays":[{"kind":"panel","component":"HotkeysComponent","lines":["Ctrl+C  interrupt"]}],"hint":"Enter select · Esc cancel"}"#;
        let (screen_now, line, sent) = exchange(json_reply("200 OK", body), screen);
        assert_eq!((line.as_str(), sent), ("GET /v1/screen HTTP/1.1", None));
        let s = screen_now.unwrap();
        let focus = s.focus.unwrap();
        assert_eq!((focus.kind, focus.title.as_deref(), focus.index, focus.text.as_deref()), (ScreenKind::Select, Some("Select model"), Some(0), Some("cla")));
        let items = focus.items.unwrap();
        assert_eq!(items[0], ScreenItem { label: "Claude Haiku 4.5".into(), description: Some("anthropic".into()), selected: true });
        assert_eq!(items[1], ScreenItem { label: "Claude Sonnet 4.6".into(), description: None, selected: false });
        assert_eq!((s.overlays[0].kind, s.overlays[0].lines.as_deref()), (ScreenKind::Panel, Some(["Ctrl+C  interrupt".to_string()].as_slice())));
        assert_eq!(s.hint.as_deref(), Some("Enter select · Esc cancel"));

        // Nothing focused; a kind this client doesn't know reads as other.
        let (s, ..) = exchange(json_reply("200 OK", r#"{"focus":null,"overlays":[{"kind":"wizard","title":"x"}]}"#), screen);
        let s = s.unwrap();
        assert!(s.focus.is_none() && s.overlays[0].kind == ScreenKind::Other);

        let (err, ..) = exchange(json_reply("404 Not Found", r#"{"error":"not found"}"#), screen);
        assert!(err.unwrap_err().is::<BridgeTooOld>());
        let (err, ..) = exchange(json_reply("422 Unprocessable Entity", r#"{"error":"this session has no interactive TUI"}"#), screen);
        assert_eq!(refused(err.unwrap_err()), (422, "this session has no interactive TUI".into()));
    }

    #[test]
    fn operate_screen_posts_each_action() {
        let cases = [
            (ScreenAction::Up, serde_json::json!({ "action": "up" })),
            (ScreenAction::Down, serde_json::json!({ "action": "down" })),
            (ScreenAction::PageUp, serde_json::json!({ "action": "pageUp" })),
            (ScreenAction::PageDown, serde_json::json!({ "action": "pageDown" })),
            (ScreenAction::Select, serde_json::json!({ "action": "select" })),
            (ScreenAction::SelectIndex(3), serde_json::json!({ "action": "select", "index": 3 })),
            (ScreenAction::SelectLabel("sonnet"), serde_json::json!({ "action": "select", "label": "sonnet" })),
            (ScreenAction::Enter, serde_json::json!({ "action": "enter" })),
            (ScreenAction::Escape, serde_json::json!({ "action": "escape" })),
            (ScreenAction::Tab, serde_json::json!({ "action": "tab" })),
            (ScreenAction::Backspace, serde_json::json!({ "action": "backspace" })),
            (ScreenAction::Type("son"), serde_json::json!({ "action": "type", "text": "son" })),
            (
                ScreenAction::Choose { index: 2, label: "Delete" },
                serde_json::json!({ "action": "select", "index": 2, "expect": { "index": 2, "label": "Delete" } }),
            ),
        ];
        for (action, want) in cases {
            let (after, line, sent) = exchange(json_reply("200 OK", r#"{"focus":{"kind":"editor","text":""},"overlays":[]}"#), |s| operate_screen(s, action));
            assert_eq!(after.unwrap().focus.unwrap().kind, ScreenKind::Editor);
            assert_eq!((line.as_str(), sent), ("POST /v1/screen HTTP/1.1", Some(want)));
        }
        let (err, ..) = exchange(json_reply("409 Conflict", r#"{"error":"the input box holds a draft; use the composer endpoints"}"#), |s| operate_screen(s, ScreenAction::Enter));
        assert_eq!(refused(err.unwrap_err()), (409, "the input box holds a draft; use the composer endpoints".into()));
        let (err, ..) = exchange(json_reply("400 Bad Request", r#"{"error":"no item matches \"gpt\"; close ones: GPT-5, GPT-5 mini"}"#), |s| operate_screen(s, ScreenAction::SelectLabel("gpt")));
        assert_eq!(refused(err.unwrap_err()).0, 400);
        let (err, ..) = exchange(json_reply("404 Not Found", "{}"), |s| operate_screen(s, ScreenAction::Escape));
        assert!(err.unwrap_err().is::<BridgeTooOld>());
    }

    #[test]
    fn resolve_row_asks_which_row_without_choosing() {
        let (row, line, sent) = exchange(json_reply("200 OK", r#"{"index":1,"label":"Delete session","description":"proj"}"#), |s| {
            resolve_row(s, ScreenAction::SelectLabel("delete"))
        });
        assert_eq!(row.unwrap(), ScreenRow { index: 1, label: "Delete session".into(), description: Some("proj".into()) });
        assert_eq!((line.as_str(), sent), ("POST /v1/screen HTTP/1.1", Some(serde_json::json!({ "action": "select", "label": "delete", "resolve": true }))));
        let (err, ..) = exchange(json_reply("409 Conflict", r#"{"error":"omp has a question open; answer it by voice"}"#), |s| resolve_row(s, ScreenAction::Select));
        assert_eq!(refused(err.unwrap_err()), (409, "omp has a question open; answer it by voice".into()));
    }

    #[test]
    fn queue_reads_the_waiting_prompts_and_spots_an_old_bridge() {
        let body = r#"{"items":[{"index":0,"text":"stop that","kind":"steer","images":0},{"index":1,"text":"look at this","kind":"followUp","images":2}]}"#;
        let (items, line, sent) = exchange(json_reply("200 OK", body), queue);
        assert_eq!((line.as_str(), sent), ("GET /v1/queue HTTP/1.1", None));
        assert_eq!(
            items.unwrap(),
            [
                QueuedPrompt { index: 0, text: "stop that".into(), kind: QueueKind::Steer, images: 0 },
                QueuedPrompt { index: 1, text: "look at this".into(), kind: QueueKind::FollowUp, images: 2 },
            ]
        );
        let (items, ..) = exchange(json_reply("200 OK", r#"{"items":[]}"#), queue);
        assert!(items.unwrap().is_empty());

        let (err, ..) = exchange(json_reply("404 Not Found", r#"{"error":"not found"}"#), queue);
        assert!(err.unwrap_err().is::<BridgeTooOld>());
        let reason = "this session's prompt queue can't be reached (not the interactive TUI)";
        let (err, ..) = exchange(json_reply("422 Unprocessable Entity", &format!(r#"{{"error":"{reason}"}}"#)), queue);
        assert_eq!(refused(err.unwrap_err()), (422, reason.into()));
    }

    #[test]
    fn edit_queue_removes_by_index_and_text_or_clears() {
        let after = r#"{"items":[{"index":0,"text":"commit it","kind":"followUp","images":0}]}"#;
        let (items, line, sent) = exchange(json_reply("200 OK", after), |s| edit_queue(s, QueueEdit::Remove { index: 0, text: "run the tests" }));
        assert_eq!(items.unwrap()[0].text, "commit it");
        assert_eq!(line, "POST /v1/queue HTTP/1.1");
        assert_eq!(sent, Some(serde_json::json!({ "action": "remove", "index": 0, "text": "run the tests" })));

        let (items, _, sent) = exchange(json_reply("200 OK", r#"{"items":[]}"#), |s| edit_queue(s, QueueEdit::Clear));
        assert!(items.unwrap().is_empty());
        assert_eq!(sent, Some(serde_json::json!({ "action": "clear" })));

        let (err, ..) = exchange(json_reply("409 Conflict", r#"{"error":"the queue changed"}"#), |s| edit_queue(s, QueueEdit::Remove { index: 1, text: "x" }));
        assert_eq!(refused(err.unwrap_err()), (409, "the queue changed".into()));
        let (err, ..) = exchange(json_reply("404 Not Found", "{}"), |s| edit_queue(s, QueueEdit::Clear));
        assert!(err.unwrap_err().is::<BridgeTooOld>());
    }
}

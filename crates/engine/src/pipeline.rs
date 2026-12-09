//! The listening loop: wake word → wake check → capture until the endpoint →
//! speech-to-text → router → omp or Tern; a push-to-talk press captures until its release, with
//! no wake check. Between utterances it also follows the omp sessions' events (done sound, spoken
//! questions). The wake word can interrupt our speech (barge-in), and after a spoken question
//! speech is taken as its answer for a few seconds without the wake word. Everything that
//! happens is reported as an [`Event`].
//! The models and side effects sit behind small traits so the loop can be tested with fakes.

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::apps::{self, App, Apps, Found};
use crate::capture::SAMPLE_RATE;
use crate::commands::{CommandSpec, Commands, Finished, Run, Status as CommandStatus};
use crate::dialog::{Answer, AskAnswer, Pending, PendingAsk, Question};
use crate::game;
use crate::history::{self, Entry, Latency};
use crate::interpreter::{
    self, BackgroundRequest, Call, Interpret, OmpReading, ProjectOp, ProjectPlace, QueueRequest, Scope, SettingsRequest, Step,
    UiOp, UiTarget,
};
use crate::learned::{self, Shortcut};
use crate::model_match::{self, Match};
use crate::omp::{
    self, BridgeEvent, BridgeRefused, BridgeTooOld, Composer, ComposerAction, Delivered, Mode, ModeAction, ModeRequest,
    ModeStatus, ModelRef, ModelState, Modes, Pick, QueueEdit, QueuedPrompt, Screen, ScreenAction, ScreenItem, ScreenKind,
    ScreenRow, ScreenView, Session, SessionChange, SessionState, Sessions, Status, Watcher,
};
use crate::router::{
    self, AppCommand, FontSize, FormStep, ModelChange, OmpCommand, Route, ScreenCommand, Scroll, TernCommand, TernOp, TextBox,
    Thinking,
};
use crate::settings::{
    self, Allowed, AnnounceQuestions, EditOp, Phrase, SPEECH_RATE_MAX, SPEECH_RATE_MIN, SPEECH_RATE_STEP, SettingChange,
    Settings, SettingsEdit, SettingsSection, SpeakReplies,
};
use crate::source::{Read, Source};
use crate::tern::{
    self, Block, Direction, Launch, Layout, MoveTo, Palette, PickerOp, SessionOp, Side, SplitSide, TabTo, Tern, UiAction,
    UiElement, UiState, Until, WaitOutcome,
};
use crate::tones::{self, Tone};
use crate::vad::EndReason;
use crate::{asr, kws, project, speech, tts, vad};

const RATE: usize = SAMPLE_RATE as usize;
/// Audio kept while listening: 3 s.
const RING: usize = RATE * 3;
/// Audio before the wake hit that is checked and kept: 2.0 s.
const WAKE_WINDOW: usize = RATE * 2;
/// Audio kept before the first and after the last speech when a capture is trimmed for
/// speech-to-text: 400 ms (best of 200–1000 ms on the synthetic sets).
const SPEECH_PAD: usize = RATE * 2 / 5;
/// With `privacy.saveWakeAudio`: audio kept while listening, and saved for an accepted wake: 10 s.
const WAKE_AUDIO: usize = RATE * 10;
/// Capture also ends this long after `max_utterance` by the wall clock, in case the mic stops
/// delivering audio (the endpointer only advances on samples).
const CAPTURE_SLACK: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_millis(100);
/// Wake detection stays off this long after a tone or spoken reply ends.
const ECHO_TAIL: Duration = Duration::from_millis(250);
/// How often a wait for our speech to end looks.
const SPEECH_POLL: Duration = Duration::from_millis(20);
/// A spoken "yes"/"no" reply: at most 6 s, and given up after 5 s without speech.
const REPLY_MAX: usize = RATE * 6;
const REPLY_NO_SPEECH: usize = RATE * 5;
const CLOSED: &str = "That question is already closed";
const APPROVAL_CLOSED: &str = "That approval is already closed";
const PLAN_CLOSED: &str = "That plan review is already closed";
/// Said for a yes, or "approve …" with more words, while a tool approval waits.
const APPROVE_HOW: &str = "Say approve it, or deny it";
/// The reason a steer prompt gives when "deny" comes without one.
const DEFAULT_DENY: &str = "denied by voice";
/// Said once the answers to an ask with several questions went out.
const SENT: &str = "Sent";
const NOTHING_TO_READ: &str = "Nothing to read";
const SPEECH_OFF: &str = "Spoken replies are off in Settings";
const READ_FAILED: &str = "Couldn't read the reply aloud";
const NO_SUGGESTION: &str = "No suggestion";
const OLD_BRIDGE: &str = "Restart that omp session to send suggestions";
const OLD_BRIDGE_READ: &str = "Restart that omp session to hear its suggestions";
const OLD_BRIDGE_MODEL: &str = "Restart that omp session to change its model";
/// Said after a model change that couldn't be made.
const UNCHANGED: &str = "Nothing changed.";
const NO_SESSIONS: &str = "No omp sessions";
/// Said after a summary: "read it all" then reads the reply whole.
const READ_ALL_HINT: &str = "Say read it all for the whole reply.";
/// How long the interpreter may take to summarize a reply before two of its own sentences are
/// read instead.
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(8);
/// Longest reply the interpreter is given to summarize.
const SUMMARY_SOURCE_CHARS: usize = 6000;
/// Longest spoken summary.
const SUMMARY_CHARS: usize = speech::MAX_CHARS;
/// Most history entries `read_history` looks through for the kinds asked for.
const HISTORY_SCAN: usize = 500;
const TERN_OFF: &str = "Terminal commands are off in Settings";
const NOT_CONFIRMED: &str = "Not run: they didn't say yes.";
const NOT_CLOSED: &str = "Not closed: they didn't say yes.";
const DRY_RUN: &str = "Dry run: nothing was done.";
/// Longest last reply `read_session` passes to the interpreter.
const SESSION_REPLY_CHARS: usize = 2000;
/// Longest last reply `read_state` gives per omp session.
const STATE_REPLY_CHARS: usize = 600;
/// Longest screen text `read_screen` passes to the interpreter.
const SCREEN_CHARS: usize = 3000;
/// Audio before a push-to-talk press that is kept: 300 ms.
const PRE_ROLL: usize = RATE * 3 / 10;
/// The history `wakeWord` of a push-to-talk utterance.
const PUSH_TO_TALK: &str = "push-to-talk";
/// The history `wakeWord` of an answer said without the wake word after a spoken question.
const FOLLOW_UP: &str = "follow-up";
/// "not that" forgets the shortcut just used: as the next utterance, within a minute of its end.
const UNDO_WINDOW: Duration = Duration::from_secs(60);
const FORGOT: &str = "Forgot that shortcut";
/// Said when game mode refuses a Tern verb that may bring Tern to the front.
const NOT_IN_GAME: &str = "Not during a game";
const STOPPED_WAITING: &str = "Stopped waiting";
/// "read the last error" reads at most this many lines naming an error.
const ERROR_LINES: usize = 5;
/// Said when a tool or phrase that waits for a spoken "yes" didn't get one.
const NOT_DONE: &str = "Not done: they didn't say yes.";
/// Said after "go to sleep".
const ASLEEP: &str = "Going to sleep. Say wake up when you need me.";
const AWAKE: &str = "I'm awake";
const NOTHING_TO_REPEAT: &str = "Nothing to repeat";
/// The "yes" before commands run without one.
const CONFIRM_RUN_OFF: &str = "Run terminal commands without asking first?";
/// Said when the settings window is asked for outside the tray app (`roger listen`).
const NOT_IN_APP: &str = "The settings window only opens in the tray app";
/// What restarting an omp session with an old bridge makes possible for the screen phrases.
const UI_RESTART: &str = "use its screen by voice";
/// Said when what a "yes" was for is no longer there to act on.
const CHANGED: &str = "it changed; say it again";
/// How far a spoken name of a Tern button may be from the real one, per character of it (as
/// the wake check).
const UI_NAME_DISTANCE: f64 = 0.34;
/// `open_app` before the first app index is built.
const STILL_FINDING_APPS: &str = "Still finding your apps; try again in a moment.";
/// `run_command` and `background_commands` with `interpreter.commands` off.
const COMMANDS_OFF: &str = "Running commands on this PC is off in Settings (interpreter.commands).";

/// Wake word spotting ([`kws::Spotter`]).
pub trait Spot {
    fn accept(&mut self, samples: &[f32]) -> Option<String>;
    fn reset(&mut self);
}

/// Endpointing ([`vad::Endpointer`]).
pub trait Endpointing {
    fn push(&mut self, samples: &[f32]) -> Option<EndReason>;
    fn reset(&mut self);
    /// Whether any speech was heard since the last reset.
    fn heard_speech(&self) -> bool;
    /// After a `Silence` end, listens on ([`vad::Endpointer::resume`]).
    fn resume(&mut self);
    /// Where speech is in `samples`, as sample ranges in order ([`vad::Endpointer::speech`]);
    /// the endpointing state is left as it is.
    fn speech(&mut self, samples: &[f32]) -> Vec<Range<usize>>;
}

/// Speech-to-text ([`asr::Transcriber`]).
pub trait Transcribe {
    /// Transcribes `samples` with `hotwords` added to the configured ones for this audio only.
    fn transcribe_with(&mut self, samples: &[f32], hotwords: &[&str]) -> Result<String>;
    /// Transcribes a command with its `live` hotwords added, boosted less than the others
    /// ([`asr::Transcriber::transcribe_live`]).
    fn transcribe_live(&mut self, samples: &[f32], live: &[&str]) -> Result<String>;
    fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
        self.transcribe_with(samples, &[])
    }
    /// Which model made the last `transcribe_live` transcript, and the one that failed for it
    /// ([`crate::stt::Commands`]); taken once. `None`: only Parakeet transcribes.
    fn used(&mut self) -> Option<SttUsed> {
        None
    }
}

/// What transcribed a command ([`Transcribe::used`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SttUsed {
    /// The model whose transcript was used: `parakeet` or a custom model's id.
    pub model: String,
    /// The custom model that failed or took too long (Parakeet's transcript was used).
    pub fallback: Option<String>,
    /// The notice to show for it: the first failure of a streak only.
    pub notice: Option<String>,
}

/// Where audio comes from ([`Source`]).
pub trait Feed {
    fn read(&mut self, timeout: Duration) -> Result<Read>;
}

/// Everything the loop does to the outside world.
pub trait Effects {
    /// Plays a tone; returns how long it sounds (zero if it doesn't).
    fn tone(&mut self, t: Tone) -> Duration;
    /// Starts speaking `text`; returns how long it lasts (zero if nothing is spoken): exact for a
    /// Windows voice, an estimate for a neural one (`speaking` says when it really ends).
    fn speak(&mut self, text: &str) -> Duration;
    /// Like `speak`, with text cut to `max_chars` instead of 300 ("read that").
    fn speak_up_to(&mut self, text: &str, max_chars: usize) -> Duration;
    /// Stops any tone or speech still playing.
    fn stop_sound(&mut self);
    /// Whether our speech is still playing ([`speech::speaking`]).
    fn speaking(&mut self) -> bool;
    /// Every voice of every speech model ([`tts::voices`]).
    fn voices(&mut self) -> Vec<tts::Voice>;
    /// Picks the voice spoken replies are in ([`tts::set_voice`]).
    fn set_voice(&mut self, model: &str, voice: &str) -> Result<()>;
    /// What speaks now, the neural model being loaded and why the last load failed.
    fn voice_state(&mut self) -> VoiceState;
    /// Starts downloading neural speech model `model` ([`tts::download`]) on a thread of its
    /// own; its end comes back from `voice_downloads`.
    fn start_voice_download(&mut self, model: &str);
    /// The speech model downloads that ended since the last call: the model, and why it failed.
    fn voice_downloads(&mut self) -> Vec<VoiceDownload>;
    fn record(&mut self, e: &Entry) -> Result<()>;
    /// Saves the audio of history entry `id` (`privacy.saveWakeAudio`); returns the file.
    fn save_audio(&mut self, id: &str, samples: &[f32]) -> Result<PathBuf>;
    /// Up to `limit` history entries (as written), newest first.
    fn history(&mut self, limit: usize) -> Vec<Value>;
    /// The omp sessions: live ones, and running ones whose bridge didn't answer.
    fn sessions(&mut self) -> Sessions;
    /// `mode`: "auto", "steer" or "followUp".
    fn send(&mut self, s: &Session, text: &str, mode: &str) -> Result<Delivered>;
    fn abort(&mut self, s: &Session) -> Result<()>;
    /// The text of the last assistant message in `s`; `None` if there is none.
    fn last(&mut self, s: &Session) -> Result<Option<String>>;
    /// omp's composer prediction in `s` as shown; `None` if none is shown. An error that is
    /// [`omp::BridgeTooOld`] when its bridge predates suggestions.
    fn suggestion(&mut self, s: &Session) -> Result<Option<String>>;
    /// The model and thinking level of `s` and the models it can switch to. An error that is
    /// [`omp::BridgeTooOld`] when its bridge predates model changes.
    fn model(&mut self, s: &Session) -> Result<ModelState>;
    /// Switches `s` to `model`, then sets its `thinking` level; the state after. Errors as
    /// `model`.
    fn set_model(&mut self, s: &Session, model: Option<&ModelRef>, thinking: Option<&str>) -> Result<ModelState>;
    /// False if that ask is no longer open.
    fn answer_ask(&mut self, s: &Session, call_id: &str, answers: &[AskAnswer]) -> Result<bool>;
    /// False if that plan review is no longer open.
    fn answer_plan(
        &mut self,
        s: &Session,
        review_id: &str,
        choice: &str,
        feedback: Option<&str>,
    ) -> Result<bool>;
    /// Approves (once) or denies the tool call waiting for approval in `s`.
    fn answer_approval(&mut self, s: &Session, tool_call_id: &str, approve: bool) -> Result<()>;
    /// The name, context use, cost, modes, fast mode, tool output and jobs of `s`.
    fn session_state(&mut self, s: &Session) -> Result<SessionState>;
    /// Renames `s`, turns fast mode on or off, or expands or collapses its tool output.
    fn set_session(&mut self, s: &Session, change: &SessionChange) -> Result<SessionState>;
    /// Plan, vibe, loop or goal mode of `s`; the modes after.
    fn set_mode(&mut self, s: &Session, request: &ModeRequest) -> Result<Modes>;
    /// Starts compacting `s`.
    fn compact(&mut self, s: &Session, focus: Option<&str>) -> Result<()>;
    /// Asks `s` a side question (omp's `/btw`) on a thread of its own: the answer can take two
    /// minutes. It comes back from `side_answers` with `entry`.
    fn start_side_question(&mut self, entry: Entry, s: &Session, text: &str);
    /// The side questions answered (or failed) since the last call.
    fn side_answers(&mut self) -> Vec<SideAnswer>;
    /// The input box ("the text box") of `s`.
    fn composer(&mut self, s: &Session) -> Result<Composer>;
    /// Sets, appends to, clears or sends the input box of `s`; the text after.
    fn edit_composer(&mut self, s: &Session, action: ComposerAction<'_>) -> Result<String>;
    /// The slash commands `s` takes.
    fn commands(&mut self, s: &Session) -> Result<Vec<omp::Command>>;
    /// Runs `text` ("/name args") in `s` as its Enter key would.
    fn run_command(&mut self, s: &Session, text: &str) -> Result<()>;
    /// Ends `s`.
    fn quit(&mut self, s: &Session) -> Result<()>;
    /// The prompts waiting in `s` ([`omp::queue`]).
    fn queue(&mut self, s: &Session) -> Result<Vec<QueuedPrompt>>;
    /// Takes one or all of them out ([`omp::edit_queue`]); the queue after.
    fn edit_queue(&mut self, s: &Session, edit: QueueEdit<'_>) -> Result<Vec<QueuedPrompt>>;
    /// A read-only look into the project in `folder` ([`project::Project`]): `{root, <action>:
    /// result}`.
    fn inspect_project(&mut self, folder: &Path, op: &ProjectOp) -> Result<Value>;
    /// The project in `folder`'s words for speech-to-text ([`project::vocabulary`]); none when
    /// they aren't ready.
    fn vocabulary(&mut self, folder: &Path) -> Vec<String>;
    /// The voices as said ([`tts::voice_words`]), for the live hotwords.
    fn voice_words(&mut self) -> Vec<String>;
    /// Registers the settings' custom models and picks `stt.model`
    /// ([`crate::any_models::apply`]).
    fn apply_models(&mut self, settings: &Settings);
    /// Whether custom model `id` has a key saved ([`crate::secrets::exists`]; never the key).
    fn key_saved(&mut self, id: &str) -> bool;
    /// omp bridge events that arrived since the last call.
    fn bridge_events(&mut self) -> Vec<BridgeEvent>;
    /// The blocks of Tern window `window` (`auto` or a key).
    fn tern_blocks(&mut self, window: &str) -> Result<Vec<Block>>;
    /// Runs `cmd` in `block`, a block from the last `tern_blocks` call.
    fn tern(&mut self, block: &Block, cmd: &TernCommand) -> Result<()>;
    /// The text on `block`'s screen, a block from the last `tern_blocks` call.
    fn tern_capture(&mut self, block: &Block) -> Result<String>;
    /// Does `act` in the Tern window of the last `tern_blocks` call; its blocks are from that
    /// call.
    fn tern_act(&mut self, act: &TernAct) -> Result<Acted>;
    /// The text of `block`'s screen and scrollback, a block from the last `tern_blocks` call.
    fn tern_scrollback(&mut self, block: &Block) -> Result<String>;
    /// Starts waiting in the background until `block` (from the last `tern_blocks` call) shows
    /// its shell prompt again; `tab` names it when the end is reported. A wait still running is
    /// stopped first: one at a time. The end arrives through `tern_waits`.
    fn tern_wait(&mut self, block: &Block, tab: &str) -> Result<()>;
    /// Stops the wait running, if any; true if one was.
    fn tern_wait_stop(&mut self) -> bool;
    /// The waits that ended since the last call (stopped ones are not reported).
    fn tern_waits(&mut self) -> Vec<WaitEnd>;
    /// The tab the running wait is for ("tab 2"), if one runs.
    fn tern_waiting(&mut self) -> Option<String>;
    /// `inspect --json` of the Tern window of the last `tern_blocks` call: every Tern session,
    /// tab, block and pane.
    fn tern_inspect(&mut self) -> Result<Value>;
    /// `ctl state` of that window: its focused pane, tabs, layout, theme and font sizes.
    fn tern_view(&mut self) -> Result<Value>;
    /// Game mode: a fullscreen game or a presentation is in front.
    fn in_game(&mut self) -> bool;
    /// Turns the tones on or off (`feedback.tones`).
    fn set_tones(&mut self, on: bool);
    /// The voice's speaking rate (`feedback.speechRate`).
    fn set_speech_rate(&mut self, rate: f32);
    /// Starts following the omp sessions' events if it doesn't yet: the done sound or spoken
    /// questions were turned on by voice.
    fn watch_events(&mut self);
    /// What omp's TUI in `s` shows: what has the keyboard and what lies over it
    /// (`GET /v1/screen`).
    fn screen(&mut self, s: &Session) -> Result<Screen>;
    /// Operates what has the keyboard in omp's TUI in `s` (`POST /v1/screen`); the screen after.
    fn operate_screen(&mut self, s: &Session, action: ScreenAction<'_>) -> Result<Screen>;
    /// The row a `select` would choose in `s`'s TUI, nothing done ([`omp::resolve_row`]).
    fn resolve_screen_row(&mut self, s: &Session, action: ScreenAction<'_>) -> Result<ScreenRow>;
    /// Tern's own window as a screen reader sees it ([`Tern::ui_tree`]): the window of the last
    /// `tern_blocks` call.
    fn tern_ui_tree(&mut self) -> Result<Vec<UiElement>>;
    /// What has the keyboard in that window and which palette, menu or picker is open.
    fn tern_ui_state(&mut self) -> Result<UiState>;
    /// Opens that window's command palette with `query` typed in; the palette as shown.
    fn tern_palette(&mut self, query: Option<&str>) -> Result<Palette>;
    /// Does `op` in that window.
    fn tern_ui(&mut self, op: &TernUi) -> Result<()>;
    /// The installed program or game `name` names ([`Apps::find`]).
    fn find_app(&mut self, name: &str) -> Found;
    /// Opens `app` as the Start menu would ([`apps::launch`]).
    fn open_app(&mut self, app: &App) -> Result<()>;
    /// Starts a hidden command and waits up to `wait` for it ([`Commands::run`]).
    fn start_command(&mut self, spec: CommandSpec, wait: Duration) -> Result<Run>;
    /// Every command still kept, oldest first.
    fn command_list(&mut self) -> Vec<CommandStatus>;
    /// The end of command `id`'s output so far; `None` for an unknown id.
    fn command_output(&mut self, id: u32) -> Option<String>;
    /// Stops command `id` with everything it started.
    fn stop_command(&mut self, id: u32) -> Result<Finished>;
    /// Background commands that ended since the last call.
    fn commands_ended(&mut self) -> Vec<Finished>;
}

/// An action on Tern's own window by voice ([`Effects::tern_ui`]). None types into an omp pane:
/// the Tern adapter refuses elements inside one and keys while one has the keyboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TernUi {
    /// A screen reader's click on the element with this selector.
    Click(String),
    /// Expands it (a menu button).
    Expand(String),
    /// Closes the open menu.
    CloseMenu,
    /// A move in, or the choice of, the open picker.
    Picker(PickerOp),
    /// A key combo: `Escape`, `ArrowDown`, `Enter`.
    Key(String),
    /// Text typed into what has the keyboard (the palette's or a picker's filter).
    Type(String),
}

/// A Tern change voice asks for, its blocks by id ([`Effects::tern_act`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TernAct {
    /// `new tab` in the session shown.
    NewTab(Launch),
    /// `ctl session new "<name>"`: creates a session and switches to it.
    NewSession(String),
    SwitchSession(String),
    /// `rename BLOCK NAME`: the block's tab.
    RenameTab { block: String, name: String },
    /// `ctl session rename`: the current session.
    RenameSession(String),
    KillSession(String),
    KeepOpen { block: String, on: bool },
    Split { block: String, side: SplitSide, launch: Launch },
    /// To tab `n` of its session, or (`None`) a new tab.
    Move { block: String, tab: Option<u32> },
    /// `pip BLOCK`.
    Float(String),
    Dock { block: String, side: Option<Side> },
    /// Zooms (true) or unzooms the active tab's focused pane; nothing when it already is.
    Zoom(bool),
    Equalize,
    Focus(Direction),
    Tab(TabTo),
    Find(String),
    Font(FontSize),
    Layout(Layout),
    Copy,
    Paste { block: String, text: String },
}

/// What [`Effects::tern_act`] did.
#[derive(Clone, Debug)]
pub enum Acted {
    Done,
    /// A block was opened: it, when it could be told apart.
    Opened(Option<Block>),
    /// The terminal font size is now this many px.
    Font(u32),
    /// It already was so; nothing changed.
    Unchanged,
}

/// A background wait ([`Effects::tern_wait`]) that ended.
#[derive(Clone, Debug)]
pub struct WaitEnd {
    /// The waited-for tab as said back ("tab 2").
    pub tab: String,
    /// How it ended, or why it couldn't wait.
    pub outcome: Result<WaitOutcome, String>,
}

/// How long "tell me when it's done" waits at most.
const WAIT_LIMIT: Duration = Duration::from_secs(2 * 3600);

/// A background wait the [`System`] runs.
struct WaitJob {
    cancel: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    /// The tab waited for, as said back.
    tab: String,
}

impl Spot for kws::Spotter {
    fn accept(&mut self, samples: &[f32]) -> Option<String> {
        kws::Spotter::accept(self, samples)
    }
    fn reset(&mut self) {
        kws::Spotter::reset(self);
    }
}

impl Endpointing for vad::Endpointer {
    fn push(&mut self, samples: &[f32]) -> Option<EndReason> {
        vad::Endpointer::push(self, samples)
    }
    fn reset(&mut self) {
        vad::Endpointer::reset(self);
    }
    fn heard_speech(&self) -> bool {
        vad::Endpointer::heard_speech(self)
    }
    fn resume(&mut self) {
        vad::Endpointer::resume(self);
    }
    fn speech(&mut self, samples: &[f32]) -> Vec<Range<usize>> {
        vad::Endpointer::speech(self, samples)
    }
}

impl Transcribe for asr::Transcriber {
    fn transcribe_with(&mut self, samples: &[f32], hotwords: &[&str]) -> Result<String> {
        asr::Transcriber::transcribe_with(self, samples, hotwords)
    }
    fn transcribe_live(&mut self, samples: &[f32], live: &[&str]) -> Result<String> {
        asr::Transcriber::transcribe_live(self, samples, live)
    }
}

impl Feed for Source {
    fn read(&mut self, timeout: Duration) -> Result<Read> {
        Source::read(self, timeout)
    }
}

/// A speech model download that ended: the model, and why it failed.
pub type VoiceDownload = (String, Result<(), String>);

/// The real world: tones, speech, the history folder, live omp sessions and their events, Tern.
pub struct System {
    watcher: Option<Watcher>,
    events: Option<Receiver<BridgeEvent>>,
    tern: Option<Tern>,
    /// The blocks the last `tern_blocks` call read.
    blocks: Vec<Block>,
    wait: Option<WaitJob>,
    waits: (mpsc::Sender<WaitEnd>, Receiver<WaitEnd>),
    /// Side questions answered on their own threads.
    side: (Sender<SideAnswer>, Receiver<SideAnswer>),
    /// The interpreter's commands: one set for the app's whole life, so a listener started
    /// again (a settings save) keeps them running, numbered and announced.
    commands: Arc<Commands>,
    /// Speech model downloads ended on their own threads: the model, and why one failed.
    voice_downloads: (Sender<VoiceDownload>, Receiver<VoiceDownload>),
}

impl System {
    /// `watch`: follow the omp sessions' events (needed for the done sound and spoken questions;
    /// see [`Config::watches`]). `commands`: the app's one [`Commands`].
    pub fn new(watch: bool, commands: Arc<Commands>) -> System {
        let (watcher, events) = if watch {
            let (tx, rx) = mpsc::channel();
            (Some(Watcher::start(tx)), Some(rx))
        } else {
            (None, None)
        };
        System {
            watcher,
            events,
            tern: None,
            blocks: Vec::new(),
            wait: None,
            waits: mpsc::channel(),
            side: mpsc::channel(),
            commands,
            voice_downloads: mpsc::channel(),
        }
    }

    fn block(&self, id: &str) -> Result<&Block> {
        self.blocks.iter().find(|b| b.id == id).with_context(|| format!("Tern block {id} is gone"))
    }
}

/// A side question's answer ([`Effects::start_side_question`]).
pub struct SideAnswer {
    /// The history entry of the utterance that asked it.
    pub entry: Entry,
    pub session: Session,
    pub answer: Result<String>,
}

/// What speaks now ([`Effects::voice_state`]).
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceState {
    pub current: tts::Selection,
    /// The neural model being loaded, with the voice it will speak in.
    pub loading: Option<tts::Selection>,
    /// Why the last model picked couldn't be loaded.
    pub error: Option<String>,
}

impl Drop for System {
    fn drop(&mut self) {
        if let Some(w) = self.watcher.take() {
            w.stop();
        }
        self.tern_wait_stop();
    }
}

impl Effects for System {
    fn tone(&mut self, t: Tone) -> Duration {
        tones::play(t)
    }
    fn speak(&mut self, text: &str) -> Duration {
        speech::speak(text)
    }
    fn speak_up_to(&mut self, text: &str, max_chars: usize) -> Duration {
        speech::speak_up_to(text, max_chars)
    }
    fn stop_sound(&mut self) {
        speech::stop();
    }
    fn speaking(&mut self) -> bool {
        speech::speaking()
    }
    fn voices(&mut self) -> Vec<tts::Voice> {
        tts::voices()
    }
    fn set_voice(&mut self, model: &str, voice: &str) -> Result<()> {
        tts::set_voice(model, voice)
    }
    fn voice_state(&mut self) -> VoiceState {
        VoiceState { current: tts::current(), loading: tts::loading(), error: tts::load_error() }
    }
    fn start_voice_download(&mut self, model: &str) {
        let (tx, model) = (self.voice_downloads.0.clone(), model.to_string());
        let kept = model.clone();
        let spawned = std::thread::Builder::new().name("tts-download".into()).spawn(move || {
            let result = tts::download(&model, &|_| {}).map_err(|e| format!("{e:#}"));
            let _ = tx.send((model, result));
        });
        if let Err(e) = spawned {
            let _ = self.voice_downloads.0.send((kept, Err(format!("couldn't start the download: {e}"))));
        }
    }
    fn voice_downloads(&mut self) -> Vec<VoiceDownload> {
        self.voice_downloads.1.try_iter().collect()
    }
    fn record(&mut self, e: &Entry) -> Result<()> {
        history::append(e)
    }
    fn save_audio(&mut self, id: &str, samples: &[f32]) -> Result<PathBuf> {
        history::save_audio(id, samples)
    }
    fn history(&mut self, limit: usize) -> Vec<Value> {
        history::recent(limit)
    }
    fn sessions(&mut self) -> Sessions {
        omp::sessions()
    }
    fn send(&mut self, s: &Session, text: &str, mode: &str) -> Result<Delivered> {
        omp::send_prompt_mode(s, text, mode)
    }
    fn last(&mut self, s: &Session) -> Result<Option<String>> {
        omp::last(s)
    }
    fn suggestion(&mut self, s: &Session) -> Result<Option<String>> {
        omp::suggestion(s)
    }
    fn model(&mut self, s: &Session) -> Result<ModelState> {
        omp::model(s)
    }
    fn set_model(&mut self, s: &Session, model: Option<&ModelRef>, thinking: Option<&str>) -> Result<ModelState> {
        omp::set_model(s, model, thinking)
    }
    fn abort(&mut self, s: &Session) -> Result<()> {
        omp::abort(s)
    }
    fn answer_ask(&mut self, s: &Session, call_id: &str, answers: &[AskAnswer]) -> Result<bool> {
        omp::answer_ask(s, call_id, answers)
    }
    fn answer_plan(
        &mut self,
        s: &Session,
        review_id: &str,
        choice: &str,
        feedback: Option<&str>,
    ) -> Result<bool> {
        omp::answer_plan_review(s, review_id, choice, feedback)
    }
    fn answer_approval(&mut self, s: &Session, tool_call_id: &str, approve: bool) -> Result<()> {
        omp::answer_approval(s, tool_call_id, approve)
    }
    fn session_state(&mut self, s: &Session) -> Result<SessionState> {
        omp::session_state(s)
    }
    fn set_session(&mut self, s: &Session, change: &SessionChange) -> Result<SessionState> {
        omp::set_session(s, change)
    }
    fn set_mode(&mut self, s: &Session, request: &ModeRequest) -> Result<Modes> {
        omp::set_mode(s, request)
    }
    fn compact(&mut self, s: &Session, focus: Option<&str>) -> Result<()> {
        omp::compact(s, focus)
    }
    fn start_side_question(&mut self, entry: Entry, s: &Session, text: &str) {
        let (tx, session, text) = (self.side.0.clone(), s.clone(), text.to_string());
        let kept = entry.clone();
        let spawned = std::thread::Builder::new().name("omp-btw".into()).spawn(move || {
            let answer = omp::btw(&session, &text);
            let _ = tx.send(SideAnswer { entry, session, answer });
        });
        if let Err(e) = spawned {
            let _ = self.side.0.send(SideAnswer { entry: kept, session: s.clone(), answer: Err(e.into()) });
        }
    }
    fn side_answers(&mut self) -> Vec<SideAnswer> {
        self.side.1.try_iter().collect()
    }
    fn composer(&mut self, s: &Session) -> Result<Composer> {
        omp::composer(s)
    }
    fn edit_composer(&mut self, s: &Session, action: ComposerAction<'_>) -> Result<String> {
        omp::edit_composer(s, action)
    }
    fn commands(&mut self, s: &Session) -> Result<Vec<omp::Command>> {
        omp::commands(s)
    }
    fn run_command(&mut self, s: &Session, text: &str) -> Result<()> {
        omp::run_command(s, text)
    }
    fn quit(&mut self, s: &Session) -> Result<()> {
        omp::quit(s)
    }
    fn queue(&mut self, s: &Session) -> Result<Vec<QueuedPrompt>> {
        omp::queue(s)
    }
    fn edit_queue(&mut self, s: &Session, edit: QueueEdit<'_>) -> Result<Vec<QueuedPrompt>> {
        omp::edit_queue(s, edit)
    }
    fn inspect_project(&mut self, folder: &Path, op: &ProjectOp) -> Result<Value> {
        let p = project::Project::open(folder)?;
        let (name, result) = match op {
            ProjectOp::Status => ("status", serde_json::to_value(p.status()?)),
            ProjectOp::Diff { path } => ("diff", serde_json::to_value(p.diff(path.as_deref(), project::DIFF_CHARS)?)),
            ProjectOp::Log { count } => ("log", serde_json::to_value(p.log(*count)?)),
            ProjectOp::List { under, name } => {
                ("list", serde_json::to_value(p.list(under.as_deref(), name.as_deref(), project::LIST_MAX)?))
            }
            ProjectOp::Read { path, lines } => ("read", serde_json::to_value(p.read(path, *lines, project::READ_CHARS)?)),
            ProjectOp::Search { query, regex, under } => {
                ("search", serde_json::to_value(p.search(query, *regex, under.as_deref(), project::SEARCH_MAX)?))
            }
        };
        let mut out = serde_json::Map::new();
        out.insert("root".into(), p.root().display().to_string().into());
        out.insert(name.into(), result?);
        Ok(Value::Object(out))
    }
    fn vocabulary(&mut self, folder: &Path) -> Vec<String> {
        project::vocabulary(folder, PROJECT_WORDS)
    }
    fn voice_words(&mut self) -> Vec<String> {
        tts::voice_words().to_vec()
    }
    fn apply_models(&mut self, settings: &Settings) {
        crate::any_models::apply(settings);
    }
    fn key_saved(&mut self, id: &str) -> bool {
        crate::secrets::exists(id).unwrap_or(false)
    }
    fn bridge_events(&mut self) -> Vec<BridgeEvent> {
        self.events.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default()
    }
    fn tern_blocks(&mut self, window: &str) -> Result<Vec<Block>> {
        let t = Tern::find(window)?;
        let blocks = t.blocks()?;
        self.tern = Some(t);
        self.blocks = blocks.clone();
        Ok(blocks)
    }
    fn tern(&mut self, block: &Block, cmd: &TernCommand) -> Result<()> {
        let t = self.tern.as_ref().context("Tern wasn't found")?;
        match cmd {
            TernCommand::Run(command) => t.run(block, command),
            TernCommand::Type(text) => t.send_text(block, text),
            TernCommand::Press(keys) => t.send_keys(block, keys),
            TernCommand::ShowTab(_) => t.show(block),
            TernCommand::CloseTab(_) => t.close(block),
            TernCommand::Scroll(by) => t.scroll(*by),
        }
    }
    fn tern_capture(&mut self, block: &Block) -> Result<String> {
        self.tern.as_ref().context("Tern wasn't found")?.capture(block, false)
    }
    fn tern_act(&mut self, act: &TernAct) -> Result<Acted> {
        let t = self.tern.as_ref().context("Tern wasn't found")?;
        let done = |r: Result<()>| r.map(|()| Acted::Done);
        match act {
            TernAct::NewTab(launch) => t.new_tab(None, launch).map(Acted::Opened),
            TernAct::NewSession(name) => done(t.session(SessionOp::New(Some(name)))),
            TernAct::SwitchSession(name) => done(t.session(SessionOp::Switch(name))),
            TernAct::RenameTab { block, name } => done(t.rename(&self.block(block)?.id, name)),
            TernAct::RenameSession(name) => done(t.session(SessionOp::Rename(name))),
            TernAct::KillSession(name) => done(t.kill_session(name)),
            TernAct::KeepOpen { block, on } => done(t.keep_open(self.block(block)?, *on)),
            TernAct::Split { block, side, launch } => t.split(self.block(block)?, *side, launch).map(Acted::Opened),
            TernAct::Move { block, tab } => {
                done(t.move_block(self.block(block)?, tab.map_or(MoveTo::NewTab, MoveTo::Tab)))
            }
            TernAct::Float(block) => done(t.pip(self.block(block)?, None, None)),
            TernAct::Dock { block, side } => done(t.dock(self.block(block)?, *side)),
            TernAct::Zoom(on) if t.zoomed()? == *on => Ok(Acted::Unchanged),
            TernAct::Zoom(_) => done(t.zoom()),
            TernAct::Equalize => done(t.equalize()),
            TernAct::Focus(to) => done(t.focus_pane(*to)),
            TernAct::Tab(to) => done(t.tab(*to)),
            TernAct::Find(query) => done(t.find_text(query)),
            TernAct::Font(size) => {
                let px = match size {
                    FontSize::Set(px) => u32::from(*px),
                    FontSize::Bigger => t.font_size()? + 2,
                    FontSize::Smaller => t.font_size()?.saturating_sub(2).max(1),
                };
                t.set_font(u16::try_from(px).unwrap_or(u16::MAX))?;
                t.font_size().map(Acted::Font)
            }
            TernAct::Layout(layout) => done(t.set_layout(*layout)),
            TernAct::Copy => done(t.copy()),
            TernAct::Paste { block, text } => done(t.paste(self.block(block)?, text)),
        }
    }
    fn tern_scrollback(&mut self, block: &Block) -> Result<String> {
        self.tern.as_ref().context("Tern wasn't found")?.capture(block, true)
    }
    fn tern_wait(&mut self, block: &Block, tab: &str) -> Result<()> {
        self.tern_wait_stop();
        let t = self.tern.clone().context("Tern wasn't found")?;
        let job = WaitJob { cancel: Arc::default(), ended: Arc::default(), tab: tab.to_string() };
        let (cancel, ended) = (Arc::clone(&job.cancel), Arc::clone(&job.ended));
        let (block, tab, tx) = (block.clone(), tab.to_string(), self.waits.0.clone());
        let limit = u32::try_from(WAIT_LIMIT.as_secs()).unwrap_or(u32::MAX);
        std::thread::Builder::new()
            .name("tern-wait".into())
            .spawn(move || {
                let waited = t.wait(&block, Until::Prompt, limit, &cancel);
                ended.store(true, Ordering::Relaxed);
                let outcome = match waited {
                    Ok(None) => return,
                    Ok(Some(o)) => Ok(o),
                    Err(e) => Err(format!("{e:#}")),
                };
                if !cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(WaitEnd { tab, outcome });
                }
            })
            .context("starting the wait")?;
        self.wait = Some(job);
        Ok(())
    }
    fn tern_wait_stop(&mut self) -> bool {
        let Some(job) = self.wait.take() else {
            return false;
        };
        job.cancel.store(true, Ordering::Relaxed);
        !job.ended.load(Ordering::Relaxed)
    }
    fn tern_waits(&mut self) -> Vec<WaitEnd> {
        self.waits.1.try_iter().collect()
    }
    fn tern_waiting(&mut self) -> Option<String> {
        self.wait.as_ref().filter(|job| !job.ended.load(Ordering::Relaxed)).map(|job| job.tab.clone())
    }
    fn tern_inspect(&mut self) -> Result<Value> {
        self.tern.as_ref().context("Tern wasn't found")?.inspect()
    }
    fn tern_view(&mut self) -> Result<Value> {
        self.tern.as_ref().context("Tern wasn't found")?.view()
    }
    fn in_game(&mut self) -> bool {
        game::in_game()
    }
    fn set_tones(&mut self, on: bool) {
        tones::set_enabled(on);
    }
    fn set_speech_rate(&mut self, rate: f32) {
        speech::set_rate(rate);
    }
    fn watch_events(&mut self) {
        if self.watcher.is_none() {
            let (tx, rx) = mpsc::channel();
            self.watcher = Some(Watcher::start(tx));
            self.events = Some(rx);
        }
    }
    fn screen(&mut self, s: &Session) -> Result<Screen> {
        omp::screen(s)
    }
    fn operate_screen(&mut self, s: &Session, action: ScreenAction<'_>) -> Result<Screen> {
        omp::operate_screen(s, action)
    }
    fn resolve_screen_row(&mut self, s: &Session, action: ScreenAction<'_>) -> Result<ScreenRow> {
        omp::resolve_row(s, action)
    }
    fn tern_ui_tree(&mut self) -> Result<Vec<UiElement>> {
        self.tern.as_ref().context("Tern wasn't found")?.ui_tree()
    }
    fn tern_ui_state(&mut self) -> Result<UiState> {
        self.tern.as_ref().context("Tern wasn't found")?.ui_state()
    }
    fn tern_palette(&mut self, query: Option<&str>) -> Result<Palette> {
        self.tern.as_ref().context("Tern wasn't found")?.palette(query)
    }
    fn tern_ui(&mut self, op: &TernUi) -> Result<()> {
        let t = self.tern.as_ref().context("Tern wasn't found")?;
        match op {
            TernUi::Click(selector) => t.ui_action(selector, UiAction::Click),
            TernUi::Expand(selector) => t.ui_action(selector, UiAction::Expand),
            TernUi::CloseMenu => t.close_menu(),
            TernUi::Picker(p) => t.picker(*p),
            TernUi::Key(combo) => t.key(combo),
            TernUi::Type(text) => t.type_text(text),
        }
    }
    fn find_app(&mut self, name: &str) -> Found {
        Apps::find(name)
    }
    fn open_app(&mut self, app: &App) -> Result<()> {
        apps::launch(app)
    }
    fn start_command(&mut self, spec: CommandSpec, wait: Duration) -> Result<Run> {
        self.commands.run(spec, wait)
    }
    fn command_list(&mut self) -> Vec<CommandStatus> {
        self.commands.list()
    }
    fn command_output(&mut self, id: u32) -> Option<String> {
        self.commands.output(id)
    }
    fn stop_command(&mut self, id: u32) -> Result<Finished> {
        self.commands.stop(id)
    }
    fn commands_ended(&mut self) -> Vec<Finished> {
        self.commands.ended()
    }
}

/// How a prompt was handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Now,
    FollowUp,
    Steer,
    /// `dry_run`: the target was picked but nothing was sent.
    DryRun,
}

impl Outcome {
    /// The history `result` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Now => "now",
            Outcome::FollowUp => "followUp",
            Outcome::Steer => "steer",
            Outcome::DryRun => "dryRun",
        }
    }
}

impl From<Delivered> for Outcome {
    fn from(d: Delivered) -> Outcome {
        match d {
            Delivered::Now => Outcome::Now,
            Delivered::FollowUp => Outcome::FollowUp,
            Delivered::Steer => Outcome::Steer,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Event {
    /// A wake word fired and passed the wake check (if on); the command is being captured.
    Wake { phrase: String, wake_check_ms: Option<u64> },
    /// The push-to-talk key was pressed; the command is being captured until it is released.
    PushToTalk,
    /// Speech came in the answer window after `target` asked something aloud; it is being
    /// captured as the answer, no wake word needed.
    FollowUp { target: String },
    /// A wake word fired but the wake window's transcript doesn't contain it.
    WakeRejected { phrase: String, heard: String },
    /// Capture ended; speech-to-text is running.
    Transcribing,
    /// Nothing was heard after the wake word, and the transcript holds no command.
    NoSpeech,
    /// The command ended with "never mind" or similar.
    Cancelled { transcript: String },
    /// Nothing worth sending was said.
    Empty { transcript: String },
    /// No live omp session with the bridge.
    NoTarget { text: String },
    /// `text` is the prompt without the voice tag; `target` the session's folder.
    Delivered { target: String, text: String, outcome: Outcome, latency: Latency },
    /// "stop": the run in `target` was aborted.
    Stopped { target: String },
    /// "switch to": voice prompts now go to `target`.
    Switched { target: String },
    /// A spoken yes or no is awaited (no wake word needed).
    Confirming { question: String },
    /// The confirmation wasn't a yes; `action` was not done.
    Declined { action: String },
    /// A Tern command was done; `block` is its title.
    Terminal { block: String, action: String },
    /// An open omp dialog in `target` was answered with `text`.
    Answered { target: String, text: String },
    /// Pending tool approvals in `target` were denied.
    Denied { target: String, reason: String },
    /// The interpreter handled free speech; `reply` is its last sentence. `ignored`: it judged
    /// the speech not meant for it or an agent, and nothing was done.
    Interpreted { said: String, reply: String, ignored: bool },
    /// The interpreter did the same for `said` twice: from now on `action` is done at once.
    Learned { said: String, action: String },
    /// A learned shortcut: `action` is done for `said` without the interpreter.
    Shortcut { said: String, action: String },
    /// "not that" right after the shortcut for `said`: it is forgotten.
    Forgot { said: String },
    /// A run started by voice in `target` finished.
    RunDone { target: String },
    /// `target` asks a question or has a plan to review; `text` is the announcement.
    Question { target: String, text: String },
    /// Something was said back that is neither a success nor an error.
    Notice { text: String },
    Error { target: Option<String>, message: String },
    /// A problem that didn't stop anything, e.g. the history file couldn't be written.
    Warning { message: String },
    /// "go to sleep" (`asleep`) or "wake up": while asleep only "wake up" acts.
    Sleep { asleep: bool },
    /// A setting was changed by voice and is in effect: the app saves it (no restart).
    SettingChanged { change: SettingChange },
    /// Any settings edit by voice, checked ([`Settings::edited`]): the app writes it into
    /// settings.json, made against `old`, the value at its path when it was checked and
    /// confirmed ([`Settings::edited_from`]: refused when that changed meanwhile). Its live part
    /// ([`crate::settings::effect`]) is already in effect in the running listener; `restart`: the
    /// rest needs the listener started again, which the tray app does once this utterance is over.
    SettingsEdited { edit: SettingsEdit, old: Value, restart: bool },
    /// "open settings" (`open`, `section` scrolled into view) or "close settings": the tray app
    /// opens its settings window without taking the keyboard, or destroys it.
    SettingsWindow { open: bool, section: Option<SettingsSection> },
}

impl Event {
    /// The short line `roger listen` prints (and the tray app shows); `None` for state-only events.
    pub fn line(&self) -> Option<String> {
        Some(match self {
            Event::Wake { phrase, .. } => format!("\"{phrase}\": listening for the command…"),
            Event::PushToTalk => "push-to-talk: listening…".into(),
            Event::FollowUp { target } => format!("listening for the answer to {target}…"),
            Event::WakeRejected { heard, .. } => format!("wake word not confirmed (heard \"{heard}\")"),
            Event::Transcribing => return None,
            Event::NoSpeech => "nothing heard".into(),
            Event::Cancelled { .. } => "cancelled".into(),
            Event::Empty { transcript } => format!("nothing to send (heard \"{transcript}\")"),
            Event::NoTarget { .. } => {
                "no omp session with the voice bridge: run roger omp install, then restart omp".into()
            }
            Event::Delivered { target, text, outcome, latency } => {
                let label = match outcome {
                    Outcome::Now => "sent",
                    Outcome::FollowUp => "queued",
                    Outcome::Steer => "steered",
                    Outcome::DryRun => "dry run, not sent",
                };
                let mut parts = vec![label.to_string()];
                let times: Vec<String> = [("wake", latency.wake_check), ("asr", latency.asr)]
                    .into_iter()
                    .filter_map(|(name, ms)| ms.map(|ms| format!("{name} {ms} ms")))
                    .collect();
                if !times.is_empty() {
                    parts.push(times.join(", "));
                }
                format!("→ {target}: \"{text}\" ({})", parts.join("; "))
            }
            Event::Stopped { target } => format!("stopped the run in {target}"),
            Event::Switched { target } => format!("voice prompts now go to {target}"),
            Event::Confirming { question } => format!("{question} (say yes or no)"),
            Event::Declined { action } => format!("not confirmed: {action}"),
            Event::Terminal { block, action } => format!("→ terminal {block}: {action}"),
            Event::Answered { target, text } => format!("→ {target}: answered \"{text}\""),
            Event::Denied { target, reason } => format!("→ {target}: denied approvals (\"{reason}\")"),
            Event::Interpreted { said, ignored: true, .. } => format!("ignored \"{said}\""),
            Event::Interpreted { reply, .. } if reply.is_empty() => "interpreter: done".into(),
            Event::Interpreted { reply, .. } => format!("interpreter: {reply}"),
            Event::Learned { said, action } => format!("learned \"{said}\" → {action}"),
            Event::Shortcut { said, action } => format!("shortcut \"{said}\" → {action}"),
            Event::Forgot { said } => format!("forgot the shortcut \"{said}\""),
            Event::RunDone { target } => format!("{target}: run finished"),
            Event::Question { text, .. } => text.clone(),
            Event::Notice { text } => text.clone(),
            Event::Error { target: Some(t), message } => format!("error ({t}): {message}"),
            Event::Error { target: None, message } => format!("error: {message}"),
            Event::Warning { message } => format!("warning: {message}"),
            Event::Sleep { asleep: true } => "asleep: only \"wake up\" acts until then".into(),
            Event::Sleep { asleep: false } => "awake".into(),
            Event::SettingChanged { change } => format!("setting {} = {}", change.field(), change.value()),
            Event::SettingsEdited { edit, .. } => match (edit.op, &edit.value) {
                (EditOp::Set, value) => format!("setting {} = {value}", edit.path),
                (EditOp::Add, value) => format!("setting {}: added {value}", edit.path),
                (EditOp::Remove, serde_json::Value::Null) => format!("setting {}: removed", edit.path),
                (EditOp::Remove, value) => format!("setting {}: removed {value}", edit.path),
            },
            Event::SettingsWindow { open: true, section: Some(s) } => format!("settings window: open at {}", s.name()),
            Event::SettingsWindow { open: true, section: None } => "settings window: open".into(),
            Event::SettingsWindow { open: false, .. } => "settings window: closed".into(),
        })
    }
}

pub struct Config {
    pub wake_check: bool,
    /// Put in front of every prompt.
    pub voice_tag: String,
    /// Pick and report the target, but don't send, abort, answer or run anything.
    pub dry_run: bool,
    /// Return after the first handled utterance (a rejected wake doesn't count).
    pub once: bool,
    /// Skip wake detection while our own tones and speech play (speech that may be interrupted
    /// excepted: `barge_in`), and wait for them to end before listening for a spoken "yes" or an
    /// answer. Wall-clock based, so it is meant for live audio; turn it off for files read
    /// faster than real time.
    pub echo_guard: bool,
    /// The longest utterance (`listening.maxUtteranceS`). Capture ends `max_utterance` + 2 s
    /// after the wake hit by the wall clock even if no audio arrives.
    pub max_utterance: Duration,
    /// Try spoken text as an answer to an open omp dialog first (`omp.answerDialogs`).
    pub answer_dialogs: bool,
    /// Which omp questions and plan reviews are read aloud (`omp.announceQuestions`); the rest
    /// get the question tone only.
    pub announce_questions: AnnounceQuestions,
    /// Play the done tone when a run started (or answered) by voice ends (`omp.doneSound`).
    pub done_sound: bool,
    /// "terminal …" commands (`tern.enabled`).
    pub tern_enabled: bool,
    /// Tern window key, or `auto` (`tern.window`).
    pub tern_window: String,
    /// Ask for a spoken "yes" before Tern run and type (`tern.confirmRun`).
    pub confirm_run: bool,
    /// Tones play (`feedback.tones`); the tones module itself is switched by the service.
    pub tones: bool,
    /// The voice's speaking rate (`feedback.speechRate`); the speech module itself is set by the
    /// service.
    pub speech_rate: f32,
    /// Free speech goes to the interpreter (`interpreter.enabled`); "turn off the interpreter"
    /// clears it and ends the interpreter's omp.
    pub interpreter_on: bool,
    /// "go to sleep": while set only "wake up" acts (the wake word still listens). The service
    /// passes one flag for the whole process, so a Settings save keeps it.
    pub asleep: Arc<AtomicBool>,
    /// Set to make [`Listener::run`] return.
    pub stop: Arc<AtomicBool>,
    /// While set, audio is read and dropped: no wake word can fire. Push-to-talk still works.
    pub muted: Arc<AtomicBool>,
    /// Push-to-talk is active: set by the service (the key, or Start/Stop talking in the tray),
    /// cleared by the listener when a push-to-talk capture ends for another reason than the
    /// key's release, when a press ends a wake word capture, and when a press during a spoken
    /// yes/no is ignored.
    pub ptt: Arc<AtomicBool>,
    /// Longest text "read that" speaks (`feedback.readMaxChars`).
    pub read_max_chars: usize,
    /// Spoken replies are on (`feedback.speech`); only tells why "read that" said nothing.
    pub speech: bool,
    /// What the listener remembers between utterances. The service passes one shared by every
    /// listener it starts, so a Settings save keeps it.
    pub memory: Arc<Mutex<Memory>>,
    /// The user's own fixed phrases (`phrases`), checked before the built-in ones.
    pub phrases: Vec<Phrase>,
    /// When the interpreter's reply is spoken (`interpreter.speak`).
    pub speak_replies: SpeakReplies,
    /// Learn and use shortcuts for what the interpreter did (`interpreter.learn`).
    pub learn: bool,
    /// The learned shortcuts. The service and `roger listen` pass [`learned::shared`]; the default
    /// is an empty store kept in memory.
    pub learned: Arc<Mutex<learned::Store>>,
    /// The end word (`listening.endWord`), normalized. When set, pauses don't end a command:
    /// at each pause what was said since the last one is transcribed, and the command ends once
    /// it ends with this word (or a cancel), a push-to-talk press, or the longest utterance.
    pub end_word: Option<String>,
    /// Save the audio of each wake attempt next to the history (`privacy.saveWakeAudio`): the
    /// wake window of a rejected wake, the 10 s before the hit of an accepted one.
    pub save_wake_audio: bool,
    /// The enabled wake phrases. Speech whose text has one in it can't be interrupted by the
    /// wake word (our own voice would do it), and the first is dropped from the start of an
    /// answer said after a spoken question.
    pub wake_phrases: Vec<String>,
    /// The wake word interrupts our speech (not tones) and starts a command
    /// (`listening.bargeIn`).
    pub barge_in: bool,
    /// After a spoken question, how long speech is taken as its answer without the wake word
    /// (`listening.followUpS`); zero: never.
    pub follow_up: Duration,
    /// Replies read aloud that are longer than this (characters) are summarized first
    /// (`feedback.summarizeOverChars`); 0: never.
    pub summarize_over: usize,
    /// The tray app runs this listener, so "open settings" can open its settings window
    /// ([`Event::SettingsWindow`]); `roger listen` has none. Set by the service.
    pub app_window: bool,
    /// The whole settings this listener started from, kept current by edits by voice (the
    /// fields above are what it acts on; [`Listener::settings_now`] puts both together). The
    /// mishearing fixes (`stt.replacements`) are read from here for every utterance.
    pub settings: Settings,
    /// Set while an utterance is handled, from the wake word or push-to-talk press until its
    /// last action (an interpreter turn included): the tray app never restarts the listener
    /// meanwhile. The service passes its own flag to read.
    pub busy: Arc<AtomicBool>,
    /// Settings saved by the app (the tray's menus, the Settings window) whose change needs no
    /// listener restart ([`settings::Effect::restart`] false): taken between utterances, never
    /// during one, and put into effect as an edit by voice is (the live changes at once, the
    /// interpreter started again for a new model, thinking level or commands setting). The
    /// newest replaces one not taken yet. The service passes its own slot to fill.
    pub pending: Arc<Mutex<Option<Settings>>>,
}

/// The voice target and the runs started by voice; see [`Config::memory`].
#[derive(Debug, Default)]
pub struct Memory {
    /// The session file of the omp session voice prompts go to (it stays the same across `/new`,
    /// `/resume` and `/fork`, which change the session id).
    last_used: Option<PathBuf>,
    /// Sessions that got a voice prompt or a voice answer since their last turn end (session
    /// ids): the sessions used by voice, whose questions `voice` reads aloud and whose run end
    /// gets the done sound.
    voiced: HashSet<String>,
}

impl Config {
    /// Everything the settings say; not a dry run, not `once`, echo guard on, fresh flags and
    /// memory.
    pub fn from_settings(s: &Settings) -> Config {
        Config {
            wake_check: s.listening.wake_check,
            voice_tag: s.omp.voice_tag.clone(),
            dry_run: false,
            once: false,
            echo_guard: true,
            max_utterance: Duration::from_secs(s.listening.max_utterance_s.into()),
            answer_dialogs: s.omp.answer_dialogs,
            announce_questions: s.omp.announce_questions,
            done_sound: s.omp.done_sound,
            tern_enabled: s.tern.enabled,
            tern_window: s.tern.window.clone(),
            confirm_run: s.tern.confirm_run,
            tones: s.feedback.tones,
            speech_rate: s.feedback.speech_rate,
            interpreter_on: s.interpreter.enabled,
            asleep: Arc::default(),
            stop: Arc::default(),
            muted: Arc::default(),
            ptt: Arc::default(),
            read_max_chars: s.feedback.read_max_chars as usize,
            speech: s.feedback.speech,
            memory: Arc::default(),
            phrases: s.phrases.clone(),
            speak_replies: s.interpreter.speak,
            learn: s.interpreter.learn,
            learned: Arc::default(),
            end_word: Some(router::normalize(&s.listening.end_word)).filter(|w| !w.is_empty()),
            save_wake_audio: s.privacy.save_wake_audio,
            wake_phrases: s.wake_words.iter().filter(|w| w.enabled).map(|w| w.phrase.clone()).collect(),
            barge_in: s.listening.barge_in,
            follow_up: Duration::from_secs(s.listening.follow_up_s.into()),
            summarize_over: s.feedback.summarize_over_chars as usize,
            app_window: false,
            settings: s.clone(),
            busy: Arc::default(),
            pending: Arc::default(),
        }
    }

    /// Whether the listener uses omp bridge events ([`System::new`]'s `watch`).
    pub fn watches(&self) -> bool {
        self.done_sound || self.announce_questions != AnnounceQuestions::Never
    }
}

pub struct Listener {
    cfg: Config,
    spotter: Box<dyn Spot>,
    endpointer: Box<dyn Endpointing>,
    transcriber: Box<dyn Transcribe>,
    effects: Box<dyn Effects>,
    ring: Ring,
    guard: EchoGuard,
    /// The Tern block voice last sent to (block id).
    last_block: Option<String>,
    was_muted: bool,
    source_ended: bool,
    /// Free speech goes here when set ([`Listener::with_interpreter`]).
    interpreter: Option<Box<dyn Interpret>>,
    /// The shortcut the last utterance used, for "not that".
    recent: Option<Recent>,
    /// After a spoken question: the answer window.
    follow: Option<FollowUp>,
    /// While an answer from the window is handled: the asking session's id. It is the voice
    /// target for that answer.
    aim: Option<String>,
    /// The whole reply last summarized aloud and its session, for "read it all".
    summarized: Option<(Session, String)>,
    /// The live hotwords gathered when the current capture started, for its speech-to-text.
    live: Option<Vec<String>>,
    /// The ask with several questions being read aloud one question at a time.
    form: Option<Form>,
    /// What the last screen operation that waited for a "yes" asked about.
    confirming: Option<Confirming>,
    /// The last thing said aloud, and whether it was a reading (cut at `read_max_chars`, not
    /// 300): "repeat that" says it again.
    last_said: Option<(String, bool)>,
    /// Starts an interpreter for "turn on the interpreter", and again after an edit by voice
    /// changed how it runs ([`Listener::with_interpreter_factory`]).
    make_interpreter: Option<MakeInterpreter>,
    /// An edit by voice changed the interpreter's model, thinking level or commands: its omp
    /// starts again once the current turn is over ([`settings::Effect::interpreter`]).
    restart_interpreter: bool,
    /// The speech model downloading after a spoken yes, with the voice to pick once it is in
    /// place ([`Listener::voice_downloaded`]).
    voice_download: Option<tts::Selection>,
    /// The voice was just picked: what speaks is reported once a neural model has loaded
    /// ([`Listener::voice_loaded`]), and said when this is true (a download's end).
    voice_wait: Option<bool>,
    /// The voice of the settings was picked as listening first started.
    voice_picked: bool,
}

/// Starts an interpreter that runs as the options say ([`Listener::with_interpreter_factory`]).
pub type MakeInterpreter = Box<dyn FnMut(&interpreter::Options) -> Box<dyn Interpret>>;

/// Sets [`Config::busy`] for as long as it lives, even when handling fails.
struct Busy(Arc<AtomicBool>);

impl Busy {
    fn new(flag: &Arc<AtomicBool>) -> Busy {
        flag.store(true, Ordering::SeqCst);
        Busy(Arc::clone(flag))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

enum Flow {
    /// Wake rejected: keep listening as before.
    Continue,
    /// An utterance was handled.
    Handled,
    /// Return now (stop flag, or the source ended).
    Stop,
}

/// A spoken reply to a yes/no question.
enum Reply {
    Yes,
    No,
    /// The stop flag was set while waiting.
    Stopped,
    Failed(String),
}

impl Listener {
    pub fn new(
        cfg: Config,
        spotter: Box<dyn Spot>,
        endpointer: Box<dyn Endpointing>,
        transcriber: Box<dyn Transcribe>,
        effects: Box<dyn Effects>,
    ) -> Listener {
        // Saving wake audio needs 10 s before the hit; otherwise 3 s is kept.
        let ring = Ring::new(if cfg.save_wake_audio { WAKE_AUDIO } else { RING });
        Listener {
            cfg,
            spotter,
            endpointer,
            transcriber,
            effects,
            ring,
            guard: EchoGuard::default(),
            last_block: None,
            was_muted: false,
            source_ended: false,
            interpreter: None,
            recent: None,
            follow: None,
            aim: None,
            summarized: None,
            live: None,
            form: None,
            confirming: None,
            last_said: None,
            make_interpreter: None,
            restart_interpreter: false,
            voice_download: None,
            voice_wait: None,
            voice_picked: false,
        }
    }

    /// Free speech, anything that isn't a fixed phrase, goes to `interpreter`.
    pub fn with_interpreter(mut self, interpreter: Box<dyn Interpret>) -> Listener {
        self.interpreter = Some(interpreter);
        self
    }

    /// How "turn on the interpreter" starts one (and how one starts again with new options); it
    /// is also started now when the interpreter is on (`interpreter.enabled`) and none was given.
    pub fn with_interpreter_factory(mut self, mut make: MakeInterpreter) -> Listener {
        if self.cfg.interpreter_on && self.interpreter.is_none() {
            self.interpreter = Some(make(&self.interpreter_options()));
        }
        self.make_interpreter = Some(make);
        self
    }

    /// How the interpreter runs now: the `interpreter` settings, edits by voice included.
    fn interpreter_options(&self) -> interpreter::Options {
        interpreter::Options::from(&self.cfg.settings.interpreter)
    }

    /// Listens until the source ends, the stop flag is set, or (with `once`) the first handled
    /// utterance. Errors only when the source fails; then it can be called again with a new one.
    pub fn run(&mut self, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<()> {
        self.source_ended = false;
        // A toggle-mode press while no listener ran (the mic was retried) is stale.
        self.clear_ptt();
        // The settings' custom models and voice, once: a neural model loads meanwhile, the voice
        // before it speaking.
        if !std::mem::replace(&mut self.voice_picked, true) {
            let settings = self.cfg.settings.clone();
            self.effects.apply_models(&settings);
            self.pick_voice(on);
        }
        loop {
            // An answer window counts as an utterance under way, also while it waits for our
            // speech to end: what is said in it is one.
            let window = self.follow.as_ref().is_some_and(|f| f.closes.is_none_or(|closes| Instant::now() < closes));
            self.cfg.busy.store(window, Ordering::SeqCst);
            if self.stopping() {
                return Ok(());
            }
            // Settings the app saved, between utterances (an open answer window is one).
            let saved = if window { None } else { self.cfg.pending.lock().unwrap_or_else(PoisonError::into_inner).take() };
            if let Some(next) = saved {
                self.adopt_settings(next, on);
            }
            // Checked before every read, so a press is noticed within one read even while muted
            // or while the echo guard skips the spotter. The flag is only set between captures
            // by a new press: every other capture end clears it.
            if self.cfg.ptt.load(Ordering::Relaxed) {
                self.follow = None;
                let flow = {
                    let _busy = Busy::new(&self.cfg.busy);
                    self.push_to_talk(source, on)?
                };
                if self.handled(flow) {
                    return Ok(());
                }
                continue;
            }
            for e in self.effects.bridge_events() {
                self.bridge_event(e, on);
            }
            for end in self.effects.tern_waits() {
                self.wait_ended(end, on);
            }
            for f in self.effects.commands_ended() {
                self.command_ended(f, on);
            }
            for a in self.effects.side_answers() {
                self.side_answer(a, on);
            }
            for (model, result) in self.effects.voice_downloads() {
                self.voice_downloaded(&model, result, on);
            }
            if self.voice_wait.is_some() {
                self.voice_loaded(on);
            }
            let block = match source.read(READ_TIMEOUT)? {
                Read::Samples(b) => b,
                Read::Timeout => continue,
                Read::End => return Ok(()),
            };
            if self.cfg.muted.load(Ordering::Relaxed) {
                if !self.was_muted {
                    self.was_muted = true;
                    self.ring.clear();
                    self.follow = None;
                    // Muting also silences a reading still going.
                    self.effects.stop_sound();
                }
                continue;
            }
            if self.was_muted {
                self.was_muted = false;
                self.spotter.reset();
            }
            self.ring.push(&block);
            let now = Instant::now();
            let speaking = self.guard.waits_for_speech() && self.effects.speaking();
            match self.guard.poll(now, speaking) {
                Guard::Skip => continue,
                Guard::Resume => self.spotter.reset(),
                Guard::Listen => {}
            }
            if self.answer_started(&block, now) {
                let flow = {
                    let _busy = Busy::new(&self.cfg.busy);
                    self.follow_up(source, on)?
                };
                if self.handled(flow) {
                    return Ok(());
                }
                continue;
            }
            let Some(phrase) = self.spotter.accept(&block) else {
                continue;
            };
            // Barge-in while our speech plays: the reading stops in `utterance` once the wake
            // check passes.
            self.follow = None;
            let flow = {
                let _busy = Busy::new(&self.cfg.busy);
                self.utterance(&phrase, source, on, false)?
            };
            if self.handled(flow) {
                return Ok(());
            }
        }
    }

    /// After an utterance; true when [`Listener::run`] should return.
    fn handled(&mut self, flow: Flow) -> bool {
        match flow {
            Flow::Continue => false,
            Flow::Handled => {
                self.spotter.reset();
                self.ring.clear();
                self.cfg.once
            }
            Flow::Stop => true,
        }
    }

    fn stopping(&self) -> bool {
        self.cfg.stop.load(Ordering::Relaxed)
    }

    /// Clears the push-to-talk flag: a push-to-talk capture ended for another reason than the
    /// key's release, or a press came during a spoken yes/no (ignored).
    fn clear_ptt(&self) {
        self.cfg.ptt.store(false, Ordering::Relaxed);
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.cfg.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn learned(&self) -> MutexGuard<'_, learned::Store> {
        self.cfg.learned.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The done sound and spoken questions. Called between utterances and before a prompt is
    /// sent, never while capturing.
    fn bridge_event(&mut self, e: BridgeEvent, on: &mut dyn FnMut(Event)) {
        match e {
            BridgeEvent::TurnEnd { session_id, folder } => {
                let voiced = self.memory().voiced.remove(&session_id);
                if voiced {
                    if self.cfg.done_sound {
                        self.tone(Tone::Done);
                    }
                    on(Event::RunDone { target: folder });
                }
            }
            BridgeEvent::AskOpen { session_id, folder, ask } if ask.questions.len() > 1 => {
                // Read one question at a time; each answer window takes one answer.
                let text = format!("{}. {}", ask_text(&folder, &ask), question_text(&ask.questions, 0));
                let read = self.reads_questions_from(&session_id);
                if read {
                    self.form = Some(Form { session_id: session_id.clone(), folder: folder.clone(), ask, at: 0, answers: Vec::new() });
                }
                self.announce(folder, text, read, Some(session_id), on);
            }
            BridgeEvent::AskOpen { session_id, folder, ask } => {
                let text = ask_text(&folder, &ask);
                let read = self.reads_questions_from(&session_id);
                let asker = (!ask.questions.is_empty()).then_some(session_id);
                self.announce(folder, text, read, asker, on);
            }
            BridgeEvent::AskClosed { session_id } => {
                // Answered on the keyboard, or by the voice: nothing more to read.
                if self.form.as_ref().is_some_and(|f| f.session_id == session_id) {
                    self.form = None;
                }
            }
            BridgeEvent::PlanReviewOpen { session_id, folder, .. } => {
                let text = format!("{folder} has a plan to review");
                let read = self.reads_questions_from(&session_id);
                self.announce(folder, text, read, None, on);
            }
            _ => {}
        }
    }

    /// Whether a question or plan review from `session_id` is read aloud
    /// (`omp.announceQuestions`): `voice` only when that session is used by voice (its run was
    /// started, steered or answered by voice), so sessions worked on at the keyboard stay quiet.
    fn reads_questions_from(&self, session_id: &str) -> bool {
        match self.cfg.announce_questions {
            AnnounceQuestions::Always => true,
            AnnounceQuestions::Never => false,
            AnnounceQuestions::Voice => self.memory().voiced.contains(session_id),
        }
    }

    /// `text` is read aloud when `read`, else only the question tone plays. `asker`: the id of
    /// the session asking a question it can take a spoken answer to; once the question is
    /// spoken, the answer window opens.
    fn announce(&mut self, target: String, text: String, read: bool, asker: Option<String>, on: &mut dyn FnMut(Event)) {
        if read {
            self.say(Some(Tone::Question), &text);
            if let Some(id) = asker {
                self.expect_answer(id, target.clone());
            }
        } else {
            self.tone(Tone::Question);
        }
        on(Event::Question { target, text });
    }

    /// After a spoken question from session `session_id`: once the speech has stopped (and its
    /// echo guard is over), speech within `listening.followUpS` is its answer, no wake word
    /// needed.
    fn expect_answer(&mut self, session_id: String, folder: String) {
        // Asleep, an answer would be ignored anyway.
        if self.cfg.follow_up.is_zero() || self.asleep() {
            return;
        }
        self.follow = Some(FollowUp { session_id, folder, closes: None });
    }

    /// Feeds `block` to the answer window, if one is open; true once speech started in it. It
    /// opens with the first block heard once our speech has stopped, as the echo guard last
    /// saw it; a window that passed in silence closes without a sound.
    fn answer_started(&mut self, block: &[f32], now: Instant) -> bool {
        let Some(f) = &mut self.follow else {
            return false;
        };
        let closes = match f.closes {
            Some(closes) => closes,
            None if self.guard.playing(now) => return false,
            None => {
                let closes = now + self.cfg.follow_up;
                f.closes = Some(closes);
                // The answer is what is said after our speech: the ring and the VAD start here.
                self.ring.clear();
                self.ring.push(block);
                self.endpointer.reset();
                closes
            }
        };
        if now >= closes {
            self.follow = None;
            return false;
        }
        // A no-speech end would stick; the window has its own length.
        if self.endpointer.push(block).is_some_and(|r| r != EndReason::Silence) {
            self.endpointer.reset();
        }
        self.endpointer.heard_speech()
    }

    /// Speech in the answer window: captured like a command, without the wake word or its
    /// check, and handled with the asking session as the voice target (an answer to its open
    /// question works as usual).
    fn follow_up(&mut self, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<Flow> {
        let Some(f) = self.follow.take() else {
            return Ok(Flow::Continue);
        };
        on(Event::FollowUp { target: f.folder });
        self.aim = Some(f.session_id);
        // Said out of habit, the wake phrase is dropped from the start of the answer.
        let phrase = self.cfg.wake_phrases.first().cloned().unwrap_or_default();
        let flow = self.utterance(&phrase, source, on, true);
        self.aim = None;
        flow
    }

    /// From a wake hit to the end of the utterance. `follow_up`: speech that started in the
    /// answer window after a spoken question ([`Listener::follow_up`]): no wake check, no wake
    /// tone, and the endpointer goes on from the speech it already heard.
    fn utterance(
        &mut self,
        phrase: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
        follow_up: bool,
    ) -> Result<Flow> {
        let hit = Instant::now();
        let mut entry = Entry {
            id: history::new_id(),
            time: history::now_utc(),
            wake_word: if follow_up { FOLLOW_UP.into() } else { phrase.to_string() },
            ..Entry::default()
        };
        let window = self.ring.last(WAKE_WINDOW);
        let mut latency = Latency::default();
        if self.cfg.wake_check && !follow_up {
            let started = Instant::now();
            // The wake phrase as a hotword for this window only: in background voices it is
            // otherwise often heard as something else ("Yeah.").
            let heard = match self.transcriber.transcribe_with(&window, &[phrase]) {
                Ok(h) => h,
                Err(e) => {
                    self.fail(entry, None, format!("wake check failed: {e:#}"), on);
                    return Ok(Flow::Handled);
                }
            };
            latency.wake_check = Some(ms(started.elapsed()));
            entry.wake_transcript = Some(heard.clone());
            if !router::wake_heard(&heard, phrase) {
                entry.kind = "wakeRejected".into();
                entry.latency_ms = Some(latency);
                self.save_wake_audio(&mut entry, &window, on);
                self.record(&entry, on);
                on(Event::WakeRejected { phrase: phrase.to_string(), heard });
                self.spotter.reset();
                return Ok(Flow::Continue);
            }
        }
        if !follow_up {
            if self.guard.interruptible(Instant::now()) {
                // Barge-in, confirmed by the wake check: the reading stops. A rejected check
                // leaves it playing.
                self.effects.stop_sound();
                self.guard = EchoGuard::default();
            }
            self.tone(Tone::Wake);
            on(Event::Wake { phrase: phrase.to_string(), wake_check_ms: latency.wake_check });
        }
        if self.cfg.save_wake_audio && !follow_up {
            // After the tone, so saving doesn't delay it. Covers tries the spotter missed.
            let before = self.ring.last(WAKE_AUDIO);
            self.save_wake_audio(&mut entry, &before, on);
        }
        // After the tone and while the command is said: the mic keeps buffering meanwhile.
        self.live = Some(self.live_hotwords());

        // The endpointer starts fresh at the hit: the wake window ends with the phrase itself,
        // which would count as speech and end capture before the command starts. A command
        // spoken before the hit is still in `audio`: `finish` trims it to the speech, so a
        // NoSpeech end transcribes just what was said around the phrase.
        let mut audio = window;
        if !follow_up {
            self.endpointer.reset();
        }
        let deadline = hit + self.cfg.max_utterance + CAPTURE_SLACK;
        let end_word = self.cfg.end_word.clone();
        let mut heard = end_word.as_ref().map(|_| Heard::default());
        let mut end = None;
        let mut after = 0;
        let reason = loop {
            if let Some(r) = end {
                // With an end word, a pause ends the command only once it was said.
                let Some((h, word)) =
                    heard.as_mut().zip(end_word.as_deref()).filter(|_| r == EndReason::Silence && !self.source_ended)
                else {
                    break r;
                };
                let live = self.live.as_deref().unwrap_or_default();
                match h.take(&mut *self.transcriber, &mut *self.endpointer, &audio, live) {
                    Ok(text) if router::ends_command(text, word) => break r,
                    Ok(_) => {
                        self.endpointer.resume();
                        end = None;
                    }
                    Err(e) => {
                        self.fail(entry, None, format!("speech-to-text failed: {e:#}"), on);
                        return Ok(Flow::Handled);
                    }
                }
            }
            if Instant::now() >= deadline {
                break EndReason::MaxLength;
            }
            if self.stopping() {
                return Ok(Flow::Stop);
            }
            // A push-to-talk press (the key, or Start/Stop talking in the tray) ends the capture.
            if self.cfg.ptt.swap(false, Ordering::Relaxed) {
                break EndReason::Silence;
            }
            match source.read(READ_TIMEOUT)? {
                Read::Samples(b) => {
                    after += b.len();
                    audio.extend_from_slice(&b);
                    end = self.endpointer.push(&b);
                }
                Read::Timeout => {}
                Read::End => {
                    self.source_ended = true;
                    end = Some(EndReason::Silence);
                }
            }
        };
        latency.endpoint = Some((after * 1000 / RATE) as u64);
        self.finish(reason, entry, phrase, &audio, heard, latency, source, on)?;
        Ok(if self.source_ended { Flow::Stop } else { Flow::Handled })
    }

    /// From a push-to-talk press until the key is released, the longest utterance or stop (or,
    /// with an end word, the end word); then the same as a wake word utterance, with no phrase
    /// to remove.
    fn push_to_talk(&mut self, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<Flow> {
        let pressed = Instant::now();
        let entry = Entry {
            id: history::new_id(),
            time: history::now_utc(),
            wake_word: PUSH_TO_TALK.into(),
            ..Entry::default()
        };
        // Whatever plays is cut off: the user wants to talk.
        self.effects.stop_sound();
        self.guard = EchoGuard::default();
        self.tone(Tone::Wake);
        on(Event::PushToTalk);
        // After the tone and while the command is said, as for a wake word.
        self.live = Some(self.live_hotwords());
        let mut audio = self.ring.last(PRE_ROLL);
        let max = self.cfg.max_utterance.as_millis() as usize * RATE / 1000;
        let deadline = pressed + self.cfg.max_utterance + CAPTURE_SLACK;
        let end_word = self.cfg.end_word.clone();
        let mut heard = end_word.as_ref().map(|_| Heard::default());
        if heard.is_some() {
            self.endpointer.reset();
        }
        let mut after = 0;
        let reason = loop {
            if !self.cfg.ptt.load(Ordering::Relaxed) {
                break EndReason::Silence;
            }
            if after >= max || Instant::now() >= deadline {
                self.clear_ptt();
                break EndReason::MaxLength;
            }
            if self.stopping() {
                self.clear_ptt();
                return Ok(Flow::Stop);
            }
            match source.read(READ_TIMEOUT).inspect_err(|_| self.clear_ptt())? {
                Read::Samples(b) => {
                    after += b.len();
                    audio.extend_from_slice(&b);
                    let Some((h, word)) = heard.as_mut().zip(end_word.as_deref()) else {
                        continue;
                    };
                    match self.endpointer.push(&b) {
                        Some(EndReason::Silence) => {
                            let live = self.live.as_deref().unwrap_or_default();
                            match h.take(&mut *self.transcriber, &mut *self.endpointer, &audio, live) {
                                Ok(text) if router::ends_command(text, word) => {
                                    self.clear_ptt();
                                    break EndReason::Silence;
                                }
                                Ok(_) => self.endpointer.resume(),
                                Err(e) => {
                                    self.clear_ptt();
                                    self.fail(entry, None, format!("speech-to-text failed: {e:#}"), on);
                                    return Ok(Flow::Handled);
                                }
                            }
                        }
                        // No no-speech end while talking by key, and its own length limit.
                        Some(_) => self.endpointer.reset(),
                        None => {}
                    }
                }
                Read::Timeout => {}
                Read::End => {
                    self.source_ended = true;
                    self.clear_ptt();
                    break EndReason::Silence;
                }
            }
        };
        self.finish(reason, entry, "", &audio, heard, Latency::default(), source, on)?;
        Ok(if self.source_ended { Flow::Stop } else { Flow::Handled })
    }

    /// Transcribes `audio` and routes it; `phrase` is the wake phrase to remove ("" for
    /// push-to-talk). With an end word, `heard` has what was transcribed at the pauses: only the
    /// rest is transcribed, and the end word said last is dropped.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &mut self,
        reason: EndReason,
        mut entry: Entry,
        phrase: &str,
        audio: &[f32],
        heard: Option<Heard>,
        mut latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        // A NoSpeech end is transcribed too: a command said in one breath with the phrase may
        // have finished before the wake hit. Only the speech is transcribed, so the seconds of
        // silence or noise that ended the capture can't drown it.
        on(Event::Transcribing);
        let live = self.live.take().unwrap_or_else(|| self.live_hotwords());
        let (t, ep) = (&mut *self.transcriber, &mut *self.endpointer);
        let transcribed = match heard {
            Some(heard) => {
                let end = self.cfg.end_word.clone().unwrap_or_default();
                heard.finish(t, ep, audio, &end, &live)
            }
            None => {
                let started = Instant::now();
                transcribe_command(t, ep, audio, &live).map(|text| (text, ms(started.elapsed())))
            }
        };
        // Which model's transcript this is, and a model that failed for it (once per streak).
        if let Some(used) = self.transcriber.used() {
            entry.stt_model = Some(used.model);
            entry.stt_fallback = used.fallback;
            if let Some(text) = used.notice {
                on(Event::Notice { text });
            }
        }
        let (heard, asr_ms) = match transcribed {
            Ok(t) => t,
            Err(e) => {
                self.fail(entry, None, format!("speech-to-text failed: {e:#}"), on);
                return Ok(());
            }
        };
        latency.asr = Some(asr_ms);
        // Words it mishears, fixed before anything reads them (`stt.replacements`).
        let transcript = settings::corrected(&heard, &self.cfg.settings.stt.replacements);
        entry.heard = (transcript != heard).then_some(heard);
        entry.transcript = Some(transcript.clone());
        entry.latency_ms = Some(latency.clone());
        let route = router::route(&transcript, phrase, &self.cfg.phrases);
        // Asleep: only "wake up" acts; nothing heard stays nothing.
        if self.asleep() && !matches!(route, Route::App(AppCommand::Wake) | Route::Empty) {
            entry.kind = "app".into();
            entry.text = Some(router::spoken(&transcript, phrase).to_string());
            entry.result = Some("asleep".into());
            self.record(&entry, on);
            self.tone(Tone::Cancel);
            on(Event::Notice { text: "asleep: ignored; say \"wake up\" first".into() });
            return Ok(());
        }
        // "not that" only counts as the utterance right after a shortcut.
        let recent = self.recent.take();
        if let (Route::Prompt(text), Some(recent)) = (&route, recent)
            && recent.at.elapsed() <= UNDO_WINDOW
            && router::is_not_that(text)
        {
            self.forget(entry, recent, on);
            return Ok(());
        }
        match route {
            Route::Cancel if router::only_cancel(&transcript, phrase) && self.effects.tern_wait_stop() => {
                self.stopped_waiting(entry, on)
            }
            Route::Cancel => {
                self.end(entry, Tone::Cancel, "cancelled", Event::Cancelled { transcript }, on)
            }
            Route::Empty if reason == EndReason::NoSpeech => {
                self.end(entry, Tone::Cancel, "noSpeech", Event::NoSpeech, on)
            }
            Route::Empty => self.end(entry, Tone::Cancel, "empty", Event::Empty { transcript }, on),
            Route::Prompt(text) => return self.free_speech(entry, text, latency, source, on),
            Route::FixedPrompt(text) => self.prompt(entry, text, latency, on),
            Route::Stop => self.stop_run(entry, on),
            Route::ReadThat => self.read_that(entry, on),
            Route::SendSuggestion => self.send_suggestion(entry, latency, on),
            Route::SwitchTo(name) => return self.switch(entry, &name, latency, source, on),
            Route::Tell { name, text } => return self.tell(entry, &name, &text, latency, source, on),
            Route::Terminal(cmd) => return self.terminal(entry, cmd, source, on),
            Route::ReadSuggestion => self.read_suggestion(entry, on),
            Route::ReadAll => self.read_all(entry, on),
            Route::RollCall => self.roll_call(entry, on),
            Route::Model(change) => self.change_model(entry, change, on),
            Route::ReadModel => self.read_model(entry, on),
            Route::TernOp(op) => return self.tern_op(entry, op, phrase, latency, source, on),
            Route::Omp(cmd) => return self.omp_command(entry, cmd, source, on),
            Route::App(cmd) => return self.app_command(entry, cmd, source, on),
            Route::Screen { session, cmd } => return self.screen(entry, session, cmd, phrase, latency, source, on),
        }
        Ok(())
    }

    /// [`hotword_list`] for what is there now. Tern is asked only when terminal commands are on,
    /// and its tabs are left out when it isn't found. The project words are those of the voice
    /// target's folder and of the omp session on screen in Tern.
    fn live_hotwords(&mut self) -> Vec<String> {
        let blocks = if self.cfg.tern_enabled {
            self.effects.tern_blocks(&self.cfg.tern_window).unwrap_or_default()
        } else {
            Vec::new()
        };
        let found = self.effects.sessions();
        let target = match self.target(&found) {
            Pick::Live((s, _)) => Some(s.cwd.clone()),
            _ => None,
        };
        let shown = blocks
            .iter()
            .find(|b| b.focused && b.is_omp)
            .and_then(|b| interpreter::block_session(b, &found))
            .map(|(s, _)| s.cwd.clone());
        let mut folders: Vec<String> = target.into_iter().chain(shown).filter(|f| !f.is_empty()).collect();
        folders.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        let project: Vec<String> = folders.iter().flat_map(|f| self.effects.vocabulary(Path::new(f))).collect();
        let voices = self.effects.voice_words();
        let store = self.learned();
        hotword_list(&blocks, &found, &self.cfg.phrases, &store.learned(), self.cfg.end_word.as_deref(), &project, &voices)
    }

    /// A tone, a history entry of `kind` and an event.
    fn end(&mut self, mut entry: Entry, tone: Tone, kind: &str, event: Event, on: &mut dyn FnMut(Event)) {
        self.tone(tone);
        entry.kind = kind.into();
        self.record(&entry, on);
        on(event);
    }

    /// The session voice prompts go to, with its status (see [`omp::pick_target`]).
    fn target<'a>(&self, found: &'a Sessions) -> Pick<'a> {
        let last_used = self.voice_file(found);
        omp::pick_target(found, last_used.as_deref())
    }

    /// The session file of the voice target: while an answer from the answer window is handled,
    /// the asking session's (if it is still there); else the session voice last prompted.
    fn voice_file(&self, found: &Sessions) -> Option<PathBuf> {
        let asker = self.aim.as_ref().and_then(|id| {
            found.live.iter().map(|(s, _)| s).chain(&found.skipped).find(|s| &s.session_id == id)
        });
        asker.map(|s| s.file.clone()).or_else(|| self.memory().last_used.clone())
    }

    fn prompt(&mut self, entry: Entry, text: String, latency: Latency, on: &mut dyn FnMut(Event)) {
        let started = Instant::now();
        let found = self.effects.sessions();
        self.prompt_in(&found, entry, text, latency, started, on);
    }

    /// An open dialog in the target gets first try; anything else is a prompt.
    fn prompt_in(
        &mut self,
        found: &Sessions,
        entry: Entry,
        text: String,
        latency: Latency,
        started: Instant,
        on: &mut dyn FnMut(Event),
    ) {
        let (target, status) = match self.target(found) {
            Pick::Live(pair) => pair,
            Pick::NotAnswering(s) => return self.not_answering(entry, s.folder.clone(), text, on),
            Pick::Missing => return self.no_target(entry, text, on),
        };
        // Speech sent to this session: a text question takes it whole.
        if let Some(reply) = self.dialog_reply(target, status, &text, true) {
            return self.reply_to_dialog(entry, target.clone(), reply, text, on);
        }
        self.deliver(entry, target.clone(), text, "prompt", latency, started, on);
    }

    /// What `text` answers among the dialogs open in `target` (with `omp.answerDialogs` on): a
    /// step of the ask with several questions read one at a time (the form being read, else one
    /// read from its first question), else [`router::parse_answer`]. `whole`: the speech is
    /// meant for that session, so a text question takes the words themselves.
    fn dialog_reply(&mut self, target: &Session, status: &Status, text: &str, whole: bool) -> Option<DialogReply> {
        let pending = &status.pending;
        if !self.cfg.answer_dialogs || pending.is_empty() {
            return None;
        }
        if let Some(ask) = pending.ask.as_ref().filter(|a| a.questions.len() > 1) {
            let reading = self.form.as_ref().filter(|f| f.session_id == target.session_id && f.ask.call_id == ask.call_id);
            let at = reading.map_or(0, |f| f.at.min(ask.questions.len() - 1));
            let step = router::form_step(text, &ask.questions[at], whole)?;
            if reading.is_none() {
                self.form = Some(Form {
                    session_id: target.session_id.clone(),
                    folder: target.folder.clone(),
                    ask: ask.clone(),
                    at: 0,
                    answers: Vec::new(),
                });
            }
            return Some(DialogReply::Form(step));
        }
        router::parse_answer(text, pending)
            .or_else(|| whole.then(|| router::text_answer(text, pending)).flatten())
            .map(DialogReply::Answer)
    }

    /// Handles what [`Listener::dialog_reply`] found.
    fn reply_to_dialog(&mut self, entry: Entry, target: Session, reply: DialogReply, said: String, on: &mut dyn FnMut(Event)) {
        match reply {
            DialogReply::Answer(answer) => self.answer(entry, target, answer, said, on),
            DialogReply::Form(step) => self.form_step(entry, target, step, said, on),
        }
    }

    fn no_target(&mut self, mut entry: Entry, text: String, on: &mut dyn FnMut(Event)) {
        self.tone(Tone::Error);
        entry.kind = "noTarget".into();
        entry.text = Some(text.clone());
        self.record(&entry, on);
        on(Event::NoTarget { text });
    }

    /// The voice target `folder` is running but its bridge didn't answer: nothing is sent, and
    /// certainly not to another session.
    fn not_answering(&mut self, mut entry: Entry, folder: String, text: String, on: &mut dyn FnMut(Event)) {
        let message = format!("{folder} isn't answering");
        entry.kind = "noTarget".into();
        entry.text = Some(text);
        entry.target = Some(folder.clone());
        entry.result = Some("notAnswering".into());
        self.record(&entry, on);
        self.say(Some(Tone::Error), &message);
        on(Event::Error { target: Some(folder), message });
    }

    /// Sends `text` with the voice tag to `target`, which becomes the voice target.
    #[allow(clippy::too_many_arguments)]
    fn deliver(
        &mut self,
        entry: Entry,
        target: Session,
        text: String,
        kind: &str,
        latency: Latency,
        started: Instant,
        on: &mut dyn FnMut(Event),
    ) {
        let sent = format!("{}{text}", self.cfg.voice_tag);
        self.deliver_as(entry, target, text, sent, kind, latency, started, on);
    }

    /// Sends `sent` (`text` as it goes out) to `target`, which becomes the voice target.
    #[allow(clippy::too_many_arguments)]
    fn deliver_as(
        &mut self,
        mut entry: Entry,
        target: Session,
        text: String,
        sent: String,
        kind: &str,
        mut latency: Latency,
        started: Instant,
        on: &mut dyn FnMut(Event),
    ) {
        // A turn end still queued from an earlier run must be handled before this prompt is
        // sent: afterwards it would take this run's done sound.
        for e in self.effects.bridge_events() {
            self.bridge_event(e, on);
        }
        entry.text = Some(sent.clone());
        entry.target = Some(target.folder.clone());
        let result = if self.cfg.dry_run {
            Ok(Outcome::DryRun)
        } else {
            self.effects.send(&target, &sent, "auto").map(Outcome::from)
        };
        latency.deliver = Some(ms(started.elapsed()));
        entry.latency_ms = Some(latency.clone());
        match result {
            Ok(outcome) => {
                let queued = matches!(outcome, Outcome::FollowUp | Outcome::Steer);
                self.tone(if queued { Tone::Queued } else { Tone::Sent });
                {
                    let mut memory = self.memory();
                    memory.last_used = Some(target.file.clone());
                    if outcome != Outcome::DryRun {
                        memory.voiced.insert(target.session_id.clone());
                    }
                }
                entry.kind = kind.into();
                entry.result = Some(outcome.as_str().into());
                self.record(&entry, on);
                on(Event::Delivered { target: target.folder, text, outcome, latency });
            }
            Err(e) => self.fail(entry, Some(target.folder), format!("{e:#}"), on),
        }
    }

    /// `said` answers a dialog open in `target`.
    fn answer(
        &mut self,
        mut entry: Entry,
        target: Session,
        answer: Answer,
        said: String,
        on: &mut dyn FnMut(Event),
    ) {
        let dry = self.cfg.dry_run;
        entry.kind = "answer".into();
        entry.target = Some(target.folder.clone());
        entry.text = Some(said.clone());
        let answered = match answer {
            Answer::Ask { call_id, answers } if !dry => {
                self.effects.answer_ask(&target, &call_id, &answers)
            }
            Answer::Plan { review_id, choice, feedback } if !dry => {
                self.effects.answer_plan(&target, &review_id, &choice, feedback.as_deref())
            }
            Answer::Ask { .. } | Answer::Plan { .. } => Ok(true),
            Answer::Deny { tool_call_id, reason } => return self.deny(entry, target, tool_call_id, reason, on),
            Answer::Approve(tool_call_id) => return self.approve(entry, target, tool_call_id, on),
            Answer::ApproveHow => {
                entry.result = Some("approveHow".into());
                self.record(&entry, on);
                self.say(None, APPROVE_HOW);
                on(Event::Notice { text: APPROVE_HOW.into() });
                return;
            }
        };
        match answered {
            Ok(true) => {
                self.tone(Tone::Sent);
                if !dry {
                    // Answered by voice: used by voice until its run ends.
                    self.memory().voiced.insert(target.session_id.clone());
                }
                entry.result = Some(if dry { "dryRun" } else { "answered" }.into());
                self.record(&entry, on);
                on(Event::Answered { target: target.folder, text: said });
            }
            Ok(false) => self.closed(entry, target.folder, CLOSED, on),
            Err(e) => self.dialog_failed(entry, &target, e, on),
        }
    }

    /// The dialog answered was closed meanwhile: `message` is said.
    fn closed(&mut self, mut entry: Entry, folder: String, message: &str, on: &mut dyn FnMut(Event)) {
        entry.result = Some("closed".into());
        self.record(&entry, on);
        self.say(Some(Tone::Error), message);
        on(Event::Error { target: Some(folder), message: message.into() });
    }

    /// An answer to a dialog in `target` failed: a refusal (the form's own rules, say) is said
    /// and the answer window opens again; anything else is an error.
    fn dialog_failed(&mut self, mut entry: Entry, target: &Session, e: anyhow::Error, on: &mut dyn FnMut(Event)) {
        let Some(refused) = e.downcast_ref::<BridgeRefused>() else {
            return self.fail(entry, Some(target.folder.clone()), format!("{e:#}"), on);
        };
        let line = refusal_line(&target.folder, refused);
        entry.result = Some("refused".into());
        self.record(&entry, on);
        self.say(Some(Tone::Error), &line);
        on(Event::Error { target: Some(target.folder.clone()), message: line });
        self.expect_answer(target.session_id.clone(), target.folder.clone());
    }

    /// "deny": the tool call waiting in `target` is denied as [`deny_do`] does (a dry run only
    /// says the steer prompt it would send).
    fn deny(&mut self, mut entry: Entry, target: Session, tool_call_id: String, reason: Option<String>, on: &mut dyn FnMut(Event)) {
        let dry = self.cfg.dry_run;
        entry.kind = "denied".into();
        let result = if dry {
            Ok(Denied::Steer(reason.unwrap_or_else(|| DEFAULT_DENY.into())))
        } else {
            deny_do(&mut *self.effects, &target, &tool_call_id, reason)
        };
        match result {
            Ok(Denied::Dialog) => {
                self.tone(Tone::Sent);
                entry.text = Some("deny".into());
                entry.result = Some("denied".into());
                self.record(&entry, on);
                on(Event::Denied { target: target.folder, reason: DEFAULT_DENY.into() });
            }
            Ok(Denied::Steer(reason)) => {
                self.tone(Tone::Sent);
                entry.text = Some(format!("deny: {reason}"));
                entry.result = Some(if dry { "dryRun" } else { "steer" }.into());
                self.record(&entry, on);
                on(Event::Denied { target: target.folder, reason });
            }
            Err(e) if approval_closed(&e) => self.closed(entry, target.folder, APPROVAL_CLOSED, on),
            Err(e) => self.fail(entry, Some(target.folder), format!("{e:#}"), on),
        }
    }

    /// "approve", "approve it", "allow it": the tool call waiting in `target` is approved once
    /// in its dialog (`POST /v1/approval`). With several waiting the bridge refuses (the keyboard
    /// must choose), and that is said.
    fn approve(&mut self, mut entry: Entry, target: Session, tool_call_id: String, on: &mut dyn FnMut(Event)) {
        let folder = target.folder.clone();
        if self.cfg.dry_run {
            return self.omp_dry(entry, &folder, "approve", on);
        }
        match self.effects.answer_approval(&target, &tool_call_id, true) {
            Ok(()) => {
                self.tone(Tone::Sent);
                self.memory().voiced.insert(target.session_id.clone());
                entry.result = Some("approved".into());
                let said = entry.text.clone().unwrap_or_default();
                self.record(&entry, on);
                on(Event::Answered { target: folder, text: said });
            }
            Err(e) if approval_closed(&e) => self.closed(entry, folder, APPROVAL_CLOSED, on),
            Err(e) => self.omp_failed(entry, folder, e, "approve by voice", on),
        }
    }

    /// A reply to the question being read of an ask with several questions: its answer is
    /// kept (or the question skipped) and the next question read; after the last one (or "use
    /// the recommendations for the rest") every answer goes out at once and "Sent" is said. A
    /// refusal (a required question left empty, say) is said and that question asked again.
    fn form_step(&mut self, mut entry: Entry, target: Session, step: FormStep, said: String, on: &mut dyn FnMut(Event)) {
        entry.kind = "answer".into();
        entry.target = Some(target.folder.clone());
        entry.text = Some(said.clone());
        let Some(mut form) = self.form.take() else {
            return;
        };
        let count = form.ask.questions.len();
        let id = form.ask.questions[form.at.min(count - 1)].id.clone();
        let repeat = step == FormStep::Repeat;
        match step {
            FormStep::Repeat => {}
            FormStep::Answer(answer) => {
                form.answers.retain(|a| a.id != id);
                form.answers.push(answer);
                form.at += 1;
            }
            FormStep::Keep => {
                form.answers.retain(|a| a.id != id);
                form.at += 1;
            }
            FormStep::KeepRest => form.at = count,
        }
        if form.at < count {
            entry.result = Some(if repeat { "repeated" } else { "noted" }.into());
            self.record(&entry, on);
            self.ask_next(form, on);
            return;
        }
        if self.cfg.dry_run {
            return self.omp_dry(entry, &target.folder, "send the answers", on);
        }
        match self.effects.answer_ask(&target, &form.ask.call_id, &form.answers) {
            Ok(true) => {
                self.memory().voiced.insert(target.session_id.clone());
                entry.result = Some("answered".into());
                self.record(&entry, on);
                self.say(Some(Tone::Sent), SENT);
                on(Event::Answered { target: target.folder, text: said });
            }
            Ok(false) => self.closed(entry, target.folder, CLOSED, on),
            Err(e) => match e.downcast::<BridgeRefused>() {
                Ok(refused) => {
                    // The form's own rules said no: that question again.
                    form.at = refused_question(&form.ask.questions, &refused.message).unwrap_or(count - 1);
                    let again = &form.ask.questions[form.at].id;
                    form.answers.retain(|a| &a.id != again);
                    entry.result = Some("refused".into());
                    self.record(&entry, on);
                    let line = refusal_line(&target.folder, &refused);
                    on(Event::Error { target: Some(target.folder.clone()), message: line.clone() });
                    self.say(Some(Tone::Error), &line);
                    self.ask_next(form, on);
                }
                Err(e) => self.fail(entry, Some(target.folder), format!("{e:#}"), on),
            },
        }
    }

    /// Reads the question `form` is at and opens its answer window.
    fn ask_next(&mut self, form: Form, on: &mut dyn FnMut(Event)) {
        let text = question_text(&form.ask.questions, form.at);
        self.say(Some(Tone::Question), &text);
        on(Event::Question { target: form.folder.clone(), text });
        self.expect_answer(form.session_id.clone(), form.folder.clone());
        self.form = Some(form);
    }

    /// "stop": aborts the run in the voice target.
    fn stop_run(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        let found = self.effects.sessions();
        let target = match self.target(&found) {
            Pick::Live((s, _)) => s.clone(),
            Pick::NotAnswering(s) => return self.not_answering(entry, s.folder.clone(), "stop".into(), on),
            Pick::Missing => return self.no_target(entry, "stop".into(), on),
        };
        entry.kind = "stop".into();
        self.abort(entry, target, on);
    }

    /// Aborts the run in `target`.
    fn abort(&mut self, mut entry: Entry, target: Session, on: &mut dyn FnMut(Event)) {
        entry.target = Some(target.folder.clone());
        let result = if self.cfg.dry_run { Ok(()) } else { self.effects.abort(&target) };
        match result {
            Ok(()) => {
                // An aborted run gets no done sound.
                self.memory().voiced.remove(&target.session_id);
                self.tone(Tone::Cancel);
                entry.result = Some(if self.cfg.dry_run { "dryRun" } else { "aborted" }.into());
                self.record(&entry, on);
                on(Event::Stopped { target: target.folder });
            }
            Err(e) => self.fail(entry, Some(target.folder), format!("{e:#}"), on),
        }
    }

    /// "read that": speaks the last reply in the voice target, a long one summarized first. It
    /// changes nothing, so a dry run reads too.
    fn read_that(&mut self, entry: Entry, on: &mut dyn FnMut(Event)) {
        self.read_last(entry, true, on);
    }

    /// "read it all": the whole reply last summarized aloud; with none, the voice target's last
    /// reply, not summarized.
    fn read_all(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        let Some((s, reply)) = self.summarized.clone() else {
            return self.read_last(entry, false, on);
        };
        entry.kind = "read".into();
        entry.target = Some(s.folder.clone());
        let text = speech::readable(&reply, self.cfg.read_max_chars);
        let notice = format!("reading the whole reply from {}", s.folder);
        let asks = speech::readable(&reply, usize::MAX).ends_with('?');
        self.read_out(entry, Some(s.folder.clone()), &text, notice, asks.then_some(&s), on);
    }

    /// The last reply in the voice target, read aloud; `summarize`: a long one is summarized.
    fn read_last(&mut self, mut entry: Entry, summarize: bool, on: &mut dyn FnMut(Event)) {
        let found = self.effects.sessions();
        let target = match self.target(&found) {
            Pick::Live((s, _)) => s.clone(),
            Pick::NotAnswering(s) => return self.not_answering(entry, s.folder.clone(), "read that".into(), on),
            Pick::Missing => return self.no_target(entry, "read that".into(), on),
        };
        entry.kind = "read".into();
        entry.target = Some(target.folder.clone());
        let reply = match self.effects.last(&target) {
            Ok(last) => last.unwrap_or_default(),
            Err(e) => return self.fail(entry, Some(target.folder), format!("{e:#}"), on),
        };
        let whole = speech::readable(&reply, usize::MAX);
        if whole.is_empty() {
            entry.result = Some("nothing".into());
            self.record(&entry, on);
            self.say(None, NOTHING_TO_READ);
            on(Event::Notice { text: NOTHING_TO_READ.into() });
            return;
        }
        let folder = target.folder.clone();
        let summary = if summarize { self.summary_of(&target, &reply, &whole, on) } else { None };
        let (text, notice) = match summary {
            Some(summary) => (summary, format!("reading a summary of the last reply from {folder}")),
            None => (speech::readable(&reply, self.cfg.read_max_chars), format!("reading the last reply from {folder}")),
        };
        let asks = whole.ends_with('?');
        self.read_out(entry, Some(folder), &text, notice, asks.then_some(&target), on);
    }

    /// When `whole` (`reply` as read aloud, uncut) is longer than `feedback.summarizeOverChars`:
    /// what is said instead, a summary and how to hear all of it. The reply is kept for "read it
    /// all".
    fn summary_of(&mut self, s: &Session, reply: &str, whole: &str, on: &mut dyn FnMut(Event)) -> Option<String> {
        if self.cfg.summarize_over == 0 || whole.chars().count() <= self.cfg.summarize_over {
            return None;
        }
        let summary = self.summarize(&speech::readable(reply, SUMMARY_SOURCE_CHARS), on);
        self.summarized = Some((s.clone(), reply.to_string()));
        Some(format!("{summary} {READ_ALL_HINT}"))
    }

    /// `text` in at most two sentences, by the interpreter's model (its hidden session, never
    /// one of the user's); two of its own sentences ([`speech::two_sentences`]: the first, and a
    /// question it ends with) when there is no interpreter, or it failed or took longer than
    /// `SUMMARY_TIMEOUT`.
    fn summarize(&mut self, text: &str, on: &mut dyn FnMut(Event)) -> String {
        let own = || speech::two_sentences(text, SUMMARY_CHARS);
        let Some(interpreter) = self.interpreter.as_mut() else {
            return own();
        };
        let why = match interpreter.summarize(text, SUMMARY_TIMEOUT) {
            Ok(s) => {
                let s = speech::readable(&s, usize::MAX);
                if !s.is_empty() {
                    return speech::two_sentences(&s, SUMMARY_CHARS);
                }
                "it was empty".to_string()
            }
            Err(e) => format!("{e:#}"),
        };
        on(Event::Warning { message: format!("no summary ({why}); reading two of the reply's sentences") });
        own()
    }

    /// "send the suggestion": omp's composer prediction (the grey suggested next prompt), exactly
    /// as shown, is sent as a prompt to the omp session on screen in Tern, else to the voice
    /// target.
    fn send_suggestion(&mut self, entry: Entry, latency: Latency, on: &mut dyn FnMut(Event)) {
        const SAID: &str = "send the suggestion";
        let started = Instant::now();
        let found = self.effects.sessions();
        let target = match self.suggestion_session(&found) {
            Ok(s) => s,
            Err(Some(folder)) => return self.not_answering(entry, folder, SAID.into(), on),
            Err(None) => return self.no_target(entry, SAID.into(), on),
        };
        match self.effects.suggestion(&target) {
            Ok(Some(text)) => self.deliver_as(entry, target, text.clone(), text, "prompt", latency, started, on),
            Ok(None) => self.no_suggestion(entry, target.folder, None, on),
            Err(e) if e.is::<omp::BridgeTooOld>() => self.no_suggestion(entry, target.folder, Some(OLD_BRIDGE), on),
            Err(e) => self.fail(entry, Some(target.folder), format!("{e:#}"), on),
        }
    }

    /// "what's the suggestion": omp's composer prediction, from the session "send the
    /// suggestion" would send it to, read aloud; nothing is sent.
    fn read_suggestion(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        const SAID: &str = "what's the suggestion";
        let found = self.effects.sessions();
        let target = match self.suggestion_session(&found) {
            Ok(s) => s,
            Err(Some(folder)) => return self.not_answering(entry, folder, SAID.into(), on),
            Err(None) => return self.no_target(entry, SAID.into(), on),
        };
        match self.effects.suggestion(&target) {
            Ok(Some(text)) => {
                entry.kind = "suggestion".into();
                entry.target = Some(target.folder.clone());
                let notice = format!("reading the suggestion from {}", target.folder);
                self.read_out(entry, Some(target.folder), &text, notice, None, on);
            }
            Ok(None) => self.no_suggestion(entry, target.folder, None, on),
            Err(e) if e.is::<omp::BridgeTooOld>() => self.no_suggestion(entry, target.folder, Some(OLD_BRIDGE_READ), on),
            Err(e) => self.fail(entry, Some(target.folder), format!("{e:#}"), on),
        }
    }

    /// Where "send / read the suggestion" looks: the omp session on screen in Tern, else the
    /// voice target. `Err`: there is none (`Some`: the voice target, this folder, isn't
    /// answering).
    fn suggestion_session(&mut self, found: &Sessions) -> Result<Session, Option<String>> {
        if let Some(s) = self.shown_session(found) {
            return Ok(s);
        }
        match self.target(found) {
            Pick::Live((s, _)) => Ok(s.clone()),
            Pick::NotAnswering(s) => Err(Some(s.folder.clone())),
            Pick::Missing => Err(None),
        }
    }

    /// `folder` shows no suggestion: "No suggestion"; or, with `old_bridge` (the restart
    /// message), its bridge predates suggestions.
    fn no_suggestion(&mut self, mut entry: Entry, folder: String, old_bridge: Option<&str>, on: &mut dyn FnMut(Event)) {
        entry.kind = "suggestion".into();
        entry.target = Some(folder.clone());
        entry.result = Some(if old_bridge.is_some() { "bridgeTooOld" } else { "none" }.into());
        self.record(&entry, on);
        match old_bridge {
            Some(message) => {
                self.say(Some(Tone::Error), message);
                on(Event::Error { target: Some(folder), message: message.into() });
            }
            None => {
                self.say(Some(Tone::Cancel), NO_SUGGESTION);
                on(Event::Notice { text: NO_SUGGESTION.into() });
            }
        }
    }

    /// "switch the model to opus", "set thinking to high", "think harder" …: the model and/or
    /// thinking level of the omp session on screen in Tern, else of the voice target, changes,
    /// and what they are now is said ("proj: Opus 5.5, thinking high"). A model name that fits
    /// several models or none, or a step past the model's last level, changes nothing and says
    /// why.
    fn change_model(&mut self, entry: Entry, change: ModelChange, on: &mut dyn FnMut(Event)) {
        let Some((mut entry, target, state)) = self.model_session(entry, "change the model", on) else {
            return;
        };
        let folder = target.folder.clone();
        let (model, thinking) = match model_wanted(&change, &state, &folder) {
            Ok(wanted) => wanted,
            Err(Unchanged { text, result, why }) => {
                entry.text = Some(text);
                return self.model_unchanged(entry, result, why, on);
            }
        };
        let wanted: Vec<String> = model
            .iter()
            .map(|m| format!("{}/{}", m.provider, m.id))
            .chain(thinking.as_ref().map(|t| format!("thinking {t}")))
            .collect();
        let wanted = wanted.join(", ");
        entry.text = Some(wanted.clone());
        if self.cfg.dry_run {
            entry.result = Some("dryRun".into());
            self.record(&entry, on);
            self.tone(Tone::Sent);
            on(Event::Notice { text: format!("{folder}: {DRY_RUN} ({wanted})") });
            return;
        }
        match self.effects.set_model(&target, model.as_ref(), thinking.as_deref()) {
            Ok(after) => {
                let text = model_line(&folder, &after, thinking.as_deref());
                entry.result = Some("changed".into());
                self.record(&entry, on);
                self.say(Some(Tone::Sent), &text);
                on(Event::Notice { text });
            }
            Err(e) if e.is::<omp::BridgeTooOld>() => self.model_too_old(entry, folder, on),
            Err(e) => self.fail(entry, Some(folder), format!("{e:#}"), on),
        }
    }

    /// "what model": the model and thinking level of the session "switch the model" would
    /// change, said aloud.
    fn read_model(&mut self, entry: Entry, on: &mut dyn FnMut(Event)) {
        let Some((mut entry, target, state)) = self.model_session(entry, "what model", on) else {
            return;
        };
        let text = model_line(&target.folder, &state, None);
        entry.result = Some("read".into());
        self.record(&entry, on);
        self.say(None, &text);
        on(Event::Notice { text });
    }

    /// Where the model phrases act (as "send the suggestion": the omp session on screen in
    /// Tern, else the voice target) and its model state, with `entry` made a "model" entry for
    /// it. None when there is no such session, it isn't answering, its bridge is too old or the
    /// state couldn't be read: that is then said and recorded.
    fn model_session(&mut self, mut entry: Entry, said: &str, on: &mut dyn FnMut(Event)) -> Option<(Entry, Session, ModelState)> {
        let found = self.effects.sessions();
        let target = match self.suggestion_session(&found) {
            Ok(s) => s,
            Err(Some(folder)) => {
                self.not_answering(entry, folder, said.into(), on);
                return None;
            }
            Err(None) => {
                self.no_target(entry, said.into(), on);
                return None;
            }
        };
        entry.kind = "model".into();
        entry.target = Some(target.folder.clone());
        match self.effects.model(&target) {
            Ok(state) => Some((entry, target, state)),
            Err(e) if e.is::<omp::BridgeTooOld>() => {
                self.model_too_old(entry, target.folder, on);
                None
            }
            Err(e) => {
                self.fail(entry, Some(target.folder), format!("{e:#}"), on);
                None
            }
        }
    }

    /// `folder`'s bridge predates model changes: restart that session.
    fn model_too_old(&mut self, mut entry: Entry, folder: String, on: &mut dyn FnMut(Event)) {
        entry.result = Some("bridgeTooOld".into());
        self.record(&entry, on);
        self.say(Some(Tone::Error), OLD_BRIDGE_MODEL);
        on(Event::Error { target: Some(folder), message: OLD_BRIDGE_MODEL.into() });
    }

    /// A model phrase that changed nothing: `why` is said, `result` recorded.
    fn model_unchanged(&mut self, mut entry: Entry, result: &str, why: String, on: &mut dyn FnMut(Event)) {
        entry.result = Some(result.into());
        self.record(&entry, on);
        self.say(Some(Tone::Cancel), &why);
        on(Event::Notice { text: why });
    }

    /// "compact", "plan mode", "rename the session to …", "slash …", "in the text box: …" and the
    /// other omp session phrases: they act on the omp session on screen in Tern, else on the
    /// voice target (as the model phrases), and the result is said starting with its folder
    /// ("proj: plan mode is on"). Quitting, setting or dropping a goal, a slash command that ends
    /// or wipes something, and clearing a text box of several lines wait for a spoken "yes".
    fn omp_command(&mut self, entry: Entry, cmd: OmpCommand, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<()> {
        let found = self.effects.sessions();
        let target = match self.suggestion_session(&found) {
            Ok(s) => s,
            Err(Some(folder)) => {
                self.not_answering(entry, folder, omp_said(&cmd), on);
                return Ok(());
            }
            Err(None) => {
                self.no_target(entry, omp_said(&cmd), on);
                return Ok(());
            }
        };
        self.omp_command_in(entry, cmd, target, &found, source, on)
    }

    /// An omp session phrase on `target` (a learned shortcut names its session; the entry of one
    /// keeps its kind and words).
    fn omp_command_in(
        &mut self,
        mut entry: Entry,
        cmd: OmpCommand,
        target: Session,
        found: &Sessions,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        use OmpCommand as C;
        let said = omp_said(&cmd);
        let folder = target.folder.clone();
        if entry.kind.is_empty() {
            entry.kind = match cmd {
                C::Slash(_) => "slash",
                C::TextBox(_) => "composer",
                _ => "session",
            }
            .into();
        }
        entry.target = Some(folder.clone());
        if entry.text.is_none() {
            entry.text = Some(said.clone());
        }
        // "compact" answers an open plan review first, as other replies to a dialog do.
        let review = found.live.iter().find(|(s, _)| s.session_id == target.session_id).and_then(|(_, st)| st.pending.plan_review.as_ref());
        if cmd == C::Compact(None)
            && self.cfg.answer_dialogs
            && let Some(review) = review
        {
            let answer = Answer::Plan { review_id: review.review_id.clone(), choice: "compact".into(), feedback: None };
            self.answer(entry, target, answer, said, on);
            return Ok(());
        }
        match cmd {
            C::SideQuestion(text) => self.side_question(entry, &target, &text, on),
            C::Slash(words) => return self.slash(entry, &target, &words, source, on),
            C::TextBox(action) => return self.text_box(entry, &target, action, source, on),
            cmd => {
                if let Some(question) = omp_question(&cmd, &folder) {
                    let Some(e) = self.yes_for(&question, entry, Some(folder.clone()), said, source, on)? else {
                        return Ok(());
                    };
                    entry = e;
                }
                let restart = omp_restart(&cmd);
                if omp_reads(&cmd) {
                    self.omp_read(entry, &target, restart, |fx, s| omp_do(fx, &cmd, s), on);
                } else {
                    self.omp_change(entry, &target, restart, |fx, s| omp_do(fx, &cmd, s), on);
                }
            }
        }
        Ok(())
    }

    /// "slash <words>": the first 1-3 words name one of the session's commands ([`find_command`]),
    /// the rest are its arguments as said, and it runs through omp's own Enter handler. One that
    /// ends or wipes something waits for a spoken "yes"; a draft in the text box is left alone
    /// and said.
    fn slash(&mut self, mut entry: Entry, target: &Session, said: &str, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<()> {
        const RESTART: &str = "run its commands by voice";
        let folder = target.folder.clone();
        let commands = match self.effects.commands(target) {
            Ok(c) => c,
            Err(e) => {
                self.omp_failed(entry, folder, e, RESTART, on);
                return Ok(());
            }
        };
        let (text, wipes) = match slash_text(said, &commands, &folder) {
            Ok(found) => found,
            Err(line) => {
                entry.result = Some("unknown".into());
                self.record(&entry, on);
                self.say(Some(Tone::Cancel), &line);
                on(Event::Notice { text: line });
                return Ok(());
            }
        };
        entry.text = Some(text.clone());
        if wipes {
            let question = format!("Run {text} in {folder}?");
            let Some(e) = self.yes_for(&question, entry, Some(folder.clone()), text.clone(), source, on)? else {
                return Ok(());
            };
            entry = e;
        }
        if self.cfg.dry_run {
            self.omp_dry(entry, &folder, &text, on);
            return Ok(());
        }
        match self.effects.run_command(target, &text) {
            Ok(()) => self.omp_result(entry, &folder, Ok(format!("{folder}: ran {text}")), "done", RESTART, on),
            Err(e) if text_box_busy(&e) => {
                let line = format!("{folder}: the text box isn't empty; send or clear it first");
                entry.result = Some("refused".into());
                self.record(&entry, on);
                self.say(Some(Tone::Cancel), &line);
                on(Event::Notice { text: line });
            }
            Err(e) => self.omp_failed(entry, folder, e, RESTART, on),
        }
        Ok(())
    }

    /// "in the text box: …", "add … to the text box", "read / clear / send the text box": omp's
    /// input box. Clearing several lines waits for a spoken "yes".
    fn text_box(&mut self, entry: Entry, target: &Session, action: TextBox, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<()> {
        const RESTART: &str = "use its text box by voice";
        let folder = target.folder.clone();
        match action {
            TextBox::Read => match self.effects.composer(target) {
                Ok(c) => self.read_box(entry, &folder, &c, on),
                Err(e) => self.omp_failed(entry, folder, e, RESTART, on),
            },
            TextBox::Clear => {
                let lines = match self.effects.composer(target) {
                    Ok(c) => c.text.trim().lines().count(),
                    Err(e) => {
                        self.omp_failed(entry, folder, e, RESTART, on);
                        return Ok(());
                    }
                };
                let mut entry = entry;
                if lines > 1 {
                    let question = format!("Clear the text box in {folder}? It has {lines} lines.");
                    let said = entry.text.clone().unwrap_or_default();
                    let Some(e) = self.yes_for(&question, entry, Some(folder.clone()), said, source, on)? else {
                        return Ok(());
                    };
                    entry = e;
                }
                self.omp_change(entry, target, RESTART, |fx, s| box_edit(fx, s, &TextBox::Clear), on);
            }
            edit => self.omp_change(entry, target, RESTART, |fx, s| box_edit(fx, s, &edit), on),
        }
        Ok(())
    }

    /// "read the text box": what is in it, read like "read that"; "proj: the text box is empty".
    fn read_box(&mut self, entry: Entry, folder: &str, c: &Composer, on: &mut dyn FnMut(Event)) {
        let images = match c.images {
            0 => String::new(),
            1 => " (and 1 image)".into(),
            n => format!(" (and {n} images)"),
        };
        let text = c.text.trim();
        if text.is_empty() {
            let line = format!("{folder}: the text box is empty{images}");
            return self.omp_result(entry, folder, Ok(line), "read", "", on);
        }
        let line = format!("{folder}: {}{images}", speech::readable(text, self.cfg.read_max_chars));
        self.read_out(entry, Some(folder.to_string()), &line, format!("reading the text box of {folder}"), None, on);
    }

    /// "side question: …": omp's `/btw` answers from the session's context, without tools and
    /// without adding to its history. That can take two minutes, so it runs on a thread of its
    /// own while listening goes on; the answer is read aloud when it comes
    /// ([`Listener::side_answer`]).
    fn side_question(&mut self, entry: Entry, target: &Session, text: &str, on: &mut dyn FnMut(Event)) {
        if self.cfg.dry_run {
            return self.omp_dry(entry, &target.folder, &format!("side question: {text}"), on);
        }
        self.effects.start_side_question(entry, target, text);
        self.tone(Tone::Sent);
        on(Event::Notice { text: format!("asked {} a side question; the answer is read when it comes", target.folder) });
    }

    /// A side question's answer, back from its thread: read aloud like "read that" ("proj: …",
    /// a long one summarized first, "read it all" then reads it whole).
    fn side_answer(&mut self, a: SideAnswer, on: &mut dyn FnMut(Event)) {
        let SideAnswer { entry, session, answer } = a;
        let folder = session.folder.clone();
        let reply = match answer {
            Ok(reply) => reply,
            Err(e) => return self.omp_failed(entry, folder, e, "ask it side questions", on),
        };
        let whole = speech::readable(&reply, usize::MAX);
        if whole.is_empty() {
            return self.omp_result(entry, &folder, Ok(format!("{folder}: no answer")), "nothing", "", on);
        }
        let (text, notice) = match self.summary_of(&session, &reply, &whole, on) {
            Some(summary) => (format!("{folder}: {summary}"), format!("reading a summary of the side answer from {folder}")),
            None => (format!("{folder}: {}", speech::readable(&reply, self.cfg.read_max_chars)), format!("reading the side answer from {folder}")),
        };
        self.read_out(entry, Some(folder), &text, notice, None, on);
    }

    /// Does `call` on `target` and says the line it makes, after the sent tone; a dry run only
    /// says what it would have done. A refusal, an old bridge (`restart`: what restarting the
    /// session allows) or an error is said instead.
    fn omp_change(
        &mut self,
        entry: Entry,
        target: &Session,
        restart: &str,
        call: impl FnOnce(&mut dyn Effects, &Session) -> Result<String>,
        on: &mut dyn FnMut(Event),
    ) {
        if self.cfg.dry_run {
            let what = entry.text.clone().unwrap_or_default();
            return self.omp_dry(entry, &target.folder, &what, on);
        }
        let result = call(&mut *self.effects, target);
        self.omp_result(entry, &target.folder, result, "done", restart, on);
    }

    /// Reads with `call` (in a dry run too: nothing changes) and says the line it makes.
    fn omp_read(
        &mut self,
        entry: Entry,
        target: &Session,
        restart: &str,
        call: impl FnOnce(&mut dyn Effects, &Session) -> Result<String>,
        on: &mut dyn FnMut(Event),
    ) {
        let result = call(&mut *self.effects, target);
        self.omp_result(entry, &target.folder, result, "read", restart, on);
    }

    /// Says `result`'s line and records `done` (the sent tone first for "done"); else says why it
    /// failed ([`Listener::omp_failed`]).
    fn omp_result(&mut self, mut entry: Entry, folder: &str, result: Result<String>, done: &str, restart: &str, on: &mut dyn FnMut(Event)) {
        match result {
            Ok(line) => {
                entry.result = Some(done.into());
                self.record(&entry, on);
                self.say((done == "done").then_some(Tone::Sent), &line);
                on(Event::Notice { text: line });
            }
            Err(e) => self.omp_failed(entry, folder.to_string(), e, restart, on),
        }
    }

    /// Why an omp session phrase did nothing, said: an old bridge ("Restart that omp session to
    /// <restart>"), a refusal in the bridge's words ("proj: omp is working; compact once it is
    /// idle"), else an error.
    fn omp_failed(&mut self, mut entry: Entry, folder: String, e: anyhow::Error, restart: &str, on: &mut dyn FnMut(Event)) {
        if e.is::<BridgeTooOld>() {
            let message = format!("Restart that omp session to {restart}");
            entry.result = Some("bridgeTooOld".into());
            self.record(&entry, on);
            self.say(Some(Tone::Error), &message);
            on(Event::Error { target: Some(folder), message });
        } else if let Some(refused) = e.downcast_ref::<BridgeRefused>() {
            let line = refusal_line(&folder, refused);
            entry.result = Some("refused".into());
            self.record(&entry, on);
            self.say(Some(Tone::Cancel), &line);
            on(Event::Notice { text: line });
        } else {
            self.fail(entry, Some(folder), format!("{e:#}"), on);
        }
    }

    /// A dry run: nothing is done, and `what` it would have been is said back.
    fn omp_dry(&mut self, mut entry: Entry, folder: &str, what: &str, on: &mut dyn FnMut(Event)) {
        entry.result = Some("dryRun".into());
        self.record(&entry, on);
        self.tone(Tone::Sent);
        on(Event::Notice { text: format!("{folder}: {DRY_RUN} ({what})") });
    }

    fn asleep(&self) -> bool {
        self.cfg.asleep.load(Ordering::Relaxed)
    }

    /// The app phrases (history kind `app`): "go to sleep" and "wake up", "repeat that", the
    /// speech rate and the settings switched by voice. A setting takes effect at once and the app
    /// is asked to save it ([`Event::SettingChanged`]); nothing restarts.
    fn app_command(&mut self, mut entry: Entry, cmd: AppCommand, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<()> {
        if entry.kind.is_empty() {
            entry.kind = "app".into();
        }
        if entry.text.is_none() {
            entry.text = Some(app_said(cmd));
        }
        match cmd {
            AppCommand::Sleep => self.sleep(entry, on),
            AppCommand::Wake => self.wake(entry, on),
            AppCommand::Repeat => self.repeat(entry, on),
            AppCommand::Faster | AppCommand::Slower => match self.rate_step(cmd == AppCommand::Faster) {
                Ok(rate) => return self.change_setting(entry, SettingChange::SpeechRate(rate), source, on),
                Err(line) => {
                    entry.result = Some("unchanged".into());
                    self.record(&entry, on);
                    self.say(Some(Tone::Cancel), line);
                    on(Event::Notice { text: line.into() });
                }
            },
            AppCommand::Set(toggle) => return self.change_setting(entry, toggle.change(), source, on),
            AppCommand::OpenSettings(section) => self.settings_window(entry, true, section, on),
            AppCommand::CloseSettings => self.settings_window(entry, false, None, on),
        }
        Ok(())
    }

    /// "go to sleep": until "wake up" nothing said acts (the wake word still listens, so "wake
    /// up" can be heard); no answer windows open meanwhile.
    fn sleep(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        self.cfg.asleep.store(true, Ordering::Relaxed);
        self.follow = None;
        entry.result = Some("done".into());
        self.record(&entry, on);
        self.say(Some(Tone::Cancel), ASLEEP);
        on(Event::Sleep { asleep: true });
    }

    /// "wake up": everything acts again.
    fn wake(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        if !self.asleep() {
            entry.result = Some("unchanged".into());
            self.record(&entry, on);
            let line = format!("{AWAKE} already");
            self.say(Some(Tone::Cancel), &line);
            on(Event::Notice { text: line });
            return;
        }
        self.cfg.asleep.store(false, Ordering::Relaxed);
        entry.result = Some("done".into());
        self.record(&entry, on);
        self.say(Some(Tone::Sent), AWAKE);
        on(Event::Sleep { asleep: false });
    }

    /// "repeat that": the last thing said aloud, again (a reading as a reading).
    fn repeat(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        let Some((text, read)) = self.last_said.clone() else {
            entry.result = Some("nothing".into());
            self.record(&entry, on);
            self.say(None, NOTHING_TO_REPEAT);
            on(Event::Notice { text: NOTHING_TO_REPEAT.into() });
            return;
        };
        entry.result = Some("done".into());
        self.record(&entry, on);
        if read {
            self.read_aloud(&text);
        } else {
            self.say(None, &text);
        }
        on(Event::Notice { text: "repeating the last thing said".into() });
    }

    /// The speech rate one step faster or slower (on the 0.25 grid, within the allowed range);
    /// the line to say when it already is at the end.
    fn rate_step(&self, faster: bool) -> Result<f32, &'static str> {
        let now = self.cfg.speech_rate;
        let next = if faster { now + SPEECH_RATE_STEP } else { now - SPEECH_RATE_STEP };
        let next = ((next / SPEECH_RATE_STEP).round() * SPEECH_RATE_STEP).clamp(SPEECH_RATE_MIN, SPEECH_RATE_MAX);
        if (next - now).abs() < 1e-3 {
            Err(if faster { "Already the fastest speech rate" } else { "Already the slowest speech rate" })
        } else {
            Ok(next)
        }
    }

    /// `change` as it is now: the same setting with the listener's current value.
    fn setting_now(&self, change: SettingChange) -> SettingChange {
        let c = &self.cfg;
        match change {
            SettingChange::AnnounceQuestions(_) => SettingChange::AnnounceQuestions(c.announce_questions),
            SettingChange::SpeakReplies(_) => SettingChange::SpeakReplies(c.speak_replies),
            SettingChange::Interpreter(_) => SettingChange::Interpreter(c.interpreter_on),
            SettingChange::DoneSound(_) => SettingChange::DoneSound(c.done_sound),
            SettingChange::Tones(_) => SettingChange::Tones(c.tones),
            SettingChange::ConfirmRun(_) => SettingChange::ConfirmRun(c.confirm_run),
            SettingChange::SpeechRate(_) => SettingChange::SpeechRate(c.speech_rate),
        }
    }

    /// A setting switched by voice: said back as it now is ("Tones are off"). Running commands
    /// without a "yes" needs a spoken "yes" first; a dry run changes nothing.
    fn change_setting(&mut self, mut entry: Entry, change: SettingChange, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<()> {
        let state = setting_state(change);
        if self.setting_now(change) == change {
            entry.result = Some("unchanged".into());
            self.record(&entry, on);
            let line = format!("{state} already");
            self.say(Some(Tone::Cancel), &line);
            on(Event::Notice { text: line });
            return Ok(());
        }
        if change == SettingChange::ConfirmRun(false) {
            let said = entry.text.clone().unwrap_or_default();
            let Some(e) = self.yes_for(CONFIRM_RUN_OFF, entry, None, said, source, on)? else {
                return Ok(());
            };
            entry = e;
        }
        if self.cfg.dry_run {
            entry.result = Some("dryRun".into());
            self.record(&entry, on);
            self.tone(Tone::Sent);
            on(Event::Notice { text: format!("{DRY_RUN} ({})", state.to_lowercase()) });
            return Ok(());
        }
        self.apply_setting(change, on);
        entry.result = Some("done".into());
        self.record(&entry, on);
        // At the new rate, and with or without tones as they now are.
        self.say(Some(Tone::Sent), &state);
        Ok(())
    }

    /// Puts `change` into effect in the running listener at once and asks the app to save it.
    fn apply_setting(&mut self, change: SettingChange, on: &mut dyn FnMut(Event)) {
        self.apply_live(change, on);
        on(Event::SettingChanged { change });
    }

    /// Settings the app saved ([`Config::pending`]), between utterances: the live changes take
    /// effect at once, the voice is picked when it changed, and the interpreter starts again
    /// when its model, thinking level or commands setting changed, as after an edit by voice.
    /// What only a listener restart applies is kept in the settings held but not acted on (the
    /// app restarts the listener for it).
    fn adopt_settings(&mut self, next: Settings, on: &mut dyn FnMut(Event)) {
        let effect = settings::effect(&self.settings_now(), &next);
        let running = self.interpreter.is_some();
        self.cfg.settings = next;
        for change in &effect.live {
            self.apply_live(*change, on);
        }
        // One turned on just now started with the new settings already.
        if effect.interpreter && running && self.cfg.interpreter_on {
            // Its omp ends before the new one starts.
            self.interpreter = None;
            self.start_interpreter(on);
        }
        if effect.models {
            let settings = self.cfg.settings.clone();
            self.effects.apply_models(&settings);
        }
        if effect.voice {
            self.apply_voice(false, on);
        }
    }

    /// Puts `change` into effect in the running listener.
    fn apply_live(&mut self, change: SettingChange, on: &mut dyn FnMut(Event)) {
        match change {
            SettingChange::AnnounceQuestions(announce) => {
                self.cfg.announce_questions = announce;
                if announce != AnnounceQuestions::Never {
                    self.effects.watch_events();
                }
            }
            SettingChange::SpeakReplies(when) => self.cfg.speak_replies = when,
            SettingChange::Interpreter(true) => {
                self.cfg.interpreter_on = true;
                if self.interpreter.is_none() {
                    self.start_interpreter(on);
                }
            }
            SettingChange::Interpreter(false) => {
                self.cfg.interpreter_on = false;
                // Its hidden omp ends (during a turn it is put away after the turn).
                self.interpreter = None;
            }
            SettingChange::DoneSound(sound) => {
                self.cfg.done_sound = sound;
                if sound {
                    self.effects.watch_events();
                }
            }
            SettingChange::Tones(tones) => {
                self.cfg.tones = tones;
                self.effects.set_tones(tones);
            }
            SettingChange::ConfirmRun(confirm) => self.cfg.confirm_run = confirm,
            SettingChange::SpeechRate(rate) => {
                self.cfg.speech_rate = rate;
                self.effects.set_speech_rate(rate);
            }
        }
    }

    /// The settings as they are now: those the listener started from (with the edits by voice
    /// since), with the values it acts on.
    fn settings_now(&self) -> Settings {
        let c = &self.cfg;
        let mut s = c.settings.clone();
        for change in [
            SettingChange::AnnounceQuestions(c.announce_questions),
            SettingChange::SpeakReplies(c.speak_replies),
            SettingChange::Interpreter(c.interpreter_on),
            SettingChange::DoneSound(c.done_sound),
            SettingChange::Tones(c.tones),
            SettingChange::ConfirmRun(c.confirm_run),
            SettingChange::SpeechRate(c.speech_rate),
        ] {
            change.apply(&mut s);
        }
        s
    }

    /// "roll call": one short line per omp session, read aloud.
    fn roll_call(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        let found = self.effects.sessions();
        entry.kind = "rollCall".into();
        let text = roll_call_text(&found);
        if text.is_empty() {
            entry.result = Some("nothing".into());
            self.record(&entry, on);
            self.say(None, NO_SESSIONS);
            on(Event::Notice { text: NO_SESSIONS.into() });
            return;
        }
        self.read_out(entry, None, &text, "reading what each session is doing".into(), None, on);
    }

    /// The live omp session in the block on screen in Tern, when Tern is on and that block runs
    /// omp.
    fn shown_session(&mut self, found: &Sessions) -> Option<Session> {
        if !self.cfg.tern_enabled {
            return None;
        }
        let blocks = self.effects.tern_blocks(&self.cfg.tern_window).ok()?;
        let shown = blocks.iter().find(|b| b.focused && b.is_omp)?;
        match interpreter::block_session(shown, found)? {
            (s, Some(_)) => Some(s.clone()),
            (_, None) => None,
        }
    }

    /// A learned "how is <session> doing": its state and open dialogs, then its last reply, read
    /// like "read that" (a long one summarized).
    fn read_session(&mut self, mut entry: Entry, s: Session, status: &Status, on: &mut dyn FnMut(Event)) {
        entry.target = Some(s.folder.clone());
        let reply = match self.effects.last(&s) {
            Ok(last) => last.unwrap_or_default(),
            Err(e) => return self.fail(entry, Some(s.folder), format!("{e:#}"), on),
        };
        let whole = speech::readable(&reply, usize::MAX);
        let last = match self.summary_of(&s, &reply, &whole, on) {
            Some(summary) => summary,
            None => speech::readable(&reply, self.cfg.read_max_chars),
        };
        let text = status_text(&s.folder, status, &last);
        let notice = format!("reading how {} is doing", s.folder);
        let asks = whole.ends_with('?') || status.pending.ask.as_ref().is_some_and(|a| a.questions.len() == 1);
        self.read_out(entry, Some(s.folder.clone()), &text, notice, asks.then_some(&s), on);
    }

    /// Reads `text` aloud and records it; says why when nothing can be heard. `asker`: the text
    /// asks something of the user for that session, so the answer window opens once it is read.
    fn read_out(
        &mut self,
        mut entry: Entry,
        folder: Option<String>,
        text: &str,
        notice: String,
        asker: Option<&Session>,
        on: &mut dyn FnMut(Event),
    ) {
        if self.read_aloud(text).is_zero() {
            let (result, message) =
                if self.cfg.speech { ("error", READ_FAILED) } else { ("speechOff", SPEECH_OFF) };
            self.tone(Tone::Error);
            entry.result = Some(result.into());
            self.record(&entry, on);
            on(Event::Error { target: folder, message: message.into() });
            return;
        }
        entry.result = Some("read".into());
        self.record(&entry, on);
        on(Event::Notice { text: notice });
        if let Some(s) = asker {
            self.expect_answer(s.session_id.clone(), s.folder.clone());
        }
    }

    /// "tell <name> <text>": sends `text` to the named session, which becomes the voice target.
    /// A name the interpreter taught (a learned shortcut) works too. Else the whole "tell …" text
    /// is free speech.
    fn tell(
        &mut self,
        entry: Entry,
        name: &str,
        text: &str,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let started = Instant::now();
        let found = self.effects.sessions();
        if let Some((s, rest)) = find_named(&found.live, name, text) {
            let s = s.clone();
            self.deliver(entry, s, rest, "tell", latency, started, on);
            return Ok(());
        }
        let whole = tell_text(entry.transcript.as_deref().unwrap_or_default(), name, text);
        if let Some((shortcut, s, rest)) = self.learned_name(&found, name, text) {
            let mut entry = entry;
            self.shortcut_start(&mut entry, &shortcut, &whole, on);
            self.deliver(entry, s, rest, "learned", latency, started, on);
            self.shortcut_done(&shortcut, &whole, on);
            return Ok(());
        }
        self.free_speech_in(&found, entry, whole, latency, started, source, on)
    }

    /// "switch to <name>": the named session becomes the voice target. No session by that name
    /// ("switch to the dev branch and rebase"): the whole "switch to …" text is free speech.
    fn switch(
        &mut self,
        mut entry: Entry,
        name: &str,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let started = Instant::now();
        let found = self.effects.sessions();
        let Some(target) = omp::find_by_name(&found.live, name).cloned() else {
            let whole = switch_text(entry.transcript.as_deref().unwrap_or_default(), name);
            return self.free_speech_in(&found, entry, whole, latency, started, source, on);
        };
        self.memory().last_used = Some(target.file.clone());
        entry.kind = "switch".into();
        entry.target = Some(target.folder.clone());
        entry.result = Some("switched".into());
        self.record(&entry, on);
        self.say(None, &format!("Switched to {}", target.folder));
        on(Event::Switched { target: target.folder });
        Ok(())
    }

    /// Free speech: see [`Listener::free_speech_in`].
    fn free_speech(
        &mut self,
        entry: Entry,
        text: String,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let started = Instant::now();
        let found = self.effects.sessions();
        self.free_speech_in(&found, entry, text, latency, started, source, on)
    }

    /// Free speech (no fixed phrase) is the interpreter's, once an open dialog in
    /// the voice target and then a learned shortcut had their try; without an interpreter it is a
    /// prompt for the voice target.
    #[allow(clippy::too_many_arguments)]
    fn free_speech_in(
        &mut self,
        found: &Sessions,
        entry: Entry,
        text: String,
        latency: Latency,
        started: Instant,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        if self.interpreter.is_some() {
            // In the answer window the words are the asker's: a text question takes them whole.
            let window = self.aim.is_some();
            let dialog = match self.target(found) {
                Pick::Live((target, status)) => {
                    self.dialog_reply(target, status, &text, window).map(|reply| (target.clone(), reply))
                }
                _ => None,
            };
            if let Some((target, reply)) = dialog {
                self.reply_to_dialog(entry, target, reply, text, on);
                return Ok(());
            }
            // The interpreter stays in place: a shortcut's reading may summarize with it.
            if let Some((shortcut, fast)) = self.shortcut(found, &text) {
                return self.run_shortcut(entry, &shortcut, fast, &text, found, latency, source, on);
            }
        }
        let Some(mut interpreter) = self.interpreter.take() else {
            self.prompt_in(found, entry, text, latency, started, on);
            return Ok(());
        };
        let result = self.interpret(&mut *interpreter, found, entry, text, latency, started, source, on);
        // "turn off the interpreter" during the turn ends it once the turn is over; a new model,
        // thinking level or commands setting starts it again then.
        if self.cfg.interpreter_on {
            if std::mem::take(&mut self.restart_interpreter) {
                // Its omp ends before the new one starts.
                drop(interpreter);
                self.start_interpreter(on);
            } else {
                self.interpreter = Some(interpreter);
            }
        }
        self.restart_interpreter = false;
        result
    }

    /// Starts an interpreter as the settings say now ([`Listener::interpreter_options`]).
    fn start_interpreter(&mut self, on: &mut dyn FnMut(Event)) {
        let options = self.interpreter_options();
        match self.make_interpreter.as_mut() {
            Some(make) => {
                on(Event::Notice { text: format!("starting the interpreter ({})", options_text(&options)) });
                self.interpreter = Some(make(&options));
            }
            None => on(Event::Warning { message: "no interpreter can be started here".into() }),
        }
    }

    /// The learned shortcut for free speech `text`, if it can be done now: its tab or session is
    /// still there. Else the interpreter gets the speech.
    fn shortcut(&mut self, found: &Sessions, text: &str) -> Option<(Shortcut, Fast)> {
        if !self.cfg.learn {
            return None;
        }
        let shortcut = self.learned().for_words(&router::phrase_key(text))?.clone();
        let fast = match &shortcut.action {
            learned::Action::ShowTab { .. } | learned::Action::ShowSessionTab { .. } if self.cfg.tern_enabled => {
                let blocks = self.effects.tern_blocks(&self.cfg.tern_window).ok()?;
                Fast::Tab(learned::find_tab(&blocks, found, &shortcut.action)?, blocks)
            }
            learned::Action::ReadSession { session } => {
                let (s, status) = learned::live_session(found, session)?;
                Fast::Read(s.clone(), status.clone())
            }
            learned::Action::StopSession { session } => Fast::Stop(learned::live_session(found, session)?.0.clone()),
            learned::Action::Tool { tool, args } => match tool.as_str() {
                "omp_session" | "text_box" => {
                    let (s, _) = learned::live_session(found, args["session"].as_str()?)?;
                    let cmd = if tool == "text_box" {
                        OmpCommand::TextBox(interpreter::text_box_arg(args).ok()?)
                    } else {
                        interpreter::omp_session_arg(args).ok()?
                    };
                    Fast::Omp(s.clone(), cmd)
                }
                "tern_layout" if self.cfg.tern_enabled => Fast::Tern(interpreter::tern_layout_arg(args).ok()?),
                "open_app" => Fast::App(Call { id: String::new(), name: tool.clone(), args: args.clone() }),
                "settings" | "read_history" | "prompt_queue" | "inspect_project" | "background_commands" => {
                    let mut args = args.clone();
                    if let Some(name) = args["session"].as_str() {
                        args["session"] = learned::live_session(found, name)?.0.folder.clone().into();
                    }
                    Fast::Reading(Call { id: String::new(), name: tool.clone(), args })
                }
                "read_ui" => {
                    let session = match args["session"].as_str() {
                        Some(name) => Some(learned::live_session(found, name)?.0.folder.clone()),
                        None => None,
                    };
                    let tern = interpreter::ui_target_arg(args).ok()? == UiTarget::Tern;
                    Fast::Screen(session, if tern { ScreenCommand::ReadTern } else { ScreenCommand::Read })
                }
                _ => return None,
            },
            _ => return None,
        };
        Some((shortcut, fast))
    }

    /// Does a shortcut's action at once, as the fixed phrase for it would.
    #[allow(clippy::too_many_arguments)]
    fn run_shortcut(
        &mut self,
        mut entry: Entry,
        shortcut: &Shortcut,
        fast: Fast,
        said: &str,
        found: &Sessions,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        self.shortcut_start(&mut entry, shortcut, said, on);
        match fast {
            Fast::Tab(n, blocks) => self.show_tab(entry, n, &blocks, describe(&TernCommand::ShowTab(n)), on),
            Fast::Read(s, status) => self.read_session(entry, s, &status, on),
            Fast::Stop(s) => self.abort(entry, s, on),
            Fast::Omp(s, cmd) => self.omp_command_in(entry, cmd, s, found, source, on)?,
            Fast::Tern(op) => self.tern_op(entry, op, "", latency, source, on)?,
            Fast::Reading(call) => self.learned_reading(entry, &call, found, latency, source, on)?,
            Fast::App(call) => self.learned_app(entry, &call, found, latency, source, on)?,
            Fast::Screen(session, cmd) => self.screen(entry, session, cmd, "", latency, source, on)?,
        }
        self.shortcut_done(shortcut, said, on);
        Ok(())
    }

    /// A learned reading of the settings, the history, a prompt queue or a project: done again
    /// as the interpreter did it, and what it found said in two sentences (by the interpreter's
    /// model when it is there, [`Listener::summarize`]).
    fn learned_reading(
        &mut self,
        entry: Entry,
        call: &Call,
        found: &Sessions,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let ctx = Ctx { found, blocks: Err(""), started: Instant::now(), latency, wake_word: entry.wake_word.clone() };
        let (ok, text) = self.act(call, &ctx, &mut Done::default(), source, on)?;
        let target = call.args["session"].as_str().map(str::to_string);
        if !ok {
            self.fail(entry, target, text, on);
            return Ok(());
        }
        let said = self.summarize(&speech::readable(&text, SUMMARY_SOURCE_CHARS), on);
        let notice = format!("reading: {}", interpreter::action_label(&call.name, &call.args));
        self.read_out(entry, target, &said, notice, None, on);
        Ok(())
    }

    /// A learned "open <app>": done again as the interpreter did it (a game in front still asks
    /// for a "yes"); the sent tone once it opened, else what happened is said.
    fn learned_app(
        &mut self,
        mut entry: Entry,
        call: &Call,
        found: &Sessions,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let ctx = Ctx { found, blocks: Err(""), started: Instant::now(), latency, wake_word: entry.wake_word.clone() };
        let mut done = Done::default();
        let (ok, text) = self.act(call, &ctx, &mut done, source, on)?;
        entry.target = done.target.clone();
        match (ok, done.changed > 0) {
            (true, true) => {
                entry.result = Some(if self.cfg.dry_run { "dryRun" } else { "done" }.into());
                self.record(&entry, on);
                self.tone(Tone::Sent);
            }
            // Several apps match: which one is asked.
            (true, false) => {
                entry.result = Some("answered".into());
                self.record(&entry, on);
                self.say(None, &text);
                on(Event::Notice { text });
            }
            (false, _) if text == NOT_DONE => {
                entry.result = Some("declined".into());
                self.record(&entry, on);
                self.tone(Tone::Cancel);
            }
            (false, _) => {
                self.say(Some(Tone::Error), &text);
                entry.kind = "error".into();
                entry.result = Some(text.clone());
                self.record(&entry, on);
                on(Event::Error { target: None, message: text });
            }
        }
        Ok(())
    }

    /// The session a learned "tell" name stands for (the name being `name` plus up to three
    /// words of `text`, longest first), and the message; only with the interpreter on.
    fn learned_name(&self, found: &Sessions, name: &str, text: &str) -> Option<(Shortcut, Session, String)> {
        if self.interpreter.is_none() || !self.cfg.learn {
            return None;
        }
        let store = self.learned();
        name_splits(name, text).into_iter().rev().find_map(|(spoken, rest)| {
            let shortcut = store.for_name(&spoken)?;
            let learned::Action::Tell { session } = &shortcut.action else {
                return None;
            };
            let (s, _) = learned::live_session(found, session)?;
            Some((shortcut.clone(), s.clone(), without_to(rest).to_string()))
        })
    }

    /// Before a shortcut's action: its event, and the history entry marked as a shortcut's.
    fn shortcut_start(&mut self, entry: &mut Entry, shortcut: &Shortcut, said: &str, on: &mut dyn FnMut(Event)) {
        let action = shortcut.action.label();
        on(Event::Shortcut { said: said.trim().to_string(), action: action.clone() });
        entry.kind = "learned".into();
        entry.text = Some(said.trim().to_string());
        entry.actions = Some(vec![action]);
    }

    /// After a shortcut's action: the use counted, and "not that" possible until a minute after
    /// its sound ends. A dry run changes nothing.
    fn shortcut_done(&mut self, shortcut: &Shortcut, said: &str, on: &mut dyn FnMut(Event)) {
        if self.cfg.dry_run {
            return;
        }
        let used = self.learned().used(&shortcut.id(), interpreter::now_ms());
        if let Err(e) = used {
            on(Event::Warning { message: format!("couldn't save learned shortcuts: {e:#}") });
        }
        let now = Instant::now();
        let at = self.guard.until.map_or(now, |end| end.max(now));
        self.recent = Some(Recent { id: shortcut.id(), said: said.trim().to_string(), at });
    }

    /// After an interpreter turn that did one action that can be learned: one more hit for the
    /// words `said` ([`learned::Store::saw`]).
    fn learn(&mut self, said: &str, seen: Seen, on: &mut dyn FnMut(Event)) {
        let (key, shown, action) = match seen {
            Seen::Action(action) => (router::phrase_key(said), said.trim().to_string(), action),
            Seen::Prompted { session, text } => {
                let Some(name) = learned::tell_name(said, &text) else {
                    return;
                };
                let shown = format!("tell {name} …");
                (name, shown, learned::Action::Tell { session })
            }
        };
        if key.is_empty() {
            return;
        }
        let label = action.label();
        let saw = self.learned().saw(&key, &shown, action, interpreter::now_ms());
        match saw {
            Ok(true) => on(Event::Learned { said: shown, action: label }),
            Ok(false) => {}
            Err(e) => on(Event::Warning { message: format!("couldn't save learned shortcuts: {e:#}") }),
        }
    }

    /// "not that" right after a shortcut: it is forgotten, and a reading still going stops.
    fn forget(&mut self, mut entry: Entry, recent: Recent, on: &mut dyn FnMut(Event)) {
        self.effects.stop_sound();
        entry.kind = "learned".into();
        entry.text = Some(recent.said.clone());
        let forgot = self.learned().forget(Some(&recent.id));
        if let Err(e) = forgot {
            return self.fail(entry, None, format!("couldn't forget the shortcut: {e:#}"), on);
        }
        entry.result = Some("forgot".into());
        self.record(&entry, on);
        self.say(Some(Tone::Cancel), FORGOT);
        on(Event::Forgot { said: recent.said });
    }

    /// One interpreter turn: the speech and the state go in; each action it asks for is carried
    /// out here under the fixed phrases' rules (never typing into omp, a spoken "yes" before a
    /// command); its reply is spoken per `interpreter.speak`. A turn that fails before asking
    /// for anything leaves the speech to the voice target as a prompt, as without an interpreter.
    #[allow(clippy::too_many_arguments)]
    fn interpret(
        &mut self,
        interpreter: &mut dyn Interpret,
        found: &Sessions,
        mut entry: Entry,
        text: String,
        mut latency: Latency,
        started: Instant,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let blocks = if self.cfg.tern_enabled {
            self.effects.tern_blocks(&self.cfg.tern_window).map_err(|e| format!("Tern isn't available: {e:#}"))
        } else {
            Err(TERN_OFF.to_string())
        };
        let ctx = Ctx {
            found,
            blocks: blocks.as_deref().map_err(String::as_str),
            started,
            latency: latency.clone(),
            wake_word: entry.wake_word.clone(),
        };
        let last_used = self.voice_file(found);
        let mut state = interpreter::state_text(ctx.blocks, found, last_used.as_deref(), interpreter::now_ms());
        if let Some(line) = self.screen_state(ctx.blocks, found) {
            state.push('\n');
            state.push_str(&line);
        }
        if let Some(line) = interpreter::commands_state_line(&self.effects.command_list()) {
            state.push('\n');
            state.push_str(&line);
        }
        let message = format!("{}{text}\n\n{state}", self.cfg.voice_tag);
        let mut done = Done::default();
        let thinking = Instant::now();
        let ended = match interpreter.begin(&message) {
            Err(e) => Err(e),
            Ok(()) => loop {
                match interpreter.next() {
                    Ok(Step::Call(call)) => {
                        let (ok, answer) = self.act(&call, &ctx, &mut done, source, on)?;
                        if let Err(e) = interpreter.respond(&call, ok, &answer) {
                            break Err(e);
                        }
                    }
                    Ok(Step::Done { reply }) => break Ok(reply),
                    Err(e) => break Err(e),
                }
            },
        };
        latency.interpret = Some(ms(thinking.elapsed()));
        entry.text = Some(text.clone());
        let reply = match ended {
            Ok(reply) => reply,
            Err(e) if done.actions.is_empty() => {
                on(Event::Warning { message: format!("interpreter: {e:#}; sent as a prompt") });
                entry.text = None;
                self.prompt_in(found, entry, text, latency, started, on);
                return Ok(());
            }
            Err(e) => {
                entry.actions = Some(done.actions);
                entry.latency_ms = Some(latency);
                self.fail(entry, done.target, format!("interpreter: {e:#}"), on);
                return Ok(());
            }
        };
        self.turn_feedback(&done, &reply);
        let ignored = done.ignored && done.changed == 0;
        // One action that worked and can be learned: the words are on their way to a shortcut.
        let seen = if done.actions.len() == 1 && !done.failed && !done.ignored { done.seen.take() } else { None };
        entry.kind = "interpreted".into();
        entry.result = Some(done.result(self.cfg.dry_run, !reply.is_empty()).into());
        entry.target = done.target;
        entry.actions = Some(done.actions);
        entry.reply = (!reply.is_empty()).then(|| reply.clone());
        entry.latency_ms = Some(latency);
        self.record(&entry, on);
        on(Event::Interpreted { said: text.clone(), reply, ignored });
        if let Some(seen) = seen
            && self.cfg.learn
            && !self.cfg.dry_run
        {
            self.learn(&text, seen, on);
        }
        Ok(())
    }

    /// Carries out one action the interpreter asked for; returns whether it worked and what to
    /// tell the interpreter. Errors only when the microphone fails during a spoken "yes".
    fn act(
        &mut self,
        call: &Call,
        ctx: &Ctx,
        done: &mut Done,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<(bool, String)> {
        let a = &call.args;
        let label = interpreter::action_label(&call.name, a);
        // `None`: it waited for a spoken "yes" and didn't get one.
        let acted = match call.name.as_str() {
            "show_tab" => Some(self.act_show_tab(a, ctx, done, on)),
            "prompt_session" => Some(self.act_prompt(a, ctx, done, on)),
            "stop_session" => Some(self.act_stop(a, ctx, done, on)),
            "read_session" => Some(self.act_read_session(a, ctx)),
            "read_state" => Some(self.act_read_state(a, ctx)),
            "run_in_shell" => self.act_run(a, ctx, done, source, on)?,
            "send_keys" => Some(self.act_keys(a, ctx, done, on)),
            "read_screen" => Some(self.act_read_screen(a, ctx)),
            "scroll" => Some(self.act_scroll(a, ctx, done, on)),
            "close_tab" => self.act_close(a, ctx, done, source, on)?,
            "omp_session" => self.act_omp_session(a, ctx, done, &label, source, on)?,
            "slash_command" => self.act_slash(a, ctx, done, &label, source, on)?,
            "text_box" => self.act_text_box(a, ctx, done, &label, source, on)?,
            "set_model" => Some(self.act_set_model(a, ctx, done, on)),
            "answer_dialog" => Some(self.act_answer_dialog(a, ctx, done, on)),
            "side_question" => Some(self.act_side_question(a, ctx, done, on)),
            "tern_layout" => self.act_tern_layout(a, ctx, done, source, on)?,
            "wait_for_done" => Some(self.act_wait(a, ctx, done, on)),
            "read_scrollback" => Some(self.act_read_scrollback(a, ctx)),
            "settings" => self.act_settings(a, done, &label, source, on)?,
            "read_history" => Some(self.act_read_history(a)),
            "prompt_queue" => self.act_prompt_queue(a, ctx, done, &label, source, on)?,
            "inspect_project" => Some(self.act_inspect_project(a, ctx)),
            "read_ui" => Some(self.act_read_ui(a, ctx)),
            "operate_ui" => self.act_operate_ui(a, ctx, done, &label, source, on)?,
            "app_window" => Some(self.act_app_window(a, done, on)),
            "open_app" => self.act_open_app(a, ctx, done, &label, source, on)?,
            "run_command" => self.act_run_command(a, ctx, done, &label, source, on)?,
            "background_commands" => Some(self.act_background(a, ctx, done, on)),
            "ignore" => {
                done.ignored = true;
                Some(Ok("Ignored.".into()))
            }
            other => Some(Err(format!("There is no tool {other}."))),
        };
        let Some(acted) = acted else {
            done.actions.push(format!("{label} → not confirmed"));
            let why = match call.name.as_str() {
                "run_in_shell" | "run_command" => NOT_CONFIRMED,
                "close_tab" => NOT_CLOSED,
                _ => NOT_DONE,
            };
            return Ok((false, why.into()));
        };
        Ok(match acted {
            Ok(answer) => {
                done.actions.push(label);
                done.seen = learnable(call, ctx);
                (true, answer)
            }
            Err(why) => {
                done.failed = true;
                done.actions.push(format!("{label} → {why}"));
                (false, why)
            }
        })
    }

    /// A tool's spoken "yes" to `question`: `Ok(())` on a yes; `Err(None)` when they didn't say
    /// yes (reported as declined); `Err(Some(why))` when listening stopped or the reply failed.
    fn tool_yes(
        &mut self,
        question: &str,
        action: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Result<(), Option<String>>> {
        Ok(match self.confirm(question, source, on)? {
            Reply::Yes => Ok(()),
            Reply::No => {
                on(Event::Declined { action: action.to_string() });
                Err(None)
            }
            Reply::Stopped => Err(Some("Not done: listening stopped.".into())),
            Reply::Failed(message) => Err(Some(format!("Not done: {message}"))),
        })
    }

    /// `omp_session`: like the omp session phrases, on the session named; setting or dropping a
    /// goal and quitting after a spoken "yes".
    fn act_omp_session(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let parsed = ctx.session(a).and_then(|(s, _)| Ok((s.clone(), interpreter::omp_session_arg(a)?)));
        let (s, cmd) = match parsed {
            Ok(p) => p,
            Err(why) => return Ok(Some(Err(why))),
        };
        if let Some(question) = omp_question(&cmd, &s.folder) {
            match self.tool_yes(&question, label, source, on)? {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(why)) => return Ok(Some(Err(why))),
            }
        }
        let reads = omp_reads(&cmd);
        if self.cfg.dry_run && !reads {
            done.did(s.folder.clone());
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        Ok(Some(match omp_do(&mut *self.effects, &cmd, &s) {
            Ok(line) => {
                if !reads {
                    done.did(s.folder.clone());
                }
                on(Event::Notice { text: line.clone() });
                Ok(line)
            }
            Err(e) => Err(omp_error(&s.folder, &e, omp_restart(&cmd))),
        }))
    }

    /// `slash_command`: like "slash …", the command as typed; one that ends or wipes something
    /// after a spoken "yes".
    fn act_slash(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        const RESTART: &str = "run its commands by voice";
        let parsed = ctx.session(a).and_then(|(s, _)| Ok((s.clone(), interpreter::text_arg(a, "command")?)));
        let (s, typed) = match parsed {
            Ok(p) => p,
            Err(why) => return Ok(Some(Err(why))),
        };
        let folder = s.folder.clone();
        let commands = match self.effects.commands(&s) {
            Ok(c) => c,
            Err(e) => return Ok(Some(Err(omp_error(&folder, &e, RESTART)))),
        };
        let (text, wipes) = match slash_text(typed.trim_start_matches('/'), &commands, &folder) {
            Ok(found) => found,
            Err(line) => return Ok(Some(Err(format!("{line}.")))),
        };
        if wipes {
            match self.tool_yes(&format!("Run {text} in {folder}?"), label, source, on)? {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(why)) => return Ok(Some(Err(why))),
            }
        }
        if self.cfg.dry_run {
            done.did(folder);
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        Ok(Some(match self.effects.run_command(&s, &text) {
            Ok(()) => {
                done.did(folder.clone());
                let line = format!("{folder}: ran {text}");
                on(Event::Notice { text: line.clone() });
                Ok(line)
            }
            Err(e) if text_box_busy(&e) => Err(format!("{folder}: the text box isn't empty; send or clear it first.")),
            Err(e) => Err(omp_error(&folder, &e, RESTART)),
        }))
    }

    /// `text_box`: like the text box phrases; clearing several lines after a spoken "yes".
    fn act_text_box(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        const RESTART: &str = "use its text box by voice";
        let parsed = ctx.session(a).and_then(|(s, _)| Ok((s.clone(), interpreter::text_box_arg(a)?)));
        let (s, action) = match parsed {
            Ok(p) => p,
            Err(why) => return Ok(Some(Err(why))),
        };
        let folder = s.folder.clone();
        if matches!(action, TextBox::Read | TextBox::Clear) {
            let c = match self.effects.composer(&s) {
                Ok(c) => c,
                Err(e) => return Ok(Some(Err(omp_error(&folder, &e, RESTART)))),
            };
            if action == TextBox::Read {
                return Ok(Some(Ok(box_report(&c))));
            }
            let lines = c.text.trim().lines().count();
            if lines > 1 {
                match self.tool_yes(&format!("Clear the text box in {folder}? It has {lines} lines."), label, source, on)? {
                    Ok(()) => {}
                    Err(None) => return Ok(None),
                    Err(Some(why)) => return Ok(Some(Err(why))),
                }
            }
        }
        if self.cfg.dry_run {
            done.did(folder);
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        Ok(Some(match box_edit(&mut *self.effects, &s, &action) {
            Ok(line) => {
                done.did(folder);
                on(Event::Notice { text: line.clone() });
                Ok(line)
            }
            Err(e) => Err(omp_error(&folder, &e, RESTART)),
        }))
    }

    /// `side_question`: like "side question: …"; the answer is read aloud when it comes, with a
    /// history entry of its own.
    fn act_side_question(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let (s, _) = ctx.session(a)?;
        let text = interpreter::text_arg(a, "text")?;
        done.did(s.folder.clone());
        if self.cfg.dry_run {
            return Ok(DRY_RUN.into());
        }
        let entry = Entry {
            id: history::new_id(),
            time: history::now_utc(),
            kind: "session".into(),
            wake_word: ctx.wake_word.clone(),
            target: Some(s.folder.clone()),
            text: Some(format!("side question: {text}")),
            ..Entry::default()
        };
        self.effects.start_side_question(entry, s, text);
        on(Event::Notice { text: format!("asked {} a side question; the answer is read when it comes", s.folder) });
        Ok("Asked; the answer is read aloud when it comes.".into())
    }

    /// `tern_layout`: like the Tern phrases for tabs, panes and the view; what may bring Tern to
    /// the front is refused during a game, and what can't be undone waits for a spoken "yes".
    fn act_tern_layout(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let op = match interpreter::tern_layout_arg(a) {
            Ok(op) => op,
            Err(why) => return Ok(Some(Err(why))),
        };
        let blocks = match ctx.blocks {
            Ok(b) => b,
            Err(why) => return Ok(Some(Err(format!("{why}.")))),
        };
        let action = describe_op(&op);
        let (act, question, target) = match op {
            TernOp::Paste(text) => {
                let block = if a["tab"].is_null() {
                    tern::pick_block(blocks, self.last_block.as_deref()).ok_or_else(|| "Which tab? No plain shell tab is showing.".to_string())
                } else {
                    ctx.shell(a).map(|(_, b)| b)
                };
                let block = match block {
                    Ok(b) => b,
                    Err(why) => return Ok(Some(Err(why))),
                };
                let question = self.cfg.confirm_run.then(|| format!("Paste {text}?"));
                (TernAct::Paste { block: block.id.clone(), text }, question, Some(block_tab(block)))
            }
            op => {
                let forward = brings_tern_forward(&op);
                match self.resolve(op, blocks) {
                    Resolved::Act { act, question, target } => {
                        if forward && self.effects.in_game() {
                            return Ok(Some(Err(format!("{NOT_IN_GAME}: that may bring Tern to the front."))));
                        }
                        (act, question, target)
                    }
                    Resolved::NoPane => return Ok(Some(Err("No tab is showing.".into()))),
                    Resolved::NoFolder => return Ok(Some(Err("No tab or omp session is in a folder by that name.".into()))),
                }
            }
        };
        if let Some(question) = question {
            match self.tool_yes(&question, &action, source, on)? {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(why)) => return Ok(Some(Err(why))),
            }
        }
        let name = target.unwrap_or_else(|| "Tern".into());
        if self.cfg.dry_run {
            done.did(name);
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        Ok(Some(match self.effects.tern_act(&act) {
            Ok(acted) => {
                self.tern_acted(&act, &acted);
                done.did(name.clone());
                on(Event::Terminal { block: name, action });
                Ok(act_line(&act, &acted).map_or_else(|| "Done.".into(), |line| format!("{line}.")))
            }
            Err(e) => Err(format!("Tern: {e:#}")),
        }))
    }

    /// After a Tern change: a new plain block, or the one pasted into, is the terminal voice uses
    /// next.
    fn tern_acted(&mut self, act: &TernAct, acted: &Acted) {
        match (act, acted) {
            (_, Acted::Opened(Some(b))) if !b.is_omp => self.last_block = Some(b.id.clone()),
            (TernAct::Paste { block, .. }, _) => self.last_block = Some(block.clone()),
            _ => {}
        }
    }

    /// `wait_for_done`: like "tell me when it's done", for a plain shell tab (else the terminal
    /// last used); the end comes with the done tone, after the turn.
    fn act_wait(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let blocks = ctx.blocks.map_err(|why| format!("{why}."))?;
        let block = if a["tab"].is_null() {
            tern::pick_block(blocks, self.last_block.as_deref()).ok_or("Which tab? No plain shell tab is showing.")?
        } else {
            let (n, block) = ctx.tab(a)?;
            if block.is_omp {
                return Err(format!("Tab {n} runs omp: its runs end with the done sound already."));
            }
            block
        };
        let tab = block_tab(block);
        done.did(tab.clone());
        if self.cfg.dry_run {
            return Ok(DRY_RUN.into());
        }
        self.effects.tern_wait(block, &tab).map_err(|e| format!("Tern: {e:#}"))?;
        self.last_block = Some(block.id.clone());
        on(Event::Terminal { block: tab.clone(), action: describe_op(&TernOp::WaitDone) });
        Ok(format!("Waiting for {tab}; the done sound plays when it finishes."))
    }

    /// `read_scrollback`: like "read the scrollback" / "read the last <n> lines", in a tab (omp
    /// ones too) or the terminal last used; changes nothing.
    fn act_read_scrollback(&mut self, a: &Value, ctx: &Ctx) -> Result<String, String> {
        let blocks = ctx.blocks.map_err(|why| format!("{why}."))?;
        let block = if a["tab"].is_null() {
            tern::pick_block(blocks, self.last_block.as_deref()).ok_or("Which tab? No plain shell tab is showing.")?
        } else {
            ctx.tab(a)?.1
        };
        let lines = match &a["lines"] {
            Value::Null => None,
            v => Some(
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|t| t.trim().parse().ok()))
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| (1..=100).contains(n))
                    .ok_or("Give lines as a number from 1 to 100.")?,
            ),
        };
        let screen = self.effects.tern_scrollback(block).map_err(|e| format!("Tern: {e:#}"))?;
        let text = lines.map_or(screen.clone(), |n| last_lines(&screen, n));
        let tail = interpreter::screen_tail(&text, SCREEN_CHARS);
        Ok(if tail.is_empty() { "Nothing on screen.".into() } else { tail })
    }

    /// `settings`: reads any setting, or changes one as the Settings window's save would check
    /// it. A change that can stop voice from working or loosens safety waits for a spoken "yes"
    /// ([`settings::needs_yes`]); its live part takes effect at once, the interpreter's own model,
    /// thinking level and commands when its omp starts again after this turn, the rest when the
    /// listener starts again (the tray app restarts it once no utterance is handled:
    /// [`Config::busy`]). A model for the interpreter is checked against the models omp can use
    /// ([`Listener::usable_models`]) and saved as `provider/id`. `asleep` true is "go to sleep";
    /// the speech rate "faster" / "slower" a step.
    fn act_settings(
        &mut self,
        a: &Value,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let edit = match interpreter::settings_arg(a) {
            Err(why) => return Ok(Some(Err(why))),
            Ok(SettingsRequest::Read(path)) => {
                let read = self.settings_now().read_by_voice(&path).map_err(|e| format!("{e:#}."));
                return Ok(Some(read.map(|(shown, value)| if shown.is_empty() { value.to_string() } else { format!("{shown}: {value}") })));
            }
            Ok(SettingsRequest::Sleep(true)) => {
                done.did("app".into());
                self.cfg.asleep.store(true, Ordering::Relaxed);
                self.follow = None;
                on(Event::Sleep { asleep: true });
                return Ok(Some(Ok("Asleep: only \"wake up\" acts until then.".into())));
            }
            Ok(SettingsRequest::Sleep(false)) => return Ok(Some(Ok(format!("{AWAKE} already.")))),
            Ok(SettingsRequest::Options { path, query }) => return Ok(Some(self.settings_options(&path, query.as_deref()))),
            Ok(SettingsRequest::RateStep(faster)) => match self.rate_step(faster) {
                Ok(rate) => SettingsEdit { op: EditOp::Set, path: "feedback.speechRate".into(), value: Value::from(rate) },
                Err(line) => return Ok(Some(Ok(format!("{line}.")))),
            },
            Ok(SettingsRequest::Edit(edit)) => edit,
        };
        let old = self.settings_now();
        // Custom models and their keys: only in the Settings window. By the path's first step as
        // it is read (any spelling), and by what the edit would change.
        let refused = || {
            Ok(Some(Err(
                "Your own models (and their keys) are added, changed and removed only in the Settings window, under Models; by voice you can switch to one with stt.model or tts.model."
                    .into(),
            )))
        };
        if settings::is_models_path(&edit.path) {
            return refused();
        }
        let edit = with_model_id(edit, &old);
        let new = match old.edited(&edit) {
            Ok(new) => new,
            Err(e) => return Ok(Some(Err(format!("{e:#}.")))),
        };
        if new.models != old.models {
            return refused();
        }
        let (edit, new) = match with_model_checked(edit, &old, new, || self.usable_models()) {
            Ok(checked) => checked,
            Err(why) => return Ok(Some(Err(why))),
        };
        let new = if new.tts == old.tts {
            new
        } else {
            let voices = self.effects.voices();
            let new = match with_voice_checked(new, &old, &voices) {
                Ok(new) => new,
                Err(why) => return Ok(Some(Err(why))),
            };
            // A neural model not downloaded yet: downloaded after a yes, picked once in place.
            let missing = voices.iter().any(|v| v.model == new.tts.model && !v.installed);
            if new.tts.model != old.tts.model && missing {
                return self.download_voice(new.tts, label, done, source, on);
            }
            new
        };
        if new == old {
            return Ok(Some(Ok(format!("{} is already so; nothing changed.", edit.path.trim()))));
        }
        if let Some(question) = settings::needs_yes(&old, &new) {
            match self.tool_yes(&question, label, source, on)? {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(why)) => return Ok(Some(Err(why))),
            }
        }
        done.did("app".into());
        if self.cfg.dry_run {
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        let effect = settings::effect(&old, &new);
        for change in &effect.live {
            self.apply_live(*change, on);
        }
        // A voice as said is saved as its id, and may bring its model along: those are saved.
        let edits = if old.tts != new.tts { tts_edits(&old, &new) } else { vec![edit] };
        let what: Vec<String> = edits
            .iter()
            .map(|edit| match edit.op {
                EditOp::Set => match new.read(&edit.path) {
                    Ok((path, value)) => format!("{path} is now {value}."),
                    Err(_) => format!("Set {}.", edit.path.trim()),
                },
                EditOp::Add => format!("Added to {}.", edit.path.trim()),
                EditOp::Remove => format!("Removed from {}.", edit.path.trim()),
            })
            .collect();
        let when = match (effect.restart, self.cfg.app_window) {
            (false, _) => "",
            (true, true) => " It takes effect when listening restarts, right after this.",
            (true, false) => " It takes effect the next time roger listen starts.",
        };
        let you = if effect.interpreter { " You start again with it right after this turn." } else { "" };
        self.restart_interpreter |= effect.interpreter;
        self.cfg.settings = new;
        if effect.models || effect.voice {
            let settings = self.cfg.settings.clone();
            self.effects.apply_models(&settings);
        }
        if effect.voice {
            self.apply_voice(false, on);
        }
        for edit in edits {
            let before = old.read(&edit.path).map(|(_, value)| value).unwrap_or_default();
            on(Event::SettingsEdited { edit, old: before, restart: effect.restart });
        }
        Ok(Some(Ok(format!("{}{when}{you}", what.join(" ")))))
    }

    /// `settings` set to a neural speech model that isn't downloaded (`wanted`, with the voice
    /// it will speak in): its download, after a spoken yes, on a thread of its own; it is
    /// picked and saved once in place ([`Listener::voice_downloaded`]).
    fn download_voice(
        &mut self,
        wanted: settings::Tts,
        label: &str,
        done: &mut Done,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let Some(m) = tts::neural_model(&wanted.model) else {
            return Ok(Some(Err(format!("There is no speech model called {}.", wanted.model))));
        };
        let mb = m.download.bytes.div_ceil(1_000_000);
        match self.tool_yes(&format!("Download the {} voice model, {mb} MB?", m.name), label, source, on)? {
            Ok(()) => {}
            Err(None) => return Ok(None),
            Err(Some(why)) => return Ok(Some(Err(why))),
        }
        done.did("app".into());
        if self.cfg.dry_run {
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        self.effects.start_voice_download(m.id);
        self.voice_download = Some(tts::Selection { model: m.id.into(), voice: wanted.voice });
        on(Event::Notice { text: format!("downloading the {} voice model ({mb} MB)", m.name) });
        Ok(Some(Ok(format!(
            "Downloading the {} voice model ({mb} MB); it is picked once it is in place, and says so.",
            m.name
        ))))
    }

    /// A speech model download ended: on success the voice waiting for it (if it is still the
    /// one wanted) is picked and saved, as an edit by voice is; a failure is said.
    fn voice_downloaded(&mut self, model: &str, result: Result<(), String>, on: &mut dyn FnMut(Event)) {
        let wanted = self.voice_download.take_if(|w| w.model.eq_ignore_ascii_case(model));
        let name = tts::neural_model(model).map_or(model, |m| m.name);
        if let Err(why) = result {
            let said = format!("Couldn't download the {name} voice model.");
            self.say(Some(Tone::Error), &said);
            on(Event::Error { target: None, message: format!("{said} {why}") });
            return;
        }
        on(Event::Notice { text: format!("downloaded the {name} voice model") });
        let Some(wanted) = wanted else { return };
        let old = self.settings_now();
        let mut new = old.clone();
        new.tts = settings::Tts { model: wanted.model, voice: wanted.voice };
        if let Err(e) = new.validate() {
            on(Event::Warning { message: format!("couldn't pick the {name} voice: {e:#}") });
            return;
        }
        self.cfg.settings = new.clone();
        self.apply_voice(true, on);
        for edit in tts_edits(&old, &new) {
            let before = old.read(&edit.path).map(|(_, value)| value).unwrap_or_default();
            on(Event::SettingsEdited { edit, old: before, restart: false });
        }
    }

    /// Picks the voice of the settings held (`tts`); it speaks from the next sentence, a neural
    /// model once loaded ([`Listener::voice_loaded`] reports it, and says so when `announce`).
    fn apply_voice(&mut self, announce: bool, on: &mut dyn FnMut(Event)) {
        if self.pick_voice(on) {
            self.voice_wait = Some(announce);
            // A Windows voice (or another of the loaded model's) speaks at once: said now.
            self.voice_loaded(on);
        }
    }

    /// Picks the voice of the settings held ([`Effects::set_voice`]); a voice the model lacks is
    /// its default voice. False (with a warning) when it couldn't be picked.
    fn pick_voice(&mut self, on: &mut dyn FnMut(Event)) -> bool {
        let settings::Tts { model, voice } = self.cfg.settings.tts.clone();
        let picked = match self.effects.set_voice(&model, &voice) {
            Err(e) if !voice.is_empty() && e.downcast_ref::<tts::NotDownloaded>().is_none() => {
                on(Event::Warning { message: format!("{e:#}; the model's default voice speaks") });
                self.effects.set_voice(&model, "")
            }
            picked => picked,
        };
        match picked {
            Ok(()) => true,
            Err(e) => {
                on(Event::Warning { message: format!("couldn't pick the voice: {e:#}") });
                false
            }
        }
    }

    /// After [`Listener::apply_voice`], once no neural model is loading: what speaks, or why the
    /// model couldn't be loaded (the voice before it speaks on).
    fn voice_loaded(&mut self, on: &mut dyn FnMut(Event)) {
        let state = self.effects.voice_state();
        if state.loading.is_some() {
            return;
        }
        let announce = self.voice_wait.take().unwrap_or(false);
        match state.error {
            Some(why) => on(Event::Warning { message: why }),
            None => {
                let name = voice_name(&state.current);
                on(Event::Notice { text: format!("voice: {name}") });
                if announce {
                    self.say(None, &format!("{name} is ready."));
                }
            }
        }
    }

    /// `settings` `options`: what the setting at `path` can be; for a model setting the quick
    /// models and the models omp can use (those with every word of `query`); for the speech
    /// model and voice, the models (downloaded or not) and the voices of the chosen model (or
    /// of the model `query` names, or with every word of it).
    fn settings_options(&mut self, path: &str, query: Option<&str>) -> Result<String, String> {
        let now = self.settings_now();
        let (shown, allowed) = now.allowed(path).map_err(|e| format!("{e:#}."))?;
        match allowed {
            Allowed::Models => {
                let models = self.usable_models();
                let quick = now.interpreter.quick(models.as_deref().ok());
                Ok(settings::models_line(&shown, models.as_deref().map_err(String::as_str), &quick, query))
            }
            Allowed::SpeechModels | Allowed::SttModels | Allowed::Voices => {
                // Whether each API model's key is saved; never the key, the server or the folder.
                let keys: Vec<Option<bool>> = now
                    .models
                    .custom
                    .iter()
                    .map(|m| (m.source != settings::ModelSource::Local).then(|| self.effects.key_saved(&m.id)))
                    .collect();
                let custom: Vec<(&settings::CustomModel, Option<bool>)> = now.models.custom.iter().zip(keys).collect();
                Ok(match allowed {
                    Allowed::SpeechModels => settings::speech_models_line(&shown, &self.effects.voices(), &custom),
                    Allowed::SttModels => settings::stt_models_line(&shown, &now.stt.model, &custom),
                    _ => settings::voices_line(&shown, &self.effects.voices(), &now.tts.model, &now.tts.voice, query, &custom),
                })
            }
            allowed => Ok(allowed.line(&shown)),
        }
    }

    /// The models omp can use, as the bridge of a live omp session lists them (`GET /v1/model`).
    /// The interpreter's own RPC can't list them: omp's `get_available_models` answer is over its
    /// RPC transport limit.
    fn usable_models(&mut self) -> Result<Vec<ModelRef>, String> {
        let found = self.effects.sessions();
        let mut why = "no omp session with the voice bridge is running to ask".to_string();
        for (s, _) in &found.live {
            match self.effects.model(s) {
                Ok(state) if !state.models.is_empty() => return Ok(state.models),
                Ok(_) => {}
                Err(e) => why = omp_error(&s.folder, &e, "list its models"),
            }
        }
        Err(why)
    }

    /// `read_history`: the newest history entries, of the kinds asked for (among the newest
    /// `HISTORY_SCAN`).
    fn act_read_history(&mut self, a: &Value) -> Result<String, String> {
        let (count, kinds) = interpreter::history_arg(a)?;
        let looked_at = if kinds.is_empty() { count } else { HISTORY_SCAN };
        let of_kind = |e: &Value| kinds.is_empty() || kinds.iter().any(|k| e["kind"].as_str().is_some_and(|ek| ek.eq_ignore_ascii_case(k)));
        let entries: Vec<Value> = self.effects.history(looked_at).into_iter().filter(of_kind).take(count).collect();
        Ok(interpreter::history_text(&entries, interpreter::now_ms()))
    }

    /// `prompt_queue`: reads the prompts waiting in a session, or takes one (by its number as
    /// read) or all of them out; clearing (it can't be undone) after a spoken "yes".
    fn act_prompt_queue(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        const RESTART: &str = "change its queue by voice";
        let parsed = ctx.session(a).and_then(|(s, _)| Ok((s.clone(), interpreter::queue_arg(a)?)));
        let (s, request) = match parsed {
            Ok(p) => p,
            Err(why) => return Ok(Some(Err(why))),
        };
        let folder = s.folder.clone();
        let items = match self.effects.queue(&s) {
            Ok(items) => items,
            Err(e) => return Ok(Some(Err(omp_error(&folder, &e, RESTART)))),
        };
        // The prompt to take out (its index and text), or all of them.
        let one = match request {
            QueueRequest::Read => return Ok(Some(Ok(interpreter::queue_text(&items)))),
            QueueRequest::Remove(n) => match items.get(n as usize - 1) {
                Some(item) => Some((item.index, item.text.clone())),
                None => return Ok(Some(Err(format!("{folder} has {} queued prompts; there is no number {n}.", items.len())))),
            },
            QueueRequest::Clear if items.is_empty() => return Ok(Some(Ok("Nothing is queued.".into()))),
            QueueRequest::Clear => None,
        };
        if one.is_none() {
            let what = if items.len() == 1 { "the prompt".to_string() } else { format!("the {} prompts", items.len()) };
            match self.tool_yes(&format!("Clear {what} queued in {folder}?"), label, source, on)? {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(why)) => return Ok(Some(Err(why))),
            }
        }
        done.did(folder.clone());
        if self.cfg.dry_run {
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        let edit = match &one {
            Some((index, text)) => QueueEdit::Remove { index: *index, text },
            None => QueueEdit::Clear,
        };
        Ok(Some(match self.effects.edit_queue(&s, edit) {
            Ok(after) => {
                let what = if one.is_some() { "Removed" } else { "Cleared" };
                on(Event::Notice { text: format!("{folder}: queue {}", what.to_lowercase()) });
                Ok(format!("{what}. Still queued: {}", interpreter::queue_text(&after)))
            }
            Err(e) => Err(omp_error(&folder, &e, RESTART)),
        }))
    }

    /// `inspect_project`: a read-only look into a session's project, or a folder.
    fn act_inspect_project(&mut self, a: &Value, ctx: &Ctx) -> Result<String, String> {
        let (place, op) = interpreter::inspect_project_arg(a)?;
        let folder = match place {
            ProjectPlace::Session(_) => ctx.session(a)?.0.cwd.clone(),
            ProjectPlace::Folder(folder) => folder,
        };
        if folder.trim().is_empty() {
            return Err("That session's folder isn't known.".into());
        }
        let found = self.effects.inspect_project(Path::new(folder.trim()), &op).map_err(|e| format!("{e:#}."))?;
        Ok(found.to_string())
    }

    /// `show_tab`: like "tab <n>"; omp tabs too, as nothing is typed.
    fn act_show_tab(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let (n, block) = ctx.tab(a)?;
        self.tern_do(n, block, &TernCommand::ShowTab(n), done, on)?;
        Ok(if self.cfg.dry_run { DRY_RUN.into() } else { format!("Showing tab {n}.") })
    }

    /// `scroll`: like "scroll …", in `tab` (shown first) when given, else in the tab showing.
    /// omp tabs too: only Tern's view moves.
    fn act_scroll(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let by = interpreter::scroll_arg(a)?;
        let (n, block) = if a["tab"].is_null() {
            let blocks = ctx.blocks.map_err(|why| format!("{why}."))?;
            let block = blocks.iter().find(|b| b.focused).ok_or("No tab is showing.")?;
            (block.tab.unwrap_or(0), block)
        } else {
            let (n, block) = ctx.tab(a)?;
            self.tern_do(n, block, &TernCommand::ShowTab(n), done, on)?;
            (n, block)
        };
        self.tern_do(n, block, &TernCommand::Scroll(by), done, on)?;
        Ok(if self.cfg.dry_run { DRY_RUN.into() } else { format!("Scrolled tab {n}.") })
    }

    /// `prompt_session`: like "tell <name> <text>"; that session becomes the voice target.
    fn act_prompt(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let (s, _) = ctx.session(a)?;
        let text = interpreter::text_arg(a, "text")?;
        // Words copied from the queue or the history already carry the tag: it goes in once.
        let text = text.strip_prefix(self.cfg.voice_tag.as_str()).unwrap_or(text).to_string();
        // As in `deliver`: an earlier run's turn end must not take this run's done sound.
        for e in self.effects.bridge_events() {
            self.bridge_event(e, on);
        }
        let sent = format!("{}{text}", self.cfg.voice_tag);
        let outcome = if self.cfg.dry_run {
            Outcome::DryRun
        } else {
            self.effects.send(s, &sent, "auto").map(Outcome::from).map_err(|e| format!("{e:#}"))?
        };
        {
            let mut memory = self.memory();
            memory.last_used = Some(s.file.clone());
            if outcome != Outcome::DryRun {
                memory.voiced.insert(s.session_id.clone());
            }
        }
        done.queued |= matches!(outcome, Outcome::FollowUp | Outcome::Steer);
        done.did(s.folder.clone());
        let mut latency = ctx.latency.clone();
        latency.deliver = Some(ms(ctx.started.elapsed()));
        on(Event::Delivered { target: s.folder.clone(), text, outcome, latency });
        Ok(match outcome {
            Outcome::Now => "Sent; it started working on it.",
            Outcome::FollowUp => "Queued; it runs after the current run.",
            Outcome::Steer => "Sent into its current run.",
            Outcome::DryRun => DRY_RUN,
        }
        .into())
    }

    /// `stop_session`: like "stop", for that session.
    fn act_stop(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let (s, _) = ctx.session(a)?;
        if !self.cfg.dry_run {
            self.effects.abort(s).map_err(|e| format!("{e:#}"))?;
        }
        // An aborted run gets no done sound.
        self.memory().voiced.remove(&s.session_id);
        done.did(s.folder.clone());
        on(Event::Stopped { target: s.folder.clone() });
        Ok(if self.cfg.dry_run { DRY_RUN } else { "Stopped its run." }.into())
    }

    /// `read_session`: its state, open dialogs and last reply; changes nothing.
    fn act_read_session(&mut self, a: &Value, ctx: &Ctx) -> Result<String, String> {
        let (s, status) = ctx.session(a)?;
        let last = self.effects.last(s).map_err(|e| format!("{e:#}"))?;
        let last = last.map(|t| speech::readable(&t, SESSION_REPLY_CHARS)).filter(|t| !t.is_empty());
        Ok(interpreter::session_report(status, last.as_deref(), interpreter::now_ms()))
    }

    /// `read_state`: everything voice can see of Tern (every Tern session with its tabs, blocks
    /// and panes, the window's view, the running wait) and of the omp sessions (all, or the one
    /// named); changes nothing, so a dry run reads too.
    fn act_read_state(&mut self, a: &Value, ctx: &Ctx) -> Result<String, String> {
        let scope = interpreter::scope_arg(a)?;
        let named = if a["session"].is_null() { None } else { Some(ctx.session(a)?) };
        let mut parts = Vec::new();
        if scope != Scope::Omp {
            parts.push(match ctx.blocks {
                Err(why) => format!("Tern: unknown ({why})"),
                Ok(_) => match self.effects.tern_inspect() {
                    Ok(inspect) => {
                        let view = self.effects.tern_view().map_err(|e| format!("{e:#}"));
                        let waiting = self.effects.tern_waiting();
                        interpreter::tern_report(&inspect, view.as_ref().map_err(String::as_str), waiting.as_deref(), ctx.found)
                    }
                    Err(e) => format!("Tern: unknown ({e:#})"),
                },
            });
        }
        if scope != Scope::Tern {
            let now = interpreter::now_ms();
            let live: Vec<&(Session, Status)> = match named {
                Some(pair) => vec![pair],
                None => ctx.found.live.iter().collect(),
            };
            for (s, st) in live {
                let reading = self.omp_reading(s);
                parts.push(interpreter::omp_report(s, st, &reading, named.is_some(), now));
            }
            if named.is_none() {
                parts.extend(ctx.found.skipped.iter().map(|s| format!("omp session {}: not answering", s.folder)));
                if ctx.found.live.is_empty() && ctx.found.skipped.is_empty() {
                    parts.push("No omp sessions.".into());
                }
            }
        }
        Ok(parts.join("\n\n"))
    }

    /// What `read_state` reads of omp session `s`, each part on its own: one its bridge is too
    /// old for, or refuses, says so and the others are still read.
    fn omp_reading(&mut self, s: &Session) -> OmpReading {
        let why = |e: anyhow::Error| {
            if e.is::<BridgeTooOld>() {
                "bridge too old (restart that omp session to read this)".to_string()
            } else if let Some(refused) = e.downcast_ref::<BridgeRefused>() {
                refused.message.replace("input box", "text box")
            } else {
                format!("{e:#}")
            }
        };
        OmpReading {
            model: self.effects.model(s).map_err(why),
            state: self.effects.session_state(s).map_err(why),
            composer: self.effects.composer(s).map_err(why),
            last: self
                .effects
                .last(s)
                .map(|l| l.map(|t| speech::readable(&t, STATE_REPLY_CHARS)).filter(|t| !t.is_empty()))
                .map_err(why),
        }
    }

    /// `set_model`: like "switch the model to …", "set thinking to …" and "think harder", on the
    /// session named; what it is now is the result ("proj: Opus 5.5, thinking high").
    fn act_set_model(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        const RESTART: &str = "change its model";
        let (s, _) = ctx.session(a)?;
        let change = interpreter::set_model_arg(a)?;
        let folder = s.folder.clone();
        let state = self.effects.model(s).map_err(|e| omp_error(&folder, &e, RESTART))?;
        let (model, thinking) = model_wanted(&change, &state, &folder).map_err(|n| n.why)?;
        if self.cfg.dry_run {
            done.did(folder);
            return Ok(DRY_RUN.into());
        }
        let after = self.effects.set_model(s, model.as_ref(), thinking.as_deref()).map_err(|e| omp_error(&folder, &e, RESTART))?;
        done.did(folder.clone());
        let line = model_line(&folder, &after, thinking.as_deref());
        on(Event::Notice { text: line.clone() });
        Ok(line)
    }

    /// `answer_dialog`: answers the question, plan review or tool approval open in the session
    /// named, as a spoken answer does; one closed meanwhile, or refused (the form's own rules),
    /// is the tool's error.
    fn act_answer_dialog(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let (s, status) = ctx.session(a)?;
        let answer = interpreter::answer_dialog_arg(a, &status.pending)?;
        let folder = s.folder.clone();
        if self.cfg.dry_run {
            done.did(folder);
            return Ok(DRY_RUN.into());
        }
        let tool = |id: &str| {
            status.pending.approvals.iter().find(|p| p.tool_call_id == id).map_or_else(|| "the tool call".to_string(), |p| p.tool_name.clone())
        };
        let answered = |text: String| Event::Answered { target: folder.clone(), text };
        let (line, event) = match answer {
            Answer::Ask { call_id, answers } => match self.effects.answer_ask(s, &call_id, &answers) {
                Ok(true) => {
                    // The ask being read aloud a question at a time is answered.
                    if self.form.as_ref().is_some_and(|f| f.session_id == s.session_id) {
                        self.form = None;
                    }
                    (format!("{folder}: answers sent"), answered(answers_text(&answers)))
                }
                Ok(false) => return Err(format!("{CLOSED}.")),
                Err(e) => return Err(omp_error(&folder, &e, "answer it by voice")),
            },
            Answer::Plan { review_id, choice, feedback } => match self.effects.answer_plan(s, &review_id, &choice, feedback.as_deref()) {
                Ok(true) => {
                    let said = feedback.as_deref().map_or_else(|| choice.clone(), |f| format!("{choice}: {f}"));
                    (format!("{folder}: plan review answered: {choice}"), answered(said))
                }
                Ok(false) => return Err(format!("{PLAN_CLOSED}.")),
                Err(e) => return Err(omp_error(&folder, &e, "answer it by voice")),
            },
            Answer::Approve(id) => match self.effects.answer_approval(s, &id, true) {
                Ok(()) => (format!("{folder}: approved {} once", tool(&id)), answered("approve".into())),
                Err(e) if approval_closed(&e) => return Err(format!("{APPROVAL_CLOSED}.")),
                Err(e) => return Err(omp_error(&folder, &e, "approve by voice")),
            },
            Answer::Deny { tool_call_id, reason } => match deny_do(&mut *self.effects, s, &tool_call_id, reason) {
                Ok(Denied::Dialog) => {
                    (format!("{folder}: denied {}", tool(&tool_call_id)), Event::Denied { target: folder.clone(), reason: DEFAULT_DENY.into() })
                }
                Ok(Denied::Steer(reason)) => (
                    format!("{folder}: denied every waiting approval, telling it \"deny: {reason}\""),
                    Event::Denied { target: folder.clone(), reason },
                ),
                Err(e) if approval_closed(&e) => return Err(format!("{APPROVAL_CLOSED}.")),
                Err(e) => return Err(omp_error(&folder, &e, "deny by voice")),
            },
            Answer::ApproveHow => return Err(APPROVE_HOW.into()),
        };
        done.did(folder);
        on(event);
        Ok(line)
    }

    /// `run_in_shell`: like "terminal run", in that tab, after a spoken "yes" when
    /// `tern.confirmRun` is on. `None`: they didn't say yes.
    fn act_run(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let target = ctx.shell(a).and_then(|(n, block)| Ok((n, block, interpreter::text_arg(a, "command")?)));
        let (n, block, command) = match target {
            Ok(t) => t,
            Err(why) => return Ok(Some(Err(why))),
        };
        let cmd = TernCommand::Run(command.to_string());
        if self.cfg.confirm_run {
            match self.confirm(&format!("Run {command}?"), source, on)? {
                Reply::Yes => {}
                Reply::No => {
                    on(Event::Declined { action: describe(&cmd) });
                    return Ok(None);
                }
                Reply::Stopped => return Ok(Some(Err("Not run: listening stopped.".into()))),
                Reply::Failed(message) => return Ok(Some(Err(format!("Not run: {message}")))),
            }
        }
        let ran = self.tern_do(n, block, &cmd, done, on);
        Ok(Some(ran.map(|()| if self.cfg.dry_run { DRY_RUN.into() } else { format!("Ran it in tab {n}.") })))
    }

    /// `send_keys`: like "terminal press", in that tab.
    fn act_keys(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let (n, block) = ctx.shell(a)?;
        let keys = interpreter::text_arg(a, "keys")?.split_whitespace().map(str::to_lowercase).collect();
        self.tern_do(n, block, &TernCommand::Press(keys), done, on)?;
        Ok(if self.cfg.dry_run { DRY_RUN.into() } else { format!("Pressed them in tab {n}.") })
    }

    /// `read_screen`: the text on a tab's screen, omp tabs too; changes nothing.
    fn act_read_screen(&mut self, a: &Value, ctx: &Ctx) -> Result<String, String> {
        let (_, block) = ctx.tab(a)?;
        let screen = self.effects.tern_capture(block).map_err(|e| format!("Tern: {e:#}"))?;
        let tail = interpreter::screen_tail(&screen, SCREEN_CHARS);
        Ok(if tail.is_empty() { "The screen is empty.".into() } else { tail })
    }

    /// Runs `cmd` in `block`, of tab `n` (not in a dry run), and reports it.
    fn tern_do(&mut self, n: u32, block: &Block, cmd: &TernCommand, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<(), String> {
        if !self.cfg.dry_run {
            self.effects.tern(block, cmd).map_err(|e| format!("Tern: {e:#}"))?;
        }
        self.last_block = Some(block.id.clone());
        let name = format!("tab {n}");
        done.did(name.clone());
        on(Event::Terminal { block: name, action: describe(cmd) });
        Ok(())
    }

    /// The tone for what an interpreter turn did, and its reply spoken per `interpreter.speak`:
    /// by default only when nothing was done or something failed (an answer, a question back, a
    /// refusal). Ignored speech gets the cancel tone and no words.
    fn turn_feedback(&mut self, done: &Done, reply: &str) {
        let ignored = done.ignored && done.changed == 0;
        let tone = if done.changed > 0 {
            Some(if done.queued { Tone::Queued } else { Tone::Sent })
        } else if ignored {
            Some(Tone::Cancel)
        } else if done.failed {
            Some(Tone::Error)
        } else {
            None
        };
        let speak = !reply.is_empty()
            && !ignored
            && match self.cfg.speak_replies {
                SpeakReplies::Always => true,
                SpeakReplies::Never => false,
                SpeakReplies::Answers => done.changed == 0 || done.failed || done.told,
            };
        match (speak, tone) {
            // Models write markdown now and then: `cargo test` must not be read as "backtick".
            (true, tone) => self.say(tone, &speech::readable(reply, speech::MAX_CHARS)),
            (false, Some(t)) => {
                self.tone(t);
            }
            // An answer that isn't spoken: a tone, so they know it was handled.
            (false, None) => {
                self.tone(Tone::Sent);
            }
        }
    }

    /// "terminal …": runs the command in a Tern block, after a spoken "yes" for run and type;
    /// "tab <n>" makes Tern show that tab, "close tab <n>" closes it after a "yes", and
    /// "scroll …" scrolls the pane on screen.
    fn terminal(
        &mut self,
        mut entry: Entry,
        cmd: TernCommand,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let action = describe(&cmd);
        entry.kind = "terminal".into();
        entry.text = Some(action.clone());
        if !self.cfg.tern_enabled {
            let text = TERN_OFF;
            entry.result = Some("off".into());
            self.record(&entry, on);
            self.say(None, text);
            on(Event::Notice { text: text.into() });
            return Ok(());
        }
        let blocks = match self.effects.tern_blocks(&self.cfg.tern_window) {
            Ok(b) => b,
            Err(e) => {
                self.fail(entry, None, format!("Tern: {e:#}"), on);
                return Ok(());
            }
        };
        match cmd {
            TernCommand::ShowTab(n) => {
                self.show_tab(entry, n, &blocks, action, on);
                return Ok(());
            }
            TernCommand::CloseTab(n) => return self.close_tab(entry, n, &blocks, action, source, on),
            TernCommand::Scroll(by) => {
                self.scroll(entry, by, &blocks, action, on);
                return Ok(());
            }
            _ => {}
        }
        // Hard rule 1: never type into a block that runs omp.
        let picked = tern::pick_block(&blocks, self.last_block.as_deref()).filter(|b| !b.is_omp);
        let Some(block) = picked.cloned() else {
            entry.result = Some("noBlock".into());
            self.record(&entry, on);
            self.say(None, "Which terminal?");
            on(Event::Notice { text: "Which terminal? No Tern block to send to".into() });
            return Ok(());
        };
        let name = if block.title.is_empty() { block.program.clone() } else { block.title.clone() };
        entry.target = Some(name.clone());
        let question = match &cmd {
            TernCommand::Run(c) if self.cfg.confirm_run => Some(format!("Run {c}?")),
            TernCommand::Type(t) if self.cfg.confirm_run => Some(format!("Type {t}?")),
            _ => None,
        };
        if let Some(question) = question {
            match self.yes_for(&question, entry, Some(name.clone()), action.clone(), source, on)? {
                Some(e) => entry = e,
                None => return Ok(()),
            }
        }
        let result = if self.cfg.dry_run { Ok(()) } else { self.effects.tern(&block, &cmd) };
        match result {
            Ok(()) => {
                self.last_block = Some(block.id);
                self.tone(Tone::Sent);
                entry.result = Some(if self.cfg.dry_run { "dryRun" } else { "done" }.into());
                self.record(&entry, on);
                on(Event::Terminal { block: name, action });
            }
            Err(e) => self.fail(entry, Some(name), format!("Tern: {e:#}"), on),
        }
        Ok(())
    }

    /// A fixed phrase's spoken "yes": the entry back on a yes; else what happened is recorded
    /// (declined, or the reply failed; stopping records nothing) and `None`.
    fn yes_for(
        &mut self,
        question: &str,
        mut entry: Entry,
        target: Option<String>,
        action: String,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Entry>> {
        match self.confirm(question, source, on)? {
            Reply::Yes => Ok(Some(entry)),
            Reply::No => {
                self.tone(Tone::Cancel);
                entry.result = Some("declined".into());
                self.record(&entry, on);
                on(Event::Declined { action });
                Ok(None)
            }
            // Stopping is not an answer: nothing to record.
            Reply::Stopped => Ok(None),
            Reply::Failed(message) => {
                self.fail(entry, target, message, on);
                Ok(None)
            }
        }
    }

    fn no_tab(&mut self, mut entry: Entry, n: u32, on: &mut dyn FnMut(Event)) {
        let text = format!("No tab {n}");
        entry.result = Some("noTab".into());
        self.record(&entry, on);
        self.say(Some(Tone::Error), &text);
        on(Event::Notice { text });
    }

    /// "tab <n>": Tern shows tab `n` of the session on screen, without coming to the front
    /// (`Tern::show`). omp tabs are fine: nothing is typed.
    fn show_tab(&mut self, mut entry: Entry, n: u32, blocks: &[Block], action: String, on: &mut dyn FnMut(Event)) {
        let Some(block) = tern::tab_block(blocks, n).cloned() else {
            return self.no_tab(entry, n, on);
        };
        let name = format!("tab {n}");
        entry.target = Some(name.clone());
        let cmd = TernCommand::ShowTab(n);
        let result = if self.cfg.dry_run { Ok(()) } else { self.effects.tern(&block, &cmd) };
        match result {
            Ok(()) => {
                self.last_block = Some(block.id);
                self.tone(Tone::Sent);
                entry.result = Some(if self.cfg.dry_run { "dryRun" } else { "shown" }.into());
                self.record(&entry, on);
                on(Event::Terminal { block: name, action });
            }
            Err(e) => self.fail(entry, Some(name), format!("Tern: {e:#}"), on),
        }
    }

    /// "scroll …": Tern scrolls the pane on screen (`Tern::scroll`), its view only, so omp panes
    /// too. No "yes": nothing changes but what the window shows.
    fn scroll(&mut self, mut entry: Entry, by: Scroll, blocks: &[Block], action: String, on: &mut dyn FnMut(Event)) {
        let Some(block) = blocks.iter().find(|b| b.focused).cloned() else {
            let text = "No tab is showing";
            entry.result = Some("noTab".into());
            self.record(&entry, on);
            self.say(Some(Tone::Error), text);
            on(Event::Notice { text: text.into() });
            return;
        };
        let name = block.tab.map_or_else(|| "the tab showing".to_string(), |n| format!("tab {n}"));
        entry.target = Some(name.clone());
        let result = if self.cfg.dry_run { Ok(()) } else { self.effects.tern(&block, &TernCommand::Scroll(by)) };
        match result {
            Ok(()) => {
                self.tone(Tone::Sent);
                entry.result = Some(if self.cfg.dry_run { "dryRun" } else { "scrolled" }.into());
                self.record(&entry, on);
                on(Event::Terminal { block: name, action });
            }
            Err(e) => self.fail(entry, Some(name), format!("Tern: {e:#}"), on),
        }
    }

    /// "close tab <n>": after a spoken "yes" (always: what runs there ends), closes every block
    /// of tab `n` of the session on screen, omp ones too (closing types nothing).
    fn close_tab(
        &mut self,
        mut entry: Entry,
        n: u32,
        blocks: &[Block],
        action: String,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let in_tab: Vec<Block> = tern::tab_blocks(blocks, n).into_iter().cloned().collect();
        if in_tab.is_empty() {
            self.no_tab(entry, n, on);
            return Ok(());
        }
        let name = format!("tab {n}");
        entry.target = Some(name.clone());
        let found = self.effects.sessions();
        let question = close_question(n, &in_tab, &found);
        let Some(mut entry) = self.yes_for(&question, entry, Some(name.clone()), action.clone(), source, on)? else {
            return Ok(());
        };
        match self.close_blocks(n, &in_tab, &found) {
            Ok(()) => {
                self.tone(Tone::Sent);
                entry.result = Some(if self.cfg.dry_run { "dryRun" } else { "closed" }.into());
                self.record(&entry, on);
                on(Event::Terminal { block: name, action });
            }
            Err(e) => self.fail(entry, Some(name), format!("Tern: {e:#}"), on),
        }
        Ok(())
    }

    /// `close_tab`: like "close tab <n>", always after a spoken "yes". `None`: they didn't say
    /// yes.
    fn act_close(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let n = match ctx.tab(a) {
            Ok((n, _)) => n,
            Err(why) => return Ok(Some(Err(why))),
        };
        let in_tab: Vec<Block> =
            ctx.blocks.map(|b| tern::tab_blocks(b, n).into_iter().cloned().collect()).unwrap_or_default();
        let cmd = TernCommand::CloseTab(n);
        match self.confirm(&close_question(n, &in_tab, ctx.found), source, on)? {
            Reply::Yes => {}
            Reply::No => {
                on(Event::Declined { action: describe(&cmd) });
                return Ok(None);
            }
            Reply::Stopped => return Ok(Some(Err("Not closed: listening stopped.".into()))),
            Reply::Failed(message) => return Ok(Some(Err(format!("Not closed: {message}")))),
        }
        if let Err(e) = self.close_blocks(n, &in_tab, ctx.found) {
            return Ok(Some(Err(format!("Tern: {e:#}"))));
        }
        let name = format!("tab {n}");
        done.did(name.clone());
        on(Event::Terminal { block: name, action: describe(&cmd) });
        Ok(Some(Ok(if self.cfg.dry_run { DRY_RUN.into() } else { format!("Closed tab {n}.") })))
    }

    /// Closes `in_tab`, the blocks of tab `n` (not in a dry run). An omp session in them ends
    /// without a done sound.
    fn close_blocks(&mut self, n: u32, in_tab: &[Block], found: &Sessions) -> Result<()> {
        if self.cfg.dry_run {
            return Ok(());
        }
        for b in in_tab {
            self.effects.tern(b, &TernCommand::CloseTab(n))?;
            if self.last_block.as_deref() == Some(b.id.as_str()) {
                self.last_block = None;
            }
            if let Some((s, _)) = b.is_omp.then(|| interpreter::block_session(b, found)).flatten() {
                self.memory().voiced.remove(&s.session_id);
            }
        }
        Ok(())
    }

    /// The Tern phrases of [`TernOp`]: tabs, sessions, panes and the view change at
    /// once, or after a spoken "yes" for what can't be undone (a command in a new tab or pane,
    /// ending a session, pasting with `tern.confirmRun`); "tell me when it's done" waits in the
    /// background; reading the scrollback changes nothing. Game mode refuses what may bring Tern
    /// to the front. A folder no block or omp session is in makes it free speech.
    fn tern_op(
        &mut self,
        mut entry: Entry,
        op: TernOp,
        phrase: &str,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let action = describe_op(&op);
        // A learned shortcut's entry keeps its kind and words.
        if entry.kind.is_empty() {
            entry.kind = op_kind(&op).into();
            entry.text = Some(action.clone());
        }
        if !self.cfg.tern_enabled {
            entry.result = Some("off".into());
            self.record(&entry, on);
            self.say(None, TERN_OFF);
            on(Event::Notice { text: TERN_OFF.into() });
            return Ok(());
        }
        // Checked once the phrase stands: a folder nobody is in makes it free speech instead.
        let forward = brings_tern_forward(&op);
        let blocks = match self.effects.tern_blocks(&self.cfg.tern_window) {
            Ok(b) => b,
            Err(e) => {
                self.fail(entry, None, format!("Tern: {e:#}"), on);
                return Ok(());
            }
        };
        match op {
            TernOp::WaitDone => self.wait_for_prompt(entry, &blocks, action, on),
            TernOp::ReadScrollback(lines) => {
                self.read_scrollback(entry, &blocks, lines.map_or(Reading::Tail, Reading::Lines), on);
            }
            TernOp::ReadError => self.read_scrollback(entry, &blocks, Reading::Errors, on),
            TernOp::Paste(text) => {
                let Some(block) = tern::pick_block(&blocks, self.last_block.as_deref()).cloned() else {
                    self.which_terminal(entry, on);
                    return Ok(());
                };
                entry.target = Some(block_tab(&block));
                let question = self.cfg.confirm_run.then(|| format!("Paste {text}?"));
                return self.do_tern_act(entry, TernAct::Paste { block: block.id, text }, question, action, source, on);
            }
            op => match self.resolve(op, &blocks) {
                Resolved::Act { act, question, target } => {
                    entry.target = target;
                    if forward && self.effects.in_game() {
                        entry.result = Some("refused".into());
                        self.record(&entry, on);
                        self.say(Some(Tone::Error), NOT_IN_GAME);
                        on(Event::Notice { text: format!("{NOT_IN_GAME}: {action}") });
                        return Ok(());
                    }
                    return self.do_tern_act(entry, act, question, action, source, on);
                }
                Resolved::NoPane => self.no_pane(entry, on),
                Resolved::NoFolder => {
                    // "new tab in the browser with the docs": no such folder, so not this phrase.
                    let said = router::spoken(entry.transcript.as_deref().unwrap_or_default(), phrase).to_string();
                    entry.kind = String::new();
                    entry.text = None;
                    return self.free_speech(entry, said, latency, source, on);
                }
            },
        }
        Ok(())
    }

    /// What `op` does in Tern, the "yes" it needs, and the tab showing. "This pane" and "this
    /// tab" are the block focused in the tab showing; a folder is matched like a session name
    /// against the folders of the blocks and the live omp sessions.
    fn resolve(&mut self, op: TernOp, blocks: &[Block]) -> Resolved {
        let shown = blocks.iter().find(|b| b.focused);
        if needs_pane(&op) && shown.is_none() {
            return Resolved::NoPane;
        }
        let target = shown.map(block_tab);
        let block = shown.map(|b| b.id.clone()).unwrap_or_default();
        let launch = |cwd: Option<String>, command: Option<&str>| Launch {
            cwd,
            keep_open: false,
            command: command.map(|c| c.split_whitespace().map(String::from).collect()).unwrap_or_default(),
        };
        let (act, question) = match op {
            TernOp::NewTab { folder, command } => {
                let cwd = match folder {
                    Some(f) => match self.folder(&f, blocks) {
                        Some(dir) => Some(dir),
                        None => return Resolved::NoFolder,
                    },
                    None => None,
                };
                let question = command.as_ref().map(|c| format!("Open a new tab running {c}?"));
                (TernAct::NewTab(launch(cwd, command.as_deref())), question)
            }
            TernOp::StartOmp(folder) => match self.folder(&folder, blocks) {
                Some(dir) => (TernAct::NewTab(launch(Some(dir), Some("omp"))), None),
                None => return Resolved::NoFolder,
            },
            TernOp::NewSession(name) => (TernAct::NewSession(name), None),
            TernOp::SwitchSession(name) => (TernAct::SwitchSession(name), None),
            TernOp::RenameTab(name) => (TernAct::RenameTab { block, name }, None),
            TernOp::RenameSession(name) => (TernAct::RenameSession(name), None),
            TernOp::EndSession(name) => {
                let question = format!("End the terminal session {name} and everything running in it?");
                (TernAct::KillSession(name), Some(question))
            }
            TernOp::KeepOpen(on) => (TernAct::KeepOpen { block, on }, None),
            TernOp::Split { side, command } => {
                let question = command.as_ref().map(|c| format!("Split {} running {c}?", split_word(side)));
                (TernAct::Split { block, side, launch: launch(None, command.as_deref()) }, question)
            }
            TernOp::MovePane(tab) => (TernAct::Move { block, tab }, None),
            TernOp::Float => (TernAct::Float(block), None),
            TernOp::Dock(side) => (TernAct::Dock { block, side }, None),
            TernOp::Zoom(on) => (TernAct::Zoom(on), None),
            TernOp::Equalize => (TernAct::Equalize, None),
            TernOp::FocusPane(to) => (TernAct::Focus(to), None),
            TernOp::Tab(to) => (TernAct::Tab(to), None),
            TernOp::Find(query) => (TernAct::Find(query), None),
            TernOp::Font(size) => (TernAct::Font(size), None),
            TernOp::Layout(layout) => (TernAct::Layout(layout), None),
            TernOp::Copy => (TernAct::Copy, None),
            // Handled by `tern_op` itself.
            TernOp::WaitDone | TernOp::ReadScrollback(_) | TernOp::ReadError | TernOp::Paste(_) => {
                unreachable!("tern_op handles waiting, reading and pasting itself")
            }
        };
        Resolved::Act { act, question, target }
    }

    /// The folder of a block or live omp session whose name sounds like `spoken`.
    fn folder(&mut self, spoken: &str, blocks: &[Block]) -> Option<String> {
        let found = self.effects.sessions();
        let cwds = blocks.iter().map(|b| b.cwd.as_str()).chain(found.live.iter().map(|(s, _)| s.cwd.as_str()));
        best_folder(spoken, cwds).map(str::to_string)
    }

    /// Does `act` after a spoken "yes" to `question` (if any), and says what came of it.
    fn do_tern_act(
        &mut self,
        mut entry: Entry,
        act: TernAct,
        question: Option<String>,
        action: String,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        if let Some(question) = question {
            let target = entry.target.clone();
            match self.yes_for(&question, entry, target, action.clone(), source, on)? {
                Some(e) => entry = e,
                None => return Ok(()),
            }
        }
        if self.cfg.dry_run {
            self.tern_dry_run(entry, action, on);
            return Ok(());
        }
        let target = entry.target.clone();
        match self.effects.tern_act(&act) {
            Ok(acted) => {
                self.tern_acted(&act, &acted);
                let unchanged = matches!(acted, Acted::Unchanged);
                entry.result = Some(if unchanged { "unchanged" } else { "done" }.into());
                self.record(&entry, on);
                match act_line(&act, &acted) {
                    Some(line) => self.say(Some(if unchanged { Tone::Cancel } else { Tone::Sent }), &line),
                    None => {
                        self.tone(Tone::Sent);
                    }
                }
                on(Event::Terminal { block: target.unwrap_or_else(|| "Tern".into()), action });
            }
            Err(e) => self.fail(entry, target, format!("Tern: {e:#}"), on),
        }
        Ok(())
    }

    /// A Tern phrase in a dry run: nothing is done.
    fn tern_dry_run(&mut self, mut entry: Entry, action: String, on: &mut dyn FnMut(Event)) {
        entry.result = Some("dryRun".into());
        self.record(&entry, on);
        self.tone(Tone::Sent);
        on(Event::Notice { text: format!("{DRY_RUN} ({action})") });
    }

    /// "tell me when it's done": waits in the background for the default block (the one voice
    /// last used, else the focused one; never omp) to show its prompt; the end comes through
    /// [`Listener::wait_ended`]. A wait already running is replaced.
    fn wait_for_prompt(&mut self, mut entry: Entry, blocks: &[Block], action: String, on: &mut dyn FnMut(Event)) {
        let Some(block) = tern::pick_block(blocks, self.last_block.as_deref()).cloned() else {
            return self.which_terminal(entry, on);
        };
        let tab = block_tab(&block);
        entry.target = Some(tab.clone());
        if self.cfg.dry_run {
            return self.tern_dry_run(entry, action, on);
        }
        match self.effects.tern_wait(&block, &tab) {
            Ok(()) => {
                self.last_block = Some(block.id);
                entry.result = Some("waiting".into());
                self.record(&entry, on);
                self.say(Some(Tone::Sent), &format!("Waiting for {tab}"));
                on(Event::Terminal { block: tab, action });
            }
            Err(e) => self.fail(entry, Some(tab), format!("Tern: {e:#}"), on),
        }
    }

    /// A background wait ended: the done tone (`omp.doneSound`) and "tab 2 finished"; a time-out
    /// or a failure is said too.
    fn wait_ended(&mut self, end: WaitEnd, on: &mut dyn FnMut(Event)) {
        let tab = end.tab;
        match end.outcome {
            Ok(WaitOutcome::Done(code)) => {
                let text = if code == 0 { format!("{tab} finished") } else { format!("{tab} finished with exit code {code}") };
                let tone = self.cfg.done_sound.then_some(Tone::Done);
                self.say(tone, &text);
                on(Event::RunDone { target: tab });
            }
            Ok(WaitOutcome::TimedOut) => {
                let hours = WAIT_LIMIT.as_secs() / 3600;
                let text = format!("Stopped waiting: {tab} is still running after {hours} hours");
                self.say(Some(Tone::Cancel), &text);
                on(Event::Notice { text });
            }
            Err(message) => {
                self.say(Some(Tone::Error), &format!("Couldn't wait for {tab}"));
                on(Event::Error { target: Some(tab), message });
            }
        }
    }

    /// "never mind" while a wait runs: the wait was stopped.
    fn stopped_waiting(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        entry.kind = "wait".into();
        entry.result = Some("cancelled".into());
        self.record(&entry, on);
        self.say(Some(Tone::Cancel), STOPPED_WAITING);
        on(Event::Notice { text: STOPPED_WAITING.into() });
    }

    /// "read the scrollback", "read the last <n> lines", "read the last error": the default
    /// block's screen and scrollback, the end of it read aloud like "read that" (up to
    /// `feedback.readMaxChars`, the newest lines kept). Changes nothing, so a dry run reads too.
    fn read_scrollback(&mut self, mut entry: Entry, blocks: &[Block], reading: Reading, on: &mut dyn FnMut(Event)) {
        let Some(block) = tern::pick_block(blocks, self.last_block.as_deref()).cloned() else {
            return self.which_terminal(entry, on);
        };
        let tab = block_tab(&block);
        entry.target = Some(tab.clone());
        let screen = match self.effects.tern_scrollback(&block) {
            Ok(s) => s,
            Err(e) => return self.fail(entry, Some(tab), format!("Tern: {e:#}"), on),
        };
        let (text, what) = match reading {
            Reading::Tail => (screen, "the scrollback".to_string()),
            Reading::Lines(n) => (last_lines(&screen, n), format!("the last {n} lines")),
            Reading::Errors => (last_errors(&screen), "the last error".to_string()),
        };
        let text = interpreter::screen_tail(&text, self.cfg.read_max_chars);
        if text.is_empty() {
            let said = if matches!(reading, Reading::Errors) { format!("No errors in {tab}") } else { NOTHING_TO_READ.into() };
            entry.result = Some("nothing".into());
            self.record(&entry, on);
            self.say(None, &said);
            on(Event::Notice { text: said });
            return;
        }
        self.read_out(entry, Some(tab.clone()), &text, format!("reading {what} of {tab}"), None, on);
    }

    /// No block to type into, wait for or read: "Which terminal?".
    fn which_terminal(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        entry.result = Some("noBlock".into());
        self.record(&entry, on);
        self.say(None, "Which terminal?");
        on(Event::Notice { text: "Which terminal? No Tern block to send to".into() });
    }

    /// "This pane" when no tab is showing.
    fn no_pane(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        let text = "No tab is showing";
        entry.result = Some("noTab".into());
        self.record(&entry, on);
        self.say(Some(Tone::Error), text);
        on(Event::Notice { text: text.into() });
    }

    /// Asks `question` aloud, plays the question tone, then captures one short reply without a
    /// wake word and checks it for a yes. The reply ends at its first pause even with an end
    /// word set, and may end with the end word ("Yes, over.").
    fn confirm(&mut self, question: &str, source: &mut dyn Feed, on: &mut dyn FnMut(Event)) -> Result<Reply> {
        on(Event::Confirming { question: question.to_string() });
        let speech = self.effects.speak(question);
        self.said(question, false);
        self.wait_for_speech(speech);
        let tone = self.tone(Tone::Question);
        if self.cfg.echo_guard && !(speech + tone).is_zero() {
            // Wait out the tone, then drop what the mic heard meanwhile: our own voice.
            std::thread::sleep(tone + ECHO_TAIL);
            loop {
                match source.read(Duration::ZERO)? {
                    Read::Samples(_) => {}
                    Read::Timeout => break,
                    Read::End => {
                        self.source_ended = true;
                        return Ok(Reply::No);
                    }
                }
            }
        }
        self.endpointer.reset();
        let deadline = Instant::now() + Duration::from_secs((REPLY_MAX / RATE) as u64) + CAPTURE_SLACK;
        let mut audio = Vec::new();
        loop {
            if self.stopping() {
                return Ok(Reply::Stopped);
            }
            self.clear_ptt();
            if audio.len() >= REPLY_MAX || Instant::now() >= deadline {
                break;
            }
            if audio.len() >= REPLY_NO_SPEECH && !self.endpointer.heard_speech() {
                return Ok(Reply::No);
            }
            match source.read(READ_TIMEOUT)? {
                Read::Samples(b) => {
                    audio.extend_from_slice(&b);
                    match self.endpointer.push(&b) {
                        Some(EndReason::NoSpeech) => return Ok(Reply::No),
                        Some(_) => break,
                        None => {}
                    }
                }
                Read::Timeout => {}
                Read::End => {
                    self.source_ended = true;
                    break;
                }
            }
        }
        on(Event::Transcribing);
        Ok(match self.transcriber.transcribe(&audio) {
            Ok(t) => {
                let end = self.cfg.end_word.as_deref();
                let reply = end.and_then(|end| router::without_end_word(&t, end)).unwrap_or(&t);
                if router::is_yes(reply) { Reply::Yes } else { Reply::No }
            }
            Err(e) => Reply::Failed(format!("speech-to-text failed: {e:#}")),
        })
    }

    /// Error tone, an "error" history entry (the message in `result`) and an event.
    fn fail(
        &mut self,
        mut entry: Entry,
        target: Option<String>,
        message: String,
        on: &mut dyn FnMut(Event),
    ) {
        self.tone(Tone::Error);
        entry.kind = "error".into();
        entry.target = target.clone();
        entry.result = Some(message.clone());
        self.record(&entry, on);
        on(Event::Error { target, message });
    }

    /// Plays a tone, guarded against echo; returns how long it sounds.
    fn tone(&mut self, t: Tone) -> Duration {
        let now = Instant::now();
        let length = self.effects.tone(t);
        if self.cfg.echo_guard {
            self.guard.start(now, length);
        }
        length
    }

    /// Plays `tone` (if any), then speaks `text` once the tone is over; both guarded against echo.
    fn say(&mut self, tone: Option<Tone>, text: &str) {
        if let Some(t) = tone {
            let length = self.tone(t);
            self.pause(length);
        }
        let length = self.effects.speak(text);
        self.said(text, false);
        // `speak` synthesizes first and returns once playback starts: the sound starts now.
        self.guard_speech(text, length);
    }

    /// Speaks `text` cut to `read_max_chars`, guarded against echo; returns how long it lasts
    /// (zero if nothing is spoken).
    fn read_aloud(&mut self, text: &str) -> Duration {
        let length = self.effects.speak_up_to(text, self.cfg.read_max_chars);
        self.said(text, true);
        self.guard_speech(text, length);
        length
    }

    /// Remembers `text` as the last thing said aloud, for "repeat that".
    fn said(&mut self, text: &str, read: bool) {
        if !text.trim().is_empty() {
            self.last_said = Some((text.to_string(), read));
        }
    }

    /// Our speech of `text`, `length` long, just started: guarded against echo, but the wake
    /// word still interrupts it when it may ([`Listener::may_interrupt`]).
    fn guard_speech(&mut self, text: &str, length: Duration) {
        if self.cfg.echo_guard {
            let interruptible = self.may_interrupt(text);
            self.guard.start_speech(Instant::now(), length, interruptible);
        }
    }

    /// Whether the wake word may interrupt us saying `text`: barge-in is on and `text` doesn't
    /// say a wake phrase, or anything the wake check would take for one (our own voice would
    /// interrupt itself).
    fn may_interrupt(&self, text: &str) -> bool {
        self.cfg.barge_in && !self.cfg.wake_phrases.iter().any(|p| says_wake_phrase(text, p))
    }

    /// Waits `d` with live audio (echo guard on); files read at full speed don't wait.
    fn pause(&self, d: Duration) {
        if self.cfg.echo_guard && !d.is_zero() {
            std::thread::sleep(d);
        }
    }

    /// After our speech `length` long (an estimate for a neural voice) started: waits with live
    /// audio (echo guard on) until it has stopped playing ([`Effects::speaking`]), or listening
    /// stops. Nothing spoken, or files read at full speed: no wait.
    fn wait_for_speech(&mut self, length: Duration) {
        if !self.cfg.echo_guard || length.is_zero() {
            return;
        }
        while self.effects.speaking() && !self.stopping() {
            std::thread::sleep(SPEECH_POLL);
        }
    }

    /// With `privacy.saveWakeAudio`, saves `samples` as the audio of `entry`; a failure is only
    /// a warning.
    fn save_wake_audio(&mut self, entry: &mut Entry, samples: &[f32], on: &mut dyn FnMut(Event)) {
        if !self.cfg.save_wake_audio {
            return;
        }
        match self.effects.save_audio(&entry.id, samples) {
            Ok(path) => entry.audio = Some(path.to_string_lossy().into_owned()),
            Err(e) => on(Event::Warning { message: format!("couldn't save the wake audio: {e:#}") }),
        }
    }

    /// A phrase about what is on screen ([`ScreenCommand`]). An open ask, plan review or approval
    /// in the voice target (or the session named) takes the words as its answer first, as it
    /// did before these phrases. omp's act on the session on screen in Tern (else the voice
    /// target) or the one named, and on Tern's window instead while its palette, a menu or a
    /// picker is open; Tern's act on its window. Words that fit nothing open ("pick" or "type"
    /// with only the text box there, "press" with no such button) are free speech instead.
    #[allow(clippy::too_many_arguments)]
    fn screen(
        &mut self,
        mut entry: Entry,
        session: Option<String>,
        cmd: ScreenCommand,
        phrase: &str,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let said = router::spoken(entry.transcript.as_deref().unwrap_or_default(), phrase).to_string();
        // A learned shortcut's entry keeps its kind and words.
        if entry.kind.is_empty() {
            entry.kind = "ui".into();
            entry.text = Some(screen_said(session.as_deref(), &cmd));
        }
        let found = self.effects.sessions();
        let named = match session.as_deref() {
            None => None,
            Some(name) => match interpreter::find_session(&found.live, name) {
                Some(pair) => Some(pair),
                None => {
                    self.ui_end(entry, "noTarget", Some(Tone::Error), &format!("There is no omp session called {name}"), on);
                    return Ok(());
                }
            },
        };
        if cmd.on_omp() && cmd != ScreenCommand::Read {
            let asked = match named {
                Some(pair) => Some(pair),
                None => match self.target(&found) {
                    Pick::Live(pair) => Some(pair),
                    _ => None,
                },
            };
            // "in proj, pick 3": the answer is what follows the session's name.
            let reply = if session.is_some() { said.split_once(',').map_or(said.as_str(), |(_, t)| t.trim()) } else { said.as_str() };
            let reply = reply.to_string();
            let whole = named.is_some() || self.aim.is_some();
            if let Some((target, status)) = asked
                && let Some(answer) = self.dialog_reply(target, status, &reply, whole)
            {
                self.reply_to_dialog(entry, target.clone(), answer, reply, on);
                return Ok(());
            }
        }
        let op = match cmd {
            ScreenCommand::Read => {
                let target = match named {
                    Some((s, _)) => Ok(s.clone()),
                    None => self.suggestion_session(&found),
                };
                match target {
                    Ok(s) => self.read_screen(entry, &s, on),
                    Err(Some(folder)) => self.not_answering(entry, folder, said, on),
                    Err(None) => self.no_target(entry, said, on),
                }
                return Ok(());
            }
            ScreenCommand::ReadTern => {
                self.read_tern(entry, on);
                return Ok(());
            }
            cmd => match ui_op_of(cmd) {
                Some(op) => op,
                None => return Ok(()),
            },
        };
        let at = if op.tern_only() || (named.is_none() && self.tern_overlay()) {
            UiAt::Tern
        } else {
            let picked = match named {
                Some((s, st)) => Ok((s.clone(), st.pending.clone())),
                None => self.suggestion_session(&found).map(|s| {
                    let pending = pending_of(&found, &s);
                    (s, pending)
                }),
            };
            match picked {
                Ok((session, pending)) => UiAt::Omp { session, pending },
                Err(Some(folder)) => {
                    self.not_answering(entry, folder, said, on);
                    return Ok(());
                }
                Err(None) => {
                    self.no_target(entry, said, on);
                    return Ok(());
                }
            }
        };
        self.ui_phrase(entry, at, op, said, latency, source, on)
    }

    /// Does a screen phrase's `op` at `at`, after a spoken "yes" when it ends or runs something,
    /// and says what came of it.
    #[allow(clippy::too_many_arguments)]
    fn ui_phrase(
        &mut self,
        mut entry: Entry,
        at: UiAt,
        op: UiOp,
        said: String,
        latency: Latency,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<()> {
        let name = at.name();
        entry.target = Some(name.clone());
        let mut outcome = self.ui_op(&at, &op, false, false);
        if let UiDone::Ask(question) = &outcome {
            let Some(e) = self.yes_for(question, entry, Some(name.clone()), said.clone(), source, on)? else {
                return Ok(());
            };
            entry = e;
            outcome = self.ui_op(&at, &op, true, false);
        }
        match outcome {
            UiDone::Done(line) => {
                let result = if self.cfg.dry_run { "dryRun" } else { "done" };
                self.ui_end(entry, result, Some(Tone::Sent), &line, on);
            }
            UiDone::Refused(line) | UiDone::Ask(line) => self.ui_end(entry, "refused", Some(Tone::Error), &line, on),
            UiDone::Failed(line) => self.fail(entry, Some(name), line, on),
            UiDone::NotHere(_) => {
                entry.kind = String::new();
                entry.text = None;
                entry.target = None;
                return self.free_speech(entry, said, latency, source, on);
            }
        }
        Ok(())
    }

    /// Records `entry` with `result`, then says `line` after `tone` (also as a notice).
    fn ui_end(&mut self, mut entry: Entry, result: &str, tone: Option<Tone>, line: &str, on: &mut dyn FnMut(Event)) {
        entry.result = Some(result.into());
        self.record(&entry, on);
        self.say(tone, line);
        on(Event::Notice { text: line.to_string() });
    }

    /// "what's on screen": what is open in `s`'s TUI, said briefly ([`screen_line`]).
    fn read_screen(&mut self, mut entry: Entry, s: &Session, on: &mut dyn FnMut(Event)) {
        entry.target = Some(s.folder.clone());
        match self.effects.screen(s) {
            Ok(screen) => self.ui_end(entry, "read", None, &screen_line(&s.folder, &screen), on),
            Err(e) => match ui_failed(&s.folder, &e) {
                UiDone::Failed(message) => self.fail(entry, Some(s.folder.clone()), message, on),
                other => self.ui_end(entry, "refused", Some(Tone::Error), &other.line(), on),
            },
        }
    }

    /// "what's on Tern's screen": what can be pressed in Tern's window, said briefly. Only
    /// reads, so during a game too.
    fn read_tern(&mut self, mut entry: Entry, on: &mut dyn FnMut(Event)) {
        entry.target = Some("Tern".into());
        if !self.cfg.tern_enabled {
            return self.ui_end(entry, "off", None, TERN_OFF, on);
        }
        match self.tern_reading() {
            Ok((tree, state)) => self.ui_end(entry, "read", None, &tern_ui_line(&tree, &state), on),
            Err(e) => self.fail(entry, Some("Tern".into()), format!("Tern: {e:#}"), on),
        }
    }

    /// Tern's window as a screen reader sees it, and what is open in it.
    fn tern_reading(&mut self) -> Result<(Vec<UiElement>, UiState)> {
        self.effects.tern_blocks(&self.cfg.tern_window)?;
        Ok((self.effects.tern_ui_tree()?, self.effects.tern_ui_state()?))
    }

    /// Whether Tern's command palette, one of its menus or a picker is open: then moving,
    /// choosing, Escape and typing go there.
    fn tern_overlay(&mut self) -> bool {
        self.cfg.tern_enabled
            && self.effects.tern_blocks(&self.cfg.tern_window).is_ok()
            && self.effects.tern_ui_state().is_ok_and(|s| s.palette.is_some() || s.menu_open || s.picker.is_some())
    }

    /// Does `op` at `at` under the voice rules: an open dialog is answered elsewhere (`tool`:
    /// the interpreter, told to use `answer_dialog`); choosing what ends or runs something asks
    /// first ([`UiDone::Ask`]; again with `confirmed` after a "yes"); Tern's window not during a
    /// game; a dry run does nothing.
    fn ui_op(&mut self, at: &UiAt, op: &UiOp, confirmed: bool, tool: bool) -> UiDone {
        // "\r" is Enter and "\x7f" Backspace (a delete in /resume): keys go by name, never as text.
        if let UiOp::Type(text) = op
            && text.chars().any(char::is_control)
        {
            return UiDone::Refused("The text to type can't hold control keys; say enter, escape or backspace instead".into());
        }
        let done = match at {
            UiAt::Omp { session, pending } if !pending.is_empty() => UiDone::Refused(dialog_hint(&session.folder, pending, tool)),
            UiAt::Omp { session, .. } => self.omp_ui(session, op, confirmed),
            UiAt::Tern => self.tern_ui_op(op, confirmed),
        };
        match done {
            // What the "yes" was for is gone: never free speech after a yes.
            UiDone::NotHere(_) if confirmed => UiDone::Refused(format!("{}: {CHANGED}", at.name())),
            other => other,
        }
    }

    /// `op` on what has the keyboard in `s`'s TUI (`/v1/screen`); never on its text box. Choosing
    /// a row (or Enter on a list) asks the bridge which row it would choose, asks the user about
    /// that row when it ends or runs something, and then chooses only that row (after a "yes":
    /// the row asked about, else "the list changed").
    fn omp_ui(&mut self, s: &Session, op: &UiOp, confirmed: bool) -> UiDone {
        let folder = s.folder.clone();
        let asked = if confirmed { self.confirming.take() } else { None };
        let screen = match self.effects.screen(s) {
            Ok(screen) => screen,
            Err(e) => return ui_failed(&folder, &e),
        };
        let view = match screen.focus.clone().filter(|v| v.kind != ScreenKind::Editor) {
            Some(v) => v,
            // An overlay over the text box (a panel) closes with Escape.
            None if *op == UiOp::Escape && !screen.overlays.is_empty() => screen.overlays.last().cloned().unwrap_or_default(),
            None => {
                let line = format!("{folder}: nothing is open");
                return if matches!(op, UiOp::SelectLabel(_) | UiOp::Type(_)) { UiDone::NotHere(line) } else { UiDone::Refused(line) };
            }
        };
        let rows = view.items.as_ref().map_or(0, Vec::len);
        if let UiOp::SelectIndex(n) = op
            && (*n == 0 || *n as usize > rows)
        {
            return UiDone::Refused(match rows {
                0 => format!("{folder}: {} has no rows to pick", view_name(&view)),
                1 => format!("{folder}: there is only 1 row"),
                _ => format!("{folder}: there are only {rows} rows"),
            });
        }
        // The row a choice lands on, as the bridge matches it.
        let choice = match op {
            UiOp::Select | UiOp::Enter if rows > 0 => Some(ScreenAction::Select),
            UiOp::SelectIndex(n) => Some(ScreenAction::SelectIndex(n - 1)),
            UiOp::SelectLabel(label) => Some(ScreenAction::SelectLabel(label)),
            _ => None,
        };
        let row = match (choice, asked) {
            (None, _) => None,
            (Some(_), Some(Confirming::Row(row))) => Some(row),
            // A "yes" to something else, or to nothing: never choose unasked.
            (Some(_), Some(_)) => return UiDone::Refused(format!("{folder}: {CHANGED}")),
            (Some(_), None) if confirmed => return UiDone::Refused(format!("{folder}: {CHANGED}")),
            (Some(action), None) => match self.effects.resolve_screen_row(s, action) {
                Ok(row) => {
                    if let Some(question) = row_question(&folder, &view, &row) {
                        self.confirming = Some(Confirming::Row(row));
                        return UiDone::Ask(question);
                    }
                    Some(row)
                }
                Err(e) => return ui_failed(&folder, &e),
            },
        };
        if self.cfg.dry_run {
            return UiDone::Done(format!("{DRY_RUN} ({})", ui_said(op)));
        }
        let result = match (op, &row) {
            (_, Some(row)) => self.effects.operate_screen(s, ScreenAction::Choose { index: row.index, label: &row.label }),
            (UiOp::Move(n), None) => {
                let step = if *n < 0 { ScreenAction::Up } else { ScreenAction::Down };
                let mut last = Ok(screen.clone());
                for _ in 0..n.unsigned_abs() {
                    last = self.effects.operate_screen(s, step);
                    if last.is_err() {
                        break;
                    }
                }
                last
            }
            (other, None) => match screen_action(other) {
                Some(action) => self.effects.operate_screen(s, action),
                None => return UiDone::Refused("That is for Tern's window.".into()),
            },
        };
        match result {
            Ok(after) => UiDone::Done(after_line(&folder, op, row.as_ref().map(|r| r.label.as_str()), &after)),
            Err(e) => ui_failed(&folder, &e),
        }
    }

    /// `op` on Tern's own window. Refused during a game: no Tern window action was seen to stay
    /// behind a game (NativeUiOps checked them on a hidden `tern serve` only), so none is
    /// assumed to. Elements inside omp panes are never pressed; keys never go into one.
    fn tern_ui_op(&mut self, op: &UiOp, confirmed: bool) -> UiDone {
        if !self.cfg.tern_enabled {
            return UiDone::Refused(TERN_OFF.into());
        }
        if let Err(e) = self.effects.tern_blocks(&self.cfg.tern_window) {
            return UiDone::Failed(format!("Tern: {e:#}"));
        }
        if self.effects.in_game() {
            return UiDone::Refused(format!("{NOT_IN_GAME}: Tern's window may come to the front"));
        }
        match op {
            UiOp::Palette(query) => {
                if self.cfg.dry_run {
                    return UiDone::Done(format!("{DRY_RUN} ({})", ui_said(op)));
                }
                match self.effects.tern_palette(query.as_deref()) {
                    Ok(p) => UiDone::Done(palette_line(&p)),
                    Err(e) => UiDone::Failed(format!("Tern: {e:#}")),
                }
            }
            UiOp::CloseMenu => self.tern_ui_do(TernUi::CloseMenu, Some("Menu closed".into())),
            UiOp::Press(name) | UiOp::OpenMenu(name) => {
                let menu = matches!(op, UiOp::OpenMenu(_));
                let tree = match self.effects.tern_ui_tree() {
                    Ok(t) => t,
                    Err(e) => return UiDone::Failed(format!("Tern: {e:#}")),
                };
                // A menu opens from what offers expand or says it has a menu ("Pane menu" opens on a click).
                let pool: Vec<&UiElement> = interpreter::pressable(&tree)
                    .filter(|e| if menu { takes(e, "expand") || (e.popup && takes(e, "click")) } else { takes(e, "click") || takes(e, "expand") })
                    .collect();
                match pick_element(name, &pool) {
                    Ok(e) => {
                        let e = e.clone();
                        self.press_element(&e, menu, confirmed)
                    }
                    Err(None) if menu => UiDone::NotHere(format!("Tern has no menu called {name}")),
                    Err(None) => UiDone::NotHere(format!("Nothing in Tern is called {name}")),
                    Err(Some(line)) => UiDone::Refused(line),
                }
            }
            nav => self.tern_nav(nav, confirmed),
        }
    }

    /// Presses `e` (a button, tab or row) or, with `menu`, opens the menu it shows; one named
    /// like close, quit, delete or reset asks first, and after the "yes" only that same element
    /// (selector, role and name) is pressed.
    fn press_element(&mut self, e: &UiElement, menu: bool, confirmed: bool) -> UiDone {
        let name = e.name.trim().to_string();
        let Some(selector) = e.selector.clone() else {
            return UiDone::Refused(format!("Tern gives nothing to act on for {name}"));
        };
        if confirmed {
            let same = matches!(self.confirming.take(), Some(Confirming::Element(a)) if a.selector == e.selector && a.role == e.role && a.name == e.name);
            if !same {
                return UiDone::Refused(format!("Tern: {CHANGED}"));
            }
        } else if !menu && ends_something(&name) {
            self.confirming = Some(Confirming::Element(e.clone()));
            return UiDone::Ask(format!("Press {name} in Tern?"));
        }
        let ui = if (menu || !takes(e, "click")) && takes(e, "expand") {
            TernUi::Expand(selector)
        } else if takes(e, "click") && (!menu || e.popup) {
            TernUi::Click(selector)
        } else if menu {
            return UiDone::Refused(format!("{name} doesn't open a menu"));
        } else {
            return UiDone::Refused(format!("{name} can't be pressed"));
        };
        if !menu {
            return self.tern_ui_do(ui, Some(format!("Pressed {name}")));
        }
        match self.tern_ui_do(ui, Some(format!("Opened the {name} menu"))) {
            UiDone::Done(_) if !self.cfg.dry_run => UiDone::Done(self.menu_line(&name)),
            other => other,
        }
    }

    /// "Edit menu open: Copy, Paste, Select all": the menu items now shown.
    fn menu_line(&mut self, name: &str) -> String {
        let items: Vec<String> = self
            .effects
            .tern_ui_tree()
            .map(|tree| interpreter::pressable(&tree).filter(|e| e.role == "MenuItem").take(8).map(|e| e.name.trim().to_string()).collect())
            .unwrap_or_default();
        // "Pane menu open", not "Pane menu menu open".
        let menu = if router::normalize(name).ends_with(" menu") { name.to_string() } else { format!("{name} menu") };
        if items.is_empty() { format!("{menu} open") } else { format!("{menu} open: {}", items.join(", ")) }
    }

    /// Moving, choosing, Escape and typing in Tern's open picker, command palette or menu.
    fn tern_nav(&mut self, op: &UiOp, confirmed: bool) -> UiDone {
        let state = match self.effects.tern_ui_state() {
            Ok(s) => s,
            Err(e) => return UiDone::Failed(format!("Tern: {e:#}")),
        };
        let key = |combo: &str| TernUi::Key(combo.to_string());
        let steps = |n: &i32| n.unsigned_abs();
        if let Some(p) = &state.picker {
            let ui = match op {
                UiOp::Move(n) => TernUi::Picker(if *n < 0 { PickerOp::Up(steps(n)) } else { PickerOp::Down(steps(n)) }),
                UiOp::Select | UiOp::Enter => {
                    if let Some(done) = self.tern_row_yes(p.selected.as_deref(), confirmed) {
                        return done;
                    }
                    TernUi::Picker(PickerOp::Enter)
                }
                UiOp::Escape => TernUi::Picker(PickerOp::Esc),
                UiOp::Type(t) => TernUi::Type(t.clone()),
                UiOp::Tab => key("Tab"),
                UiOp::Backspace => key("Backspace"),
                _ => return UiDone::Refused("In Tern's picker, say up or down, type to filter it, then enter".into()),
            };
            let moved = matches!(op, UiOp::Move(_) | UiOp::Type(_) | UiOp::Backspace);
            return self.tern_ui_do(ui, (!moved).then(|| "Done".into()));
        }
        let (palette, menu) = (state.palette.is_some(), state.menu_open);
        if !palette && !menu {
            let line = "Nothing is open in Tern".to_string();
            return if matches!(op, UiOp::SelectLabel(_) | UiOp::Type(_)) { UiDone::NotHere(line) } else { UiDone::Refused(line) };
        }
        let role = if palette { "ListBoxOption" } else { "MenuItem" };
        let rows = |fx: &mut Self| -> Result<Vec<UiElement>, UiDone> {
            let tree = fx.effects.tern_ui_tree().map_err(|e| UiDone::Failed(format!("Tern: {e:#}")))?;
            Ok(tree.into_iter().filter(|e| e.role == role && e.enabled && !e.omp).collect())
        };
        let ui = match op {
            UiOp::Move(n) => {
                if self.cfg.dry_run {
                    return UiDone::Done(format!("{DRY_RUN} ({})", ui_said(op)));
                }
                let combo = if *n < 0 { "ArrowUp" } else { "ArrowDown" };
                for _ in 0..steps(n) {
                    if let Err(e) = self.effects.tern_ui(&key(combo)) {
                        return UiDone::Failed(format!("Tern: {e:#}"));
                    }
                }
                return UiDone::Done(self.tern_highlighted().unwrap_or_else(|| "Moved".into()));
            }
            UiOp::Page(down) => key(if *down { "PageDown" } else { "PageUp" }),
            UiOp::Select | UiOp::Enter => {
                let rows = match rows(self) {
                    Ok(r) => r,
                    Err(done) => return done,
                };
                let highlighted = rows.iter().find(|r| r.selected || r.focused).map(|r| r.name.clone());
                if let Some(done) = self.tern_row_yes(highlighted.as_deref(), confirmed) {
                    return done;
                }
                key("Enter")
            }
            UiOp::SelectIndex(n) => {
                let rows = match rows(self) {
                    Ok(r) => r,
                    Err(done) => return done,
                };
                return match rows.get((*n as usize).wrapping_sub(1)) {
                    Some(row) => self.press_element(&row.clone(), false, confirmed),
                    None => UiDone::Refused(format!("Tern shows {} rows", rows.len())),
                };
            }
            UiOp::SelectLabel(label) => {
                let rows = match rows(self) {
                    Ok(r) => r,
                    Err(done) => return done,
                };
                let pool: Vec<&UiElement> = rows.iter().collect();
                return match pick_element(label, &pool) {
                    Ok(row) => {
                        let row = row.clone();
                        self.press_element(&row, false, confirmed)
                    }
                    Err(None) => UiDone::Refused(format!("No row in Tern is called {label}")),
                    Err(Some(line)) => UiDone::Refused(line),
                };
            }
            UiOp::Escape if menu => TernUi::CloseMenu,
            UiOp::Escape => key("Escape"),
            UiOp::Type(t) => TernUi::Type(t.clone()),
            UiOp::Tab => key("Tab"),
            UiOp::Backspace => key("Backspace"),
            UiOp::Press(_) | UiOp::OpenMenu(_) | UiOp::CloseMenu | UiOp::Palette(_) => return UiDone::Refused("Not here".into()),
        };
        let moved = matches!(op, UiOp::Page(_) | UiOp::Type(_) | UiOp::Backspace);
        self.tern_ui_do(ui, (!moved).then(|| "Done".into()))
    }

    /// The "yes" for choosing `now`, the highlighted row of Tern's picker, palette or menu: asked
    /// for when it ends or runs something; after the "yes", the row must still be the one asked
    /// about. `None`: go ahead.
    fn tern_row_yes(&mut self, now: Option<&str>, confirmed: bool) -> Option<UiDone> {
        let now = now.map(str::trim);
        if confirmed {
            let same = matches!(self.confirming.take(), Some(Confirming::TernRow(asked)) if Some(asked.as_str()) == now);
            return (!same).then(|| UiDone::Refused(format!("Tern: {CHANGED}")));
        }
        let row = now.filter(|r| ends_something(r))?;
        self.confirming = Some(Confirming::TernRow(row.to_string()));
        Some(UiDone::Ask(format!("Choose {row} in Tern?")))
    }

    /// Does `ui` in Tern's window (not in a dry run); `line` is said after, or (`None`) the row
    /// now highlighted.
    fn tern_ui_do(&mut self, ui: TernUi, line: Option<String>) -> UiDone {
        if self.cfg.dry_run {
            return UiDone::Done(format!("{DRY_RUN} ({})", line.as_deref().unwrap_or("Tern")));
        }
        match self.effects.tern_ui(&ui) {
            Ok(()) => UiDone::Done(line.or_else(|| self.tern_highlighted()).unwrap_or_else(|| "Done".into())),
            Err(e) => UiDone::Failed(format!("Tern: {e:#}")),
        }
    }

    /// The highlighted row of Tern's open picker, palette or menu.
    fn tern_highlighted(&mut self) -> Option<String> {
        let state = self.effects.tern_ui_state().ok()?;
        if let Some(p) = state.picker {
            return p.selected.map(|s| s.trim().to_string());
        }
        let role = if state.palette.is_some() { "ListBoxOption" } else { "MenuItem" };
        let tree = self.effects.tern_ui_tree().ok()?;
        tree.into_iter().find(|e| e.role == role && !e.omp && (e.selected || e.focused)).map(|e| e.name.trim().to_string())
    }

    /// "Settings open", "Settings closed": the tray app's settings window, opened without taking
    /// the keyboard or destroyed; only in the tray app, and not opened during a game.
    fn settings_window(&mut self, mut entry: Entry, open: bool, section: Option<SettingsSection>, on: &mut dyn FnMut(Event)) {
        entry.kind = "ui".into();
        if let Some(why) = self.window_refusal(open) {
            return self.ui_end(entry, "refused", Some(Tone::Error), why, on);
        }
        let line = window_line(open, section);
        if self.cfg.dry_run {
            return self.ui_end(entry, "dryRun", Some(Tone::Sent), &format!("{DRY_RUN} ({line})"), on);
        }
        on(Event::SettingsWindow { open, section });
        self.ui_end(entry, "done", Some(Tone::Sent), &line, on);
    }

    /// Why the settings window can't be opened (`open`) or closed now: outside the tray app, or
    /// opening during a game.
    fn window_refusal(&mut self, open: bool) -> Option<&'static str> {
        if !self.cfg.app_window {
            Some(NOT_IN_APP)
        } else if open && self.effects.in_game() {
            Some(NOT_IN_GAME)
        } else {
            None
        }
    }

    /// The per-turn state's line for what is open in the omp session on screen in Tern (else
    /// the voice target), when it isn't the text box.
    fn screen_state(&mut self, blocks: Result<&[Block], &str>, found: &Sessions) -> Option<String> {
        let shown = blocks
            .ok()
            .and_then(|b| b.iter().find(|b| b.focused && b.is_omp))
            .and_then(|b| interpreter::block_session(b, found))
            .and_then(|(s, st)| st.map(|_| s.clone()));
        let s = match shown {
            Some(s) => s,
            None => match self.target(found) {
                Pick::Live((s, _)) => s.clone(),
                _ => return None,
            },
        };
        let screen = self.effects.screen(&s).ok()?;
        interpreter::screen_state_line(&s.folder, &screen)
    }

    /// The omp session a screen tool means, with its open dialogs: the one named, else the one
    /// on screen in Tern, else the voice target.
    fn ui_session(&mut self, a: &Value, ctx: &Ctx) -> Result<(Session, Pending), String> {
        if !a["session"].is_null() {
            let (s, st) = ctx.session(a)?;
            return Ok((s.clone(), st.pending.clone()));
        }
        match self.suggestion_session(ctx.found) {
            Ok(s) => {
                let pending = pending_of(ctx.found, &s);
                Ok((s, pending))
            }
            Err(Some(folder)) => Err(format!("{folder} isn't answering.")),
            Err(None) => Err("There is no omp session.".into()),
        }
    }

    /// `read_ui`: what is open in an omp session's TUI, or what can be pressed in Tern's window;
    /// changes nothing.
    fn act_read_ui(&mut self, a: &Value, ctx: &Ctx) -> Result<String, String> {
        match interpreter::ui_target_arg(a)? {
            UiTarget::Omp => {
                let (s, pending) = self.ui_session(a, ctx)?;
                let screen = self.effects.screen(&s).map_err(|e| omp_error(&s.folder, &e, UI_RESTART))?;
                let mut report = interpreter::screen_report(&s.folder, &screen);
                if !pending.is_empty() {
                    report.push_str(&format!("\n{}", dialog_hint(&s.folder, &pending, true)));
                }
                Ok(report)
            }
            UiTarget::Tern => {
                if !self.cfg.tern_enabled {
                    return Err(format!("{TERN_OFF}."));
                }
                let (tree, state) = self.tern_reading().map_err(|e| format!("Tern: {e:#}"))?;
                Ok(interpreter::tern_ui_report(&tree, &state))
            }
        }
    }

    /// `operate_ui`: like the screen phrases, with the same refusals; what ends or runs
    /// something after a spoken "yes".
    fn act_operate_ui(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let (target, op) = match interpreter::operate_ui_arg(a) {
            Ok(parsed) => parsed,
            Err(why) => return Ok(Some(Err(why))),
        };
        let at = match target {
            UiTarget::Tern => UiAt::Tern,
            UiTarget::Omp => match self.ui_session(a, ctx) {
                Ok((session, pending)) => UiAt::Omp { session, pending },
                Err(why) => return Ok(Some(Err(why))),
            },
        };
        let mut outcome = self.ui_op(&at, &op, false, true);
        if let UiDone::Ask(question) = &outcome {
            match self.tool_yes(question, label, source, on)? {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(why)) => return Ok(Some(Err(why))),
            }
            outcome = self.ui_op(&at, &op, true, true);
        }
        Ok(Some(match outcome {
            UiDone::Done(line) => {
                done.did(at.name());
                on(Event::Notice { text: line.clone() });
                Ok(line)
            }
            UiDone::Refused(why) | UiDone::Failed(why) | UiDone::NotHere(why) | UiDone::Ask(why) => Err(why),
        }))
    }

    /// `app_window`: like "open settings" and "close settings".
    fn act_app_window(&mut self, a: &Value, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        let (open, section) = interpreter::app_window_arg(a)?;
        if let Some(why) = self.window_refusal(open) {
            return Err(format!("{why}."));
        }
        done.did("app".into());
        if self.cfg.dry_run {
            return Ok(DRY_RUN.into());
        }
        on(Event::SettingsWindow { open, section });
        Ok(format!("{}.", window_line(open, section)))
    }

    /// `open_app`: the program or game named, opened as the Start menu would; while a game is
    /// in front only after a spoken "yes". Several that match, or none, are said back for the
    /// interpreter to ask about. Recorded as an `app` entry of its own.
    fn act_open_app(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        let name = match interpreter::open_app_arg(a) {
            Ok(name) => name.to_string(),
            Err(why) => return Ok(Some(Err(why))),
        };
        let app = match self.effects.find_app(&name) {
            Found::One(app) => app,
            Found::Several(apps) => {
                let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
                return Ok(Some(Ok(format!("Several apps match {name}: {}. Which one?", interpreter::or_list(&names)))));
            }
            Found::None { closest } => return Ok(Some(Err(interpreter::no_app_text(&name, &closest)))),
            Found::Loading => return Ok(Some(Err(STILL_FINDING_APPS.into()))),
        };
        if self.effects.in_game() {
            match self.tool_yes(&format!("A game is in front. Open {} anyway?", app.name), label, source, on)? {
                Ok(()) => {}
                Err(None) => return Ok(None),
                Err(Some(why)) => return Ok(Some(Err(why))),
            }
        }
        let mut entry = own_entry(&ctx.wake_word, "app", app.name.clone());
        entry.target = Some(app.name.clone());
        if self.cfg.dry_run {
            done.did(app.name.clone());
            entry.result = Some("dryRun".into());
            self.record(&entry, on);
            on(Event::Notice { text: format!("{DRY_RUN} (open {})", app.name) });
            return Ok(Some(Ok(format!("{DRY_RUN} It would open {}.", app.name))));
        }
        Ok(Some(match self.effects.open_app(&app) {
            Ok(()) => {
                done.did(app.name.clone());
                entry.result = Some("opened".into());
                self.record(&entry, on);
                on(Event::Notice { text: format!("opened {}", app.name) });
                Ok(format!("Opened {}.", app.name))
            }
            Err(e) => Err(format!("Couldn't open {}: {e:#}.", app.name)),
        }))
    }

    /// `run_command`: a hidden PowerShell command, always after a spoken "yes" to "Run a command
    /// to <summary>?". Its result when it ends within [`interpreter::COMMAND_WAIT`] (recorded as
    /// a `command` entry), else it goes on in the background ([`Listener::command_ended`]).
    fn act_run_command(
        &mut self,
        a: &Value,
        ctx: &Ctx,
        done: &mut Done,
        label: &str,
        source: &mut dyn Feed,
        on: &mut dyn FnMut(Event),
    ) -> Result<Option<Result<String, String>>> {
        if !self.cfg.settings.interpreter.commands {
            return Ok(Some(Err(COMMANDS_OFF.into())));
        }
        let request = match interpreter::run_command_arg(a) {
            Ok(r) => r,
            Err(why) => return Ok(Some(Err(why))),
        };
        // A command this app refuses (its own files, omp or Tern) never asks for a yes.
        if let Err(e) = crate::commands::check_reach(&request.command) {
            return Ok(Some(Err(format!("Refused: {e:#}."))));
        }
        match self.tool_yes(&format!("Run a command to {}?", request.summary), label, source, on)? {
            Ok(()) => {}
            Err(None) => return Ok(None),
            Err(Some(why)) => return Ok(Some(Err(why))),
        }
        done.told = true;
        if self.cfg.dry_run {
            done.did("command".into());
            return Ok(Some(Ok(DRY_RUN.into())));
        }
        let spec = CommandSpec { command: request.command, summary: request.summary, cwd: request.cwd, timeout: None };
        let run = match self.effects.start_command(spec, interpreter::COMMAND_WAIT) {
            Ok(run) => run,
            Err(e) => return Ok(Some(Err(format!("Not run: {e:#}.")))),
        };
        Ok(Some(Ok(match run {
            Run::Finished(f) => {
                done.did(format!("command {}", f.id));
                let entry = command_entry(own_entry(&ctx.wake_word, "command", f.command.clone()), &f);
                self.record(&entry, on);
                on(Event::Notice { text: format!("command {} ended", f.id) });
                interpreter::command_result(&f)
            }
            Run::Running { id } => {
                done.did(format!("command {id}"));
                on(Event::Notice { text: format!("command {id} goes on in the background") });
                format!(
                    "Still running after {} s: it goes on in the background as command {id}, and its end is announced.",
                    interpreter::COMMAND_WAIT.as_secs()
                )
            }
        })))
    }

    /// `background_commands`: the commands `run_command` started: listed, an output read, or
    /// one stopped (no "yes": it only ends what voice started).
    fn act_background(&mut self, a: &Value, ctx: &Ctx, done: &mut Done, on: &mut dyn FnMut(Event)) -> Result<String, String> {
        if !self.cfg.settings.interpreter.commands {
            return Err(COMMANDS_OFF.into());
        }
        let request = interpreter::background_arg(a)?;
        let list = self.effects.command_list();
        // An id left out: the only command there is (running, to stop one).
        let pick = |id: Option<u32>, running: bool| -> Result<u32, String> {
            if let Some(id) = id {
                return Ok(id);
            }
            let some: Vec<&CommandStatus> = list.iter().filter(|c| c.running || !running).collect();
            match some.as_slice() {
                [one] => Ok(one.id),
                [] if running => Err("No command is running.".into()),
                [] => Err("There are no commands.".into()),
                many => {
                    let which: Vec<String> = many.iter().map(|c| format!("command {} ({})", c.id, c.summary)).collect();
                    Err(format!("Which one: {}?", which.join(", ")))
                }
            }
        };
        match request {
            BackgroundRequest::List => Ok(interpreter::command_list(&list, std::time::SystemTime::now())),
            BackgroundRequest::Output(id) => {
                let id = pick(id, false)?;
                let output = self.effects.command_output(id).ok_or_else(|| format!("There is no command {id}."))?;
                Ok(interpreter::command_output(id, &output))
            }
            BackgroundRequest::Stop(id) => {
                let id = pick(id, true)?;
                done.did(format!("command {id}"));
                if self.cfg.dry_run {
                    return Ok(DRY_RUN.into());
                }
                let f = self.effects.stop_command(id).map_err(|e| format!("{e:#}."))?;
                let entry = command_entry(own_entry(&ctx.wake_word, "command", f.command.clone()), &f);
                self.record(&entry, on);
                on(Event::Notice { text: format!("stopped command {id}") });
                Ok(interpreter::command_result(&f))
            }
        }
    }

    /// A command gone on in the background ended: the done tone (`omp.doneSound`) and "The
    /// command to <summary> finished", or the error tone and "… failed: <its last output line>";
    /// recorded as a `command` entry. Its output stays readable (`background_commands`).
    fn command_ended(&mut self, f: Finished, on: &mut dyn FnMut(Event)) {
        let target = format!("command {}", f.id);
        // Not part of an utterance: no wake word.
        let entry = command_entry(own_entry("", "command", f.command.clone()), &f);
        self.record(&entry, on);
        let what = format!("The command to {}", f.summary);
        if f.exit_code == Some(0) && !f.timed_out {
            let tone = self.cfg.done_sound.then_some(Tone::Done);
            self.say(tone, &format!("{what} finished"));
            on(Event::RunDone { target });
            return;
        }
        let (said, message) = if f.timed_out {
            (format!("{what} hit its time limit and was stopped"), "hit its time limit".to_string())
        } else {
            let code = f.exit_code.map_or_else(|| "no exit code".to_string(), |c| format!("exit code {c}"));
            let line = interpreter::last_output_line(&f.output);
            let said = if line.is_empty() { format!("{what} failed") } else { format!("{what} failed: {line}") };
            (speech::readable(&said, speech::MAX_CHARS), format!("failed with {code}"))
        };
        self.say(Some(Tone::Error), &said);
        on(Event::Error { target: Some(target), message });
    }

    fn record(&mut self, entry: &Entry, on: &mut dyn FnMut(Event)) {
        if let Err(e) = self.effects.record(entry) {
            on(Event::Warning { message: format!("couldn't write history: {e:#}") });
        }
    }
}

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

/// `run "cargo test"`, `type "hello"`, `press ctrl+c enter`, `scroll up 10 lines`.
fn describe(cmd: &TernCommand) -> String {
    match cmd {
        TernCommand::Run(c) => format!("run \"{c}\""),
        TernCommand::Type(t) => format!("type \"{t}\""),
        TernCommand::Press(keys) => format!("press {}", keys.join(" ")),
        TernCommand::ShowTab(n) => format!("show tab {n}"),
        TernCommand::CloseTab(n) => format!("close tab {n}"),
        TernCommand::Scroll(Scroll::PageUp) => "scroll up".into(),
        TernCommand::Scroll(Scroll::PageDown) => "scroll down".into(),
        TernCommand::Scroll(Scroll::Lines(n)) => {
            let way = if *n > 0 { "up" } else { "down" };
            let lines = n.unsigned_abs();
            format!("scroll {way} {lines} line{}", if lines == 1 { "" } else { "s" })
        }
        TernCommand::Scroll(Scroll::Top) => "scroll to the top".into(),
        TernCommand::Scroll(Scroll::Bottom) => "scroll to the bottom".into(),
    }
}

/// What a [`TernOp`] that isn't done by `tern_op` itself resolved to.
enum Resolved {
    /// Do `act` after a "yes" to `question`; `target`: the tab showing.
    Act { act: TernAct, question: Option<String>, target: Option<String> },
    /// "This pane" or "this tab", but no tab is showing.
    NoPane,
    /// No block or omp session is in the folder named.
    NoFolder,
}

/// What "read the …" reads of the scrollback.
#[derive(Clone, Copy)]
enum Reading {
    Tail,
    Lines(u32),
    Errors,
}

/// The history `kind` of a Tern phrase: `wait`, `terminal` (reading the scrollback, pasting),
/// else `ternLayout`.
fn op_kind(op: &TernOp) -> &'static str {
    match op {
        TernOp::WaitDone => "wait",
        TernOp::ReadScrollback(_) | TernOp::ReadError | TernOp::Paste(_) => "terminal",
        _ => "ternLayout",
    }
}

/// The Tern verbs that may bring Tern to the front, refused in game mode: `new`, `split`,
/// `move`, `pip`, `dock` and `ctl session new` (`tern.rs`).
fn brings_tern_forward(op: &TernOp) -> bool {
    matches!(
        op,
        TernOp::NewTab { .. }
            | TernOp::StartOmp(_)
            | TernOp::NewSession(_)
            | TernOp::Split { .. }
            | TernOp::MovePane(_)
            | TernOp::Float
            | TernOp::Dock(_)
    )
}

/// The phrases that act on "this pane" or "this tab": the block focused in the tab showing.
fn needs_pane(op: &TernOp) -> bool {
    matches!(
        op,
        TernOp::RenameTab(_)
            | TernOp::KeepOpen(_)
            | TernOp::Split { .. }
            | TernOp::MovePane(_)
            | TernOp::Float
            | TernOp::Dock(_)
    )
}

/// A Tern phrase as the history and the event line show it: `new tab in rogerroger`,
/// `split down running "npm run dev"`, `read the last 20 lines`.
fn describe_op(op: &TernOp) -> String {
    let quoted = |what: &str, s: &str| format!("{what} \"{s}\"");
    match op {
        TernOp::NewTab { folder: Some(f), .. } => format!("new tab in {f}"),
        TernOp::NewTab { command: Some(c), .. } => quoted("new tab running", c),
        TernOp::NewTab { .. } => "new tab".into(),
        TernOp::StartOmp(f) => format!("start omp in {f}"),
        TernOp::NewSession(n) => quoted("new terminal session", n),
        TernOp::SwitchSession(n) => quoted("switch to terminal session", n),
        TernOp::RenameTab(n) => quoted("rename the tab to", n),
        TernOp::RenameSession(n) => quoted("rename the terminal session to", n),
        TernOp::EndSession(n) => quoted("end the terminal session", n),
        TernOp::KeepOpen(true) => "keep this tab open".into(),
        TernOp::KeepOpen(false) => "don't keep this tab open".into(),
        TernOp::Split { side, command: None } => format!("split {}", split_word(*side)),
        TernOp::Split { side, command: Some(c) } => quoted(&format!("split {} running", split_word(*side)), c),
        TernOp::MovePane(Some(n)) => format!("move this pane to tab {n}"),
        TernOp::MovePane(None) => "move this pane to a new tab".into(),
        TernOp::Float => "float this pane".into(),
        TernOp::Dock(None) => "dock it".into(),
        TernOp::Dock(Some(side)) => format!("dock it {}", side_name(*side)),
        TernOp::Zoom(true) => "zoom pane".into(),
        TernOp::Zoom(false) => "unzoom".into(),
        TernOp::Equalize => "equalize panes".into(),
        TernOp::FocusPane(Direction::Next) => "next pane".into(),
        TernOp::FocusPane(Direction::Prev) => "previous pane".into(),
        TernOp::FocusPane(Direction::Left) => "pane left".into(),
        TernOp::FocusPane(Direction::Right) => "pane right".into(),
        TernOp::FocusPane(Direction::Up) => "pane up".into(),
        TernOp::FocusPane(Direction::Down) => "pane down".into(),
        TernOp::Tab(TabTo::Next) => "next tab".into(),
        TernOp::Tab(TabTo::Prev) => "previous tab".into(),
        TernOp::Tab(TabTo::Number(n)) => format!("tab {n}"),
        TernOp::Find(q) => quoted("find", q),
        TernOp::Font(FontSize::Bigger) => "bigger text".into(),
        TernOp::Font(FontSize::Smaller) => "smaller text".into(),
        TernOp::Font(FontSize::Set(px)) => format!("text size {px}"),
        TernOp::Layout(layout) => format!("layout {}", layout_name(*layout)),
        TernOp::Copy => "copy the selection".into(),
        TernOp::WaitDone => "tell me when it's done".into(),
        TernOp::ReadScrollback(None) => "read the scrollback".into(),
        TernOp::ReadScrollback(Some(1)) => "read the last line".into(),
        TernOp::ReadScrollback(Some(n)) => format!("read the last {n} lines"),
        TernOp::ReadError => "read the last error".into(),
        TernOp::Paste(t) => quoted("paste", t),
    }
}

fn split_word(side: SplitSide) -> &'static str {
    match side {
        SplitSide::Right => "right",
        SplitSide::Down => "down",
    }
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Left => "left",
        Side::Right => "right",
        Side::Up => "up",
        Side::Down => "down",
    }
}

fn layout_name(layout: Layout) -> &'static str {
    match layout {
        Layout::Rail => "rail",
        Layout::Float => "float",
        Layout::Tiles => "tiles",
        Layout::Studio => "studio",
    }
}

/// What is said after a Tern change, when there is more to say than the sent tone: "New tab 4
/// in rogerroger", "Text size 15", "Already zoomed".
fn act_line(act: &TernAct, acted: &Acted) -> Option<String> {
    Some(match (act, acted) {
        (TernAct::NewTab(launch), Acted::Opened(block)) => {
            let n = block.as_ref().and_then(|b| b.tab);
            let dir = launch.cwd.as_deref().or(block.as_ref().map(|b| b.cwd.as_str())).map(folder_name).filter(|d| !d.is_empty());
            let tab = n.map_or_else(|| "New tab".to_string(), |n| format!("New tab {n}"));
            match (launch.command.as_slice(), dir) {
                ([omp], Some(dir)) if omp == "omp" => match n {
                    Some(n) => format!("omp started in {dir}, tab {n}"),
                    None => format!("omp started in {dir}"),
                },
                ([], Some(dir)) => format!("{tab} in {dir}"),
                ([], None) => tab,
                (command, _) => format!("{tab} running {}", command.join(" ")),
            }
        }
        (TernAct::NewSession(name), _) => format!("New terminal session {name}"),
        (TernAct::SwitchSession(name), _) => format!("Switched to terminal session {name}"),
        (TernAct::RenameTab { name, .. }, _) => format!("Tab renamed to {name}"),
        (TernAct::RenameSession(name), _) => format!("Terminal session renamed to {name}"),
        (TernAct::KillSession(name), _) => format!("Ended terminal session {name}"),
        (TernAct::KeepOpen { on: true, .. }, _) => "This tab stays open".into(),
        (TernAct::KeepOpen { on: false, .. }, _) => "This tab closes once its program succeeds".into(),
        (TernAct::Split { launch, .. }, _) if !launch.command.is_empty() => {
            format!("Running {} in the new pane", launch.command.join(" "))
        }
        (TernAct::Zoom(true), Acted::Unchanged) => "Already zoomed".into(),
        (TernAct::Zoom(false), Acted::Unchanged) => "Not zoomed".into(),
        (_, Acted::Font(px)) => format!("Text size {px}"),
        _ => return None,
    })
}

/// A block as said back: "tab 2", else its title or program.
fn block_tab(b: &Block) -> String {
    match b.tab {
        Some(n) => format!("tab {n}"),
        None if b.title.is_empty() => b.program.clone(),
        None => b.title.clone(),
    }
}

/// The last part of a path: `C:\x\rogerroger\` → `rogerroger`.
fn folder_name(path: &str) -> &str {
    let path = path.trim_end_matches(['\\', '/']);
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// The folder in `cwds` whose name sounds most like `spoken` ([`omp::name_distance`]); the first
/// of equally close ones.
fn best_folder<'a>(spoken: &str, cwds: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut best: Option<(f64, &str)> = None;
    for cwd in cwds.filter(|c| !c.trim().is_empty()) {
        if let Some(d) = omp::name_distance(spoken, folder_name(cwd))
            && best.is_none_or(|(bd, _)| d < bd)
        {
            best = Some((d, cwd));
        }
    }
    best.map(|(_, cwd)| cwd)
}

/// The last `n` lines with text on `screen`, without the shell prompt it ends with (`PS C:\x>`,
/// `C:\x>`).
fn last_lines(screen: &str, n: u32) -> String {
    let mut lines: Vec<&str> = screen.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    if lines.last().is_some_and(|l| is_prompt(l)) {
        lines.pop();
    }
    let from = lines.len().saturating_sub(n as usize);
    lines[from..].join("\n")
}

/// A bare PowerShell or cmd prompt: `PS C:\x>`, `C:\x>`.
fn is_prompt(line: &str) -> bool {
    at_prompt(line) && line.trim_end().ends_with('>')
}

/// A line starting with a PowerShell or cmd prompt: the prompt alone, or a command typed at it
/// (`PS C:\x> cargo test`).
fn at_prompt(line: &str) -> bool {
    let l = line.trim_start();
    let l = l.strip_prefix("PS ").unwrap_or(l);
    l.get(1..3) == Some(":\\") && l.contains('>')
}

/// The last lines on `screen` naming an error ("error", "failed", "panic", "exception", any
/// case), at most `ERROR_LINES`; commands typed at a prompt don't count.
fn last_errors(screen: &str) -> String {
    let hits: Vec<&str> = screen
        .lines()
        .map(str::trim)
        .filter(|l| {
            let lower = l.to_lowercase();
            !at_prompt(l) && ["error", "failed", "panic", "exception"].iter().any(|w| lower.contains(w))
        })
        .collect();
    hits[hits.len().saturating_sub(ERROR_LINES)..].join("\n")
}

/// What an interpreter turn did, for its history entry and feedback.
#[derive(Default)]
struct Done {
    /// One line per action ([`interpreter::action_label`]); a failed one ends in `→ <why>`.
    actions: Vec<String>,
    /// Actions that changed something.
    changed: usize,
    /// A prompt was queued behind, or steered into, a run under way.
    queued: bool,
    failed: bool,
    ignored: bool,
    /// The session or tab last acted on.
    target: Option<String>,
    /// What the last action that worked could be learned as.
    seen: Option<Seen>,
    /// A command ran: its result is the answer, so the reply is spoken as an answer is.
    told: bool,
}

/// A history entry of its own for something an utterance's action did (an app opened, a
/// command run), or that happened later (`wake_word` "": a background command's end).
fn own_entry(wake_word: &str, kind: &str, text: String) -> Entry {
    Entry {
        id: history::new_id(),
        time: history::now_utc(),
        kind: kind.into(),
        wake_word: wake_word.into(),
        text: Some(text),
        ..Entry::default()
    }
}

/// A `command` entry for how command `f` ended: `text` the exact command, `target` "command N",
/// `actions` its summary, `result` done (exit code 0), failed, timedOut or stopped.
fn command_entry(mut entry: Entry, f: &Finished) -> Entry {
    entry.target = Some(format!("command {}", f.id));
    entry.actions = Some(vec![f.summary.clone()]);
    let result = match (f.exit_code, f.timed_out, f.stopped) {
        (_, true, _) => "timedOut",
        (_, _, true) => "stopped",
        (Some(0), ..) => "done",
        _ => "failed",
    };
    entry.result = Some(result.into());
    entry
}

/// How the interpreter runs: "model anthropic/claude-haiku-4-5, thinking high, commands on".
fn options_text(o: &interpreter::Options) -> String {
    let model = if o.model.is_empty() { "omp's interpreter role" } else { o.model.as_str() };
    let thinking = if o.thinking.is_empty() { "default" } else { o.thinking.as_str() };
    format!("model {model}, thinking {thinking}, commands {}", if o.commands { "on" } else { "off" })
}

impl Done {
    /// An action changed something in `target`.
    fn did(&mut self, target: String) {
        self.changed += 1;
        self.target = Some(target);
    }

    /// The history `result`.
    fn result(&self, dry_run: bool, replied: bool) -> &'static str {
        if self.changed > 0 {
            if dry_run { "dryRun" } else { "done" }
        } else if self.ignored {
            "ignored"
        } else if self.failed {
            "failed"
        } else if replied {
            "answered"
        } else {
            "nothing"
        }
    }
}

/// What an interpreter turn's actions work on: the sessions and Tern blocks its state showed.
struct Ctx<'a> {
    found: &'a Sessions,
    /// `Err`: why there are none.
    blocks: Result<&'a [Block], &'a str>,
    /// When the utterance's handling began.
    started: Instant,
    latency: Latency,
    /// The utterance's wake word, for entries of its own an action records later.
    wake_word: String,
}

impl Ctx<'_> {
    /// The live session a tool names.
    fn session(&self, args: &Value) -> Result<&(Session, Status), String> {
        let name = interpreter::text_arg(args, "session")?;
        if let Some(pair) = interpreter::find_session(&self.found.live, name) {
            return Ok(pair);
        }
        match self.found.skipped.iter().find(|s| s.folder.eq_ignore_ascii_case(name)) {
            Some(s) => Err(format!("{} isn't answering.", s.folder)),
            None => Err(format!("There is no omp session called {name}.")),
        }
    }

    /// The tab a tool names, and its block ([`tern::tab_block`]).
    fn tab(&self, args: &Value) -> Result<(u32, &Block), String> {
        let n = interpreter::tab_arg(args)?;
        let blocks = self.blocks.map_err(|why| format!("{why}."))?;
        let block = tern::tab_block(blocks, n).ok_or_else(|| format!("There is no tab {n}."))?;
        Ok((n, block))
    }

    /// Like `tab`, for keys and commands: never a block that runs omp (hard rule 1).
    fn shell(&self, args: &Value) -> Result<(u32, &Block), String> {
        let (n, block) = self.tab(args)?;
        if block.is_omp {
            return Err(format!(
                "Refused: tab {n} runs omp, and voice never types into omp. Use prompt_session or stop_session."
            ));
        }
        Ok((n, block))
    }
}

/// What an action that worked could be learned as ([`learnable`]).
enum Seen {
    Action(learned::Action),
    /// `prompt_session`: the name a "tell <name> …" used may be learned.
    Prompted { session: String, text: String },
}

/// What can be learned from an action that worked: a tab by its name or the session in it, a
/// session read or stopped, a prompt (for a "tell" name), and the host tools that only read or
/// change what is easily changed back ([`interpreter::learnable_tool`]; a session named by its
/// folder). Nothing else is learned.
fn learnable(call: &Call, ctx: &Ctx) -> Option<Seen> {
    let a = &call.args;
    let folder = || ctx.session(a).ok().map(|(s, _)| s.folder.clone());
    Some(match call.name.as_str() {
        "show_tab" => Seen::Action(learned::tab_meaning(ctx.blocks.ok()?, ctx.found, ctx.tab(a).ok()?.0)?),
        "read_session" => Seen::Action(learned::Action::ReadSession { session: folder()? }),
        "stop_session" => Seen::Action(learned::Action::StopSession { session: folder()? }),
        "prompt_session" => {
            Seen::Prompted { session: folder()?, text: interpreter::text_arg(a, "text").ok()?.to_string() }
        }
        tool if interpreter::learnable_tool(tool, a) => {
            let mut args = a.clone();
            if !a["session"].is_null() {
                args["session"] = folder()?.into();
            }
            Seen::Action(learned::Action::Tool { tool: tool.into(), args })
        }
        _ => return None,
    })
}

/// A shortcut's action, checked against what is there now.
enum Fast {
    /// Show tab `n` of these blocks.
    Tab(u32, Vec<Block>),
    Read(Session, Status),
    Stop(Session),
    /// A learned host tool, done as the phrase that does the same would be.
    Omp(Session, OmpCommand),
    Tern(TernOp),
    /// A learned reading of the settings, the history, a prompt queue, a project or the
    /// background commands.
    Reading(Call),
    /// A learned `open_app`, done again under the same rules.
    App(Call),
    /// A learned `read_ui`: what is on screen in omp (in that session) or in Tern, read aloud.
    Screen(Option<String>, ScreenCommand),
}

/// An ask with several questions, read aloud and answered one question at a time.
struct Form {
    /// The asking session.
    session_id: String,
    folder: String,
    ask: PendingAsk,
    /// The question being asked.
    at: usize,
    /// The answers so far; a question skipped (or kept as preselected) has none.
    answers: Vec<AskAnswer>,
}

/// What a reply does to the dialogs open in a session ([`Listener::dialog_reply`]).
enum DialogReply {
    Answer(Answer),
    /// A step of the ask with several questions being read.
    Form(FormStep),
}

/// The shortcut the last utterance used: "not that" as the next utterance forgets it.
struct Recent {
    /// [`Shortcut::id`].
    id: String,
    said: String,
    /// Where the time for "not that" starts: once the shortcut's sound has ended.
    at: Instant,
}

/// The question before closing tab `n`: "Close tab 3, pwsh?", or with omp in it "Close tab 2 and
/// end inspectionreport2?" ("… while it's working?" when it is).
fn close_question(n: u32, in_tab: &[Block], found: &Sessions) -> String {
    let omp: Vec<&Block> = in_tab.iter().filter(|b| b.is_omp).collect();
    if omp.is_empty() {
        let what = in_tab
            .first()
            .and_then(|b| [&b.tab_name, &b.title, &b.program].into_iter().map(|s| s.trim()).find(|s| !s.is_empty()));
        return match what {
            Some(what) => format!("Close tab {n}, {what}?"),
            None => format!("Close tab {n}?"),
        };
    }
    let sessions: Vec<(&Session, Option<&Status>)> =
        omp.iter().filter_map(|b| interpreter::block_session(b, found)).collect();
    if sessions.is_empty() {
        return format!("Close tab {n} and end the omp session in it?");
    }
    let names: Vec<&str> = sessions.iter().map(|(s, _)| s.folder.as_str()).collect();
    let working = sessions.iter().any(|(_, st)| st.is_some_and(|st| st.state == "working"));
    format!("Close tab {n} and end {}{}?", names.join(" and "), if working { " while it's working" } else { "" })
}

/// What a learned reading says: "proj is working.", what it asks, then its last reply.
fn status_text(folder: &str, st: &Status, last: &str) -> String {
    let mut parts = vec![format!("{folder} is {}.", st.state)];
    if let Some(ask) = &st.pending.ask {
        let mut asks = ask_text(folder, ask);
        if !asks.ends_with(['.', '?', '!']) {
            asks.push('.');
        }
        parts.push(asks);
    }
    if st.pending.plan_review.is_some() {
        parts.push(format!("{folder} has a plan to review."));
    }
    if !st.pending.approvals.is_empty() {
        parts.push(format!("{folder} is waiting for a tool approval."));
    }
    if !last.is_empty() {
        parts.push(last.to_string());
    }
    parts.join(" ")
}

/// "proj asks: Which database? Options: Postgres, SQLite. Recommended: SQLite". Several
/// questions are only counted ("proj asks 3 questions"): they are read one at a time
/// ([`question_text`]).
fn ask_text(folder: &str, ask: &PendingAsk) -> String {
    let q = match ask.questions.as_slice() {
        [] => return format!("{folder} has a question"),
        [q] => q,
        many => return format!("{folder} asks {} questions", many.len()),
    };
    // A form label ends with ":" ("Your name:"); said as a sentence.
    let question = q.question.trim().trim_end_matches(':').trim_end();
    let mut text = format!("{folder} asks: {question}");
    if !q.options.is_empty() {
        if !question.ends_with(['?', '.', '!']) {
            text.push('.');
        }
        text.push_str(&format!(" Options: {}", q.options.join(", ")));
    }
    if let Some(recommended) = recommended_text(q) {
        let stop = if text.ends_with(['?', '.', '!']) { "" } else { "." };
        text.push_str(&format!("{stop} Recommended: {recommended}"));
    }
    text
}

/// Question `i` of an ask with several, as read aloud: "Question 2: Which port? Options: 3000,
/// 8080. Recommended: 8080."
fn question_text(questions: &[Question], i: usize) -> String {
    let q = &questions[i];
    let question = q.question.trim().trim_end_matches(':').trim_end();
    let mut text = format!("Question {}: {question}", i + 1);
    if !question.ends_with(['?', '.', '!']) {
        text.push('.');
    }
    if !q.options.is_empty() {
        text.push_str(&format!(" Options: {}.", q.options.join(", ")));
    }
    if let Some(recommended) = recommended_text(q) {
        text.push_str(&format!(" Recommended: {recommended}."));
    }
    text
}

/// What the form preselects for `q`, as said; None when nothing.
fn recommended_text(q: &Question) -> Option<String> {
    let defaults: Vec<&str> = q.defaults.iter().map(|d| d.trim()).filter(|d| !d.is_empty()).collect();
    (!defaults.is_empty()).then(|| defaults.join(", "))
}

/// The question a refusal of the form names ("Your name: Required"), by its text or its id.
fn refused_question(questions: &[Question], message: &str) -> Option<usize> {
    let said = router::normalize(message);
    questions
        .iter()
        .position(|q| {
            let name = router::normalize(&q.question);
            !name.is_empty() && said.starts_with(&name)
        })
        .or_else(|| questions.iter().position(|q| said.split(' ').any(|w| w == q.id.to_lowercase())))
}

/// A bridge refusal as said: "proj: Exit plan mode first." ("input box" said the way people say it:
/// "text box").
fn refusal_line(folder: &str, refused: &BridgeRefused) -> String {
    format!("{folder}: {}", refused.message.replace("input box", "text box"))
}

/// The bridge refused an approval because it is no longer open.
fn approval_closed(e: &anyhow::Error) -> bool {
    e.downcast_ref::<BridgeRefused>().is_some_and(|r| r.status == 409 && r.message.contains("not open"))
}

/// How a "deny" went out ([`deny_do`]).
enum Denied {
    /// In its dialog.
    Dialog,
    /// By the steer prompt `deny: <reason>`, which denies every waiting approval.
    Steer(String),
}

/// Denies tool call `tool_call_id` waiting in `s`: in its dialog (`POST /v1/approval`). With a
/// `reason`, or when the bridge can't answer that dialog (several approvals open, or a bridge
/// from before voice approvals), every waiting approval is denied by the steer prompt `deny:
/// <reason>` instead, which also tells the model why. One no longer open: an error that is
/// [`approval_closed`].
fn deny_do(fx: &mut dyn Effects, s: &Session, tool_call_id: &str, reason: Option<String>) -> Result<Denied> {
    if reason.is_none() {
        match fx.answer_approval(s, tool_call_id, false) {
            Ok(()) => return Ok(Denied::Dialog),
            Err(e) if approval_closed(&e) => return Err(e),
            // The dialog can't be answered from here: the steer prompt denies them all.
            Err(e) if e.is::<BridgeTooOld>() || e.is::<BridgeRefused>() => {}
            Err(e) => return Err(e),
        }
    }
    let reason = reason.unwrap_or_else(|| DEFAULT_DENY.into());
    fx.send(s, &format!("deny: {reason}"), "steer")?;
    Ok(Denied::Steer(reason))
}

/// How an omp session phrase is recorded and named when nothing is there to do it.
fn omp_said(cmd: &OmpCommand) -> String {
    use OmpCommand as C;
    match cmd {
        C::Compact(None) => "compact".into(),
        C::Compact(Some(focus)) => format!("compact focusing on {focus}"),
        C::Mode(Mode::Goal, ModeAction::Pause) => "pause the goal".into(),
        C::Mode(Mode::Goal, ModeAction::Resume) => "resume the goal".into(),
        C::Mode(Mode::Goal, ModeAction::Drop) => "drop the goal".into(),
        C::Mode(m, ModeAction::Enter) => format!("enter {} mode", mode_name(*m)),
        C::Mode(m, _) => format!("exit {} mode", mode_name(*m)),
        C::Loop(None) => "start a loop".into(),
        C::Loop(Some(prompt)) => format!("start a loop: {prompt}"),
        C::Goal(objective) => format!("set the goal to {objective}"),
        C::ReadGoal => "what's the goal".into(),
        C::Fast(on) => format!("fast mode {}", if *on { "on" } else { "off" }),
        C::Rename(name) => format!("rename the session to {name}"),
        C::ReadContext => "how full is the context".into(),
        C::ReadCost => "what has it cost".into(),
        C::ReadJobs => "any background jobs".into(),
        C::ToolOutput(expand) => format!("{} tool output", if *expand { "expand" } else { "collapse" }),
        C::SideQuestion(text) => format!("side question: {text}"),
        C::Quit => "quit the session".into(),
        C::Slash(words) => format!("slash {words}"),
        C::TextBox(TextBox::Set(text)) => format!("in the text box: {text}"),
        C::TextBox(TextBox::Append(text)) => format!("add {text} to the text box"),
        C::TextBox(TextBox::Read) => "read the text box".into(),
        C::TextBox(TextBox::Clear) => "clear the text box".into(),
        C::TextBox(TextBox::Send) => "send the text box".into(),
    }
}

fn mode_name(m: Mode) -> &'static str {
    match m {
        Mode::Plan => "plan",
        Mode::Vibe => "vibe",
        Mode::Goal => "goal",
        Mode::Loop => "loop",
    }
}

/// What `mode` is now, as said: "proj: plan mode is on", "proj: the goal is paused: ship it",
/// "proj: no goal".
fn mode_line(folder: &str, mode: Mode, modes: &Modes) -> String {
    let state = |s: ModeStatus| match s {
        ModeStatus::Active => "on",
        ModeStatus::Paused => "paused",
        ModeStatus::Inactive => "off",
    };
    match mode {
        Mode::Plan => format!("{folder}: plan mode is {}", state(modes.plan)),
        Mode::Vibe => format!("{folder}: vibe mode is {}", state(modes.vibe)),
        Mode::Loop => format!("{folder}: the loop is {}", state(modes.loop_mode)),
        Mode::Goal => match (modes.goal, modes.objective.as_deref().map(str::trim).filter(|o| !o.is_empty())) {
            (ModeStatus::Inactive, _) => format!("{folder}: no goal"),
            (s, Some(objective)) => format!("{folder}: the goal is {}: {objective}", state(s)),
            (s, None) => format!("{folder}: the goal is {}", state(s)),
        },
    }
}

/// "proj: context 45% full, 90 thousand of 200 thousand tokens".
fn context_line(folder: &str, state: &SessionState) -> String {
    match &state.context {
        Some(c) if c.window > 0 => format!(
            "{folder}: context {}% full, {} of {} tokens",
            c.percent.round() as u64,
            spoken_tokens(c.tokens),
            spoken_tokens(c.window)
        ),
        _ => format!("{folder}: the context use isn't known yet"),
    }
}

/// A token count as said: "950", "90 thousand", "1 million", "1.5 million".
fn spoken_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        let tenths = (n + 50_000) / 100_000;
        if tenths.is_multiple_of(10) { format!("{} million", tenths / 10) } else { format!("{}.{} million", tenths / 10, tenths % 10) }
    } else if n >= 1000 {
        format!("{} thousand", (n + 500) / 1000)
    } else {
        n.to_string()
    }
}

/// "proj: $1.23 so far".
fn cost_line(folder: &str, state: &SessionState) -> String {
    match state.cost {
        Some(cost) => format!("{folder}: ${cost:.2} so far"),
        None => format!("{folder}: the cost isn't known"),
    }
}

/// "proj: 2 background jobs running: tests, lint", "proj: no background jobs running".
fn jobs_line(folder: &str, state: &SessionState) -> String {
    let running: Vec<&str> = state.jobs.iter().filter(|j| j.status == "running").map(|j| j.label.trim()).collect();
    match running.len() {
        0 => format!("{folder}: no background jobs running"),
        1 => format!("{folder}: 1 background job running: {}", running[0]),
        n => format!("{folder}: {n} background jobs running: {}", running.join(", ")),
    }
}

/// Spoken words that only join the words of a command's name ("skill colon review"), or repeat
/// its lead (speech-to-text hears "slash, rename" as "slash slash rename"); dropped.
const NAME_GLUE: &[&str] = &["colon", "dash", "hyphen", "underscore", "slash"];

/// Most words a spoken command name has, glue words not counted.
const NAME_WORDS: usize = 3;

/// How far a spoken command name may be from the real one, per character of it (as the wake
/// check).
const NAME_DISTANCE: f64 = 0.34;

/// Slash commands that end or wipe something: they wait for a spoken "yes".
const DESTRUCTIVE_COMMANDS: &[&str] = &["clear", "drop", "delete", "restart", "share", "handoff", "quit", "exit"];

/// The slash command whose name (or an alias) the first 1-3 words of `said` say, and how many
/// words of `said` that took. Names match without "-", "_" and ":" ("skill colon review" →
/// `skill:review`) and number words count as digits; the exact match of the most words wins,
/// else the closest name within `NAME_DISTANCE`.
fn find_command<'a>(said: &str, commands: &'a [omp::Command]) -> Option<(&'a omp::Command, usize)> {
    const NUMBERS: [&str; 11] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
    let key = |name: &str| name.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let names = |c: &'a omp::Command| std::iter::once(&c.name).chain(&c.aliases);
    // Each spoken name tried: the words it took, and its key.
    let mut spoken: Vec<(usize, String)> = Vec::new();
    let mut joined = String::new();
    for (i, w) in router::normalize(said).split(' ').enumerate() {
        if NAME_GLUE.contains(&w) {
            continue;
        }
        if spoken.len() == NAME_WORDS || w.is_empty() {
            break;
        }
        match NUMBERS.iter().position(|n| *n == w) {
            Some(n) => joined.push_str(&n.to_string()),
            None => joined.push_str(w),
        }
        spoken.push((i + 1, joined.clone()));
    }
    for (used, k) in spoken.iter().rev() {
        if let Some(c) = commands.iter().find(|c| names(c).any(|n| key(n) == *k)) {
            return Some((c, *used));
        }
    }
    let mut best: Option<(f64, usize, &omp::Command)> = None;
    for (used, k) in &spoken {
        let said: Vec<char> = k.chars().collect();
        for c in commands {
            for name in names(c) {
                let name: Vec<char> = key(name).chars().collect();
                if name.is_empty() {
                    continue;
                }
                let d = router::edit_distance(&said, &name) as f64 / name.len() as f64;
                if d <= NAME_DISTANCE && best.is_none_or(|(b, u, _)| d < b || (d == b && *used > u)) {
                    best = Some((d, *used, c));
                }
            }
        }
    }
    best.map(|(_, used, c)| (c, used))
}

/// Whether running `c` ends or wipes something ([`DESTRUCTIVE_COMMANDS`]).
fn destructive(c: &omp::Command) -> bool {
    std::iter::once(&c.name).chain(&c.aliases).any(|n| DESTRUCTIVE_COMMANDS.contains(&n.to_lowercase().as_str()))
}

/// `said` (a slash command's words, as said or typed without the "/") as the command it names
/// ([`find_command`]) with its arguments as said: `("/name args", whether it ends or wipes
/// something)`; else the line saying there is none ("proj has no command explode").
fn slash_text(said: &str, commands: &[omp::Command], folder: &str) -> Result<(String, bool), String> {
    let Some((command, used)) = find_command(said, commands) else {
        let words: Vec<String> = router::normalize(said).split(' ').take(NAME_WORDS).map(String::from).collect();
        return Err(format!("{folder} has no command {}", words.join(" ")));
    };
    let args = router::after_words(said, used);
    let text = if args.is_empty() { format!("/{}", command.name) } else { format!("/{} {args}", command.name) };
    Ok((text, destructive(command)))
}

/// The bridge refused a slash command because the input box holds a draft.
fn text_box_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<BridgeRefused>().is_some_and(|r| r.status == 409)
}

/// The "yes" an omp session phrase waits for: setting or dropping a goal, quitting.
fn omp_question(cmd: &OmpCommand, folder: &str) -> Option<String> {
    match cmd {
        OmpCommand::Goal(objective) => {
            Some(format!("Set the goal in {folder} to {}?", objective.trim_end_matches(['.', '!', '?'])))
        }
        OmpCommand::Mode(Mode::Goal, ModeAction::Drop) => Some(format!("Drop the goal in {folder}?")),
        OmpCommand::Quit => Some(format!("Quit {folder}?")),
        _ => None,
    }
}

/// An omp session phrase that only reads: a dry run does it too.
fn omp_reads(cmd: &OmpCommand) -> bool {
    matches!(cmd, OmpCommand::ReadGoal | OmpCommand::ReadContext | OmpCommand::ReadCost | OmpCommand::ReadJobs)
}

/// What restarting a session with an old bridge makes possible: "Restart that omp session to …".
fn omp_restart(cmd: &OmpCommand) -> &'static str {
    use OmpCommand as C;
    match cmd {
        C::Compact(_) => "compact it by voice",
        C::Mode(..) | C::Loop(_) | C::Goal(_) => "change its modes by voice",
        C::ReadGoal | C::ReadContext | C::ReadCost | C::ReadJobs => "hear that",
        C::Fast(_) | C::Rename(_) | C::ToolOutput(_) => "change it by voice",
        C::Quit => "quit it by voice",
        C::SideQuestion(_) => "ask it side questions",
        C::Slash(_) => "run its commands by voice",
        C::TextBox(_) => "use its text box by voice",
    }
}

/// Does an omp session phrase that is one bridge call on `s` (not a side question, a slash
/// command or the text box); the line said back ("proj: plan mode is on").
fn omp_do(fx: &mut dyn Effects, cmd: &OmpCommand, s: &Session) -> Result<String> {
    use OmpCommand as C;
    let folder = s.folder.as_str();
    let mode = |fx: &mut dyn Effects, mode: Mode, action: ModeAction, objective: Option<String>, prompt: Option<String>| {
        fx.set_mode(s, &ModeRequest { mode, action, objective, prompt }).map(|m| mode_line(folder, mode, &m))
    };
    let change = |fx: &mut dyn Effects, change: SessionChange| fx.set_session(s, &change);
    match cmd {
        C::Compact(focus) => fx.compact(s, focus.as_deref()).map(|()| format!("{folder}: compacting")),
        C::Mode(m, action) => mode(fx, *m, *action, None, None),
        C::Loop(prompt) => mode(fx, Mode::Loop, ModeAction::Enter, None, prompt.clone()),
        C::Goal(objective) => mode(fx, Mode::Goal, ModeAction::Enter, Some(objective.clone()), None),
        C::ReadGoal => fx.session_state(s).map(|st| match &st.modes {
            Some(m) => mode_line(folder, Mode::Goal, m),
            None => format!("{folder}: this session has no modes"),
        }),
        C::Fast(fast) => change(fx, SessionChange { fast: Some(*fast), ..SessionChange::default() }).map(|st| match st.fast {
            Some(f) => format!("{folder}: fast mode is {}", if f { "on" } else { "off" }),
            None => format!("{folder}: this model has no fast mode"),
        }),
        C::Rename(name) => change(fx, SessionChange { name: Some(name.clone()), ..SessionChange::default() })
            .map(|_| format!("{folder}: renamed to {name}")),
        C::ReadContext => fx.session_state(s).map(|st| context_line(folder, &st)),
        C::ReadCost => fx.session_state(s).map(|st| cost_line(folder, &st)),
        C::ReadJobs => fx.session_state(s).map(|st| jobs_line(folder, &st)),
        C::ToolOutput(expand) => change(fx, SessionChange { tools_expanded: Some(*expand), ..SessionChange::default() })
            .map(|_| format!("{folder}: tool output {}", if *expand { "expanded" } else { "collapsed" })),
        C::Quit => fx.quit(s).map(|()| format!("{folder}: quitting")),
        C::SideQuestion(_) | C::Slash(_) | C::TextBox(_) => anyhow::bail!("not a single session call"),
    }
}

/// Why an omp call for a tool failed, as the interpreter is told: an old bridge ("Restart that
/// omp session to …"), a refusal in the bridge's words, else the error.
fn omp_error(folder: &str, e: &anyhow::Error, restart: &str) -> String {
    if e.is::<BridgeTooOld>() {
        format!("Restart that omp session to {restart}.")
    } else if let Some(refused) = e.downcast_ref::<BridgeRefused>() {
        refusal_line(folder, refused)
    } else {
        format!("{e:#}")
    }
}

/// Sets, appends to, sends or clears the input box of `s`; the line said back.
fn box_edit(fx: &mut dyn Effects, s: &Session, action: &TextBox) -> Result<String> {
    let folder = s.folder.as_str();
    match action {
        TextBox::Set(text) => fx.edit_composer(s, ComposerAction::Set(text)).map(|_| format!("{folder}: text box set")),
        TextBox::Append(text) => {
            // Pasted at the cursor (the end, unless moved): a space keeps it a word of its own.
            let joined = fx.composer(s)?.text.chars().last().is_some_and(|c| !c.is_whitespace());
            let text = if joined { format!(" {text}") } else { text.clone() };
            fx.edit_composer(s, ComposerAction::Append(&text)).map(|_| format!("{folder}: added to the text box"))
        }
        TextBox::Send => fx.edit_composer(s, ComposerAction::Send).map(|_| format!("{folder}: sent the text box")),
        TextBox::Clear => fx.edit_composer(s, ComposerAction::Clear).map(|_| format!("{folder}: text box cleared")),
        TextBox::Read => anyhow::bail!("reading the text box changes nothing"),
    }
}

/// What is in an input box, for the interpreter: its text, and how many images wait in it.
fn box_report(c: &Composer) -> String {
    let text = c.text.trim();
    let text = if text.is_empty() { "The text box is empty.".to_string() } else { format!("The text box holds: {text}") };
    match c.images {
        0 => text,
        n => format!("{text} ({n} pasted image{})", if n == 1 { "" } else { "s" }),
    }
}

/// What a setting is now, as said: "Tones are off", "Speech rate 1.25".
fn setting_state(change: SettingChange) -> String {
    let on_off = |on: bool| if on { "on" } else { "off" };
    match change {
        SettingChange::AnnounceQuestions(AnnounceQuestions::Voice) => {
            "Questions are announced from the sessions you use by voice".into()
        }
        SettingChange::AnnounceQuestions(AnnounceQuestions::Always) => "Every question is announced".into(),
        SettingChange::AnnounceQuestions(AnnounceQuestions::Never) => "Questions aren't announced".into(),
        SettingChange::SpeakReplies(SpeakReplies::Never) => "Interpreter replies aren't read aloud".into(),
        SettingChange::SpeakReplies(SpeakReplies::Answers) => "Interpreter replies are read aloud when they answer".into(),
        SettingChange::SpeakReplies(SpeakReplies::Always) => "Interpreter replies are always read aloud".into(),
        SettingChange::Interpreter(on) => format!("The interpreter is {}", on_off(on)),
        SettingChange::DoneSound(on) => format!("The done sound is {}", on_off(on)),
        SettingChange::Tones(on) => format!("Tones are {}", on_off(on)),
        SettingChange::ConfirmRun(true) => "Commands run only after a yes".into(),
        SettingChange::ConfirmRun(false) => "Commands run without asking".into(),
        SettingChange::SpeechRate(rate) => format!("Speech rate {rate}"),
    }
}

/// How a phrase of [`AppCommand`] is recorded.
fn app_said(cmd: AppCommand) -> String {
    match cmd {
        AppCommand::Sleep => "go to sleep".into(),
        AppCommand::Wake => "wake up".into(),
        AppCommand::Repeat => "repeat that".into(),
        AppCommand::Faster => "speak faster".into(),
        AppCommand::Slower => "speak slower".into(),
        AppCommand::Set(t) => {
            let c = t.change();
            format!("set {} to {}", c.field(), c.value())
        }
        AppCommand::OpenSettings(Some(s)) => format!("open settings at {}", s.name()),
        AppCommand::OpenSettings(None) => "open settings".into(),
        AppCommand::CloseSettings => "close settings".into(),
    }
}

/// `name` plus 0–3 following words of `text`, normalized, each with the rest of `text`
/// (separators trimmed); shortest first, and only those that leave words to send.
fn name_splits<'t>(name: &str, text: &'t str) -> Vec<(String, &'t str)> {
    let ends: Vec<usize> = text
        .split_whitespace()
        .take(3)
        .map(|w| w.as_ptr() as usize - text.as_ptr() as usize + w.len())
        .collect();
    (0..=ends.len())
        .filter_map(|k| {
            let (spoken, rest) = match k {
                0 => (name.to_string(), text),
                _ => {
                    let end = ends[k - 1];
                    (format!("{name} {}", router::normalize(&text[..end])), &text[end..])
                }
            };
            let rest = rest
                .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | '.' | ';' | ':' | '-'))
                .trim_end();
            rest.chars().any(char::is_alphanumeric).then_some((spoken, rest))
        })
        .collect()
}

/// "tell ops bot to run the tests": the message is "run the tests".
fn without_to(rest: &str) -> &str {
    match rest.get(..3) {
        Some(to) if to.eq_ignore_ascii_case("to ") && rest.len() > 3 => rest[3..].trim_start(),
        _ => rest,
    }
}

/// The session named by `name` plus 0–3 following words of `text`, and the rest of `text`
/// (without a leading "to").
/// The longest name wins ("tell ops bot run the tests" finds `ops-bot` over `ops`), but only
/// when it names a different session than a shorter one: `find_by_name` is fuzzy, so
/// "ops bot run" may still find `ops-bot` and must not eat "run".
fn find_named<'a>(live: &'a [(Session, Status)], name: &str, text: &str) -> Option<(&'a Session, String)> {
    let mut best: Option<(&Session, &str)> = None;
    for (spoken, rest) in name_splits(name, text) {
        if let Some(s) = omp::find_by_name(live, &spoken)
            && best.is_none_or(|(b, _)| b.session_id != s.session_id)
        {
            best = Some((s, rest));
        }
    }
    best.map(|(s, rest)| (s, without_to(rest).to_string()))
}

/// The whole "tell …" part of `transcript`, as said (`text` is its end, as the router returns
/// it); rebuilt from `name` and `text` if it can't be found.
fn tell_text(transcript: &str, name: &str, text: &str) -> String {
    let start = transcript.rfind(text).and_then(|end| transcript[..end].to_ascii_lowercase().rfind("tell"));
    match start {
        Some(i) => transcript[i..].trim_end().to_string(),
        None => format!("tell {name} {text}"),
    }
}

/// The whole "switch to …" part of `transcript`, as said (`name` is the normalized name the
/// router found); rebuilt from `name` if it can't be found.
fn switch_text(transcript: &str, name: &str) -> String {
    let want = format!("switch to {name}");
    let start = transcript
        .to_ascii_lowercase()
        .match_indices("switch")
        .map(|(i, _)| i)
        .filter(|&i| router::normalize(&transcript[i..]) == want)
        .last();
    match start {
        Some(i) => transcript[i..].trim_end().to_string(),
        None => want,
    }
}

/// With an end word: what was said in a capture, transcribed at each pause.
#[derive(Default)]
struct Heard {
    /// The transcripts of `audio[..upto]`, in order.
    parts: Vec<String>,
    upto: usize,
    /// Speech-to-text time so far.
    asr_ms: u64,
}

impl Heard {
    /// Transcribes what was said since the last pause and keeps it; returns it.
    fn take(
        &mut self,
        t: &mut dyn Transcribe,
        ep: &mut dyn Endpointing,
        audio: &[f32],
        live: &[String],
    ) -> Result<&str> {
        let started = Instant::now();
        let text = transcribe_command(t, ep, &audio[self.upto..], live)?;
        self.asr_ms += ms(started.elapsed());
        self.upto = audio.len();
        self.parts.push(text);
        Ok(self.parts.last().map_or("", String::as_str))
    }

    /// Once capture ended: the rest transcribed, everything joined in order, the end word `end`
    /// said last dropped. Returns the text and the speech-to-text time.
    fn finish(
        mut self,
        t: &mut dyn Transcribe,
        ep: &mut dyn Endpointing,
        audio: &[f32],
        end: &str,
        live: &[String],
    ) -> Result<(String, u64)> {
        // Under 100 ms left: nothing anyone said.
        if audio.len() > self.upto + RATE / 10 {
            self.take(t, ep, audio, live)?;
        }
        let joined = self.parts.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
        let text = router::without_end_word(&joined, end).map_or_else(|| joined.clone(), str::to_string);
        Ok((text, self.asr_ms))
    }
}

/// A command's speech-to-text: `audio` trimmed to its speech ([`speech_part`]), with the `live`
/// hotwords. Untrimmed, seconds of silence or noise can drown a short command, and boosted
/// hotwords get "heard" in them.
fn transcribe_command(
    t: &mut dyn Transcribe,
    ep: &mut dyn Endpointing,
    audio: &[f32],
    live: &[String],
) -> Result<String> {
    let speech = &audio[speech_part(audio.len(), &ep.speech(audio))];
    let hot: Vec<&str> = live.iter().map(String::as_str).collect();
    t.transcribe_live(speech, &hot)
}

/// The part of `len` samples that speech-to-text gets: from the first speech in `spans` to the
/// end of the last, plus `SPEECH_PAD` on each side. All of it when no speech was found: the VAD
/// can miss quiet speech that speech-to-text still hears.
fn speech_part(len: usize, spans: &[Range<usize>]) -> Range<usize> {
    match (spans.first(), spans.last()) {
        (Some(first), Some(last)) => {
            first.start.saturating_sub(SPEECH_PAD).min(len)..last.end.saturating_add(SPEECH_PAD).min(len)
        }
        _ => 0..len,
    }
}

/// "tab one" … "tab nine": the tab numbers as said.
const TAB_WORDS: [&str; 9] =
    ["tab one", "tab two", "tab three", "tab four", "tab five", "tab six", "tab seven", "tab eight", "tab nine"];

/// Most words a live hotword has: longer session titles are left out.
const HOTWORD_WORDS: usize = 5;

/// Most words of one project ([`project::vocabulary`]) among the live hotwords: what the
/// speech-to-text timing on the synthetic clips allows.
const PROJECT_WORDS: usize = 60;

/// The live hotwords for a command's speech-to-text: the Tern tab names, the live
/// omp sessions' folders and titles, "tab one" … "tab nine", the built-in commands, the user's
/// phrases, the learned shortcuts' words, the end word, the `project` words and the `voices` as
/// said. Each once (any case), at most `HOTWORD_WORDS` words.
fn hotword_list(
    blocks: &[Block],
    found: &Sessions,
    phrases: &[Phrase],
    learned: &[&Shortcut],
    end_word: Option<&str>,
    project: &[String],
    voices: &[String],
) -> Vec<String> {
    let tabs = blocks.iter().map(|b| b.tab_name.as_str());
    let sessions = found.live.iter().flat_map(|(s, _)| [Some(s.folder.as_str()), s.title.as_deref()]).flatten();
    let shortcuts = learned
        .iter()
        .map(|s| if matches!(s.action, learned::Action::Tell { .. }) { s.key.as_str() } else { s.said.as_str() });
    let all = tabs
        .chain(sessions)
        .chain(TAB_WORDS)
        .chain(router::command_words())
        .chain(phrases.iter().map(|p| p.say.as_str()))
        .chain(shortcuts)
        .chain(end_word)
        .chain(project.iter().map(String::as_str))
        .chain(voices.iter().map(String::as_str));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for h in all {
        let h = h.split_whitespace().collect::<Vec<_>>().join(" ");
        let words = h.split(' ').count();
        if !h.is_empty() && words <= HOTWORD_WORDS && seen.insert(h.to_lowercase()) {
            out.push(h);
        }
    }
    out
}

/// The last `cap` samples.
struct Ring {
    buf: VecDeque<f32>,
    cap: usize,
}

impl Ring {
    fn new(cap: usize) -> Ring {
        Ring { buf: VecDeque::with_capacity(cap + RATE), cap }
    }

    fn push(&mut self, samples: &[f32]) {
        self.buf.extend(samples);
        let over = self.buf.len().saturating_sub(self.cap);
        self.buf.drain(..over);
    }

    /// The newest `n` samples (fewer if fewer are kept), oldest first.
    fn last(&self, n: usize) -> Vec<f32> {
        self.buf.range(self.buf.len().saturating_sub(n)..).copied().collect()
    }

    fn clear(&mut self) {
        self.buf.clear();
    }
}

/// Keeps our own tones and speech out of the wake word spotter: off from a tone's start until
/// its length plus 250 ms have passed, and from our speech's start until it has stopped playing
/// ([`Effects::speaking`]: its exact end; `speak`'s length is only an estimate for a neural
/// voice) plus 250 ms. Speech the wake word may interrupt (barge-in) is the exception: the
/// spotter keeps listening through it.
#[derive(Default)]
struct EchoGuard {
    /// When the tone playing ends plus 250 ms; while `speech`, an estimate of when the speech
    /// does.
    until: Option<Instant>,
    /// Our speech started and wasn't seen to end yet: the guard lasts until `speaking` says it
    /// stopped.
    speech: bool,
    /// The sound playing is speech the wake word may interrupt.
    interruptible: bool,
    /// Audio was kept from the spotter since it last listened: it is reset before it listens
    /// again.
    skipped: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Guard {
    /// No guard: feed the spotter.
    Listen,
    /// A tone may be audible: skip the spotter.
    Skip,
    /// The guard just ended: reset the spotter, then feed it.
    Resume,
}

impl EchoGuard {
    /// A tone of `length` started at `now`; a zero length (nothing played) changes nothing.
    /// Sounds play one at a time (a new one cuts off the one playing, speech included), so a
    /// new sound sets the end, even when that is sooner than the end of the sound it cut off.
    fn start(&mut self, now: Instant, length: Duration) {
        if !length.is_zero() {
            self.until = Some(now + length + ECHO_TAIL);
            self.speech = false;
            self.interruptible = false;
            self.skipped = true;
        }
    }

    /// Our speech started at `now`, about `length` long (zero: nothing is spoken, nothing
    /// changes); it lasts until [`EchoGuard::poll`] is told it stopped. `interruptible`: the
    /// wake word may interrupt it, so the spotter keeps listening.
    fn start_speech(&mut self, now: Instant, length: Duration, interruptible: bool) {
        if !length.is_zero() {
            self.until = Some(now + length + ECHO_TAIL);
            self.speech = true;
            self.interruptible = interruptible;
            self.skipped |= !interruptible;
        }
    }

    /// Whether it waits for our speech to stop: then `poll` needs to know whether it still
    /// plays.
    fn waits_for_speech(&self) -> bool {
        self.speech
    }

    /// What to do with the audio heard at `now`; `speaking`: our speech still plays (only
    /// asked while [`EchoGuard::waits_for_speech`]).
    fn poll(&mut self, now: Instant, speaking: bool) -> Guard {
        if self.speech && !speaking {
            self.speech = false;
            self.until = Some(now + ECHO_TAIL);
        }
        let playing = self.playing(now);
        if playing && !self.interruptible {
            return Guard::Skip;
        }
        if !playing {
            self.until = None;
        }
        if std::mem::take(&mut self.skipped) { Guard::Resume } else { Guard::Listen }
    }

    /// A sound of ours (its 250 ms tail included) may still be heard, as of the last `poll`.
    fn playing(&self, now: Instant) -> bool {
        self.speech || self.until.is_some_and(|until| now < until)
    }

    /// Speech the wake word may interrupt is playing (its 250 ms tail included).
    fn interruptible(&self, now: Instant) -> bool {
        self.interruptible && self.playing(now)
    }
}

/// The answer window after a spoken question ([`Listener::expect_answer`]).
struct FollowUp {
    /// The asking session.
    session_id: String,
    folder: String,
    /// When it closes; `None` until it opens, once our speech (and its echo guard) is over.
    closes: Option<Instant>,
}

/// Whether `text`, said by us, says the wake phrase `phrase`: in its words (also inside a longer
/// word) or close enough for the wake check to take it.
fn says_wake_phrase(text: &str, phrase: &str) -> bool {
    let phrase = router::normalize(phrase);
    !phrase.is_empty() && (router::normalize(text).contains(&phrase) || router::wake_heard(text, &phrase))
}

/// An edit of `stt.model` or `tts.model` with the model as said ("the mock voice", "Groq") made
/// its id ([`Settings::model_id_for`]); any other edit as it is.
fn with_model_id(mut edit: SettingsEdit, s: &Settings) -> SettingsEdit {
    let slot = match edit.path.trim().to_ascii_lowercase().as_str() {
        "stt.model" => crate::custom_models::Slot::Stt,
        "tts.model" => crate::custom_models::Slot::Tts,
        _ => return edit,
    };
    if edit.op == EditOp::Set
        && let Some(id) = edit.value.as_str().and_then(|said| s.model_id_for(slot, said))
    {
        edit.value = Value::from(id);
    }
    edit
}

/// The settings `new` after an edit of `tts.model` or `tts.voice` (from `old`), checked: the
/// model saved as its id; a voice as said ("Zira's voice", "female 1") matched against
/// `voices` ([`tts::find_voice`]) and saved as its id, among the model's voices first, else
/// another model's, which then becomes the model ("use Zira's voice" while Supertonic speaks
/// is the Windows voice). A new model keeps a voice it has, else gets its default. An error
/// for a voice no model has.
fn with_voice_checked(mut new: Settings, old: &Settings, voices: &[tts::Voice]) -> Result<Settings, String> {
    if let Some(id) = settings::speech_model_ids().into_iter().find(|id| id.eq_ignore_ascii_case(new.tts.model.trim())) {
        new.tts.model = id.to_string();
    }
    let said = new.tts.voice.trim().to_string();
    let voice_changed = said != old.tts.voice;
    if said.is_empty() || (!voice_changed && new.tts.model == old.tts.model) {
        new.tts.voice = said;
        return Ok(new);
    }
    let found = tts::find_voice(voices, Some(&new.tts.model), &said)
        .or_else(|| if voice_changed { tts::find_voice(voices, None, &said) } else { None });
    match found {
        Some(v) => {
            new.tts.model.clone_from(&v.model);
            new.tts.voice.clone_from(&v.id);
        }
        None if !voice_changed => new.tts.voice.clear(),
        None => {
            let of: Vec<&str> = voices.iter().filter(|v| v.model == new.tts.model).map(|v| v.id.as_str()).collect();
            return Err(format!("There is no voice called {said}. The {} voices: {}. {UNCHANGED}", new.tts.model, of.join(", ")));
        }
    }
    Ok(new)
}

/// The edits that take the speech model and voice from `old` to `new`, as saved: the model
/// first, then the voice.
fn tts_edits(old: &Settings, new: &Settings) -> Vec<SettingsEdit> {
    let set = |path: &str, value: &str| SettingsEdit { op: EditOp::Set, path: path.into(), value: Value::from(value) };
    let mut edits = Vec::new();
    if old.tts.model != new.tts.model {
        edits.push(set("tts.model", &new.tts.model));
    }
    if old.tts.voice != new.tts.voice {
        edits.push(set("tts.voice", &new.tts.voice));
    }
    edits
}

/// A voice as said and shown: "Microsoft Zira", "the Windows default voice", "Supertonic F1".
fn voice_name(s: &tts::Selection) -> String {
    match (tts::neural_model(&s.model), s.voice.is_empty()) {
        (None, true) => "the Windows default voice".into(),
        (None, false) => s.voice.clone(),
        (Some(m), true) => format!("{} {}", m.name, m.voices.first().map_or("", |v| v.id)),
        (Some(m), false) => format!("{} {}", m.name, s.voice),
    }
}

/// Why a model change changes nothing: what was asked (the history `text`), the history
/// `result` and the line said.
struct Unchanged {
    text: String,
    result: &'static str,
    why: String,
}

/// An edit that gives the interpreter a new model (`interpreter.model`, or the whole
/// `interpreter` section) or quick model (`interpreter.quickModels`, an item of it, or the
/// section): each name as said is matched against the models omp can use (`models`, asked
/// only then and once), by the rules of "switch the model to …" ([`model_wanted`]), and saved
/// as `provider/id`; `new` is the settings after it. The model taken away ("" is omp's
/// interpreter role) is saved empty; any other edit, or the models kept, as they are.
fn with_model_checked(
    mut edit: SettingsEdit,
    old: &Settings,
    new: Settings,
    models: impl FnOnce() -> Result<Vec<ModelRef>, String>,
) -> Result<(SettingsEdit, Settings), String> {
    let mut fetch = Some(models);
    let mut fetched: Option<Result<Vec<ModelRef>, String>> = None;
    let mut resolve = |asked: &str, path: &str| -> Result<Option<String>, String> {
        let models = fetched
            .get_or_insert_with(|| fetch.take().map_or_else(|| Err("asked twice".to_string()), |f| f()))
            .clone()
            .map_err(|why| format!("Couldn't read the models omp can use: {why}. {UNCHANGED}"))?;
        let state = ModelState { models, ..ModelState::default() };
        let change = ModelChange { model: Some(asked.to_string()), thinking: None };
        match model_wanted(&change, &state, path) {
            Ok((m, _)) => Ok(m.as_ref().map(settings::model_key)),
            Err(Unchanged { why, .. }) => Err(why),
        }
    };
    // Models write the empty value as the two characters `""`; no model name has quotes around it.
    let unquoted = |m: &str| m.trim().trim_matches(['"', '\'']).trim().to_string();
    let asked = unquoted(&new.interpreter.model);
    let model = if asked.is_empty() {
        String::new()
    } else if asked == old.interpreter.model.trim() {
        new.interpreter.model.clone()
    } else {
        resolve(&asked, "interpreter.model")?.unwrap_or_else(|| new.interpreter.model.clone())
    };
    let mut quick = Vec::with_capacity(new.interpreter.quick_models.len());
    for m in &new.interpreter.quick_models {
        quick.push(if old.interpreter.quick_models.contains(m) {
            m.clone()
        } else {
            let asked = unquoted(m);
            resolve(&asked, "interpreter.quickModels")?.unwrap_or(asked)
        });
    }
    if model == new.interpreter.model && quick == new.interpreter.quick_models {
        return Ok((edit, new));
    }
    // The edit is changed to save what was found, so the app saves the same.
    let path = new.read(&edit.path).map_or_else(|_| edit.path.trim().to_string(), |(shown, _)| shown);
    let item = path.strip_prefix("interpreter.quickModels[").and_then(|i| i.strip_suffix(']')?.parse::<usize>().ok());
    match (path.as_str(), item, edit.op) {
        ("interpreter.model", _, _) => edit.value = Value::from(model),
        ("interpreter", _, _) if edit.value.is_object() => {
            edit.value["model"] = Value::from(model);
            if edit.value.get("quickModels").is_some() {
                edit.value["quickModels"] = Value::from(quick);
            }
        }
        ("interpreter.quickModels", _, EditOp::Add) => edit.value = Value::from(quick.last().cloned().unwrap_or_default()),
        ("interpreter.quickModels", _, EditOp::Set) => edit.value = Value::from(quick),
        (_, Some(i), EditOp::Set) if i < quick.len() => edit.value = Value::from(quick[i].clone()),
        _ => return Ok((edit, new)),
    }
    let new = old.edited(&edit).map_err(|e| format!("{e:#}."))?;
    Ok((edit, new))
}

/// The model and thinking level `change` asks for in a session whose model state is `state`: a
/// model by its `provider/id` or id, else by the words said ([`model_match::find`]); a level as
/// asked, or the next one up or down that the model takes.
fn model_wanted(change: &ModelChange, state: &ModelState, folder: &str) -> Result<(Option<ModelRef>, Option<String>), Unchanged> {
    let model = match change.model.as_deref() {
        None => None,
        Some(asked) => {
            let full: Vec<&ModelRef> =
                state.models.iter().filter(|m| format!("{}/{}", m.provider, m.id).eq_ignore_ascii_case(asked)).collect();
            let by_id: Vec<&ModelRef> = state.models.iter().filter(|m| m.id.eq_ignore_ascii_case(asked)).collect();
            let found = match (full.as_slice(), by_id.as_slice()) {
                ([m], _) | ([], [m]) => Match::Found(m),
                ([], []) => model_match::find(asked, &state.models, state.model.as_ref()),
                ([], _) => Match::Ambiguous(by_id.clone()),
                _ => Match::Ambiguous(full.clone()),
            };
            match fitting(found, folder, asked) {
                Ok(m) => Some(m),
                Err((result, why)) => return Err(Unchanged { text: asked.to_string(), result, why }),
            }
        }
    };
    let thinking = match change.thinking {
        None => None,
        Some(Thinking::Set(level)) => Some(level.to_string()),
        Some(step) => {
            let up = step == Thinking::Up;
            match model_match::step(&state.levels, &state.thinking, up) {
                Some(level) => Some(level.to_string()),
                None => {
                    let text = if up { "think harder" } else { "think less" };
                    return Err(Unchanged { text: text.into(), result: "unchanged", why: level_end(folder, state, up) });
                }
            }
        }
    };
    Ok((model, thinking))
}

/// The model `found` names, or why there is none: the history result and what is said.
fn fitting(found: Match<'_>, folder: &str, spoken: &str) -> Result<ModelRef, (&'static str, String)> {
    match found {
        Match::Found(m) => Ok(m.clone()),
        Match::Ambiguous(some) => Err((
            "ambiguous",
            format!("{folder}: more than one model matches {spoken}: {}. {UNCHANGED}", model_names(&some)),
        )),
        Match::Missing(near) if near.is_empty() => {
            Err(("noMatch", format!("{folder}: no model matches {spoken}. {UNCHANGED}")))
        }
        Match::Missing(near) => Err((
            "noMatch",
            format!("{folder}: no model matches {spoken}. Closest: {}. {UNCHANGED}", model_names(&near)),
        )),
    }
}

/// What a session's model and thinking level are, as said: "proj: Opus 5.5, thinking high";
/// with the level `asked` for when the model took another one: "… thinking high (extra high
/// isn't available)".
fn model_line(folder: &str, state: &ModelState, asked: Option<&str>) -> String {
    let name = state.model.as_ref().map_or("no model", |m| model_match::spoken_name(&m.name));
    let mut line = format!("{folder}: {name}, thinking {}", model_match::spoken_level(&state.thinking));
    if let Some(asked) = asked.filter(|a| *a != state.thinking) {
        line.push_str(&format!(" ({} isn't available)", model_match::spoken_level(asked)));
    }
    line
}

/// The models' names as said, "Opus 5.5 on anthropic" where two would sound the same: "A, B or
/// C".
fn model_names(models: &[&ModelRef]) -> String {
    let names: Vec<String> = models
        .iter()
        .map(|m| {
            let name = model_match::spoken_name(&m.name);
            let twice = models.iter().filter(|o| model_match::spoken_name(&o.name) == name).count() > 1;
            if twice { format!("{name} on {}", m.provider) } else { name.to_string() }
        })
        .collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.concat(),
    }
}

/// Why "think harder" (`up`) or "think less" changed nothing.
fn level_end(folder: &str, state: &ModelState, up: bool) -> String {
    if state.levels.len() <= 1 {
        return format!("{folder}: this model has no thinking levels. {UNCHANGED}");
    }
    let level = model_match::spoken_level(&state.thinking);
    let end = if up { "highest" } else { "lowest" };
    format!("{folder}: thinking is already {level}, the {end} it goes.")
}

/// Where an operation on what is on screen goes.
#[expect(clippy::large_enum_variant, reason = "one short-lived value per operation, on the stack")]
enum UiAt {
    /// omp's TUI in `session`; `pending`: its open dialogs, which are answered elsewhere.
    Omp { session: Session, pending: Pending },
    /// Tern's own window.
    Tern,
}

impl UiAt {
    /// What it is said and recorded as: the session's folder, or "Tern".
    fn name(&self) -> String {
        match self {
            UiAt::Omp { session, .. } => session.folder.clone(),
            UiAt::Tern => "Tern".into(),
        }
    }
}

/// What a screen operation asked the user about, kept for the run after their "yes": that run
/// acts on exactly this, or refuses ([`CHANGED`]).
enum Confirming {
    /// A row of omp's screen, as the bridge resolved it.
    Row(ScreenRow),
    /// An element of Tern's window.
    Element(UiElement),
    /// The highlighted row of Tern's picker, palette or menu, by name.
    TernRow(String),
}

/// What an operation on what is on screen came to ([`Listener::ui_op`]).
enum UiDone {
    /// Done (or a dry run): the line said back.
    Done(String),
    /// It waits for a spoken "yes" to this question; then it is done again, confirmed.
    Ask(String),
    /// Not done, for the reason said.
    Refused(String),
    /// A call failed.
    Failed(String),
    /// Nothing open fits the words: a phrase is free speech instead.
    NotHere(String),
}

impl UiDone {
    fn line(self) -> String {
        match self {
            UiDone::Done(l) | UiDone::Ask(l) | UiDone::Refused(l) | UiDone::Failed(l) | UiDone::NotHere(l) => l,
        }
    }
}

/// The operation a screen phrase asks for; `None` for the reading ones.
fn ui_op_of(cmd: ScreenCommand) -> Option<UiOp> {
    Some(match cmd {
        ScreenCommand::Read | ScreenCommand::ReadTern => return None,
        ScreenCommand::Move(n) => UiOp::Move(n),
        ScreenCommand::Page(down) => UiOp::Page(down),
        ScreenCommand::Pick(label) => UiOp::SelectLabel(label),
        ScreenCommand::PickNumber(n) => UiOp::SelectIndex(n),
        ScreenCommand::Enter => UiOp::Enter,
        ScreenCommand::Escape => UiOp::Escape,
        ScreenCommand::Type(text) => UiOp::Type(text),
        ScreenCommand::OpenMenu(name) => UiOp::OpenMenu(name),
        ScreenCommand::CloseMenu => UiOp::CloseMenu,
        ScreenCommand::Palette(query) => UiOp::Palette(query),
        ScreenCommand::Press(name) => UiOp::Press(name),
    })
}

/// An operation as the history shows it: "down 3", "pick \"sonnet\"", "press \"Close tab\"".
fn ui_said(op: &UiOp) -> String {
    match op {
        UiOp::Move(-1) => "up".into(),
        UiOp::Move(1) => "down".into(),
        UiOp::Move(n) if *n < 0 => format!("up {}", n.unsigned_abs()),
        UiOp::Move(n) => format!("down {n}"),
        UiOp::Page(true) => "next page".into(),
        UiOp::Page(false) => "previous page".into(),
        UiOp::Select => "select".into(),
        UiOp::SelectIndex(n) => format!("pick {n}"),
        UiOp::SelectLabel(label) => format!("pick \"{label}\""),
        UiOp::Enter => "enter".into(),
        UiOp::Escape => "escape".into(),
        UiOp::Tab => "tab".into(),
        UiOp::Backspace => "backspace".into(),
        UiOp::Type(text) => format!("type \"{text}\""),
        UiOp::Press(name) => format!("press \"{name}\""),
        UiOp::OpenMenu(name) => format!("open the {name} menu"),
        UiOp::CloseMenu => "close the menu".into(),
        UiOp::Palette(None) => "palette".into(),
        UiOp::Palette(Some(query)) => format!("palette \"{query}\""),
    }
}

/// A screen phrase as the history shows it: "what's on screen", "in proj: down 3".
fn screen_said(session: Option<&str>, cmd: &ScreenCommand) -> String {
    let what = match cmd {
        ScreenCommand::Read => "what's on screen".to_string(),
        ScreenCommand::ReadTern => "what's on Tern's screen".to_string(),
        other => ui_op_of(other.clone()).map_or_else(String::new, |op| ui_said(&op)),
    };
    match session {
        Some(s) => format!("in {s}: {what}"),
        None => what,
    }
}

/// The `/v1/screen` action for `op` (moves are done one row at a time; Tern's own ones have none).
fn screen_action(op: &UiOp) -> Option<ScreenAction<'_>> {
    Some(match op {
        UiOp::Page(true) => ScreenAction::PageDown,
        UiOp::Page(false) => ScreenAction::PageUp,
        UiOp::Select => ScreenAction::Select,
        UiOp::SelectIndex(n) => ScreenAction::SelectIndex(n.checked_sub(1)?),
        UiOp::SelectLabel(label) => ScreenAction::SelectLabel(label),
        UiOp::Enter => ScreenAction::Enter,
        UiOp::Escape => ScreenAction::Escape,
        UiOp::Tab => ScreenAction::Tab,
        UiOp::Backspace => ScreenAction::Backspace,
        UiOp::Type(text) => ScreenAction::Type(text),
        UiOp::Move(_) | UiOp::Press(_) | UiOp::OpenMenu(_) | UiOp::CloseMenu | UiOp::Palette(_) => return None,
    })
}

/// A failed screen call: an old bridge or a refusal said plainly, anything else an error.
fn ui_failed(folder: &str, e: &anyhow::Error) -> UiDone {
    if e.is::<BridgeTooOld>() {
        UiDone::Refused(format!("Restart that omp session to {UI_RESTART}"))
    } else if let Some(refused) = e.downcast_ref::<BridgeRefused>() {
        UiDone::Refused(refusal_line(folder, refused))
    } else {
        UiDone::Failed(format!("{e:#}"))
    }
}

/// The open dialogs of `s`, as `found` read them.
fn pending_of(found: &Sessions, s: &Session) -> Pending {
    found.live.iter().find(|(x, _)| x.session_id == s.session_id).map(|(_, st)| st.pending.clone()).unwrap_or_default()
}

/// Why the screen isn't operated while a dialog is open in `folder`, and how to answer it: by
/// voice (the phrase to use), or (`tool`) with `answer_dialog`.
fn dialog_hint(folder: &str, pending: &Pending, tool: bool) -> String {
    if tool {
        let what = if pending.ask.is_some() {
            "a question"
        } else if pending.plan_review.is_some() {
            "a plan review"
        } else {
            "a tool approval"
        };
        return format!("{folder} has {what} open: answer it with answer_dialog, not on the screen.");
    }
    if pending.ask.is_some() {
        format!("{folder} asks a question: say your answer, an option or its number")
    } else if pending.plan_review.is_some() {
        format!("{folder} has a plan to review: say approve the plan, refine it, compact, or save the plan")
    } else {
        format!("{folder} waits for approval: {APPROVE_HOW}")
    }
}

/// A row's label as said: without the icon glyphs omp draws in it (private-use characters, such
/// as the mark on the current model in /switch), trimmed.
fn said_label(label: &str) -> String {
    let kept: String = label.chars().filter(|c| !matches!(u32::from(*c), 0xE000..=0xF8FF | 0xF0000..=0x10FFFF)).collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The highlighted row of a component.
fn highlighted(v: &ScreenView) -> Option<&ScreenItem> {
    let items = v.items.as_deref()?;
    v.index.and_then(|i| items.get(i as usize)).or_else(|| items.iter().find(|i| i.selected))
}

/// A component's title, else its kind as said: "Switch Model", "a panel".
fn view_name(v: &ScreenView) -> String {
    v.title.as_deref().map(str::trim).filter(|t| !t.is_empty()).map_or_else(|| interpreter::kind_word(v.kind).to_string(), str::to_string)
}

/// "1 row", "3 rows".
fn count(n: usize, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") }
}

/// The first `n` names, then how many more: "A, B, C and 4 more".
fn first_names(names: &[String], n: usize) -> String {
    let shown = names.iter().take(n).map(String::as_str).collect::<Vec<_>>().join(", ");
    match names.len().saturating_sub(n) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// "what's on screen" said back: "proj: a list, Switch Model, 650 rows, Claude Haiku 4.5
/// highlighted." (all rows when there are 5 or fewer); "proj: nothing open; the text box is
/// empty."
fn screen_line(folder: &str, screen: &Screen) -> String {
    let Some(v) = interpreter::screen_open(screen) else {
        let typed = screen.focus.as_ref().and_then(|f| f.text.as_deref()).is_some_and(|t| !t.trim().is_empty());
        return format!("{folder}: nothing open; the text box {}.", if typed { "has text" } else { "is empty" });
    };
    let title = v.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let mut parts = vec![format!("{folder}: {}", interpreter::kind_word(v.kind))];
    parts.extend(title.map(str::to_string));
    match v.items.as_ref().filter(|i| !i.is_empty()) {
        Some(items) => {
            parts.push(count(items.len(), "row"));
            parts.extend(highlighted(v).map(|h| format!("{} highlighted", said_label(&h.label))));
            if items.len() <= 5 {
                parts.push(format!("rows: {}", items.iter().map(|i| said_label(&i.label)).collect::<Vec<_>>().join(", ")));
            }
        }
        None => parts.extend(v.lines.iter().flatten().map(|l| l.trim()).find(|l| !l.is_empty() && Some(*l) != title).map(str::to_string)),
    }
    parts.extend(v.text.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(|t| format!("typed {t}")));
    format!("{}.", parts.join(", "))
}

/// Words naming ending, deleting, wiping, quitting or running something: choosing a row or
/// pressing a Tern element named with one, or confirming a question that says one, waits for a
/// spoken "yes" first.
const ENDING_WORDS: &[&str] = &[
    "close", "quit", "exit", "delete", "remove", "kill", "end", "clear", "reset", "discard", "wipe", "run", "drop",
    "erase", "uninstall", "overwrite", "terminate", "restart",
];

/// Whether `text` has one of [`ENDING_WORDS`] (also "closes", "deleted", "running" …).
fn ends_something(text: &str) -> bool {
    router::normalize(text).split(' ').any(|w| {
        ENDING_WORDS.iter().any(|word| {
            let stem = word.strip_suffix('e').unwrap_or(word);
            let Some(rest) = w.strip_prefix(stem) else { return false };
            let doubled = stem.chars().last().is_some_and(|c| rest.strip_prefix(c).is_some_and(|r| matches!(r, "ing" | "ed")));
            matches!(rest, "" | "e" | "s" | "es" | "d" | "ed" | "ing") || doubled
        })
    })
}

/// The "yes" choosing `row` on omp's screen waits for: in a yes/no question, any answer but a no
/// when the question or the answer names ending or running something ("proj asks: Delete
/// session? Confirm it?"); elsewhere a row whose label or description does, or a list whose title
/// or filter does ("Choose Delete session in proj?"). The row is the one the bridge would choose.
fn row_question(folder: &str, view: &ScreenView, row: &ScreenRow) -> Option<String> {
    if router::is_no(&row.label) {
        return None;
    }
    let row_ends = ends_something(&row.label) || row.description.as_deref().is_some_and(ends_something);
    let asked: Vec<&str> =
        view.title.iter().chain(&view.text).map(String::as_str).chain(view.lines.iter().flatten().map(String::as_str)).collect();
    if view.kind == ScreenKind::Confirm {
        if !row_ends && !asked.iter().any(|t| ends_something(t)) {
            return None;
        }
        let what = view.text.iter().chain(&view.title).map(String::as_str).chain(asked.iter().copied()).map(str::trim).find(|t| !t.is_empty()).unwrap_or("this");
        return Some(format!("{folder} asks: {}. Confirm it?", what.trim_end_matches(['?', '.'])));
    }
    let list_ends = view.title.iter().chain(&view.text).any(|t| ends_something(t));
    (row_ends || list_ends).then(|| format!("Choose {} in {folder}?", said_label(&row.label)))
}

/// What is said after an operation on omp's screen: the row now highlighted after a move; what
/// was chosen (`picked`), or "closed", once nothing is open; else what is open now.
fn after_line(folder: &str, op: &UiOp, picked: Option<&str>, after: &Screen) -> String {
    match interpreter::screen_open(after) {
        None => match (op, picked) {
            (UiOp::Escape, _) => format!("{folder}: closed"),
            (_, Some(label)) => format!("{folder}: {} chosen", said_label(label)),
            _ => format!("{folder}: done"),
        },
        Some(v) => match (op, highlighted(v)) {
            (UiOp::Move(_) | UiOp::Page(_), Some(item)) => said_label(&item.label),
            (UiOp::Type(_) | UiOp::Backspace, Some(item)) => {
                format!("{}, {} highlighted", count(v.items.as_ref().map_or(0, Vec::len), "row"), said_label(&item.label))
            }
            _ => format!("{folder}: {} open", view_name(v)),
        },
    }
}

/// Whether Tern offers `action` ("click", "expand") on `e`.
fn takes(e: &UiElement, action: &str) -> bool {
    e.actions.iter().any(|a| a == action)
}

/// A spoken or shown element name, for matching: normalized, without a leading "the" and a
/// trailing "button".
fn name_key(s: &str) -> String {
    let n = router::normalize(s);
    let n = n.strip_prefix("the ").unwrap_or(&n);
    n.strip_suffix(" button").unwrap_or(n).to_string()
}

/// The element of `pool` that `said` names: the one with that name, else the one whose name
/// starts with those words (palette rows end with their shortcut), else contains them, else
/// the closest within [`UI_NAME_DISTANCE`]. `Err(None)`: none; `Err(Some(line))`: several,
/// named ("Which one: Split right or Split down?").
fn pick_element<'a>(said: &str, pool: &[&'a UiElement]) -> Result<&'a UiElement, Option<String>> {
    let want = name_key(said);
    if want.is_empty() {
        return Err(None);
    }
    let keys: Vec<String> = pool.iter().map(|e| name_key(&e.name)).collect();
    let (starts, inside) = (format!("{want} "), format!(" {want} "));
    let tiers: [&dyn Fn(&str) -> bool; 3] =
        [&|k: &str| k == want, &|k: &str| k.starts_with(&starts), &|k: &str| format!(" {k} ").contains(&inside)];
    for tier in tiers {
        let hits: Vec<&'a UiElement> = pool.iter().zip(&keys).filter(|(_, k)| tier(k)).map(|(e, _)| *e).collect();
        match hits.as_slice() {
            [] => {}
            [one] => return Ok(one),
            several => return Err(Some(which_one(several))),
        }
    }
    let spoken: Vec<char> = want.chars().collect();
    let scored: Vec<(f64, &'a UiElement)> = pool
        .iter()
        .zip(&keys)
        .filter(|(_, k)| !k.is_empty())
        .map(|(e, k)| {
            let k: Vec<char> = k.chars().collect();
            (router::edit_distance(&spoken, &k) as f64 / k.len() as f64, *e)
        })
        .filter(|(d, _)| *d <= UI_NAME_DISTANCE)
        .collect();
    let best = scored.iter().map(|(d, _)| *d).fold(f64::INFINITY, f64::min);
    let hits: Vec<&'a UiElement> = scored.iter().filter(|(d, _)| *d == best).map(|(_, e)| *e).collect();
    match hits.as_slice() {
        [] => Err(None),
        [one] => Ok(one),
        several => Err(Some(which_one(several))),
    }
}

/// What is asked when several elements fit: "Which one: Split right, Split down or Even out
/// splits?"; "2 things in Tern are called Close" when they share a name.
fn which_one(several: &[&UiElement]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for e in several {
        let name = e.name.trim();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    match names.as_slice() {
        [one] => format!("{} things in Tern are called {one}", several.len()),
        _ => {
            let shown = &names[..names.len().min(5)];
            let (last, rest) = shown.split_last().unwrap_or((&"", &[]));
            format!("Which one: {} or {last}?", rest.join(", "))
        }
    }
}

/// Tern's command palette as said: "Palette, 3 rows: Split right Ctrl Shift Enter
/// (highlighted), Split down, Even out splits".
fn palette_line(p: &Palette) -> String {
    if p.rows.is_empty() {
        return if p.query.trim().is_empty() { "Palette open".into() } else { format!("Palette: nothing matches {}", p.query.trim()) };
    }
    let names: Vec<String> = p
        .rows
        .iter()
        .map(|r| if r.selected { format!("{} (highlighted)", r.name.trim()) } else { r.name.trim().to_string() })
        .collect();
    format!("Palette, {}: {}", count(p.rows.len(), "row"), first_names(&names, 5))
}

/// "what's on Tern's screen" said back: what is open (picker, palette, menu) and its rows, else
/// what can be pressed: "Tern: 12 things to press: Split right, Split down, … and 4 more".
fn tern_ui_line(tree: &[UiElement], state: &UiState) -> String {
    let rows = |role: &str| -> Vec<String> { interpreter::pressable(tree).filter(|e| e.role == role).map(|e| e.name.trim().to_string()).collect() };
    if let Some(p) = &state.picker {
        let selected = p.selected.as_deref().map(|s| format!(", {} highlighted", s.trim())).unwrap_or_default();
        return format!("Tern: the {} picker is open, {}{selected}", p.mode, count(p.rows as usize, "row"));
    }
    if state.palette.is_some() {
        return format!("Tern: the command palette is open: {}", first_names(&rows("ListBoxOption"), 5));
    }
    if state.menu_open {
        return format!("Tern: a menu is open: {}", first_names(&rows("MenuItem"), 8));
    }
    let mut names: Vec<String> = Vec::new();
    for e in interpreter::pressable(tree) {
        let name = e.name.trim().to_string();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return "Tern: nothing to press".into();
    }
    format!("Tern: {} to press: {}", count(names.len(), "thing"), first_names(&names, 8))
}

/// "Settings open", "Settings open at tern", "Settings closed".
fn window_line(open: bool, section: Option<SettingsSection>) -> String {
    match (open, section) {
        (false, _) => "Settings closed".into(),
        (true, None) => "Settings open".into(),
        (true, Some(s)) => format!("Settings open at {}", s.name()),
    }
}

/// What the interpreter's answers to an ask said, as the spoken answer would be recorded: each
/// question's chosen options or its text ("Blue", "Postgres; Sam"), else "the defaults".
fn answers_text(answers: &[AskAnswer]) -> String {
    let each: Vec<String> = answers
        .iter()
        .map(|a| a.selected.iter().cloned().chain(a.custom.clone()).collect::<Vec<_>>().join(", "))
        .filter(|s| !s.is_empty())
        .collect();
    if each.is_empty() { "the defaults".into() } else { each.join("; ") }
}

/// "roll call": one short line per omp session, the most recently active first, then those that
/// don't answer. "" when there are none.
fn roll_call_text(found: &Sessions) -> String {
    let mut live: Vec<&(Session, Status)> = found.live.iter().collect();
    live.sort_by_key(|(s, st)| std::cmp::Reverse((st.last_active, s.started)));
    let lines = live.into_iter().map(|(s, st)| {
        let folder = &s.folder;
        if st.pending.ask.is_some() {
            format!("{folder} asks a question.")
        } else if st.pending.plan_review.is_some() {
            format!("{folder} has a plan to review.")
        } else if !st.pending.approvals.is_empty() {
            format!("{folder} is waiting for approval.")
        } else {
            format!("{folder} is {}.", if st.state.is_empty() { "idle" } else { &st.state })
        }
    });
    let skipped = found.skipped.iter().map(|s| format!("{} isn't answering.", s.folder));
    lines.chain(skipped).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialog::{Pending, PendingApproval, PendingPlan, Question};
    use anyhow::bail;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use serde_json::json;

    const WAKE: f32 = 0.9;
    const PHRASE: &str = "hey jarvis";

    #[test]
    fn the_speech_part_spans_first_to_last_speech_plus_the_pad() {
        let pad = SPEECH_PAD;
        assert_eq!(speech_part(100_000, &[10_000..12_000, 30_000..31_000]), 10_000 - pad..31_000 + pad);
        // Clamped to the audio.
        assert_eq!(speech_part(31_000, &[1_000..2_000, 30_000..31_000]), 0..31_000);
        // No speech found: all of it, since the VAD can miss quiet speech.
        assert_eq!(speech_part(5_000, &[]), 0..5_000);
    }

    #[test]
    fn hotword_list_takes_each_source_once_and_skips_long_titles() {
        let mut tab = shell();
        tab.tab_name = "CLEAN".into();
        let mut other = shell();
        other.tab_name = " clean ".into();
        let (mut s, st) = session("rogerroger");
        s.title = Some("Fix the wake check in the router today".into());
        let (mut t, st2) = session("Temp");
        t.title = Some("Notes".into());
        let found = Sessions { live: vec![(s, st), (t, st2)], skipped: vec![session("gone").0] };
        let phrases = [Phrase { say: "kill  it".into(), does: "stop".into() }, Phrase { say: "Stop".into(), does: "stop".into() }];
        let said = |key: &str, said: &str, action| Shortcut { key: key.into(), said: said.into(), action, hits: 2, uses: 0, last: 0 };
        let words = said("go to builds", "Go to builds.", learned::Action::ShowTab { name: "BUILDREP".into() });
        let name = said("release", "tell release to wait", learned::Action::Tell { session: "ops-bot".into() });
        let project = ["wakeCheck".to_string(), "temp".to_string()];
        let voices = ["Zira".to_string(), "male two".to_string()];
        let list = hotword_list(&[tab, other], &found, &phrases, &[&words, &name], Some("over"), &project, &voices);
        let has = |h: &str| list.iter().filter(|w| *w == h).count();
        for h in ["CLEAN", "rogerroger", "Temp", "Notes", "tab one", "tab nine", "stop", "kill it", "Go to builds.", "release", "over", "wakeCheck", "Zira", "male two"] {
            assert_eq!(has(h), 1, "{h:?} in {list:?}");
        }
        // A project word a session already gave isn't there twice.
        assert_eq!(has("temp"), 0);
        // Once in any case, no titles over five words, no session whose bridge didn't answer.
        assert_eq!(has("clean") + has("Stop"), 0);
        assert!(!list.iter().any(|w| w.starts_with("Fix the") || w == "gone" || w.is_empty()));
    }

    #[test]
    fn ring_keeps_the_last_samples() {
        let mut r = Ring::new(5);
        r.push(&[1.0, 2.0, 3.0]);
        assert_eq!(r.last(10), [1.0, 2.0, 3.0]);
        r.push(&[4.0, 5.0, 6.0, 7.0]);
        assert_eq!(r.last(10), [3.0, 4.0, 5.0, 6.0, 7.0]);
        assert_eq!(r.last(2), [6.0, 7.0]);
        r.clear();
        assert!(r.last(3).is_empty());
        r.push(&[0.0; 12]);
        assert_eq!(r.last(100).len(), 5);
    }

    #[test]
    fn echo_guard_covers_the_tone_plus_250_ms() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut g = EchoGuard::default();
        assert_eq!(g.poll(t0, false), Guard::Listen);
        g.start(t0, Duration::ZERO);
        assert_eq!(g.poll(t0, false), Guard::Listen);
        g.start(t0, Duration::from_millis(150));
        assert!(!g.waits_for_speech());
        assert_eq!(g.poll(at(0), false), Guard::Skip);
        assert_eq!(g.poll(at(399), false), Guard::Skip);
        assert_eq!(g.poll(at(400), false), Guard::Resume);
        assert_eq!(g.poll(at(401), false), Guard::Listen);
        // A new tone extends the guard from its own start.
        g.start(at(500), Duration::from_millis(90));
        assert_eq!(g.poll(at(839), false), Guard::Skip);
        assert_eq!(g.poll(at(840), false), Guard::Resume);
    }

    #[test]
    fn echo_guard_follows_the_newest_sound() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut g = EchoGuard::default();
        // Speech, cut off by a short tone: the guard ends with the tone.
        g.start_speech(t0, Duration::from_millis(2000), false);
        g.start(at(10), Duration::from_millis(100));
        assert!(!g.waits_for_speech());
        assert_eq!(g.poll(at(359), false), Guard::Skip);
        assert_eq!(g.poll(at(360), false), Guard::Resume);
        // A nothing-played sound (zero length) leaves the guard alone.
        g.start(at(400), Duration::from_millis(1000));
        g.start(at(410), Duration::ZERO);
        g.start_speech(at(420), Duration::ZERO, false);
        assert_eq!(g.poll(at(1649), false), Guard::Skip);
        assert_eq!(g.poll(at(1650), false), Guard::Resume);
    }

    #[test]
    fn echo_guard_lasts_until_our_speech_has_stopped_whatever_its_estimate() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut g = EchoGuard::default();
        // A neural voice's estimate (100 ms) is shorter than its speech: the guard follows the
        // speech, then its 250 ms tail.
        g.start_speech(t0, Duration::from_millis(100), false);
        assert!(g.waits_for_speech());
        assert_eq!(g.poll(at(2000), true), Guard::Skip);
        assert!(g.playing(at(2000)));
        assert_eq!(g.poll(at(3000), false), Guard::Skip);
        assert!(!g.waits_for_speech());
        assert_eq!(g.poll(at(3249), false), Guard::Skip);
        assert_eq!(g.poll(at(3250), false), Guard::Resume);
        assert!(!g.playing(at(3250)));
        // An estimate longer than the speech: the guard ends with the speech.
        g.start_speech(at(4000), Duration::from_secs(60), false);
        assert_eq!(g.poll(at(4100), false), Guard::Skip);
        assert_eq!(g.poll(at(4350), false), Guard::Resume);
        // Speech that may be interrupted keeps the spotter listening while it plays.
        g.start_speech(at(5000), Duration::from_millis(100), true);
        assert_eq!(g.poll(at(9000), true), Guard::Listen);
        assert!(g.interruptible(at(9000)));
        assert_eq!(g.poll(at(9100), false), Guard::Listen);
        assert!(g.interruptible(at(9349)));
        assert!(!g.interruptible(at(9350)));
    }

    struct FakeSpot;
    impl Spot for FakeSpot {
        fn accept(&mut self, samples: &[f32]) -> Option<String> {
            (samples.first() == Some(&WAKE)).then(|| PHRASE.to_string())
        }
        fn reset(&mut self) {}
    }

    /// Ends `after` samples after a reset. `level`: `heard_speech` hears speech only in samples
    /// at least this loud (else always). `speech_above`: `speech` finds speech only in samples
    /// louder than that (else everywhere).
    struct FakeEnd {
        reason: EndReason,
        after: usize,
        pushed: usize,
        level: Option<f32>,
        heard: bool,
        speech_above: Option<f32>,
    }
    impl Endpointing for FakeEnd {
        fn push(&mut self, samples: &[f32]) -> Option<EndReason> {
            self.pushed += samples.len();
            self.heard |= self.level.is_some_and(|l| samples.iter().any(|s| *s >= l));
            (self.pushed >= self.after).then_some(self.reason)
        }
        fn reset(&mut self) {
            self.pushed = 0;
            self.heard = false;
        }
        fn heard_speech(&self) -> bool {
            self.level.is_none() || self.heard
        }
        fn resume(&mut self) {
            self.pushed = 0;
        }
        fn speech(&mut self, samples: &[f32]) -> Vec<Range<usize>> {
            let Some(level) = self.speech_above else {
                let all = 0..samples.len();
                return vec![all];
            };
            let mut spans: Vec<Range<usize>> = Vec::new();
            for (i, s) in samples.iter().enumerate() {
                if s.abs() <= level {
                    continue;
                }
                match spans.last_mut() {
                    Some(last) if last.end == i => last.end = i + 1,
                    _ => spans.push(i..i + 1),
                }
            }
            spans
        }
    }

    #[derive(Default)]
    struct Log {
        tones: Vec<String>,
        spoken: Vec<String>,
        entries: Vec<Entry>,
        sent: Vec<(String, String)>,
        modes: Vec<String>,
        aborted: Vec<String>,
        answers: Vec<String>,
        tern: Vec<String>,
        heard: Vec<usize>,
        transcribing: usize,
        /// Text spoken by "read that", with its cap.
        read: Vec<(String, usize)>,
        /// `stop_sound` calls.
        stops: usize,
        /// What the interpreter was given at the start of each turn.
        messages: Vec<String>,
        /// What the interpreter was told after each action: `<tool> ok|error: <text>`.
        results: Vec<String>,
        /// The extra hotwords of each transcription.
        hotwords: Vec<Vec<String>>,
        /// Per transcription: whether its hotwords were a command's live ones (lower boost).
        live: Vec<bool>,
        /// Saved audio: entry id and length.
        audio: Vec<(String, usize)>,
        /// What the interpreter was asked to summarize, and the time it was given.
        summaries: Vec<(String, Duration)>,
        /// `set_model` calls: `<folder> <provider/id or -> <thinking or ->`.
        model_sets: Vec<String>,
        /// omp session calls that change something: `<folder> <call> <details>`.
        omp: Vec<String>,
        /// App settings put into effect: `tones false`, `rate 1.25`, `watch`.
        app: Vec<String>,
        /// Operations on omp's screen (`<folder> <action>`) and on Tern's window (`TernUi`,
        /// `palette <query>`).
        ui: Vec<String>,
        /// Project looks: `<folder> <op>`; and the folders whose words were asked for.
        projects: Vec<String>,
        vocabulary: Vec<String>,
        /// Whether an utterance was being handled ([`Config::busy`]) at each interpreter step.
        busy: Vec<bool>,
        /// Apps opened: `open <name>`.
        apps: Vec<String>,
        /// Command calls: `run <command> | <summary>`, `output <id>`, `stop <id>`.
        commands: Vec<String>,
        /// Interpreters the listener started, with their options ([`options_text`]).
        starts: Vec<String>,
        /// Voices picked (`set <model> <voice>`) and speech models downloaded (`download <model>`).
        voice: Vec<String>,
        /// `stt.model` each time the custom models were applied.
        models: Vec<String>,
        /// Tones played while our speech still played (they cut it off).
        tones_over_speech: usize,
    }
    type Shared = Rc<RefCell<Log>>;

    struct FakeAsr {
        replies: VecDeque<String>,
        log: Shared,
    }
    impl FakeAsr {
        fn reply(&mut self, samples: &[f32], hotwords: &[&str], live: bool) -> Result<String> {
            let mut log = self.log.borrow_mut();
            log.heard.push(samples.len());
            log.hotwords.push(hotwords.iter().map(|h| h.to_string()).collect());
            log.live.push(live);
            Ok(self.replies.pop_front().unwrap_or_default())
        }
    }
    impl Transcribe for FakeAsr {
        fn transcribe_with(&mut self, samples: &[f32], hotwords: &[&str]) -> Result<String> {
            self.reply(samples, hotwords, false)
        }
        fn transcribe_live(&mut self, samples: &[f32], live: &[&str]) -> Result<String> {
            self.reply(samples, live, true)
        }
    }

    struct FakeWorld {
        log: Shared,
        sessions: Vec<(Session, Status)>,
        /// Running sessions whose bridge didn't answer.
        skipped: Vec<Session>,
        refuse: bool,
        /// What answer_ask and answer_plan return.
        still_open: bool,
        blocks: Vec<Block>,
        /// Bridge events, each released once this many prompts were sent.
        events: Vec<(usize, BridgeEvent)>,
        /// Bridge events that arrive when the sessions are looked up, i.e. while an utterance is
        /// handled, after the listener last asked for events.
        on_lookup: Vec<BridgeEvent>,
        arrived: Vec<BridgeEvent>,
        /// What `last` returns.
        last: Option<String>,
        /// What `suggestion` returns; `old_bridge`: it fails with `BridgeTooOld` instead.
        suggestion: Option<String>,
        old_bridge: bool,
        /// What `model` returns (also failing with `BridgeTooOld` when `old_bridge`); `set_model`
        /// changes it, clamping the level to `levels` as omp does.
        model: ModelState,
        /// How long "read that" speaks.
        read_len: Duration,
        /// Saving audio fails.
        audio_fails: bool,
        /// Game mode is on.
        game: bool,
        /// What `tern_scrollback` returns.
        scrollback: String,
        /// What `tern_waits` returns once a wait was started.
        wait_ends: Vec<WaitEnd>,
        /// A wait is running, for this tab.
        waiting: bool,
        wait_tab: String,
        /// What `tern_inspect` and `tern_view` return; `None`: they fail.
        tern_state: Option<(Value, Value)>,
        omp: FakeOmp,
        /// Side questions asked, answered at the next look.
        side: Vec<SideAnswer>,
        ui: FakeUi,
        /// The installed apps `find_app` looks in; `apps_loading`: the index isn't built yet.
        apps: Vec<App>,
        apps_loading: bool,
        commands: FakeCommands,
        speech: FakeSpeech,
    }

    /// The fake's speech and voices.
    #[derive(Default)]
    struct FakeSpeech {
        /// How long speech really plays, whatever `speak` returned (an estimate for a neural
        /// voice); `None`: as long as it returned (a `speak` returns 1 ms with this set, else 0).
        plays_for: Option<Duration>,
        /// When the speech playing stops.
        until: Option<Instant>,
        /// Supertonic is downloaded.
        installed: bool,
        current: tts::Selection,
        /// How a voice model download ends.
        download_fails: Option<&'static str>,
        /// Downloads ended, returned at the next look.
        ended: Vec<VoiceDownload>,
    }

    impl FakeSpeech {
        fn playing(&self) -> bool {
            self.until.is_some_and(|until| Instant::now() < until)
        }

        /// Speech `returned` long by `speak` starts now.
        fn start(&mut self, returned: Duration) {
            let plays = self.plays_for.unwrap_or(returned);
            if !plays.is_zero() {
                self.until = Some(Instant::now() + plays);
            }
        }
    }

    /// The Windows voices (David is the default) and Supertonic's first two, as the fake has
    /// them.
    fn fake_voices(installed: bool) -> Vec<tts::Voice> {
        let voice = |model: &str, id: &str, name: &str, installed: bool| tts::Voice {
            model: model.into(),
            id: id.into(),
            name: name.into(),
            detail: String::new(),
            installed,
        };
        vec![
            voice("windows", "Microsoft David", "Microsoft David", true),
            voice("windows", "Microsoft Zira", "Microsoft Zira", true),
            voice("supertonic", "F1", "Female 1", installed),
            voice("supertonic", "M1", "Male 1", installed),
            voice("mock-voice", "alloy", "Mock voice", true),
        ]
    }

    /// The commands the fake world runs: scripted, or the real runner (`real`, its wait cut to
    /// 300 ms) for the tests that need a command's whole life.
    #[derive(Default)]
    struct FakeCommands {
        /// What each `start_command` returns, in turn.
        runs: VecDeque<Result<Run, &'static str>>,
        /// What `command_list` returns.
        list: Vec<CommandStatus>,
        /// What `command_output` returns.
        output: Option<String>,
        /// Background ends, released once a command went on in the background.
        ends: Vec<Finished>,
        background: bool,
        real: Option<Arc<Commands>>,
    }

    /// A command that ended, as the runner reports it.
    fn finished(id: u32, summary: &str, exit_code: Option<i32>, output: &str) -> Finished {
        Finished {
            id,
            command: format!("cmd{id}"),
            summary: summary.into(),
            exit_code,
            output: output.into(),
            truncated: false,
            duration: Duration::from_secs(1),
            timed_out: false,
            stopped: false,
        }
    }

    /// A command as the runner lists it.
    fn command_status(id: u32, summary: &str, running: bool) -> CommandStatus {
        CommandStatus { id, command: format!("cmd{id}"), summary: summary.into(), started: std::time::SystemTime::now(), running, exit: None }
    }

    /// What the fake omp TUI and Tern window show.
    #[derive(Default)]
    struct FakeUi {
        /// What `screen` returns.
        screen: Screen,
        /// What `operate_screen` returns; `None`: `screen` again.
        after: Option<Screen>,
        tree: Vec<UiElement>,
        /// What the next `tern_ui_tree` calls return, in turn, before `tree` again.
        next_trees: Vec<Vec<UiElement>>,
        state: UiState,
        palette: Palette,
    }

    /// The omp session state, input box and commands the fake bridge has.
    #[derive(Default)]
    struct FakeOmp {
        state: SessionState,
        composer: Composer,
        commands: Vec<omp::Command>,
        /// Calls that fail, each once, by name: "approval", "state", "session", "mode",
        /// "compact", "btw", "composer", "commands", "command", "quit", "ask", "queue",
        /// "editQueue", "project".
        fails: Vec<(&'static str, Fail)>,
        /// What a side question answers.
        side_reply: String,
        /// The prompts queued in every session.
        queue: Vec<QueuedPrompt>,
        /// What `inspect_project` finds in any folder.
        project: Value,
        /// Each project's words.
        vocabulary: Vec<String>,
    }

    #[derive(Clone, Copy)]
    enum Fail {
        TooOld,
        Refused(u16, &'static str),
    }

    impl FakeWorld {
        /// The failure set for `call`, once.
        fn failing(&mut self, call: &str) -> Result<()> {
            let Some(i) = self.omp.fails.iter().position(|(c, _)| *c == call) else {
                return Ok(());
            };
            Err(match self.omp.fails.remove(i).1 {
                Fail::TooOld => BridgeTooOld.into(),
                Fail::Refused(status, message) => BridgeRefused { status, message: message.into() }.into(),
            })
        }

        fn did(&mut self, s: &Session, what: String) {
            self.log.borrow_mut().omp.push(format!("{} {what}", s.folder));
        }
    }
    impl Effects for FakeWorld {
        fn tone(&mut self, t: Tone) -> Duration {
            let mut log = self.log.borrow_mut();
            log.tones.push(format!("{t:?}"));
            // A tone cuts off our speech.
            if self.speech.playing() {
                log.tones_over_speech += 1;
            }
            self.speech.until = None;
            Duration::ZERO
        }
        fn speak(&mut self, text: &str) -> Duration {
            self.log.borrow_mut().spoken.push(text.to_string());
            let returned = if self.speech.plays_for.is_some() { Duration::from_millis(1) } else { Duration::ZERO };
            self.speech.start(returned);
            returned
        }
        fn speak_up_to(&mut self, text: &str, max_chars: usize) -> Duration {
            self.log.borrow_mut().read.push((text.to_string(), max_chars));
            self.speech.start(self.read_len);
            self.read_len
        }
        fn stop_sound(&mut self) {
            self.log.borrow_mut().stops += 1;
            self.speech.until = None;
        }
        fn speaking(&mut self) -> bool {
            self.speech.playing()
        }
        fn voices(&mut self) -> Vec<tts::Voice> {
            fake_voices(self.speech.installed)
        }
        fn set_voice(&mut self, model: &str, voice: &str) -> Result<()> {
            self.log.borrow_mut().voice.push(format!("set {model} {voice}").trim_end().to_string());
            let voices = fake_voices(self.speech.installed);
            if model == "supertonic" && !self.speech.installed {
                bail!("The Supertonic voice model isn't downloaded");
            }
            if !voice.is_empty() && tts::find_voice(&voices, Some(model), voice).is_none() {
                bail!("The {model} model has no voice called {voice}");
            }
            self.speech.current = tts::Selection { model: model.into(), voice: voice.into() };
            Ok(())
        }
        fn voice_state(&mut self) -> VoiceState {
            VoiceState { current: self.speech.current.clone(), loading: None, error: None }
        }
        fn start_voice_download(&mut self, model: &str) {
            self.log.borrow_mut().voice.push(format!("download {model}"));
            let result = match self.speech.download_fails {
                Some(why) => Err(why.to_string()),
                None => {
                    self.speech.installed = true;
                    Ok(())
                }
            };
            self.speech.ended.push((model.to_string(), result));
        }
        fn voice_downloads(&mut self) -> Vec<VoiceDownload> {
            std::mem::take(&mut self.speech.ended)
        }
        fn record(&mut self, e: &Entry) -> Result<()> {
            self.log.borrow_mut().entries.push(e.clone());
            Ok(())
        }
        fn history(&mut self, limit: usize) -> Vec<Value> {
            let log = self.log.borrow();
            log.entries.iter().rev().take(limit).map(|e| serde_json::to_value(e).unwrap()).collect()
        }
        fn save_audio(&mut self, id: &str, samples: &[f32]) -> Result<PathBuf> {
            if self.audio_fails {
                bail!("disk full");
            }
            self.log.borrow_mut().audio.push((id.to_string(), samples.len()));
            Ok(PathBuf::from(format!("{id}.wav")))
        }
        fn sessions(&mut self) -> Sessions {
            self.arrived.append(&mut self.on_lookup);
            Sessions { live: self.sessions.clone(), skipped: self.skipped.clone() }
        }
        fn send(&mut self, s: &Session, text: &str, mode: &str) -> Result<Delivered> {
            if self.refuse {
                bail!("refused");
            }
            let mut log = self.log.borrow_mut();
            log.sent.push((s.folder.clone(), text.to_string()));
            log.modes.push(mode.to_string());
            Ok(Delivered::Now)
        }
        fn last(&mut self, _: &Session) -> Result<Option<String>> {
            Ok(self.last.clone())
        }
        fn suggestion(&mut self, _: &Session) -> Result<Option<String>> {
            if self.old_bridge {
                return Err(omp::BridgeTooOld.into());
            }
            Ok(self.suggestion.clone())
        }
        fn model(&mut self, _: &Session) -> Result<ModelState> {
            if self.old_bridge {
                return Err(omp::BridgeTooOld.into());
            }
            Ok(self.model.clone())
        }
        fn set_model(&mut self, s: &Session, model: Option<&ModelRef>, thinking: Option<&str>) -> Result<ModelState> {
            let id = model.map_or("-".to_string(), |m| format!("{}/{}", m.provider, m.id));
            self.log.borrow_mut().model_sets.push(format!("{} {id} {}", s.folder, thinking.unwrap_or("-")));
            if let Some(m) = model {
                self.model.model = Some(m.clone());
            }
            if let Some(asked) = thinking {
                let rank = |l: &str| model_match::LEVELS.iter().position(|x| *x == l);
                let taken = self.model.levels.iter().rfind(|l| rank(l) <= rank(asked));
                self.model.thinking = taken.cloned().unwrap_or_else(|| "off".into());
            }
            Ok(ModelState { models: Vec::new(), ..self.model.clone() })
        }
        fn abort(&mut self, s: &Session) -> Result<()> {
            self.log.borrow_mut().aborted.push(s.folder.clone());
            Ok(())
        }
        fn answer_ask(&mut self, s: &Session, call_id: &str, answers: &[AskAnswer]) -> Result<bool> {
            let picked: Vec<String> =
                answers.iter().map(|a| format!("{}={}", a.id, a.custom.as_ref().map_or_else(|| a.selected.join("+"), |c| format!("{c:?}")))).collect();
            self.log.borrow_mut().answers.push(format!("{} ask {call_id} {}", s.folder, picked.join(" ")));
            self.failing("ask")?;
            Ok(self.still_open)
        }
        fn answer_plan(&mut self, s: &Session, review_id: &str, choice: &str, feedback: Option<&str>) -> Result<bool> {
            self.log.borrow_mut().answers.push(format!("{} plan {review_id} {choice} {feedback:?}", s.folder));
            Ok(self.still_open)
        }
        fn answer_approval(&mut self, s: &Session, tool_call_id: &str, approve: bool) -> Result<()> {
            self.did(s, format!("approval {tool_call_id} {}", if approve { "approve" } else { "deny" }));
            self.failing("approval")
        }
        fn session_state(&mut self, _: &Session) -> Result<SessionState> {
            self.failing("state")?;
            Ok(self.omp.state.clone())
        }
        fn set_session(&mut self, s: &Session, change: &SessionChange) -> Result<SessionState> {
            self.did(s, format!("session {}", serde_json::to_string(change)?));
            self.failing("session")?;
            let state = &mut self.omp.state;
            state.name = change.name.clone().or(state.name.take());
            state.fast = change.fast.or(state.fast);
            state.tools_expanded = change.tools_expanded.or(state.tools_expanded);
            Ok(state.clone())
        }
        fn set_mode(&mut self, s: &Session, request: &ModeRequest) -> Result<Modes> {
            self.did(s, format!("mode {}", serde_json::to_string(request)?));
            self.failing("mode")?;
            let modes = self.omp.state.modes.get_or_insert_default();
            let to = match request.action {
                ModeAction::Enter | ModeAction::Resume => ModeStatus::Active,
                ModeAction::Pause => ModeStatus::Paused,
                ModeAction::Exit | ModeAction::Drop => ModeStatus::Inactive,
            };
            match request.mode {
                Mode::Plan => modes.plan = to,
                Mode::Vibe => modes.vibe = to,
                Mode::Loop => modes.loop_mode = to,
                Mode::Goal => {
                    modes.goal = to;
                    if request.objective.is_some() {
                        modes.objective = request.objective.clone();
                    }
                }
            }
            Ok(modes.clone())
        }
        fn compact(&mut self, s: &Session, focus: Option<&str>) -> Result<()> {
            self.did(s, format!("compact {focus:?}"));
            self.failing("compact")
        }
        fn start_side_question(&mut self, entry: Entry, s: &Session, text: &str) {
            self.did(s, format!("btw {text}"));
            let answer = self.failing("btw").map(|()| self.omp.side_reply.clone());
            self.side.push(SideAnswer { entry, session: s.clone(), answer });
        }
        fn side_answers(&mut self) -> Vec<SideAnswer> {
            std::mem::take(&mut self.side)
        }
        fn composer(&mut self, _: &Session) -> Result<Composer> {
            self.failing("composer")?;
            Ok(self.omp.composer.clone())
        }
        fn edit_composer(&mut self, s: &Session, action: ComposerAction<'_>) -> Result<String> {
            self.did(s, format!("composer {action:?}"));
            self.failing("composer")?;
            let text = &mut self.omp.composer.text;
            match action {
                ComposerAction::Set(t) => *text = t.to_string(),
                ComposerAction::Append(t) => text.push_str(t),
                ComposerAction::Clear => text.clear(),
                ComposerAction::Send if text.trim().is_empty() => {
                    return Err(BridgeRefused { status: 409, message: "the input box is empty".into() }.into());
                }
                ComposerAction::Send => text.clear(),
            }
            Ok(text.clone())
        }
        fn commands(&mut self, _: &Session) -> Result<Vec<omp::Command>> {
            self.failing("commands")?;
            Ok(self.omp.commands.clone())
        }
        fn run_command(&mut self, s: &Session, text: &str) -> Result<()> {
            self.did(s, format!("command {text}"));
            self.failing("command")
        }
        fn quit(&mut self, s: &Session) -> Result<()> {
            self.did(s, "quit".into());
            self.failing("quit")
        }
        fn queue(&mut self, _: &Session) -> Result<Vec<QueuedPrompt>> {
            self.failing("queue")?;
            Ok(self.omp.queue.clone())
        }
        fn edit_queue(&mut self, s: &Session, edit: QueueEdit<'_>) -> Result<Vec<QueuedPrompt>> {
            self.did(s, format!("queue {edit:?}"));
            self.failing("editQueue")?;
            match edit {
                QueueEdit::Remove { index, text } => {
                    let Some(at) = self.omp.queue.iter().position(|q| q.index == index && q.text == text) else {
                        bail!(BridgeRefused { status: 409, message: "the queue changed".into() });
                    };
                    self.omp.queue.remove(at);
                    for (i, q) in self.omp.queue.iter_mut().enumerate() {
                        q.index = i as u32;
                    }
                }
                QueueEdit::Clear => self.omp.queue.clear(),
            }
            Ok(self.omp.queue.clone())
        }
        fn inspect_project(&mut self, folder: &Path, op: &ProjectOp) -> Result<Value> {
            self.log.borrow_mut().projects.push(format!("{} {op:?}", folder.display()));
            self.failing("project")?;
            Ok(self.omp.project.clone())
        }
        fn vocabulary(&mut self, folder: &Path) -> Vec<String> {
            self.log.borrow_mut().vocabulary.push(folder.display().to_string());
            self.omp.vocabulary.clone()
        }
        fn voice_words(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn apply_models(&mut self, settings: &Settings) {
            self.log.borrow_mut().models.push(settings.stt.model.clone());
        }
        fn key_saved(&mut self, id: &str) -> bool {
            id.contains("keyed")
        }
        fn bridge_events(&mut self) -> Vec<BridgeEvent> {
            let sent = self.log.borrow().sent.len();
            let (ready, later) = std::mem::take(&mut self.events).into_iter().partition(|(n, _)| *n <= sent);
            self.events = later;
            let mut out = std::mem::take(&mut self.arrived);
            out.extend(ready.into_iter().map(|(_, e): (usize, BridgeEvent)| e));
            out
        }
        fn tern_blocks(&mut self, _window: &str) -> Result<Vec<Block>> {
            Ok(self.blocks.clone())
        }
        fn tern(&mut self, block: &Block, cmd: &TernCommand) -> Result<()> {
            self.log.borrow_mut().tern.push(format!("{} {cmd:?}", block.id));
            Ok(())
        }
        fn tern_capture(&mut self, block: &Block) -> Result<String> {
            self.log.borrow_mut().tern.push(format!("{} capture", block.id));
            Ok("PS C:\\proj> cargo test   \n12 passed\n\n\n".into())
        }
        fn tern_act(&mut self, act: &TernAct) -> Result<Acted> {
            self.log.borrow_mut().tern.push(format!("{act:?}"));
            let opened = |id: &str, cwd: Option<&String>| Block {
                id: id.into(),
                cwd: cwd.cloned().unwrap_or_default(),
                focused: false,
                tab: Some(4),
                ..shell()
            };
            Ok(match act {
                TernAct::NewTab(launch) => Acted::Opened(Some(opened("b9", launch.cwd.as_ref()))),
                TernAct::Split { launch, .. } => Acted::Opened(Some(Block { tab: Some(1), ..opened("b8", launch.cwd.as_ref()) })),
                TernAct::Font(FontSize::Bigger) => Acted::Font(15),
                TernAct::Font(FontSize::Smaller) => Acted::Font(11),
                TernAct::Font(FontSize::Set(px)) => Acted::Font(u32::from(*px)),
                // The fake's tab isn't zoomed.
                TernAct::Zoom(false) => Acted::Unchanged,
                _ => Acted::Done,
            })
        }
        fn tern_scrollback(&mut self, block: &Block) -> Result<String> {
            self.log.borrow_mut().tern.push(format!("{} scrollback", block.id));
            Ok(self.scrollback.clone())
        }
        fn tern_wait(&mut self, block: &Block, tab: &str) -> Result<()> {
            self.log.borrow_mut().tern.push(format!("{} wait {tab}", block.id));
            self.waiting = true;
            self.wait_tab = tab.to_string();
            Ok(())
        }
        fn tern_wait_stop(&mut self) -> bool {
            std::mem::take(&mut self.waiting)
        }
        fn tern_waits(&mut self) -> Vec<WaitEnd> {
            if !self.waiting || self.wait_ends.is_empty() {
                return Vec::new();
            }
            self.waiting = false;
            std::mem::take(&mut self.wait_ends)
        }
        fn tern_waiting(&mut self) -> Option<String> {
            self.waiting.then(|| self.wait_tab.clone())
        }
        fn tern_inspect(&mut self) -> Result<Value> {
            self.log.borrow_mut().tern.push("inspect".into());
            self.tern_state.as_ref().map(|(inspect, _)| inspect.clone()).context("no Tern here")
        }
        fn tern_view(&mut self) -> Result<Value> {
            self.log.borrow_mut().tern.push("ctl state".into());
            self.tern_state.as_ref().map(|(_, view)| view.clone()).context("no Tern here")
        }
        fn in_game(&mut self) -> bool {
            self.game
        }
        fn set_tones(&mut self, on: bool) {
            self.log.borrow_mut().app.push(format!("tones {on}"));
        }
        fn set_speech_rate(&mut self, rate: f32) {
            self.log.borrow_mut().app.push(format!("rate {rate}"));
        }
        fn watch_events(&mut self) {
            self.log.borrow_mut().app.push("watch".into());
        }
        fn screen(&mut self, _: &Session) -> Result<Screen> {
            self.failing("screen")?;
            Ok(self.ui.screen.clone())
        }
        fn operate_screen(&mut self, s: &Session, action: ScreenAction<'_>) -> Result<Screen> {
            self.log.borrow_mut().ui.push(format!("{} {action:?}", s.folder));
            self.failing("operate")?;
            Ok(self.ui.after.clone().unwrap_or_else(|| self.ui.screen.clone()))
        }
        fn resolve_screen_row(&mut self, _: &Session, action: ScreenAction<'_>) -> Result<ScreenRow> {
            self.failing("operate")?;
            let view = self.ui.screen.focus.clone().unwrap_or_default();
            let items = view.items.unwrap_or_default();
            let index = match action {
                ScreenAction::Select => view.index.map(|i| i as usize),
                ScreenAction::SelectIndex(i) => Some(i as usize).filter(|i| *i < items.len()),
                ScreenAction::SelectLabel(l) => items.iter().position(|i| router::normalize(&i.label).contains(&router::normalize(l))),
                _ => None,
            };
            let index = index.ok_or_else(|| anyhow::Error::new(BridgeRefused { status: 400, message: "no row matches".into() }))?;
            let item = &items[index];
            Ok(ScreenRow { index: index as u32, label: item.label.clone(), description: item.description.clone() })
        }
        fn tern_ui_tree(&mut self) -> Result<Vec<UiElement>> {
            if !self.ui.next_trees.is_empty() {
                return Ok(self.ui.next_trees.remove(0));
            }
            Ok(self.ui.tree.clone())
        }
        fn tern_ui_state(&mut self) -> Result<UiState> {
            Ok(self.ui.state.clone())
        }
        fn tern_palette(&mut self, query: Option<&str>) -> Result<Palette> {
            self.log.borrow_mut().ui.push(format!("palette {query:?}"));
            Ok(self.ui.palette.clone())
        }
        fn tern_ui(&mut self, op: &TernUi) -> Result<()> {
            self.log.borrow_mut().ui.push(format!("{op:?}"));
            Ok(())
        }
        fn find_app(&mut self, name: &str) -> Found {
            if self.apps_loading { Found::Loading } else { apps::find_in(&self.apps, name) }
        }
        fn open_app(&mut self, app: &App) -> Result<()> {
            self.log.borrow_mut().apps.push(format!("open {}", app.name));
            Ok(())
        }
        fn start_command(&mut self, spec: CommandSpec, _: Duration) -> Result<Run> {
            self.log.borrow_mut().commands.push(format!("run {} | {}", spec.command, spec.summary));
            if let Some(real) = &self.commands.real {
                return real.run(spec, Duration::from_millis(300));
            }
            let run = self.commands.runs.pop_front().unwrap_or(Err("nothing scripted")).map_err(|e| anyhow::anyhow!("{e}"))?;
            self.commands.background |= matches!(run, Run::Running { .. });
            Ok(run)
        }
        fn command_list(&mut self) -> Vec<CommandStatus> {
            match &self.commands.real {
                Some(real) => real.list(),
                None => self.commands.list.clone(),
            }
        }
        fn command_output(&mut self, id: u32) -> Option<String> {
            self.log.borrow_mut().commands.push(format!("output {id}"));
            match &self.commands.real {
                Some(real) => real.output(id),
                None => self.commands.output.clone(),
            }
        }
        fn stop_command(&mut self, id: u32) -> Result<Finished> {
            self.log.borrow_mut().commands.push(format!("stop {id}"));
            if let Some(real) = &self.commands.real {
                return real.stop(id);
            }
            let c = self.commands.list.iter().find(|c| c.id == id).context("no such command")?;
            Ok(Finished { exit_code: None, stopped: true, ..finished(id, &c.summary, None, "") })
        }
        fn commands_ended(&mut self) -> Vec<Finished> {
            match &self.commands.real {
                Some(real) => real.ended(),
                None if self.commands.background => std::mem::take(&mut self.commands.ends),
                None => Vec::new(),
            }
        }
    }

    struct Script(VecDeque<Read>);
    impl Feed for Script {
        fn read(&mut self, _: Duration) -> Result<Read> {
            Ok(self.0.pop_front().unwrap_or(Read::End))
        }
    }

    fn session(folder: &str) -> (Session, Status) {
        let s = Session {
            file: PathBuf::from(format!("{folder}.json")),
            protocol: 1,
            port: 1,
            token: "ab".into(),
            pid: 1,
            session_id: format!("id-{folder}"),
            cwd: String::new(),
            folder: folder.into(),
            title: None,
            started: 0,
        };
        (s, Status { state: "idle".into(), ..Status::default() })
    }

    fn model_ref(provider: &str, id: &str, name: &str) -> ModelRef {
        ModelRef { provider: provider.into(), id: id.into(), name: name.into() }
    }

    /// A session on Haiku 4.5 with thinking off, which can switch to these models.
    fn model_state() -> ModelState {
        let haiku = model_ref("anthropic", "claude-haiku-4-5", "Claude Haiku 4.5");
        ModelState {
            model: Some(haiku.clone()),
            thinking: "off".into(),
            levels: ["off", "minimal", "low", "medium", "high", "xhigh"].map(String::from).to_vec(),
            models: vec![
                haiku,
                model_ref("anthropic", "claude-opus-5-5", "Claude Opus 5.5"),
                model_ref("anthropic", "claude-sonnet-5-5", "Claude Sonnet 5.5"),
                model_ref("openrouter", "anthropic/claude-sonnet-5.5", "Claude Sonnet 5.5"),
                model_ref("openai-codex", "gpt-5.6-luna", "GPT-5.6 Luna"),
                model_ref("openai-codex", "gpt-5.6-terra", "GPT-5.6 Terra"),
            ],
        }
    }

    fn with_pending(folder: &str, pending: Pending) -> (Session, Status) {
        let (s, mut st) = session(folder);
        st.pending = pending;
        (s, st)
    }

    fn ask() -> PendingAsk {
        PendingAsk {
            call_id: "c1".into(),
            questions: vec![Question {
                id: "q1".into(),
                question: "Which database?".into(),
                options: vec!["Postgres".into(), "SQLite".into()],
                multi: false,
                ..Default::default()
            }],
        }
    }

    fn shell() -> Block {
        Block {
            id: "b1".into(),
            title: "pwsh".into(),
            program: "pwsh".into(),
            cwd: String::new(),
            focused: true,
            is_omp: false,
            tab: Some(1),
            session_shown: true,
            tab_focused: true,
            tab_name: "shell".into(),
            omp_session_file: None,
        }
    }

    fn config() -> Config {
        Config {
            wake_check: true,
            voice_tag: "(voice) ".into(),
            dry_run: false,
            once: false,
            echo_guard: true,
            max_utterance: Duration::from_secs(60),
            answer_dialogs: true,
            // Most tests read every session's questions; `voice` has its own test.
            announce_questions: AnnounceQuestions::Always,
            done_sound: true,
            tern_enabled: true,
            tern_window: "auto".into(),
            confirm_run: true,
            tones: true,
            speech_rate: 1.0,
            interpreter_on: true,
            asleep: Arc::default(),
            stop: Arc::default(),
            muted: Arc::default(),
            ptt: Arc::default(),
            read_max_chars: 1500,
            speech: true,
            memory: Arc::default(),
            phrases: Vec::new(),
            speak_replies: SpeakReplies::Answers,
            learn: true,
            learned: Arc::default(),
            end_word: None,
            save_wake_audio: false,
            wake_phrases: vec![PHRASE.into()],
            barge_in: true,
            // Off unless a test turns it on: the fake VAD hears speech in every block.
            follow_up: Duration::ZERO,
            summarize_over: 400,
            app_window: false,
            settings: Settings::default(),
            busy: Arc::default(),
            pending: Arc::default(),
        }
    }

    struct Setup {
        cfg: Config,
        replies: Vec<&'static str>,
        end: EndReason,
        after: usize,
        sessions: Vec<(Session, Status)>,
        skipped: Vec<Session>,
        refuse: bool,
        still_open: bool,
        blocks: Vec<Block>,
        events: Vec<(usize, BridgeEvent)>,
        on_lookup: Vec<BridgeEvent>,
        last: Option<String>,
        suggestion: Option<String>,
        old_bridge: bool,
        model: ModelState,
        read_len: Duration,
        /// Free speech goes to a scripted interpreter with these steps, over all its turns.
        interpreter: Option<Vec<Result<interpreter::Step, String>>>,
        /// The interpreter can't start a turn, for this reason.
        interpreter_down: Option<&'static str>,
        /// Saving wake audio fails.
        audio_fails: bool,
        /// What the interpreter's summary returns; `None`: it fails.
        summary: Option<Result<&'static str, &'static str>>,
        /// The fake VAD hears speech only in samples at least this loud (else in every block).
        vad_level: Option<f32>,
        /// The VAD hears speech only in samples louder than this (else everywhere).
        speech_above: Option<f32>,
        /// Game mode is on.
        game: bool,
        /// What the default Tern block's scrollback holds.
        scrollback: &'static str,
        /// How background waits end, once one was started.
        wait_ends: Vec<WaitEnd>,
        /// What `tern inspect` and `tern ctl state` answer; `None`: they fail.
        tern_state: Option<(Value, Value)>,
        omp: FakeOmp,
        ui: FakeUi,
        apps: Vec<App>,
        apps_loading: bool,
        commands: FakeCommands,
        /// How long speech really plays ([`FakeSpeech::plays_for`]).
        plays_for: Option<Duration>,
        /// Supertonic is downloaded.
        speech_installed: bool,
        /// A voice model download fails with this.
        download_fails: Option<&'static str>,
        /// Commands go through [`crate::stt::Commands`] with this model (Parakeet = the fake).
        stt: Option<crate::stt::Choice>,
    }

    impl Default for Setup {
        fn default() -> Self {
            Setup {
                cfg: config(),
                replies: Vec::new(),
                end: EndReason::Silence,
                after: 1,
                sessions: vec![session("proj")],
                skipped: Vec::new(),
                refuse: false,
                still_open: true,
                blocks: vec![shell()],
                events: Vec::new(),
                on_lookup: Vec::new(),
                last: None,
                suggestion: None,
                old_bridge: false,
                model: model_state(),
                read_len: Duration::ZERO,
                interpreter: None,
                interpreter_down: None,
                audio_fails: false,
                summary: None,
                vad_level: None,
                speech_above: None,
                game: false,
                scrollback: "",
                wait_ends: Vec::new(),
                tern_state: None,
                omp: FakeOmp::default(),
                ui: FakeUi::default(),
                apps: Vec::new(),
                apps_loading: false,
                commands: FakeCommands::default(),
                plays_for: None,
                speech_installed: false,
                download_fails: None,
                stt: None,
            }
        }
    }

    fn block(v: f32) -> Read {
        Read::Samples(vec![v; 1600])
    }

    fn run(setup: Setup, reads: Vec<Read>) -> (Vec<Event>, Shared) {
        run_from(setup, &mut Script(reads.into()))
    }

    /// Every event except `Transcribing`, which is only counted.
    fn run_from(setup: Setup, feed: &mut dyn Feed) -> (Vec<Event>, Shared) {
        let log = Shared::default();
        let busy = setup.cfg.busy.clone();
        let l = Listener::new(
            setup.cfg,
            Box::new(FakeSpot),
            Box::new(FakeEnd {
                reason: setup.end,
                after: setup.after,
                pushed: 0,
                level: setup.vad_level,
                heard: false,
                speech_above: setup.speech_above,
            }),
            {
                let fake = Box::new(FakeAsr { replies: setup.replies.iter().map(|s| s.to_string()).collect(), log: log.clone() });
                match setup.stt {
                    Some(choice) => Box::new(crate::stt::Commands::pinned(fake, choice)),
                    None => fake as Box<dyn Transcribe>,
                }
            },
            Box::new(FakeWorld {
                log: log.clone(),
                sessions: setup.sessions,
                skipped: setup.skipped,
                refuse: setup.refuse,
                still_open: setup.still_open,
                blocks: setup.blocks,
                events: setup.events,
                on_lookup: setup.on_lookup,
                arrived: Vec::new(),
                last: setup.last,
                suggestion: setup.suggestion,
                old_bridge: setup.old_bridge,
                read_len: setup.read_len,
                audio_fails: setup.audio_fails,
                model: setup.model,
                game: setup.game,
                scrollback: setup.scrollback.into(),
                wait_ends: setup.wait_ends,
                waiting: false,
                wait_tab: String::new(),
                tern_state: setup.tern_state,
                omp: setup.omp,
                side: Vec::new(),
                ui: setup.ui,
                apps: setup.apps,
                apps_loading: setup.apps_loading,
                commands: setup.commands,
                speech: FakeSpeech {
                    plays_for: setup.plays_for,
                    installed: setup.speech_installed,
                    download_fails: setup.download_fails,
                    ..FakeSpeech::default()
                },
            }),
        );
        let mut l = match setup.interpreter {
            Some(steps) => {
                let steps = Rc::new(RefCell::new(VecDeque::from(steps)));
                let make = {
                    let (steps, log, busy) = (steps.clone(), log.clone(), busy.clone());
                    let (down, summary) = (setup.interpreter_down, setup.summary);
                    move |options: &interpreter::Options| -> Box<dyn Interpret> {
                        log.borrow_mut().starts.push(options_text(options));
                        Box::new(FakeInterpreter {
                            steps: steps.clone(),
                            down,
                            summary,
                            log: log.clone(),
                            busy: busy.clone(),
                        })
                    }
                };
                let first = FakeInterpreter {
                    steps,
                    down: setup.interpreter_down,
                    summary: setup.summary,
                    log: log.clone(),
                    busy,
                };
                l.with_interpreter(Box::new(first)).with_interpreter_factory(Box::new(make))
            }
            None => l,
        };
        let mut events = Vec::new();
        l.run(feed, &mut |e| match e {
            Event::Transcribing => log.borrow_mut().transcribing += 1,
            e => events.push(e),
        })
        .unwrap();
        (events, log)
    }

    fn kinds(log: &Shared) -> Vec<String> {
        log.borrow().entries.iter().map(|e| e.kind.clone()).collect()
    }

    fn sent(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn wake_then_command_is_delivered() {
        let mut reads: Vec<Read> = (0..4).map(|_| block(0.0)).collect();
        reads.push(block(WAKE));
        reads.extend((0..3).map(|_| block(0.1)));
        let setup = Setup {
            replies: vec!["Hey Jarvis.", "Hey Jarvis, run the tests."],
            // 200 ms of new audio: the endpointer is not fed the wake window.
            after: 3200,
            ..Setup::default()
        };
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[0], Event::Wake { phrase, wake_check_ms: Some(_) } if phrase == PHRASE));
        match &events[1] {
            Event::Delivered { target, text, outcome, latency } => {
                assert_eq!(target, "proj");
                assert_eq!(text, "run the tests.");
                assert_eq!(*outcome, Outcome::Now);
                assert_eq!(latency.endpoint, Some(200));
            }
            e => panic!("{e:?}"),
        }
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        assert_eq!(log.transcribing, 1);
        // The wake window is all 5 blocks; the utterance adds the 2 blocks until the endpoint.
        assert_eq!(log.heard, [8000, 11_200]);
        assert_eq!(log.tones, ["Wake", "Sent"]);
        assert_eq!(log.sent, sent(&[("proj", "(voice) run the tests.")]));
        assert_eq!(log.modes, ["auto"]);
        let e = &log.entries[0];
        assert_eq!(e.kind, "prompt");
        assert_eq!(e.wake_word, PHRASE);
        assert_eq!(e.text.as_deref(), Some("(voice) run the tests."));
        assert_eq!(e.target.as_deref(), Some("proj"));
        assert_eq!(e.result.as_deref(), Some("now"));
    }

    #[test]
    fn rejected_wake_keeps_listening_and_once_stops_after_the_next() {
        let reads = vec![block(WAKE), block(0.0), block(WAKE), block(0.0), block(WAKE)];
        let mut cfg = config();
        cfg.once = true;
        let setup = Setup {
            cfg,
            replies: vec!["what is the weather", "hey jarvis", "Hey Jarvis, never mind."],
            ..Setup::default()
        };
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[0], Event::WakeRejected { heard, .. } if heard == "what is the weather"));
        assert!(matches!(&events[1], Event::Wake { .. }));
        assert!(matches!(&events[2], Event::Cancelled { .. }));
        assert_eq!(events.len(), 3);
        assert_eq!(kinds(&log), ["wakeRejected", "cancelled"]);
        assert_eq!(log.borrow().entries[0].wake_transcript.as_deref(), Some("what is the weather"));
        assert_eq!(log.borrow().tones, ["Wake", "Cancel"]);
    }

    #[test]
    fn commands_get_the_live_hotwords_and_the_wake_check_only_the_phrase() {
        let mut cfg = config();
        cfg.phrases = vec![Phrase { say: "kill it".into(), does: "stop".into() }];
        let (mut s, st) = session("inspectionreport2");
        s.title = Some("Fix the router".into());
        let mut tab = shell();
        tab.tab_name = "BUILDREP".into();
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis.", "Hey Jarvis, run the tests."],
            sessions: vec![(s, st)],
            blocks: vec![tab],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(0.0), block(WAKE), block(0.1)]);
        assert!(matches!(&events[1], Event::Delivered { .. }));
        let log = log.borrow();
        // The wake check: the phrase at the usual boost; the command: the live list, boosted less.
        assert_eq!(log.live, [false, true]);
        assert_eq!(log.hotwords[0], [PHRASE]);
        let command = &log.hotwords[1];
        for h in ["BUILDREP", "inspectionreport2", "Fix the router", "tab one", "tab nine", "stop", "switch to", "kill it"] {
            assert!(command.iter().any(|c| c == h), "{h:?} missing from {command:?}");
        }
        assert!(!command.iter().any(|c| c == PHRASE));
    }

    #[test]
    fn without_terminal_commands_tern_tabs_are_not_hotwords() {
        let mut cfg = config();
        cfg.tern_enabled = false;
        let mut tab = shell();
        tab.tab_name = "BUILDREP".into();
        let setup = Setup { cfg, replies: vec!["Hey Jarvis.", "Hey Jarvis, run the tests."], blocks: vec![tab], ..Setup::default() };
        let (_, log) = run(setup, vec![block(0.0), block(WAKE), block(0.1)]);
        let command = &log.borrow().hotwords[1];
        assert!(command.iter().any(|c| c == "proj"));
        assert!(!command.iter().any(|c| c == "BUILDREP"));
    }

    /// 12 s of audio, a wake the check rejects, 100 ms, a wake it accepts, and its command.
    fn wake_audio_reads() -> Vec<Read> {
        let mut reads: Vec<Read> = (0..120).map(|_| block(0.0)).collect();
        reads.extend([block(WAKE), block(0.0), block(WAKE), block(0.1)]);
        reads
    }

    #[test]
    fn wake_audio_is_not_saved_unless_turned_on() {
        let setup = Setup { replies: vec!["what is the weather", "Hey Jarvis.", "Hey Jarvis, run it."], ..Setup::default() };
        let (events, log) = run(setup, wake_audio_reads());
        assert!(matches!(&events[2], Event::Delivered { .. }));
        let log = log.borrow();
        assert!(log.audio.is_empty());
        assert!(log.entries.iter().all(|e| e.audio.is_none()));
        // The wake window is 2 s, kept in a 3 s ring.
        assert_eq!(log.heard[..2], [32_000, 32_000]);
    }

    #[test]
    fn saved_wake_audio_rejected_window_and_10_s_before_an_accepted_hit() {
        let mut cfg = config();
        cfg.save_wake_audio = true;
        let setup = Setup { cfg, replies: vec!["what is the weather", "Hey Jarvis.", "Hey Jarvis, run it."], ..Setup::default() };
        let (events, log) = run(setup, wake_audio_reads());
        assert!(matches!(&events[0], Event::WakeRejected { .. }));
        assert!(matches!(&events[1], Event::Wake { .. }));
        assert!(matches!(&events[2], Event::Delivered { .. }));
        let log = log.borrow();
        assert_eq!(kinds_of(&log), ["wakeRejected", "prompt"]);
        let ids: Vec<&str> = log.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(log.audio, [(ids[0].to_string(), 32_000), (ids[1].to_string(), 160_000)]);
        for e in &log.entries {
            assert_eq!(e.audio.as_deref(), Some(format!("{}.wav", e.id).as_str()));
        }
        // The wake check still gets 2 s.
        assert_eq!(log.heard[..2], [32_000, 32_000]);
    }

    #[test]
    fn a_failed_wake_audio_save_is_a_warning() {
        let mut cfg = config();
        cfg.save_wake_audio = true;
        let setup = Setup {
            cfg,
            replies: vec!["what is the weather", "Hey Jarvis.", "Hey Jarvis, run it."],
            audio_fails: true,
            ..Setup::default()
        };
        let (events, log) = run(setup, wake_audio_reads());
        let warning = |e: &Event| matches!(e, Event::Warning { message } if message.contains("couldn't save the wake audio: disk full"));
        assert!(warning(&events[0]));
        assert!(matches!(&events[1], Event::WakeRejected { .. }));
        assert!(matches!(&events[2], Event::Wake { .. }));
        assert!(warning(&events[3]));
        assert!(matches!(&events[4], Event::Delivered { text, .. } if text == "run it."));
        let log = log.borrow();
        assert_eq!(kinds_of(&log), ["wakeRejected", "prompt"]);
        assert!(log.entries.iter().all(|e| e.audio.is_none()));
    }

    #[test]
    fn no_speech_cancels() {
        let setup = Setup {
            replies: vec!["hey jarvis", "Hey Jarvis."],
            end: EndReason::NoSpeech,
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0)]);
        assert!(matches!(events[1], Event::NoSpeech));
        assert_eq!(events.len(), 2);
        assert_eq!(kinds(&log), ["noSpeech"]);
        assert_eq!(log.borrow().tones, ["Wake", "Cancel"]);
        // The utterance is transcribed too, in case the command came before the wake hit.
        assert_eq!(log.borrow().heard.len(), 2);
    }

    #[test]
    fn no_speech_end_still_delivers_a_command_said_before_the_hit() {
        let setup = Setup {
            replies: vec!["hey jarvis", "Hey Jarvis, run the tests."],
            end: EndReason::NoSpeech,
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0)]);
        assert!(matches!(&events[1], Event::Delivered { text, .. } if text == "run the tests."));
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        assert_eq!(log.entries[0].kind, "prompt");
        assert_eq!(log.tones, ["Wake", "Sent"]);
        assert_eq!(log.sent, sent(&[("proj", "(voice) run the tests.")]));
    }

    #[test]
    fn a_command_said_in_one_breath_with_the_wake_phrase_is_transcribed_from_the_speech_only() {
        // "Hey Jarvis, tab one" (two blocks), the hit as it ends, then 4 s of quiet noise until
        // the NoSpeech end: the command lies in the wake window and nothing follows.
        let mut reads: Vec<Read> = (0..17).map(|_| block(0.01)).collect();
        reads.extend([block(0.5), block(0.5), block(WAKE)]);
        reads.extend((0..40).map(|_| block(0.01)));
        let setup = Setup {
            replies: vec!["Hey Jarvis, tab one.", "Hey Jarvis, tab one."],
            end: EndReason::NoSpeech,
            after: RATE * 4,
            speech_above: Some(0.1),
            ..Setup::default()
        };
        let (events, log) = run(setup, reads);
        let shown = |e: &Event| matches!(e, Event::Terminal { block, action } if block == "tab 1" && action == "show tab 1");
        assert!(shown(&events[1]), "{events:?}");
        let log = log.borrow();
        assert_eq!(log.tern, ["b1 ShowTab(1)"]);
        // The wake check gets the 2 s window; the command its own transcription of the three
        // speech blocks plus 400 ms each side, not the window and 4 s of noise.
        assert_eq!(log.heard, [WAKE_WINDOW, 3 * 1600 + 2 * SPEECH_PAD]);
        assert!(log.hotwords[1].iter().any(|h| h == "tab one"));
        assert_eq!(log.entries[0].kind, "terminal");
    }

    #[test]
    fn speech_before_the_wake_phrase_is_dropped() {
        let setup = Setup {
            replies: vec!["Hey Jarvis.", "Get to the chopper. Hey Jarvis, run the tests."],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1)]);
        assert!(matches!(&events[1], Event::Delivered { text, .. } if text == "run the tests."));
        assert_eq!(log.borrow().sent, sent(&[("proj", "(voice) run the tests.")]));
    }

    /// The scripted reads, then a mic that delivers nothing and reports no error.
    struct Stalled(VecDeque<Read>);
    impl Feed for Stalled {
        fn read(&mut self, _: Duration) -> Result<Read> {
            Ok(self.0.pop_front().unwrap_or_else(|| {
                std::thread::sleep(Duration::from_millis(10));
                Read::Timeout
            }))
        }
    }

    #[test]
    fn stalled_mic_ends_capture_by_the_wall_clock() {
        let mut cfg = config();
        cfg.wake_check = false;
        cfg.once = true;
        cfg.max_utterance = Duration::ZERO;
        let setup = Setup { cfg, replies: vec!["Hey Jarvis, run it."], after: usize::MAX, ..Setup::default() };
        let started = Instant::now();
        let (events, log) = run_from(setup, &mut Stalled(vec![block(WAKE)].into()));
        assert!(started.elapsed() >= CAPTURE_SLACK);
        match &events[1] {
            Event::Delivered { text, latency, .. } => {
                assert_eq!(text, "run it.");
                assert_eq!(latency.endpoint, Some(0));
            }
            e => panic!("{e:?}"),
        }
        assert_eq!(events.len(), 2);
        assert_eq!(kinds(&log), ["prompt"]);
    }

    #[test]
    fn phrase_only_is_empty() {
        let setup = Setup { replies: vec!["hey jarvis", "Hey Jarvis."], ..Setup::default() };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(events[1], Event::Empty { .. }));
        assert_eq!(kinds(&log), ["empty"]);
        assert_eq!(log.borrow().tones, ["Wake", "Cancel"]);
    }

    #[test]
    fn no_session_is_no_target() {
        let setup = Setup {
            replies: vec!["hey jarvis", "hey jarvis run it"],
            sessions: Vec::new(),
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::NoTarget { text } if text == "run it"));
        assert_eq!(kinds(&log), ["noTarget"]);
        assert_eq!(log.borrow().tones, ["Wake", "Error"]);
    }

    #[test]
    fn dry_run_picks_the_target_without_sending() {
        let mut cfg = config();
        cfg.dry_run = true;
        let setup = Setup { cfg, replies: vec!["hey jarvis", "hey jarvis run it"], ..Setup::default() };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Delivered { target, outcome: Outcome::DryRun, .. } if target == "proj"));
        let log = log.borrow();
        assert!(log.sent.is_empty());
        assert_eq!(log.entries[0].result.as_deref(), Some("dryRun"));
        assert_eq!(log.tones, ["Wake", "Sent"]);
    }

    #[test]
    fn send_failure_is_an_error() {
        let setup = Setup { replies: vec!["hey jarvis", "hey jarvis run it"], refuse: true, ..Setup::default() };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Error { target: Some(t), message } if t == "proj" && message == "refused"));
        let log = log.borrow();
        assert_eq!(log.entries[0].kind, "error");
        assert_eq!(log.entries[0].result.as_deref(), Some("refused"));
        assert_eq!(log.tones, ["Wake", "Error"]);
    }

    #[test]
    fn end_while_capturing_finishes_the_utterance_then_returns() {
        let mut cfg = config();
        cfg.wake_check = false;
        let setup = Setup { cfg, replies: vec!["Hey Jarvis, run it."], after: usize::MAX, ..Setup::default() };
        let reads = vec![block(WAKE), block(0.1), Read::End, block(WAKE)];
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[0], Event::Wake { wake_check_ms: None, .. }));
        assert!(matches!(&events[1], Event::Delivered { text, .. } if text == "run it."));
        assert_eq!(events.len(), 2);
        assert_eq!(log.borrow().heard, [3200]);
    }

    #[test]
    fn stop_flag_returns_and_muted_audio_never_wakes() {
        let cfg = config();
        cfg.stop.store(true, Ordering::Relaxed);
        let (events, log) = run(Setup { cfg, ..Setup::default() }, vec![block(WAKE)]);
        assert!(events.is_empty());
        assert!(log.borrow().heard.is_empty());

        let cfg = config();
        cfg.muted.store(true, Ordering::Relaxed);
        let setup = Setup { cfg, replies: vec!["hey jarvis", "hey jarvis run it"], ..Setup::default() };
        let (events, log) = run(setup, vec![block(WAKE), block(WAKE)]);
        assert!(events.is_empty());
        assert!(log.borrow().heard.is_empty());
    }

    #[test]
    fn stop_aborts_the_voice_target() {
        let setup = Setup { replies: vec!["hey jarvis", "Hey Jarvis, stop."], ..Setup::default() };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Stopped { target } if target == "proj"));
        let log = log.borrow();
        assert_eq!(log.aborted, ["proj"]);
        assert!(log.sent.is_empty());
        assert_eq!(log.tones, ["Wake", "Cancel"]);
        assert_eq!(log.entries[0].kind, "stop");
        assert_eq!(log.entries[0].target.as_deref(), Some("proj"));
    }

    #[test]
    fn tell_sends_to_the_named_session_and_makes_it_the_target() {
        let (alpha, mut alpha_status) = session("alpha");
        alpha_status.last_active = 2;
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec![
                // No comma: the router names "ops"; the longest matching name is "ops bot".
                "Hey Jarvis, tell ops bot run the tests.",
                "Hey Jarvis, and the docs.",
                "Hey Jarvis, tell ops, check the logs.",
                // No such session: the whole text is a prompt to the voice target.
                "Hey Jarvis, tell zulu do it.",
            ],
            sessions: vec![(alpha, alpha_status), session("ops"), session("ops-bot")],
            ..Setup::default()
        };
        let reads = vec![
            block(WAKE),
            block(0.0),
            block(WAKE),
            block(0.0),
            block(WAKE),
            block(0.0),
            block(WAKE),
        ];
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[1], Event::Delivered { target, text, .. } if target == "ops-bot" && text == "run the tests."));
        assert!(matches!(&events[3], Event::Delivered { target, .. } if target == "ops-bot"));
        assert!(matches!(&events[5], Event::Delivered { target, .. } if target == "ops"));
        assert!(matches!(&events[7], Event::Delivered { target, .. } if target == "ops"));
        let log = log.borrow();
        assert_eq!(
            log.sent,
            sent(&[
                ("ops-bot", "(voice) run the tests."),
                ("ops-bot", "(voice) and the docs."),
                ("ops", "(voice) check the logs."),
                ("ops", "(voice) tell zulu do it."),
            ])
        );
        assert_eq!(kinds_of(&log), ["tell", "prompt", "tell", "prompt"]);
        assert!(log.spoken.is_empty());
    }

    #[test]
    fn find_named_prefers_the_longest_name() {
        let live = vec![session("ops"), session("ops-bot")];
        let (s, rest) = find_named(&live, "ops", "bot run the tests.").unwrap();
        assert_eq!((s.folder.as_str(), rest.as_str()), ("ops-bot", "run the tests."));
        let (s, rest) = find_named(&live, "ops", "run the tests.").unwrap();
        assert_eq!((s.folder.as_str(), rest.as_str()), ("ops", "run the tests."));
        // A longer name that leaves nothing to send isn't used.
        assert_eq!(find_named(&live, "ops", "bot.").unwrap().0.folder, "ops");
        // A longer, fuzzier name for the same session doesn't eat the command.
        let only = vec![session("ops-bot")];
        let (s, rest) = find_named(&only, "ops", "bot run the tests.").unwrap();
        assert_eq!((s.folder.as_str(), rest.as_str()), ("ops-bot", "run the tests."));
        let (s, rest) = find_named(&only, "ops", "bot to run the tests.").unwrap();
        assert_eq!((s.folder.as_str(), rest.as_str()), ("ops-bot", "run the tests."));
        assert!(find_named(&live, "zulu", "do it").is_none());
        assert_eq!(tell_text("Hey Jarvis, Tell zulu do it.", "zulu", "do it."), "Tell zulu do it.");
        assert_eq!(tell_text("", "zulu", "do it."), "tell zulu do it.");
    }

    #[test]
    fn switch_to_changes_the_target() {
        let (alpha, mut alpha_status) = session("alpha");
        alpha_status.last_active = 2;
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, switch to beta.", "Hey Jarvis, run it."],
            sessions: vec![(alpha, alpha_status), session("beta")],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0), block(WAKE)]);
        assert!(matches!(&events[1], Event::Switched { target } if target == "beta"));
        let log = log.borrow();
        assert_eq!(log.spoken, ["Switched to beta"]);
        assert_eq!(log.sent, sent(&[("beta", "(voice) run it.")]));
        assert_eq!(kinds_of(&log), ["switch", "prompt"]);
    }

    fn wake_check_off() -> Config {
        let mut cfg = config();
        cfg.wake_check = false;
        cfg
    }

    fn kinds_of(log: &Log) -> Vec<String> {
        log.entries.iter().map(|e| e.kind.clone()).collect()
    }

    #[test]
    fn terminal_run_runs_after_a_spoken_yes() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, terminal run cargo test", "Yes."],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(matches!(&events[1], Event::Confirming { question } if question == "Run cargo test?"));
        assert!(matches!(&events[2], Event::Terminal { block, action } if block == "pwsh" && action == "run \"cargo test\""));
        let log = log.borrow();
        assert_eq!(log.spoken, ["Run cargo test?"]);
        assert_eq!(log.tones, ["Wake", "Question", "Sent"]);
        assert_eq!(log.tern, ["b1 Run(\"cargo test\")"]);
        assert_eq!(log.transcribing, 2);
        // The reply is transcribed alone: one block.
        assert_eq!(log.heard[1], 1600);
        assert_eq!(log.entries[0].kind, "terminal");
        assert_eq!(log.entries[0].result.as_deref(), Some("done"));
    }

    #[test]
    fn terminal_run_without_a_yes_is_cancelled() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, terminal run cargo test", "No."],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(matches!(&events[2], Event::Declined { .. }));
        let log = log.borrow();
        assert!(log.tern.is_empty());
        assert_eq!(log.tones, ["Wake", "Question", "Cancel"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("declined"));
    }

    #[test]
    fn terminal_press_runs_at_once_and_omp_blocks_are_never_used() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, terminal press control c"],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Terminal { .. }));
        assert_eq!(log.borrow().tern, ["b1 Press([\"ctrl+c\"])"]);
        assert_eq!(log.borrow().tones, ["Wake", "Sent"]);

        let omp_block = Block { is_omp: true, program: "omp".into(), title: "omp".into(), ..shell() };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, terminal press control c"],
            blocks: vec![omp_block],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Notice { .. }));
        let log = log.borrow();
        assert!(log.tern.is_empty());
        assert_eq!(log.spoken, ["Which terminal?"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("noBlock"));
    }

    #[test]
    fn tab_shows_that_tab_even_when_omp_runs_in_it() {
        let omp_tab = Block {
            id: "b2".into(),
            is_omp: true,
            focused: false,
            tab: Some(2),
            ..shell()
        };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, tab two.", "Hey Jarvis, tab 5."],
            blocks: vec![shell(), omp_tab],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0), block(WAKE)]);
        assert!(matches!(&events[1], Event::Terminal { block, .. } if block == "tab 2"));
        let log = log.borrow();
        // Shown, never typed into; no "yes" asked for.
        assert_eq!(log.tern, ["b2 ShowTab(2)"]);
        assert_eq!(log.tones, ["Wake", "Sent", "Wake", "Error"]);
        assert_eq!(log.spoken, ["No tab 5"]);
        let results: Vec<_> = log.entries.iter().map(|e| e.result.as_deref()).collect();
        assert_eq!(results, [Some("shown"), Some("noTab")]);
    }

    #[test]
    fn scroll_moves_the_tab_showing_even_when_omp_runs_in_it() {
        let omp_tab = Block { id: "b2".into(), is_omp: true, tab: Some(2), ..shell() };
        let other = Block { focused: false, ..shell() };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, scroll up.", "Hey Jarvis, scroll down 3 lines."],
            blocks: vec![other, omp_tab],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0), block(WAKE)]);
        assert!(matches!(&events[1], Event::Terminal { block, action } if block == "tab 2" && action == "scroll up"));
        assert!(matches!(events.last(), Some(Event::Terminal { action, .. }) if action == "scroll down 3 lines"));
        let log = log.borrow();
        // Only the view moves: no "yes", nothing typed.
        assert_eq!(log.tern, ["b2 Scroll(PageUp)", "b2 Scroll(Lines(-3))"]);
        assert_eq!(log.tones, ["Wake", "Sent", "Wake", "Sent"]);
        let results: Vec<_> = log.entries.iter().map(|e| e.result.as_deref()).collect();
        assert_eq!(results, [Some("scrolled"), Some("scrolled")]);
    }

    #[test]
    fn the_interpreters_scroll_shows_the_tab_it_names_first() {
        let omp_tab = Block { id: "b2".into(), is_omp: true, focused: false, tab: Some(2), ..shell() };
        let setup = Setup {
            blocks: vec![shell(), omp_tab],
            ..interpreted(
                vec!["Hey Jarvis, scroll the build tab up five lines, then the shell to the bottom."],
                vec![
                    tool_call("scroll", json!({ "tab": 2, "direction": "up", "lines": 5 })),
                    tool_call("scroll", json!({ "direction": "bottom" })),
                    tool_call("scroll", json!({ "direction": "sideways" })),
                    says("Scrolled."),
                ],
            )
        };
        let (_, log) = run(setup, vec![block(WAKE), block(0.1)]);
        let log = log.borrow();
        // Without a tab: the one showing (the fake's focus doesn't follow `tab 2`).
        assert_eq!(log.tern, ["b2 ShowTab(2)", "b2 Scroll(Lines(5))", "b1 Scroll(Bottom)"]);
        assert_eq!(log.results.last().map(String::as_str), Some("scroll error: The direction is up, down, top or bottom, not sideways."));
    }

    #[test]
    fn open_dialogs_are_answered_first() {
        let pending = Pending { ask: Some(ask()), ..Pending::default() };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, option two."],
            sessions: vec![with_pending("proj", pending.clone())],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Answered { target, .. } if target == "proj"));
        {
            let log = log.borrow();
            assert_eq!(log.answers, ["proj ask c1 q1=SQLite"]);
            assert!(log.sent.is_empty());
            assert_eq!(log.tones, ["Wake", "Sent"]);
            assert_eq!(kinds_of(&log), ["answer"]);
        }

        // Closed in the meantime.
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, option two."],
            sessions: vec![with_pending("proj", pending.clone())],
            still_open: false,
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Error { message, .. } if message == CLOSED));
        assert_eq!(log.borrow().tones, ["Wake", "Error"]);
        assert_eq!(log.borrow().spoken, [CLOSED]);

        // Answering by voice turned off: a prompt.
        let mut cfg = wake_check_off();
        cfg.answer_dialogs = false;
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, option two."],
            sessions: vec![with_pending("proj", pending)],
            ..Setup::default()
        };
        let (_, log) = run(setup, vec![block(WAKE)]);
        assert!(log.borrow().answers.is_empty());
        assert_eq!(log.borrow().sent, sent(&[("proj", "(voice) option two.")]));
    }

    #[test]
    fn plan_reviews_and_approvals() {
        let plan = Pending {
            plan_review: Some(PendingPlan { review_id: "r1".into(), title: None }),
            ..Pending::default()
        };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, approve the plan."],
            sessions: vec![with_pending("proj", plan)],
            ..Setup::default()
        };
        let (_, log) = run(setup, vec![block(WAKE)]);
        assert_eq!(log.borrow().answers, ["proj plan r1 execute None"]);

        // "compact" with a plan review open is the plan's choice, not a compaction.
        let plan = Pending { plan_review: Some(PendingPlan { review_id: "r1".into(), title: None }), ..Pending::default() };
        let setup = Setup { cfg: wake_check_off(), replies: vec!["Hey Jarvis, compact."], sessions: vec![with_pending("proj", plan)], ..Setup::default() };
        let (_, log) = run(setup, vec![block(WAKE)]);
        assert_eq!(log.borrow().answers, ["proj plan r1 compact None"]);
        assert!(log.borrow().omp.is_empty());
    }

    fn approval_setup(said: Vec<&'static str>, fails: Vec<(&'static str, Fail)>) -> (Setup, Vec<Read>) {
        let approvals = Pending {
            approvals: vec![PendingApproval { tool_call_id: "t1".into(), tool_name: "bash".into() }],
            ..Pending::default()
        };
        let reads = said.iter().flat_map(|_| [block(WAKE), block(0.0)]).collect();
        let setup = Setup {
            cfg: wake_check_off(),
            replies: said,
            sessions: vec![with_pending("proj", approvals)],
            omp: FakeOmp { fails, ..FakeOmp::default() },
            ..Setup::default()
        };
        (setup, reads)
    }

    #[test]
    fn approvals_are_answered_in_their_dialog() {
        // "approve it" approves the waiting call once; "deny" denies it there.
        let (setup, reads) = approval_setup(vec!["Hey Jarvis, approve it.", "Hey Jarvis, deny."], Vec::new());
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[1], Event::Answered { target, text } if target == "proj" && text == "approve it."), "{events:?}");
        assert!(matches!(&events[3], Event::Denied { reason, .. } if reason == DEFAULT_DENY));
        {
            let log = log.borrow();
            assert_eq!(log.omp, ["proj approval t1 approve", "proj approval t1 deny"]);
            assert!(log.sent.is_empty());
            assert_eq!(log.tones, ["Wake", "Sent", "Wake", "Sent"]);
            assert_eq!(kinds_of(&log), ["answer", "denied"]);
            let results: Vec<_> = log.entries.iter().map(|e| e.result.clone().unwrap_or_default()).collect();
            assert_eq!(results, ["approved", "denied"]);
        }

        // A reason goes to the model: every approval is denied by a steer prompt, as before.
        let (setup, reads) = approval_setup(vec!["Hey Jarvis, deny, use the tests instead."], Vec::new());
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[1], Event::Denied { reason, .. } if reason == "use the tests instead."));
        assert_eq!(log.borrow().sent, sent(&[("proj", "deny: use the tests instead.")]));
        assert_eq!(log.borrow().modes, ["steer"]);
        assert!(log.borrow().omp.is_empty());

        // Several open, or a bridge from before voice approvals: "deny" falls back to the steer.
        for fail in [Fail::Refused(409, "more than one approval is open; answer them on the keyboard"), Fail::TooOld] {
            let (setup, reads) = approval_setup(vec!["Hey Jarvis, deny it."], vec![("approval", fail)]);
            let (_, log) = run(setup, reads);
            assert_eq!(log.borrow().sent, sent(&[("proj", "deny: denied by voice")]));
            assert_eq!(log.borrow().entries[0].result.as_deref(), Some("steer"));
        }

        // Closed meanwhile: said, nothing steered.
        let (setup, reads) = approval_setup(vec!["Hey Jarvis, deny.", "Hey Jarvis, allow it."], vec![
            ("approval", Fail::Refused(409, "that approval is not open")),
            ("approval", Fail::Refused(409, "that approval is not open")),
        ]);
        let (_, log) = run(setup, reads);
        assert_eq!(log.borrow().spoken, [APPROVAL_CLOSED, APPROVAL_CLOSED]);
        assert!(log.borrow().sent.is_empty());

        // "approve" can't choose among several, and an old bridge says to restart.
        let (setup, reads) = approval_setup(vec!["Hey Jarvis, approve.", "Hey Jarvis, approve."], vec![
            ("approval", Fail::Refused(409, "more than one approval is open; answer them on the keyboard")),
            ("approval", Fail::TooOld),
        ]);
        let (_, log) = run(setup, reads);
        assert_eq!(
            log.borrow().spoken,
            ["proj: more than one approval is open; answer them on the keyboard", "Restart that omp session to approve by voice"]
        );
        let results: Vec<_> = log.borrow().entries.iter().map(|e| e.result.clone().unwrap_or_default()).collect();
        assert_eq!(results, ["refused", "bridgeTooOld"]);

        // A yes, or "approve" with more words, is only told how; a dry run approves nothing.
        let (setup, reads) = approval_setup(vec!["Hey Jarvis, yes.", "Hey Jarvis, approve the npm install."], Vec::new());
        let (_, log) = run(setup, reads);
        assert_eq!(log.borrow().spoken, [APPROVE_HOW, APPROVE_HOW]);
        assert!(log.borrow().omp.is_empty());
        let (mut setup, reads) = approval_setup(vec!["Hey Jarvis, approve it.", "Hey Jarvis, deny."], Vec::new());
        setup.cfg.dry_run = true;
        let (_, log) = run(setup, reads);
        assert!(log.borrow().omp.is_empty() && log.borrow().sent.is_empty());
        let results: Vec<_> = log.borrow().entries.iter().map(|e| e.result.clone().unwrap_or_default()).collect();
        assert_eq!(results, ["dryRun", "dryRun"]);
    }

    /// `said` one after another with the wake word, to proj with this fake bridge.
    fn omp_setup(said: Vec<&'static str>, omp: FakeOmp) -> (Setup, Vec<Read>) {
        let reads = said.iter().flat_map(|_| [block(WAKE), block(0.0)]).collect();
        (Setup { cfg: wake_check_off(), replies: said, omp, ..Setup::default() }, reads)
    }

    fn results(log: &Log) -> Vec<String> {
        log.entries.iter().map(|e| e.result.clone().unwrap_or_default()).collect()
    }

    #[test]
    fn session_controls_act_where_the_model_phrases_do_and_say_the_result() {
        let state = SessionState {
            context: Some(omp::ContextUsage { tokens: 90_000, window: 200_000, percent: 45.0 }),
            cost: Some(1.234),
            modes: Some(Modes::default()),
            fast: Some(false),
            jobs: vec![
                omp::Job { id: "1".into(), label: "cargo test".into(), status: "running".into() },
                omp::Job { id: "2".into(), label: "lint".into(), status: "completed".into() },
            ],
            ..SessionState::default()
        };
        let said = vec![
            "Hey Jarvis, compact.",
            "Hey Jarvis, plan mode.",
            "Hey Jarvis, exit plan mode.",
            "Hey Jarvis, rename the session to Parser Fix.",
            "Hey Jarvis, fast mode on.",
            "Hey Jarvis, expand tool output.",
            "Hey Jarvis, start a loop: run the tests.",
            "Hey Jarvis, stop the loop.",
            "Hey Jarvis, compact focusing on the parser.",
            "Hey Jarvis, how full is the context?",
            "Hey Jarvis, what has it cost?",
            "Hey Jarvis, any background jobs?",
            "Hey Jarvis, what's the goal?",
        ];
        let (setup, reads) = omp_setup(said, FakeOmp { state, ..FakeOmp::default() });
        let (_, log) = run(setup, reads);
        let log = log.borrow();
        assert_eq!(
            log.spoken,
            [
                "proj: compacting",
                "proj: plan mode is on",
                "proj: plan mode is off",
                "proj: renamed to Parser Fix",
                "proj: fast mode is on",
                "proj: tool output expanded",
                "proj: the loop is on",
                "proj: the loop is off",
                "proj: compacting",
                "proj: context 45% full, 90 thousand of 200 thousand tokens",
                "proj: $1.23 so far",
                "proj: 1 background job running: cargo test",
                "proj: no goal",
            ]
        );
        assert_eq!(
            log.omp,
            [
                "proj compact None",
                r#"proj mode {"mode":"plan","action":"enter"}"#,
                r#"proj mode {"mode":"plan","action":"exit"}"#,
                r#"proj session {"name":"Parser Fix"}"#,
                r#"proj session {"fast":true}"#,
                r#"proj session {"toolsExpanded":true}"#,
                r#"proj mode {"mode":"loop","action":"enter","prompt":"run the tests."}"#,
                r#"proj mode {"mode":"loop","action":"exit"}"#,
                r#"proj compact Some("the parser.")"#,
            ]
        );
        assert!(log.sent.is_empty());
        assert!(log.entries.iter().all(|e| e.kind == "session" && e.target.as_deref() == Some("proj")));
        assert_eq!(results(&log), [vec!["done"; 9], vec!["read"; 4]].concat());
        assert_eq!(log.entries[3].text.as_deref(), Some("rename the session to Parser Fix"));
        // Changes get the sent tone; readings only the voice.
        assert_eq!(log.tones.iter().filter(|t| *t == "Sent").count(), 9);
    }

    #[test]
    fn refusals_old_bridges_and_no_session_are_said() {
        let fails = vec![
            ("compact", Fail::Refused(409, "omp is working; compact once it is idle")),
            ("mode", Fail::Refused(409, "Exit plan mode first.")),
            ("compact", Fail::TooOld),
            ("state", Fail::TooOld),
            ("session", Fail::Refused(422, "this model has no fast mode")),
        ];
        let said = vec![
            "Hey Jarvis, compact.",
            "Hey Jarvis, vibe mode.",
            "Hey Jarvis, compact it.",
            "Hey Jarvis, context usage.",
            "Hey Jarvis, turn on fast mode.",
        ];
        let (setup, reads) = omp_setup(said, FakeOmp { fails, ..FakeOmp::default() });
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[5], Event::Error { target: Some(t), message } if t == "proj" && message == "Restart that omp session to compact it by voice"));
        let log = log.borrow();
        assert_eq!(
            log.spoken,
            [
                "proj: omp is working; compact once it is idle",
                "proj: Exit plan mode first.",
                "Restart that omp session to compact it by voice",
                "Restart that omp session to hear that",
                "proj: this model has no fast mode",
            ]
        );
        assert_eq!(log.tones, ["Wake", "Cancel", "Wake", "Cancel", "Wake", "Error", "Wake", "Error", "Wake", "Cancel"]);
        assert_eq!(results(&log), ["refused", "refused", "bridgeTooOld", "bridgeTooOld", "refused"]);

        // No omp session: nothing to act on.
        let (mut setup, reads) = omp_setup(vec!["Hey Jarvis, plan mode."], FakeOmp::default());
        setup.sessions = Vec::new();
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[1], Event::NoTarget { text } if text == "enter plan mode"));
        assert!(log.borrow().omp.is_empty());
    }

    #[test]
    fn quitting_and_goals_wait_for_a_spoken_yes() {
        let goal = r#"proj mode {"mode":"goal","action":"enter","objective":"green CI."}"#;
        let drop = r#"proj mode {"mode":"goal","action":"drop"}"#;
        for (said, question, call, line) in [
            ("Hey Jarvis, quit the session.", "Quit proj?", "proj quit", "proj: quitting"),
            ("Hey Jarvis, set the goal to green CI.", "Set the goal in proj to green CI?", goal, "proj: the goal is on: green CI."),
            ("Hey Jarvis, drop the goal.", "Drop the goal in proj?", drop, "proj: no goal"),
        ] {
            for yes in [true, false] {
                let reply = if yes { "Yes." } else { "No." };
                let setup = Setup { cfg: wake_check_off(), replies: vec![said, reply], ..Setup::default() };
                let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
                assert!(matches!(&events[1], Event::Confirming { question: q } if q == question), "{events:?}");
                let log = log.borrow();
                assert_eq!(log.omp, if yes { vec![call] } else { Vec::<&str>::new() }, "{said} {reply}");
                assert_eq!(log.spoken, if yes { vec![question, line] } else { vec![question] });
                assert_eq!(results(&log), [if yes { "done" } else { "declined" }]);
                assert_eq!(kinds_of(&log), ["session"]);
            }
        }
    }

    #[test]
    fn a_dry_run_changes_nothing_and_says_what_it_would_have_done() {
        let state = SessionState { context: Some(omp::ContextUsage { tokens: 950, window: 1_000_000, percent: 0.1 }), ..SessionState::default() };
        let said = vec![
            "Hey Jarvis, compact.",
            "Hey Jarvis, rename the session to X.",
            "Hey Jarvis, in the text box: hello.",
            "Hey Jarvis, slash context.",
            "Hey Jarvis, side question: what is two plus two?",
            "Hey Jarvis, how full is the context?",
        ];
        let omp = FakeOmp { state, commands: commands(), ..FakeOmp::default() };
        let (mut setup, reads) = omp_setup(said, omp);
        setup.cfg.dry_run = true;
        let (events, log) = run(setup, reads);
        let notices: Vec<&str> = events.iter().filter_map(|e| match e { Event::Notice { text } => Some(text.as_str()), _ => None }).collect();
        assert_eq!(
            notices,
            [
                "proj: Dry run: nothing was done. (compact)",
                "proj: Dry run: nothing was done. (rename the session to X)",
                "proj: Dry run: nothing was done. (in the text box: hello.)",
                "proj: Dry run: nothing was done. (/context)",
                "proj: Dry run: nothing was done. (side question: what is two plus two?)",
                // Reading changes nothing: it is done.
                "proj: context 0% full, 950 of 1 million tokens",
            ]
        );
        let log = log.borrow();
        assert!(log.omp.is_empty());
        assert_eq!(results(&log), ["dryRun", "dryRun", "dryRun", "dryRun", "dryRun", "read"]);
    }

    fn command(name: &str, aliases: &[&str]) -> omp::Command {
        omp::Command { name: name.into(), source: "builtin".into(), aliases: aliases.iter().map(|a| a.to_string()).collect(), ..omp::Command::default() }
    }

    fn commands() -> Vec<omp::Command> {
        vec![
            command("context", &[]),
            command("model", &["models"]),
            command("skill:review", &[]),
            command("new", &["clear"]),
            command("compact", &[]),
            command("plan-mode", &[]),
        ]
    }

    #[test]
    fn slash_commands_are_matched_against_the_sessions_commands() {
        let said = vec![
            "Hey Jarvis, slash context.",
            "Hey Jarvis, slash command skill colon review this file.",
            "Hey Jarvis, run slash models opus",
            "Hey Jarvis, slash contexts",
            "Hey Jarvis, slash plan mode",
            "Hey Jarvis, slash flibber jabber.",
        ];
        let (setup, reads) = omp_setup(said, FakeOmp { commands: commands(), ..FakeOmp::default() });
        let (_, log) = run(setup, reads);
        let log = log.borrow();
        assert_eq!(
            log.omp,
            [
                "proj command /context",
                "proj command /skill:review this file.",
                "proj command /model opus",
                "proj command /context",
                "proj command /plan-mode",
            ]
        );
        assert_eq!(log.spoken[0], "proj: ran /context");
        assert_eq!(log.spoken[5], "proj has no command flibber jabber");
        assert_eq!(kinds_of(&log), ["slash"; 6]);
        assert_eq!(results(&log), ["done", "done", "done", "done", "done", "unknown"]);
        assert_eq!(log.entries[1].text.as_deref(), Some("/skill:review this file."));

        // One that wipes the session waits for a yes (an alias counts).
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, slash clear.", "Yes."],
            omp: FakeOmp { commands: commands(), ..FakeOmp::default() },
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(matches!(&events[1], Event::Confirming { question } if question == "Run /new in proj?"), "{events:?}");
        assert_eq!(log.borrow().omp, ["proj command /new"]);

        // An old bridge says to restart; a draft in the text box is left alone.
        let fails = vec![("commands", Fail::TooOld), ("command", Fail::Refused(409, "the input box isn't empty"))];
        let (setup, reads) = omp_setup(vec!["Hey Jarvis, slash compact.", "Hey Jarvis, slash compact."], FakeOmp { commands: commands(), fails, ..FakeOmp::default() });
        let (_, log) = run(setup, reads);
        assert_eq!(
            log.borrow().spoken,
            ["Restart that omp session to run its commands by voice", "proj: the text box isn't empty; send or clear it first"]
        );
        assert_eq!(results(&log.borrow()), ["bridgeTooOld", "refused"]);
    }

    #[test]
    fn find_command_takes_the_most_words_that_name_one() {
        let all = commands();
        let found = |said: &str| find_command(said, &all).map(|(c, used)| (c.name.as_str(), used));
        assert_eq!(found("context"), Some(("context", 1)));
        assert_eq!(found("plan mode now"), Some(("plan-mode", 2)));
        assert_eq!(found("skill colon review it"), Some(("skill:review", 3)));
        assert_eq!(found("models opus"), Some(("model", 1)));
        assert_eq!(found("compact focus on tests"), Some(("compact", 1)));
        assert_eq!(found("contexts"), Some(("context", 1)));
        // "slash, rename" heard as "slash slash rename": the repeat is dropped.
        assert_eq!(found("slash context now"), Some(("context", 2)));
        assert_eq!(found("zebra"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn the_text_box_is_set_read_sent_and_cleared() {
        let said = vec![
            "Hey Jarvis, in the text box: fix the login bug.",
            "Hey Jarvis, add and the signup page to the text box.",
            "Hey Jarvis, read the text box.",
            "Hey Jarvis, send the text box.",
            "Hey Jarvis, send what's in the text box.",
            "Hey Jarvis, read the text box.",
            "Hey Jarvis, clear the text box.",
        ];
        let (mut setup, reads) = omp_setup(said, FakeOmp::default());
        setup.cfg = no_echo_guard();
        setup.read_len = Duration::from_secs(1);
        let (_, log) = run(setup, reads);
        let log = log.borrow();
        assert_eq!(
            log.omp,
            [
                r#"proj composer Set("fix the login bug.")"#,
                r#"proj composer Append(" and the signup page")"#,
                "proj composer Send",
                "proj composer Send",
                "proj composer Clear",
            ]
        );
        assert_eq!(log.read, [("proj: fix the login bug. and the signup page".to_string(), 1500)]);
        assert_eq!(
            log.spoken,
            [
                "proj: text box set",
                "proj: added to the text box",
                "proj: sent the text box",
                "proj: the text box is empty",
                "proj: the text box is empty",
                "proj: text box cleared",
            ]
        );
        assert_eq!(kinds_of(&log), ["composer"; 7]);
        assert_eq!(results(&log), ["done", "done", "read", "done", "refused", "read", "done"]);

        // Clearing several lines waits for a yes.
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, clear the text box.", "No."],
            omp: FakeOmp { composer: Composer { text: "line one\nline two".into(), images: 0 }, ..FakeOmp::default() },
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(matches!(&events[1], Event::Confirming { question } if question == "Clear the text box in proj? It has 2 lines."));
        assert!(log.borrow().omp.is_empty());
        assert_eq!(results(&log.borrow()), ["declined"]);
    }

    #[test]
    fn a_side_question_is_answered_off_the_listening_thread_and_read_aloud() {
        let said = vec!["Hey Jarvis, side question: what is two plus two?", "Hey Jarvis, by the way, what about a long one?"];
        let (mut setup, reads) = omp_setup(said, FakeOmp { side_reply: "4".into(), ..FakeOmp::default() });
        setup.cfg = no_echo_guard();
        setup.read_len = Duration::from_secs(1);
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[1], Event::Notice { text } if text == "asked proj a side question; the answer is read when it comes"));
        assert!(matches!(&events[2], Event::Notice { text } if text == "reading the side answer from proj"), "{events:?}");
        {
            let log = log.borrow();
            assert_eq!(log.omp, ["proj btw what is two plus two?", "proj btw what about a long one?"]);
            assert_eq!(log.read[0], ("proj: 4".to_string(), 1500));
            assert!(log.sent.is_empty());
            assert_eq!(kinds_of(&log), ["session", "session"]);
            assert_eq!(log.entries[0].text.as_deref(), Some("side question: what is two plus two?"));
            assert_eq!(results(&log), ["read", "read"]);
        }

        // An old bridge says to restart; a long answer is summarized like "read that".
        let (mut setup, reads) = omp_setup(
            vec!["Hey Jarvis, side question: and now?", "Hey Jarvis, quick question: should we ship?"],
            FakeOmp { side_reply: long_reply(), fails: vec![("btw", Fail::TooOld)], ..FakeOmp::default() },
        );
        setup.cfg = no_echo_guard();
        setup.read_len = Duration::from_secs(1);
        let (_, log) = run(setup, reads);
        let log = log.borrow();
        assert_eq!(log.spoken, ["Restart that omp session to ask it side questions"]);
        assert_eq!(log.read[0].0, "proj: I fixed the parser. Should I ship it? Say read it all for the whole reply.");
        assert_eq!(results(&log), ["bridgeTooOld", "read"]);
    }

    #[test]
    fn spoken_numbers_and_lines() {
        assert_eq!(spoken_tokens(950), "950");
        assert_eq!(spoken_tokens(10_644), "11 thousand");
        assert_eq!(spoken_tokens(200_000), "200 thousand");
        assert_eq!(spoken_tokens(1_000_000), "1 million");
        assert_eq!(spoken_tokens(1_480_000), "1.5 million");
        let modes = Modes { goal: ModeStatus::Paused, objective: Some("ship it".into()), ..Modes::default() };
        assert_eq!(mode_line("proj", Mode::Goal, &modes), "proj: the goal is paused: ship it");
        assert_eq!(mode_line("proj", Mode::Vibe, &modes), "proj: vibe mode is off");
        let none = SessionState::default();
        assert_eq!(context_line("proj", &none), "proj: the context use isn't known yet");
        assert_eq!(cost_line("proj", &none), "proj: the cost isn't known");
        assert_eq!(jobs_line("proj", &none), "proj: no background jobs running");
    }

    fn turn_end(folder: &str) -> BridgeEvent {
        BridgeEvent::TurnEnd { session_id: format!("id-{folder}"), folder: folder.into() }
    }

    #[test]
    fn done_sound_only_after_a_voice_prompt() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, run it."],
            sessions: vec![session("proj")],
            events: vec![
                // Before any voice prompt: silent.
                (0, turn_end("proj")),
                // After the prompt: the done sound, once.
                (1, turn_end("proj")),
                (1, turn_end("proj")),
            ],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0), block(0.0)]);
        assert!(matches!(&events[1], Event::Delivered { .. }));
        assert!(matches!(&events[2], Event::RunDone { target } if target == "proj"));
        assert_eq!(events.len(), 3);
        assert_eq!(log.borrow().tones, ["Wake", "Sent", "Done"]);

        let mut cfg = wake_check_off();
        cfg.done_sound = false;
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, run it."],
            events: vec![(1, turn_end("proj"))],
            ..Setup::default()
        };
        let (_, log) = run(setup, vec![block(WAKE), block(0.0)]);
        assert_eq!(log.borrow().tones, ["Wake", "Sent"]);
    }

    #[test]
    fn questions_are_announced() {
        let setup = Setup {
            events: vec![
                (0, BridgeEvent::AskOpen { session_id: "id-proj".into(), folder: "proj".into(), ask: ask() }),
                (
                    0,
                    BridgeEvent::PlanReviewOpen {
                        session_id: "id-proj".into(),
                        folder: "proj".into(),
                        review: PendingPlan::default(),
                    },
                ),
            ],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(0.0)]);
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        assert_eq!(log.tones, ["Question", "Question"]);
        assert_eq!(
            log.spoken,
            ["proj asks: Which database? Options: Postgres, SQLite", "proj has a plan to review"]
        );
    }

    #[test]
    fn with_voice_only_sessions_used_by_voice_have_their_questions_read() {
        let open = |folder: &str| BridgeEvent::AskOpen { session_id: format!("id-{folder}"), folder: folder.into(), ask: ask() };
        let voice = || {
            let mut cfg = wake_check_off();
            cfg.announce_questions = AnnounceQuestions::Voice;
            cfg
        };
        let read = "proj asks: Which database? Options: Postgres, SQLite";

        // Worked on at the keyboard: the question tone only, nothing read, no answer window.
        let plan = BridgeEvent::PlanReviewOpen { session_id: "id-proj".into(), folder: "proj".into(), review: PendingPlan::default() };
        let setup = Setup { cfg: voice(), events: vec![(0, open("proj")), (0, plan)], ..Setup::default() };
        let (events, log) = run(setup, vec![block(0.0)]);
        assert!(matches!(&events[..], [Event::Question { .. }, Event::Question { .. }]), "{events:?}");
        assert_eq!(log.borrow().tones, ["Question", "Question"]);
        assert!(log.borrow().spoken.is_empty());

        // After a voice prompt to proj its question is read; beta, untouched by voice, only
        // gets the tone.
        let setup = Setup {
            cfg: voice(),
            replies: vec!["Hey Jarvis, run it."],
            events: vec![(1, open("beta")), (1, open("proj"))],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0)]);
        let asked: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::Question { target, .. } => Some(target.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(asked, ["beta", "proj"]);
        assert_eq!(log.borrow().tones, ["Wake", "Sent", "Question", "Question"]);
        assert_eq!(log.borrow().spoken, [read]);

        // Answered by voice after the tone: its next question is read.
        let pending = Pending { ask: Some(ask()), ..Pending::default() };
        let setup = Setup {
            cfg: voice(),
            replies: vec!["Hey Jarvis, Postgres."],
            sessions: vec![with_pending("proj", pending)],
            events: vec![(0, open("proj"))],
            // Its next question arrives while the answer is being handled.
            on_lookup: vec![open("proj")],
            ..Setup::default()
        };
        let (_, log) = run(setup, vec![block(WAKE), block(0.0)]);
        let log = log.borrow();
        assert_eq!(log.answers, ["proj ask c1 q1=Postgres"]);
        assert_eq!(log.tones, ["Question", "Wake", "Sent", "Question"]);
        assert_eq!(log.spoken, [read]);
    }

    #[test]
    fn read_that_speaks_the_last_reply_even_in_a_dry_run() {
        for dry_run in [false, true] {
            let mut cfg = wake_check_off();
            cfg.dry_run = dry_run;
            cfg.read_max_chars = 500;
            let setup = Setup {
                cfg,
                replies: vec!["Hey Jarvis, read that."],
                last: Some("The tests pass.".into()),
                read_len: Duration::from_millis(5),
                ..Setup::default()
            };
            let (events, log) = run(setup, vec![block(WAKE)]);
            assert!(matches!(&events[1], Event::Notice { .. }));
            assert_eq!(events.len(), 2);
            let log = log.borrow();
            assert_eq!(log.read, [("The tests pass.".to_string(), 500)]);
            assert!(log.sent.is_empty());
            assert_eq!(log.tones, ["Wake"]);
            assert_eq!(kinds_of(&log), ["read"]);
            assert_eq!(log.entries[0].target.as_deref(), Some("proj"));
            assert_eq!(log.entries[0].result.as_deref(), Some("read"));
        }
    }

    #[test]
    fn read_that_without_a_reply_or_a_session() {
        let setup = Setup { cfg: wake_check_off(), replies: vec!["Hey Jarvis, read that."], ..Setup::default() };
        let (_, log) = run(setup, vec![block(WAKE)]);
        {
            let log = log.borrow();
            assert!(log.read.is_empty());
            assert_eq!(log.spoken, [NOTHING_TO_READ]);
            assert_eq!(kinds_of(&log), ["read"]);
            assert_eq!(log.entries[0].result.as_deref(), Some("nothing"));
        }

        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, read that."],
            sessions: Vec::new(),
            last: Some("unused".into()),
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::NoTarget { .. }));
        assert_eq!(kinds(&log), ["noTarget"]);
        assert!(log.borrow().read.is_empty());
        assert_eq!(log.borrow().tones, ["Wake", "Error"]);
    }

    #[test]
    fn send_the_suggestion_sends_it_as_shown_to_the_omp_session_on_screen() {
        let (proj, mut proj_status) = session("proj");
        proj_status.last_active = 10; // the voice target
        let beta_pane = Block {
            id: "b2".into(),
            is_omp: true,
            omp_session_file: Some("2026-11-10_id-beta.jsonl".into()),
            ..shell()
        };
        let unfocused_shell = Block { focused: false, ..shell() };
        let setup = |blocks: Vec<Block>| Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, send the suggestion."],
            sessions: vec![(proj.clone(), proj_status.clone()), session("beta")],
            blocks,
            suggestion: Some("Run the tests".into()),
            ..Setup::default()
        };

        // omp is on screen in Tern: that session gets it, without the voice tag.
        let (events, log) = run(setup(vec![unfocused_shell, beta_pane]), vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Delivered { target, text, .. } if target == "beta" && text == "Run the tests"));
        let log = log.borrow();
        assert_eq!(log.sent, sent(&[("beta", "Run the tests")]));
        assert_eq!(kinds_of(&log), ["prompt"]);
        assert_eq!(log.entries[0].text.as_deref(), Some("Run the tests"));
        drop(log);

        // A shell on screen: the voice target gets it.
        let (_, log) = run(setup(vec![shell()]), vec![block(WAKE)]);
        assert_eq!(log.borrow().sent, sent(&[("proj", "Run the tests")]));
    }

    #[test]
    fn send_the_suggestion_without_one_sends_nothing() {
        let setup = Setup { cfg: wake_check_off(), replies: vec!["Hey Jarvis, send the suggestion."], ..Setup::default() };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Notice { text } if text == NO_SUGGESTION));
        {
            let log = log.borrow();
            assert!(log.sent.is_empty());
            assert_eq!(log.tones, ["Wake", "Cancel"]);
            assert_eq!(log.spoken, [NO_SUGGESTION]);
            assert_eq!(kinds_of(&log), ["suggestion"]);
            assert_eq!(log.entries[0].result.as_deref(), Some("none"));
        }

        // A bridge from before suggestions: restart that session.
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, send the suggestion."],
            suggestion: Some("unused".into()),
            old_bridge: true,
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Error { message, .. } if message == OLD_BRIDGE));
        let log = log.borrow();
        assert!(log.sent.is_empty());
        assert_eq!(log.spoken, [OLD_BRIDGE]);
        assert_eq!(log.entries[0].result.as_deref(), Some("bridgeTooOld"));
    }

    #[test]
    fn read_that_says_why_nothing_was_spoken() {
        for speech in [true, false] {
            let mut cfg = wake_check_off();
            cfg.speech = speech;
            let setup = Setup {
                cfg,
                replies: vec!["Hey Jarvis, read that."],
                last: Some("The tests pass.".into()),
                // Nothing is spoken.
                read_len: Duration::ZERO,
                ..Setup::default()
            };
            let (events, log) = run(setup, vec![block(WAKE)]);
            let want = if speech { READ_FAILED } else { SPEECH_OFF };
            assert!(matches!(&events[1], Event::Error { target: Some(t), message } if t == "proj" && message == want));
            assert_eq!(events.len(), 2);
            let log = log.borrow();
            assert_eq!(log.read.len(), 1);
            assert_eq!(log.tones, ["Wake", "Error"]);
            assert_eq!(kinds_of(&log), ["read"]);
            assert_eq!(log.entries[0].result.as_deref(), Some(if speech { "error" } else { "speechOff" }));
        }
    }

    /// Three questions: a database (SQLite preselected), a port (8080 preselected) and a
    /// required name.
    fn three() -> PendingAsk {
        let mut a = ask();
        a.questions[0].defaults = vec!["SQLite".into()];
        a.questions.push(Question {
            id: "q2".into(),
            question: "Which port?".into(),
            options: vec!["3000".into(), "8080".into()],
            defaults: vec!["8080".into()],
            ..Question::default()
        });
        // Labelled as omp's form shows it: the colon isn't said.
        a.questions.push(Question { id: "q3".into(), question: "Your name:".into(), required: true, ..Question::default() });
        a
    }

    /// `said` one after another with the wake word, about the form `three()` open in proj
    /// (announced when `announced`).
    fn form_setup(said: Vec<&'static str>, announced: bool) -> (Setup, Vec<Read>) {
        let reads = said.iter().flat_map(|_| [block(WAKE), block(0.0)]).collect();
        let events = if announced {
            vec![(0, BridgeEvent::AskOpen { session_id: "id-proj".into(), folder: "proj".into(), ask: three() })]
        } else {
            Vec::new()
        };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: said,
            sessions: vec![with_pending("proj", Pending { ask: Some(three()), ..Pending::default() })],
            events,
            ..Setup::default()
        };
        (setup, reads)
    }

    const Q1: &str = "proj asks 3 questions. Question 1: Which database? Options: Postgres, SQLite. Recommended: SQLite.";
    const Q2: &str = "Question 2: Which port? Options: 3000, 8080. Recommended: 8080.";
    const Q3: &str = "Question 3: Your name.";

    #[test]
    fn several_questions_are_read_and_answered_one_at_a_time() {
        // An answer, a skip, the question again, then the last answer: all of them go out at once.
        let (setup, reads) = form_setup(
            vec!["Hey Jarvis, Postgres.", "Hey Jarvis, skip.", "Hey Jarvis, read the question again.", "Hey Jarvis, Sam."],
            true,
        );
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[0], Event::Question { text, .. } if text == Q1), "{events:?}");
        assert!(matches!(events.last(), Some(Event::Answered { target, .. }) if target == "proj"));
        {
            let log = log.borrow();
            assert_eq!(log.spoken, [Q1, Q2, Q3, Q3, SENT]);
            // The skipped port keeps its preselected value: it isn't sent.
            assert_eq!(log.answers, ["proj ask c1 q1=Postgres q3=\"Sam\""]);
            assert!(log.sent.is_empty());
            let results: Vec<_> = log.entries.iter().map(|e| e.result.clone().unwrap_or_default()).collect();
            assert_eq!(results, ["noted", "noted", "repeated", "answered"]);
            assert_eq!(kinds_of(&log), ["answer"; 4]);
        }

        // "use the recommendations for the rest" sends what was answered so far.
        let (setup, reads) = form_setup(vec!["Hey Jarvis, the second one.", "Hey Jarvis, use the recommendations for the rest."], true);
        let (_, log) = run(setup, reads);
        assert_eq!(log.borrow().answers, ["proj ask c1 q1=SQLite"]);
        assert_eq!(log.borrow().spoken, [Q1, Q2, SENT]);

        // A refusal is said and its question asked again; the next answer sends them all.
        let (mut setup, reads) = form_setup(
            vec!["Hey Jarvis, the recommended one.", "Hey Jarvis, use the recommendations for the rest.", "Hey Jarvis, Sam."],
            true,
        );
        setup.omp.fails = vec![("ask", Fail::Refused(400, "Your name: Required"))];
        let (events, log) = run(setup, reads);
        assert!(events.iter().any(|e| matches!(e, Event::Error { message, .. } if message == "proj: Your name: Required")));
        let log = log.borrow();
        assert_eq!(log.spoken, [Q1, Q2, "proj: Your name: Required", Q3, SENT]);
        assert_eq!(log.answers, ["proj ask c1 q1=SQLite", "proj ask c1 q1=SQLite q3=\"Sam\""]);
        let results: Vec<_> = log.entries.iter().map(|e| e.result.clone().unwrap_or_default()).collect();
        assert_eq!(results, ["noted", "refused", "answered"]);
    }

    #[test]
    fn a_form_not_read_aloud_is_answered_from_its_first_question() {
        // Questions off (or the app came late): the first answer starts the reading.
        let mut cfg = wake_check_off();
        cfg.announce_questions = AnnounceQuestions::Never;
        let (mut setup, reads) = form_setup(vec!["Hey Jarvis, option one.", "Hey Jarvis, use the recommendations for the rest."], false);
        setup.cfg = cfg;
        let (_, log) = run(setup, reads);
        assert_eq!(log.borrow().spoken, [Q2, SENT]);
        assert_eq!(log.borrow().answers, ["proj ask c1 q1=Postgres"]);

        // Speech that answers nothing is a prompt as before.
        let (setup, reads) = form_setup(vec!["Hey Jarvis, run the tests."], true);
        let (_, log) = run(setup, reads);
        assert_eq!(log.borrow().sent, sent(&[("proj", "(voice) run the tests.")]));

        // A dry run sends nothing.
        let (mut setup, reads) = form_setup(vec!["Hey Jarvis, Postgres.", "Hey Jarvis, use the recommendations for the rest."], true);
        setup.cfg.dry_run = true;
        let (_, log) = run(setup, reads);
        assert!(log.borrow().answers.is_empty());
        assert_eq!(log.borrow().entries.last().unwrap().result.as_deref(), Some("dryRun"));
    }

    #[test]
    fn an_old_turn_end_does_not_take_the_new_runs_done_sound() {
        let cfg = wake_check_off();
        // A run started by voice earlier is still going.
        cfg.memory.lock().unwrap().voiced.insert("id-proj".into());
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, run it."],
            // Its end arrives while the new prompt is being handled…
            on_lookup: vec![turn_end("proj")],
            // …and the new run ends after the prompt.
            events: vec![(1, turn_end("proj"))],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0)]);
        assert!(matches!(&events[1], Event::RunDone { .. }));
        assert!(matches!(&events[2], Event::Delivered { .. }));
        assert!(matches!(&events[3], Event::RunDone { .. }));
        assert_eq!(events.len(), 4);
        assert_eq!(log.borrow().tones, ["Wake", "Done", "Sent", "Done"]);
    }

    #[test]
    fn switch_to_an_unknown_name_is_a_prompt() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, switch to the dev branch and rebase."],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Delivered { target, text, .. }
            if target == "proj" && text == "switch to the dev branch and rebase."));
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        assert_eq!(log.sent, sent(&[("proj", "(voice) switch to the dev branch and rebase.")]));
        assert_eq!(kinds_of(&log), ["prompt"]);
        assert!(log.spoken.is_empty());
        assert_eq!(switch_text("Get the switch. Hey Jarvis, Switch to Ops-Bot!", "ops bot"), "Switch to Ops-Bot!");
        assert_eq!(switch_text("", "ops bot"), "switch to ops bot");
    }

    #[test]
    fn voice_target_survives_a_new_listener_and_a_new_session_id() {
        let memory: Arc<Mutex<Memory>> = Arc::default();
        let (alpha, mut alpha_status) = session("alpha");
        alpha_status.last_active = 2;
        let mut cfg = wake_check_off();
        cfg.memory = memory.clone();
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, switch to beta."],
            sessions: vec![(alpha.clone(), alpha_status.clone()), session("beta")],
            ..Setup::default()
        };
        let (events, _) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Switched { target } if target == "beta"));

        // A Settings save starts a new listener, and `/new` in beta gave it a new session id in
        // the same session file. The more active alpha must not get the prompt.
        let (mut beta, beta_status) = session("beta");
        beta.session_id = "id-beta-new".into();
        let mut cfg = wake_check_off();
        cfg.memory = memory;
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, run it."],
            sessions: vec![(alpha, alpha_status), (beta, beta_status)],
            ..Setup::default()
        };
        let (_, log) = run(setup, vec![block(WAKE)]);
        assert_eq!(log.borrow().sent, sent(&[("beta", "(voice) run it.")]));
    }

    #[test]
    fn a_voice_target_that_does_not_answer_gets_nothing_and_nobody_else_does() {
        let (beta, _) = session("beta");
        let cfg = wake_check_off();
        cfg.memory.lock().unwrap().last_used = Some(beta.file.clone());
        let (alpha, mut alpha_status) = session("alpha");
        alpha_status.last_active = 9;
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, run it."],
            sessions: vec![(alpha, alpha_status)],
            skipped: vec![beta],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Error { target: Some(t), message }
            if t == "beta" && message == "beta isn't answering"));
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        assert!(log.sent.is_empty());
        assert_eq!(log.tones, ["Wake", "Error"]);
        assert_eq!(log.spoken, ["beta isn't answering"]);
        assert_eq!(kinds_of(&log), ["noTarget"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("notAnswering"));
        assert_eq!(log.entries[0].target.as_deref(), Some("beta"));
        assert_eq!(log.entries[0].text.as_deref(), Some("run it."));
    }

    #[test]
    fn stop_during_a_confirmation_is_not_a_no() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, terminal run cargo test"],
            ..Setup::default()
        };
        let (events, log, _) = run_keys(setup, vec![b(WAKE), Step::Stop, b(0.1), b(0.2)]);
        assert!(matches!(&events[1], Event::Confirming { .. }));
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        assert!(log.tern.is_empty());
        assert!(log.entries.is_empty());
        assert_eq!(log.tones, ["Wake", "Question"]);
    }

    #[test]
    fn a_stale_push_to_talk_press_is_dropped_when_listening_starts() {
        let cfg = config();
        cfg.ptt.store(true, Ordering::Relaxed);
        let (events, log, ptt) = run_keys(Setup { cfg, ..Setup::default() }, vec![b(0.0)]);
        assert!(events.is_empty());
        assert!(!ptt.load(Ordering::Relaxed));
        assert!(log.borrow().heard.is_empty());
    }

    #[test]
    fn muting_stops_what_is_playing() {
        let cfg = config();
        cfg.muted.store(true, Ordering::Relaxed);
        let (events, log) = run(Setup { cfg, ..Setup::default() }, vec![block(0.0), block(0.0)]);
        assert!(events.is_empty());
        assert_eq!(log.borrow().stops, 1);
    }

    enum Step {
        Read(Read),
        /// Sets the push-to-talk flag before the next read returns.
        Ptt(bool),
        /// Sets the stop flag before the next read returns.
        Stop,
        /// Waits this long before the next read returns.
        Wait(Duration),
    }

    struct Keys {
        steps: VecDeque<Step>,
        ptt: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    }
    impl Feed for Keys {
        fn read(&mut self, _: Duration) -> Result<Read> {
            loop {
                match self.steps.pop_front() {
                    Some(Step::Ptt(on)) => self.ptt.store(on, Ordering::Relaxed),
                    Some(Step::Stop) => self.stop.store(true, Ordering::Relaxed),
                    Some(Step::Wait(d)) => std::thread::sleep(d),
                    Some(Step::Read(r)) => return Ok(r),
                    None => return Ok(Read::End),
                }
            }
        }
    }

    fn b(v: f32) -> Step {
        Step::Read(block(v))
    }

    /// Like `run`; also returns the push-to-talk flag.
    fn run_keys(setup: Setup, steps: Vec<Step>) -> (Vec<Event>, Shared, Arc<AtomicBool>) {
        let ptt = setup.cfg.ptt.clone();
        let stop = setup.cfg.stop.clone();
        let (events, log) = run_from(setup, &mut Keys { steps: steps.into(), ptt: ptt.clone(), stop });
        (events, log, ptt)
    }

    #[test]
    fn push_to_talk_captures_until_release() {
        let setup = Setup { replies: vec!["run the tests."], ..Setup::default() };
        let steps = vec![b(0.0), b(0.0), b(0.0), Step::Ptt(true), b(0.1), b(0.2), Step::Ptt(false), b(0.3)];
        let (events, log, ptt) = run_keys(setup, steps);
        assert!(matches!(events[0], Event::PushToTalk));
        assert!(matches!(&events[1], Event::Delivered { text, .. } if text == "run the tests."));
        assert_eq!(events.len(), 2);
        assert!(!ptt.load(Ordering::Relaxed));
        let log = log.borrow();
        // No wake check; 300 ms before the press plus the two blocks until the release.
        assert_eq!(log.heard, [PRE_ROLL + 3200]);
        assert_eq!(log.stops, 1);
        assert_eq!(log.tones, ["Wake", "Sent"]);
        assert_eq!(log.sent, sent(&[("proj", "(voice) run the tests.")]));
        assert_eq!(log.entries[0].wake_word, PUSH_TO_TALK);
        assert_eq!(log.entries[0].kind, "prompt");
    }

    #[test]
    fn push_to_talk_max_length_clears_the_flag() {
        let mut cfg = config();
        cfg.max_utterance = Duration::from_millis(200);
        let setup = Setup { cfg, replies: vec!["run it"], ..Setup::default() };
        let steps = vec![Step::Ptt(true), b(0.0), b(0.1), b(0.1), b(0.1)];
        let (events, log, ptt) = run_keys(setup, steps);
        assert!(matches!(events[0], Event::PushToTalk));
        assert!(matches!(&events[1], Event::Delivered { .. }));
        assert_eq!(events.len(), 2);
        assert!(!ptt.load(Ordering::Relaxed));
        // The block before the press, then 200 ms.
        assert_eq!(log.borrow().heard, [1600 + 3200]);
    }

    #[test]
    fn push_to_talk_works_while_muted() {
        let cfg = config();
        cfg.muted.store(true, Ordering::Relaxed);
        let setup = Setup { cfg, replies: vec!["run it"], ..Setup::default() };
        let steps = vec![b(WAKE), Step::Ptt(true), b(0.0), b(0.1), Step::Ptt(false), b(0.1)];
        let (events, log, _) = run_keys(setup, steps);
        assert!(matches!(events[0], Event::PushToTalk));
        assert!(matches!(&events[1], Event::Delivered { .. }));
        assert_eq!(events.len(), 2);
        // Muted audio is not kept, so there is nothing before the press.
        assert_eq!(log.borrow().heard, [3200]);
    }

    #[test]
    fn push_to_talk_ends_a_wake_capture() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, run it."],
            after: 3200,
            ..Setup::default()
        };
        let steps = vec![b(WAKE), Step::Ptt(true), b(0.1), b(0.1), b(0.0)];
        let (events, log, ptt) = run_keys(setup, steps);
        assert!(matches!(events[0], Event::Wake { .. }));
        assert!(matches!(&events[1], Event::Delivered { .. }));
        assert_eq!(events.len(), 2);
        assert!(!ptt.load(Ordering::Relaxed));
        assert_eq!(log.borrow().stops, 0);
        // The wake block and one more: the press ended the capture before the endpointer did.
        assert_eq!(log.borrow().heard, [3200]);
    }

    #[test]
    fn an_end_word_keeps_listening_through_pauses_until_it_is_said() {
        let mut cfg = wake_check_off();
        cfg.end_word = Some("over".into());
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, tell proj to run the tests", "and then the docs.", "Over."],
            ..Setup::default()
        };
        // The endpointer reports a pause after every block.
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2), block(0.3)]);
        assert!(matches!(&events[1], Event::Delivered { target, text, .. }
            if target == "proj" && text == "run the tests and then the docs"));
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        // Each stretch is transcribed at its pause, and nothing again at the end.
        assert_eq!(log.heard, [3200, 1600, 1600]);
        // Each stretch gets the live hotwords, the end word among them.
        assert!(log.hotwords.iter().all(|h| h.iter().any(|w| w == "over") && h.iter().any(|w| w == "tab one")));
        assert_eq!(log.entries[0].transcript.as_deref(), Some("Hey Jarvis, tell proj to run the tests and then the docs"));
    }

    #[test]
    fn push_to_talk_stops_speech_and_skips_the_echo_guard() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, read that.", "run it"],
            last: Some("A long answer.".into()),
            // Guards the spotter for 10 s.
            read_len: Duration::from_secs(10),
            ..Setup::default()
        };
        let steps = vec![b(WAKE), b(0.0), Step::Ptt(true), b(0.0), b(0.1), Step::Ptt(false), b(0.1)];
        let (events, log, _) = run_keys(setup, steps);
        assert!(matches!(events[1], Event::Notice { .. }));
        assert!(matches!(events[2], Event::PushToTalk));
        assert!(matches!(&events[3], Event::Delivered { .. }));
        assert_eq!(events.len(), 4);
        let log = log.borrow();
        assert_eq!(log.stops, 1);
        assert_eq!(kinds_of(&log), ["read", "prompt"]);
    }

    /// A scripted interpreter: `steps` in order over all its turns, and over the interpreters
    /// started again after it (a turn with none left ends without a reply); with `down` set, no
    /// turn can start and nothing is summarized. `summary`: what a summary returns (`None`: it
    /// fails).
    struct FakeInterpreter {
        steps: Rc<RefCell<VecDeque<Result<interpreter::Step, String>>>>,
        down: Option<&'static str>,
        summary: Option<Result<&'static str, &'static str>>,
        log: Shared,
        /// The listener's busy flag, looked at on every step.
        busy: Arc<AtomicBool>,
    }
    impl Interpret for FakeInterpreter {
        fn begin(&mut self, message: &str) -> Result<()> {
            if let Some(why) = self.down {
                bail!("{why}");
            }
            self.log.borrow_mut().messages.push(message.to_string());
            Ok(())
        }
        fn next(&mut self) -> Result<interpreter::Step> {
            self.log.borrow_mut().busy.push(self.busy.load(Ordering::SeqCst));
            let step = self.steps.borrow_mut().pop_front();
            match step {
                Some(Ok(step)) => Ok(step),
                Some(Err(e)) => bail!("{e}"),
                None => Ok(interpreter::Step::Done { reply: String::new() }),
            }
        }
        fn respond(&mut self, call: &Call, ok: bool, text: &str) -> Result<()> {
            let status = if ok { "ok" } else { "error" };
            self.log.borrow_mut().results.push(format!("{} {status}: {text}", call.name));
            Ok(())
        }
        fn summarize(&mut self, text: &str, within: Duration) -> Result<String> {
            if let Some(why) = self.down {
                bail!("{why}");
            }
            self.log.borrow_mut().summaries.push((text.to_string(), within));
            match self.summary {
                Some(Ok(s)) => Ok(s.to_string()),
                Some(Err(e)) => bail!("{e}"),
                None => bail!("no summary scripted"),
            }
        }
    }

    fn tool_call(name: &str, args: serde_json::Value) -> Result<interpreter::Step, String> {
        Ok(interpreter::Step::Call(Call { id: format!("host-{name}"), name: name.into(), args }))
    }

    fn says(reply: &str) -> Result<interpreter::Step, String> {
        Ok(interpreter::Step::Done { reply: reply.into() })
    }

    /// Wake check off; free speech goes to an interpreter that takes `steps`.
    fn interpreted(replies: Vec<&'static str>, steps: Vec<Result<interpreter::Step, String>>) -> Setup {
        Setup { cfg: wake_check_off(), replies, interpreter: Some(steps), ..Setup::default() }
    }

    #[test]
    fn free_speech_goes_to_the_interpreter_which_acts_through_the_app() {
        let (proj, mut proj_status) = session("proj");
        proj_status.last_active = 2;
        let (beta, mut beta_status) = session("beta");
        beta_status.last_active = 1;
        let setup = Setup {
            sessions: vec![(proj, proj_status), (beta, beta_status)],
            ..interpreted(
                vec!["Hey Jarvis, tell the bot to run the tests.", "Hey Jarvis, stop."],
                vec![tool_call("prompt_session", json!({ "session": "BETA", "text": "run the tests" })), says("Sent to beta.")],
            )
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0), block(WAKE)]);
        assert!(matches!(&events[1], Event::Delivered { target, text, outcome: Outcome::Now, .. }
            if target == "beta" && text == "run the tests"));
        assert!(matches!(&events[2], Event::Interpreted { reply, ignored: false, .. } if reply == "Sent to beta."));
        // The session the interpreter prompted is the voice target now.
        assert!(matches!(&events[4], Event::Stopped { target } if target == "beta"));
        let log = log.borrow();
        let message = &log.messages[0];
        // As said (from "tell" on, voice tag in front), then the state.
        assert!(message.starts_with("(voice) tell the bot to run the tests.\n\n[state]\n"), "{message}");
        assert!(message.contains("- tab 1 \"shell\": plain shell (pwsh)\n"), "{message}");
        assert!(message.ends_with("Session last prompted: none (most recently active: proj)"), "{message}");
        assert_eq!(log.sent, sent(&[("beta", "(voice) run the tests")]));
        assert_eq!(log.results, ["prompt_session ok: Sent; it started working on it."]);
        // Something was done: its tone and no words (replies are spoken for answers only).
        assert_eq!(log.tones, ["Wake", "Sent", "Wake", "Cancel"]);
        assert!(log.spoken.is_empty());
        let e = &log.entries[0];
        assert_eq!(e.kind, "interpreted");
        assert_eq!(e.text.as_deref(), Some("tell the bot to run the tests."));
        assert_eq!(e.actions, Some(vec!["prompt BETA: run the tests".to_string()]));
        assert_eq!(e.target.as_deref(), Some("beta"));
        assert_eq!(e.result.as_deref(), Some("done"));
        assert_eq!(e.reply.as_deref(), Some("Sent to beta."));
        assert!(e.latency_ms.as_ref().is_some_and(|l| l.interpret.is_some()));
        assert_eq!(kinds_of(&log), ["interpreted", "stop"]);
    }

    #[test]
    fn speech_meant_for_nobody_is_ignored() {
        let setup = interpreted(vec!["Hey Jarvis, no way, he's camping again."], vec![tool_call("ignore", json!({})), says("")]);
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Interpreted { ignored: true, .. }));
        assert_eq!(events.len(), 2);
        let log = log.borrow();
        assert!(log.sent.is_empty() && log.tern.is_empty() && log.spoken.is_empty());
        assert_eq!(log.tones, ["Wake", "Cancel"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("ignored"));
    }

    #[test]
    fn answers_are_spoken_and_reading_changes_nothing() {
        let setup = Setup {
            last: Some("All 212 tests pass.".into()),
            ..interpreted(
                vec!["Hey Jarvis, what is proj up to?"],
                vec![
                    tool_call("read_session", json!({ "session": "proj" })),
                    tool_call("read_screen", json!({ "tab": 1 })),
                    says("Proj is idle; all 212 tests pass."),
                ],
            )
        };
        let (_, log) = run(setup, vec![block(WAKE)]);
        let log = log.borrow();
        assert!(log.results[0].starts_with("read_session ok: state: idle"), "{}", log.results[0]);
        assert!(log.results[0].ends_with("last reply: All 212 tests pass."), "{}", log.results[0]);
        // The end of the screen, trailing blanks dropped.
        assert_eq!(log.results[1], "read_screen ok: PS C:\\proj> cargo test\n12 passed");
        assert_eq!(log.tern, ["b1 capture"]);
        assert!(log.sent.is_empty());
        assert_eq!(log.spoken, ["Proj is idle; all 212 tests pass."]);
        assert_eq!(log.tones, ["Wake"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("answered"));
    }

    #[test]
    fn the_interpreter_never_types_into_omp() {
        let omp_tab = Block { id: "b2".into(), is_omp: true, focused: false, tab: Some(2), ..shell() };
        let setup = Setup {
            blocks: vec![shell(), omp_tab],
            ..interpreted(
                vec!["Hey Jarvis, kill the build in tab two."],
                vec![
                    tool_call("send_keys", json!({ "tab": 2, "keys": "ctrl+c" })),
                    tool_call("run_in_shell", json!({ "tab": "2", "command": "exit" })),
                    tool_call("stop_session", json!({ "session": "proj" })),
                    says("Stopped proj."),
                ],
            )
        };
        let (_, log) = run(setup, vec![block(WAKE)]);
        let log = log.borrow();
        // No keys, no command, and no "yes" asked for.
        assert!(log.tern.is_empty());
        assert!(log.results[0].starts_with("send_keys error: Refused: tab 2 runs omp"), "{}", log.results[0]);
        assert!(log.results[1].starts_with("run_in_shell error: Refused: tab 2 runs omp"), "{}", log.results[1]);
        assert_eq!(log.aborted, ["proj"]);
        // Done after a refusal: the tone, then the reply.
        assert_eq!(log.tones, ["Wake", "Sent"]);
        assert_eq!(log.spoken, ["Stopped proj."]);
        assert_eq!(log.entries[0].result.as_deref(), Some("done"));
    }

    #[test]
    fn interpreter_commands_run_only_after_a_spoken_yes() {
        for (answer, reply) in [("Yes.", "Running cargo test."), ("No.", "Okay, not running it.")] {
            let setup = interpreted(
                vec!["Hey Jarvis, run cargo test in the shell.", answer],
                vec![tool_call("run_in_shell", json!({ "tab": 1, "command": "cargo test" })), says(reply)],
            );
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
            assert!(matches!(&events[1], Event::Confirming { question } if question == "Run cargo test?"));
            let log = log.borrow();
            if answer == "Yes." {
                assert!(matches!(&events[2], Event::Terminal { block, action } if block == "tab 1" && action == "run \"cargo test\""));
                assert_eq!(log.tern, ["b1 Run(\"cargo test\")"]);
                assert_eq!(log.results, ["run_in_shell ok: Ran it in tab 1."]);
                assert_eq!(log.tones, ["Wake", "Question", "Sent"]);
                assert_eq!(log.spoken, ["Run cargo test?"]);
            } else {
                assert!(matches!(&events[2], Event::Declined { .. }));
                assert!(log.tern.is_empty());
                assert_eq!(log.results, [format!("run_in_shell error: {NOT_CONFIRMED}")]);
                // Nothing was done: the reply is spoken, with no error tone.
                assert_eq!(log.tones, ["Wake", "Question"]);
                assert_eq!(log.spoken, ["Run cargo test?", reply]);
                assert_eq!(log.entries[0].actions, Some(vec!["tab 1: run \"cargo test\" → not confirmed".to_string()]));
            }
        }
    }

    #[test]
    fn without_a_working_interpreter_free_speech_is_a_prompt() {
        let setup = Setup {
            interpreter_down: Some("omp has no interpreter model"),
            ..interpreted(vec!["Hey Jarvis, run the tests."], Vec::new())
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Warning { message } if message.contains("omp has no interpreter model")));
        assert!(matches!(&events[2], Event::Delivered { target, text, .. } if target == "proj" && text == "run the tests."));
        let log = log.borrow();
        assert_eq!(log.sent, sent(&[("proj", "(voice) run the tests.")]));
        assert_eq!(kinds_of(&log), ["prompt"]);
    }

    #[test]
    fn an_interpreter_failing_after_it_acted_is_an_error_not_a_prompt() {
        let setup = interpreted(
            vec!["Hey Jarvis, show the shell and run the tests."],
            vec![tool_call("show_tab", json!({ "tab": 1 })), Err("omp didn't answer in time".into())],
        );
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(events.last(), Some(Event::Error { message, .. }) if message.contains("didn't answer in time")));
        let log = log.borrow();
        assert_eq!(log.tern, ["b1 ShowTab(1)"]);
        assert!(log.sent.is_empty());
        assert_eq!(log.tones, ["Wake", "Error"]);
        assert_eq!(log.entries[0].kind, "error");
        assert_eq!(log.entries[0].actions, Some(vec!["show tab 1".to_string()]));
    }

    #[test]
    fn fixed_phrases_skip_the_interpreter() {
        let mut cfg = wake_check_off();
        cfg.phrases = vec![
            Phrase { say: "status".into(), does: "Give me a one-line status.".into() },
            Phrase { say: "kill it".into(), does: "stop".into() },
        ];
        let setup = Setup { cfg, ..interpreted(vec!["Hey Jarvis, status.", "Hey Jarvis, kill it!"], Vec::new()) };
        let (_, log) = run(setup, vec![block(WAKE), block(0.0), block(WAKE)]);
        let log = log.borrow();
        assert!(log.messages.is_empty());
        assert_eq!(log.sent, sent(&[("proj", "(voice) Give me a one-line status.")]));
        assert_eq!(log.aborted, ["proj"]);
        assert_eq!(kinds_of(&log), ["prompt", "stop"]);
    }

    #[test]
    fn an_open_dialog_is_answered_before_the_interpreter_is_asked() {
        let pending = Pending { ask: Some(ask()), ..Pending::default() };
        let setup = Setup {
            sessions: vec![with_pending("proj", pending)],
            ..interpreted(vec!["Hey Jarvis, option two.", "Hey Jarvis, run the tests."], Vec::new())
        };
        let (_, log) = run(setup, vec![block(WAKE), block(0.0), block(WAKE)]);
        let log = log.borrow();
        assert_eq!(log.answers, ["proj ask c1 q1=SQLite"]);
        // Speech that doesn't answer it is the interpreter's.
        assert_eq!(log.messages.len(), 1);
        assert!(log.messages[0].starts_with("(voice) run the tests.\n"), "{}", log.messages[0]);
        assert_eq!(kinds_of(&log), ["answer", "interpreted"]);
    }

    #[test]
    fn a_text_question_takes_any_words_in_its_answer_window_only() {
        let text = || PendingAsk {
            call_id: "c1".into(),
            questions: vec![Question { id: "msg".into(), question: "Commit message?".into(), ..Question::default() }],
        };
        let setup = |replies: Vec<&'static str>, events: Vec<(usize, BridgeEvent)>| {
            let mut cfg = wake_check_off();
            cfg.follow_up = Duration::from_secs(5);
            Setup {
                cfg,
                sessions: vec![with_pending("proj", Pending { ask: Some(text()), ..Pending::default() })],
                events,
                ..interpreted(replies, Vec::new())
            }
        };
        // Said after the wake word, the words are the interpreter's.
        let (_, log) = run(setup(vec!["Hey Jarvis, fix the login bug."], Vec::new()), vec![block(WAKE)]);
        assert!(log.borrow().answers.is_empty());
        assert_eq!(kinds_of(&log.borrow()), ["interpreted"]);
        // Said in the answer window once the question is read, they are its text.
        let open = BridgeEvent::AskOpen { session_id: "id-proj".into(), folder: "proj".into(), ask: text() };
        let (_, log) = run(setup(vec!["Fix the login bug."], vec![(0, open)]), vec![block(0.1), block(0.1)]);
        assert_eq!(log.borrow().answers, ["proj ask c1 msg=\"Fix the login bug\""]);
        assert_eq!(kinds_of(&log.borrow()), ["answer"]);
    }

    #[test]
    fn spoken_replies_follow_the_setting() {
        for (speak, spoken, tones) in [
            (SpeakReplies::Answers, vec!["A shell."], vec!["Wake", "Sent", "Wake"]),
            (SpeakReplies::Always, vec!["Showing tab 1.", "A shell."], vec!["Wake", "Sent", "Wake"]),
            // An answer that isn't spoken still gets a tone.
            (SpeakReplies::Never, vec![], vec!["Wake", "Sent", "Wake", "Sent"]),
        ] {
            let mut cfg = wake_check_off();
            cfg.speak_replies = speak;
            let setup = Setup {
                cfg,
                ..interpreted(
                    vec!["Hey Jarvis, show the shell.", "Hey Jarvis, what is in tab one?"],
                    vec![tool_call("show_tab", json!({ "tab": 1 })), says("Showing tab 1."), says("A shell.")],
                )
            };
            let (_, log) = run(setup, vec![block(WAKE), block(0.0), block(WAKE)]);
            let log = log.borrow();
            assert_eq!(log.spoken, spoken, "{speak:?}");
            assert_eq!(log.tones, tones, "{speak:?}");
        }
    }

    /// `n` wake words, each followed by one block of its command.
    fn wakes(n: usize) -> Vec<Read> {
        let mut reads = vec![block(WAKE)];
        for _ in 1..n {
            reads.extend([block(0.0), block(WAKE)]);
        }
        reads
    }

    #[test]
    fn a_tab_shown_twice_for_the_same_words_is_shown_at_once_until_not_that() {
        let show = || tool_call("show_tab", json!({ "tab": 1 }));
        let setup = interpreted(
            vec![
                "Hey Jarvis, show me the shell.",
                "Hey Jarvis, show me the shell.",
                "Hey Jarvis, Show me the shell!",
                "Hey Jarvis, no, not that.",
                "Hey Jarvis, show me the shell.",
            ],
            vec![show(), says(""), show(), says(""), show(), says("")],
        );
        let (events, log) = run(setup, wakes(5));
        assert!(events.iter().any(|e| matches!(e, Event::Learned { said, action }
            if said == "show me the shell." && action == "show tab \"shell\"")));
        assert!(events.iter().any(|e| matches!(e, Event::Shortcut { action, .. } if action == "show tab \"shell\"")));
        assert!(events.iter().any(|e| matches!(e, Event::Forgot { said } if said == "Show me the shell!")));
        let log = log.borrow();
        // The third time without the interpreter; after "not that" it is asked again.
        assert_eq!(log.messages.len(), 3);
        assert_eq!(log.tern, ["b1 ShowTab(1)"; 4]);
        assert_eq!(kinds_of(&log), ["interpreted", "interpreted", "learned", "learned", "interpreted"]);
        assert_eq!(log.entries[2].actions, Some(vec!["show tab \"shell\"".to_string()]));
        assert_eq!(log.entries[3].result.as_deref(), Some("forgot"));
        assert!(log.spoken.iter().any(|s| s == FORGOT));
    }

    #[test]
    fn a_name_the_interpreter_sent_to_twice_works_in_tell_without_it() {
        let prompt = |text: &str| tool_call("prompt_session", json!({ "session": "inspectionreport2", "text": text }));
        let setup = Setup {
            sessions: vec![session("inspectionreport2"), session("proj")],
            ..interpreted(
                vec![
                    "Hey Jarvis, tell the release bot to run the tests.",
                    "Hey Jarvis, tell the release bot to check the logs.",
                    "Hey Jarvis, tell the release bot, deploy it to staging.",
                ],
                vec![prompt("run the tests"), says(""), prompt("check the logs"), says("")],
            )
        };
        let (events, log) = run(setup, wakes(3));
        assert!(events.iter().any(|e| matches!(e, Event::Learned { said, action }
            if said == "tell the release bot …" && action == "send to inspectionreport2")));
        let log = log.borrow();
        assert_eq!(log.messages.len(), 2);
        assert_eq!(
            log.sent,
            sent(&[
                ("inspectionreport2", "(voice) run the tests"),
                ("inspectionreport2", "(voice) check the logs"),
                // As said after the name.
                ("inspectionreport2", "(voice) deploy it to staging."),
            ])
        );
        assert_eq!(kinds_of(&log), ["interpreted", "interpreted", "learned"]);
    }

    #[test]
    fn a_shortcut_is_used_only_while_its_session_is_there_and_learning_is_on() {
        for learn in [true, false] {
            let mut cfg = wake_check_off();
            cfg.learn = learn;
            // Speech is read for a second: no echo guard, or the next wake word would be skipped.
            cfg.echo_guard = false;
            {
                let mut store = cfg.learned.lock().unwrap();
                for now in [1, 2] {
                    let read = learned::Action::ReadSession { session: "proj".into() };
                    store.saw("how is proj doing", "how is proj doing", read, now).unwrap();
                    let stop = learned::Action::StopSession { session: "beta".into() };
                    store.saw("kill the bot", "kill the bot", stop, now).unwrap();
                }
            }
            let setup = Setup {
                cfg,
                last: Some("All 212 tests pass.".into()),
                read_len: Duration::from_secs(1),
                ..interpreted(vec!["Hey Jarvis, how is proj doing?", "Hey Jarvis, kill the bot."], Vec::new())
            };
            let (_, log) = run(setup, wakes(2));
            let log = log.borrow();
            assert!(log.aborted.is_empty(), "learn {learn}");
            if learn {
                // proj is there: read at once. beta isn't: the interpreter gets that speech.
                assert_eq!(log.read, [("proj is idle. All 212 tests pass.".to_string(), 1500)]);
                assert_eq!(log.messages.len(), 1);
                assert!(log.messages[0].starts_with("(voice) kill the bot."), "{}", log.messages[0]);
                assert_eq!(kinds_of(&log), ["learned", "interpreted"]);
            } else {
                assert!(log.read.is_empty());
                assert_eq!(log.messages.len(), 2);
            }
        }
    }

    #[test]
    fn closing_a_tab_ends_what_runs_there_only_after_a_spoken_yes() {
        let omp_pane = Block {
            id: "b2".into(),
            is_omp: true,
            focused: false,
            tab: Some(2),
            tab_name: String::new(),
            omp_session_file: Some("2026-11-10_id-proj.jsonl".into()),
            ..shell()
        };
        let split = Block { id: "b3".into(), focused: false, tab_focused: false, tab: Some(2), tab_name: String::new(), ..shell() };
        let blocks = vec![shell(), omp_pane, split];

        // The fixed phrase: the question names the omp session, and every block of the tab closes.
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, close tab two.", "Yes."],
            blocks: blocks.clone(),
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(matches!(&events[1], Event::Confirming { question } if question == "Close tab 2 and end proj?"));
        assert!(matches!(events.last(), Some(Event::Terminal { block, action }) if block == "tab 2" && action == "close tab 2"));
        let log = log.borrow();
        assert_eq!(log.tern, ["b2 CloseTab(2)", "b3 CloseTab(2)"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("closed"));

        // The interpreter's tool: a "no" closes nothing.
        let setup = Setup {
            blocks,
            ..interpreted(
                vec!["Hey Jarvis, get rid of the shell tab.", "No."],
                vec![tool_call("close_tab", json!({ "tab": 1 })), says("Okay, it stays.")],
            )
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(matches!(&events[1], Event::Confirming { question } if question == "Close tab 1, shell?"));
        let log = log.borrow();
        assert!(log.tern.is_empty());
        assert_eq!(log.results, [format!("close_tab error: {NOT_CLOSED}")]);
    }

    #[test]
    fn with_an_end_word_a_yes_may_end_with_it_too() {
        let omp_pane = Block {
            id: "b2".into(),
            is_omp: true,
            focused: false,
            tab: Some(2),
            tab_name: String::new(),
            omp_session_file: Some("2026-11-10_id-proj.jsonl".into()),
            ..shell()
        };
        let mut cfg = wake_check_off();
        cfg.end_word = Some("over".into());
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, close tab two, over.", "Yes, over."],
            blocks: vec![shell(), omp_pane],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(matches!(&events[1], Event::Confirming { question } if question == "Close tab 2 and end proj?"));
        assert_eq!(log.borrow().tern, ["b2 CloseTab(2)"]);
    }

    #[test]
    fn the_wake_word_interrupts_a_reading_unless_it_says_the_wake_phrase() {
        let setup = |last: &str, barge_in: bool| {
            let mut cfg = wake_check_off();
            cfg.barge_in = barge_in;
            Setup {
                cfg,
                replies: vec!["Hey Jarvis, read that.", "Hey Jarvis, run it."],
                last: Some(last.into()),
                // Read for 10 s: the second wake word comes while it is read.
                read_len: Duration::from_secs(10),
                ..Setup::default()
            }
        };
        let reads = || vec![block(WAKE), block(0.0), block(WAKE), block(0.1)];

        let (events, log) = run(setup("The tests pass.", true), reads());
        assert!(matches!(&events[1], Event::Notice { .. }));
        assert!(matches!(&events[2], Event::Wake { .. }));
        assert!(matches!(&events[3], Event::Delivered { text, .. } if text == "run it."));
        assert_eq!(events.len(), 4);
        assert_eq!(log.borrow().stops, 1);
        assert_eq!(kinds(&log), ["read", "prompt"]);

        // Our own voice saying the wake phrase (or close to it) never interrupts the reading;
        // and barge-in can be off.
        for (last, on) in [
            ("Say hey jarvis, then the command.", true),
            ("Ask Hey Jarvi about it.", true),
            ("The tests pass.", false),
        ] {
            let (events, log) = run(setup(last, on), reads());
            assert_eq!(events.len(), 2, "{last} {on}");
            assert_eq!(log.borrow().stops, 0);
            assert_eq!(kinds(&log), ["read"]);
        }
    }

    #[test]
    fn a_barge_in_the_wake_check_rejects_leaves_the_reading_playing() {
        let setup = |second_check: &'static str| Setup {
            replies: vec!["Hey Jarvis.", "Hey Jarvis, read that.", second_check, "Hey Jarvis, run it."],
            last: Some("The tests pass.".into()),
            read_len: Duration::from_secs(10),
            ..Setup::default()
        };
        let reads = || vec![block(WAKE), block(0.0), block(WAKE), block(0.1)];

        let (_, log) = run(setup("what is the weather"), reads());
        assert_eq!(log.borrow().stops, 0);
        assert_eq!(kinds(&log), ["read", "wakeRejected"]);

        let (_, log) = run(setup("Hey Jarvis."), reads());
        assert_eq!(log.borrow().stops, 1);
        assert_eq!(kinds(&log), ["read", "prompt"]);
    }

    #[test]
    fn tones_are_never_interrupted() {
        let mut g = EchoGuard::default();
        let t0 = Instant::now();
        g.start(t0, Duration::from_secs(1));
        assert!(!g.interruptible(t0));
        assert_eq!(g.poll(t0, false), Guard::Skip);
        // Speech that may be interrupted, after the tone: the spotter is reset, then listens.
        g.start_speech(t0, Duration::from_secs(5), true);
        assert!(g.interruptible(t0));
        assert_eq!(g.poll(t0, true), Guard::Resume);
        assert_eq!(g.poll(t0, true), Guard::Listen);
        // A tone cuts it off: skipped again.
        g.start(t0, Duration::from_secs(1));
        assert!(!g.interruptible(t0));
        assert_eq!(g.poll(t0, false), Guard::Skip);
    }

    #[test]
    fn an_announced_question_takes_its_answer_without_the_wake_word() {
        let (proj, mut proj_status) = session("proj");
        proj_status.last_active = 10; // the voice target
        let pending = Pending { ask: Some(ask()), ..Pending::default() };
        let mut cfg = config();
        cfg.follow_up = Duration::from_secs(5);
        let setup = Setup {
            cfg,
            // Said out of habit, the wake phrase is dropped.
            replies: vec!["Hey Jarvis, Postgres.", "Hey Jarvis.", "Hey Jarvis, run it."],
            sessions: vec![(proj, proj_status), with_pending("beta", pending)],
            events: vec![(0, BridgeEvent::AskOpen { session_id: "id-beta".into(), folder: "beta".into(), ask: ask() })],
            ..Setup::default()
        };
        let reads = vec![block(0.1), block(0.1), block(WAKE), block(0.1)];
        let (events, log) = run(setup, reads);
        assert!(matches!(&events[0], Event::Question { target, .. } if target == "beta"));
        assert!(matches!(&events[1], Event::FollowUp { target } if target == "beta"));
        assert!(matches!(&events[2], Event::Answered { target, text } if target == "beta" && text == "Postgres."));
        // The asker was the target for that answer only.
        assert!(matches!(&events[3], Event::Wake { .. }));
        assert!(matches!(&events[4], Event::Delivered { target, .. } if target == "proj"));
        assert_eq!(events.len(), 5);
        let log = log.borrow();
        assert_eq!(log.answers, ["beta ask c1 q1=Postgres"]);
        // The answer had no wake tone and no wake check: one transcription for it.
        assert_eq!(log.tones, ["Question", "Sent", "Wake", "Sent"]);
        assert_eq!(log.heard.len(), 3);
        assert_eq!(log.entries[0].wake_word, FOLLOW_UP);
        assert_eq!(kinds_of(&log), ["answer", "prompt"]);
    }

    #[test]
    fn questions_of_a_form_are_answered_one_per_answer_window() {
        let mut two = ask();
        two.questions[0].defaults = vec!["SQLite".into()];
        two.questions.push(Question { id: "q2".into(), question: "Which port?".into(), ..Question::default() });
        let mut cfg = config();
        cfg.follow_up = Duration::from_secs(5);
        let setup = Setup {
            cfg,
            replies: vec!["Postgres.", "8080."],
            sessions: vec![with_pending("proj", Pending { ask: Some(two.clone()), ..Pending::default() })],
            events: vec![(0, BridgeEvent::AskOpen { session_id: "id-proj".into(), folder: "proj".into(), ask: two })],
            ..Setup::default()
        };
        let (events, log) = run(setup, (0..4).map(|_| block(0.1)).collect());
        let first = "proj asks 2 questions. Question 1: Which database? Options: Postgres, SQLite. Recommended: SQLite.";
        assert!(matches!(&events[0], Event::Question { text, .. } if text == first), "{events:?}");
        assert!(matches!(&events[1], Event::FollowUp { .. }));
        assert!(matches!(&events[2], Event::Question { text, .. } if text == "Question 2: Which port?"));
        assert!(matches!(&events[3], Event::FollowUp { .. }));
        assert!(matches!(&events[4], Event::Answered { target, text } if target == "proj" && text == "8080."));
        let log = log.borrow();
        // One post with every answer, after the last question.
        assert_eq!(log.answers, ["proj ask c1 q1=Postgres q2=\"8080\""]);
        assert_eq!(log.spoken, [first, "Question 2: Which port?", SENT]);
        assert_eq!(log.tones, ["Question", "Question", "Sent"]);
        assert_eq!(kinds_of(&log), ["answer", "answer"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("noted"));
        assert_eq!(log.entries[1].result.as_deref(), Some("answered"));
        assert!(log.entries.iter().all(|e| e.wake_word == FOLLOW_UP));
    }

    #[test]
    fn a_reply_ending_in_a_question_opens_the_answer_window_once_it_is_read() {
        let setup = |follow_up_ms: u64| {
            let mut cfg = wake_check_off();
            cfg.follow_up = Duration::from_millis(follow_up_ms);
            Setup {
                cfg,
                replies: vec!["Hey Jarvis, read that.", "Yes, run them."],
                last: Some("All 212 tests pass. Should I run the slow ones too?".into()),
                // Read for 1 ms: the first block after it finds the reading over, and the window
                // opens 250 ms later.
                read_len: Duration::from_millis(1),
                vad_level: Some(0.05),
                ..Setup::default()
            }
        };
        let wait = |ms| Step::Wait(Duration::from_millis(ms));
        // "read that", then `rest`.
        let read = |rest: Vec<Step>| [vec![b(WAKE), b(0.0)], rest].into_iter().flatten().collect::<Vec<_>>();

        // Silence, then speech in the window: the answer goes to the asking session.
        let steps = read(vec![wait(300), b(0.0), wait(300), b(0.0), b(0.1), b(0.0)]);
        let (events, log, _) = run_keys(setup(2000), steps);
        assert!(matches!(&events[1], Event::Notice { .. }));
        assert!(matches!(&events[2], Event::FollowUp { target } if target == "proj"));
        assert!(matches!(&events[3], Event::Delivered { target, text, .. } if target == "proj" && text == "Yes, run them."));
        assert_eq!(events.len(), 4);
        assert_eq!(log.borrow().entries[1].wake_word, FOLLOW_UP);

        // Speech while we are still reading is not an answer.
        let steps = read(vec![b(0.1), b(0.1)]);
        let (events, log, _) = run_keys(setup(2000), steps);
        assert_eq!(events.len(), 2);
        assert_eq!(log.borrow().transcribing, 1);

        // The window passes in silence: back to listening for the wake word, without a sound.
        let steps = read(vec![wait(300), b(0.0), wait(300), b(0.0), wait(500), b(0.1), b(0.1)]);
        let (events, log, _) = run_keys(setup(400), steps);
        assert_eq!(events.len(), 2);
        assert_eq!(log.borrow().transcribing, 1);
        assert_eq!(log.borrow().tones, ["Wake"]);

        // Off (0 s): no window.
        let steps = read(vec![wait(300), b(0.1), b(0.1)]);
        let (events, _, _) = run_keys(setup(0), steps);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn the_answer_window_opens_once_the_speech_has_really_stopped() {
        let mut cfg = wake_check_off();
        cfg.follow_up = Duration::from_millis(2000);
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, read that.", "Yes, run them."],
            last: Some("All 212 tests pass. Should I run the slow ones too?".into()),
            // A neural voice: `speak` estimated 1 ms, the reading plays 600 ms.
            read_len: Duration::from_millis(1),
            plays_for: Some(Duration::from_millis(600)),
            vad_level: Some(0.05),
            ..Setup::default()
        };
        let wait = |ms| Step::Wait(Duration::from_millis(ms));
        // Speech at 300 ms (the estimate long over, the reading still playing) is no answer;
        // after the reading and its 250 ms tail it is.
        let steps = vec![b(WAKE), b(0.0), wait(300), b(0.0), b(0.1), b(0.0), wait(400), b(0.0), wait(300), b(0.0), b(0.1), b(0.0)];
        let (events, log, _) = run_keys(setup, steps);
        assert!(matches!(&events[1], Event::Notice { .. }), "{events:?}");
        assert!(matches!(&events[2], Event::FollowUp { target } if target == "proj"), "{events:?}");
        assert!(matches!(&events[3], Event::Delivered { text, .. } if text == "Yes, run them."), "{events:?}");
        assert_eq!(events.len(), 4);
        assert_eq!(log.borrow().transcribing, 2);
    }

    #[test]
    fn a_spoken_yes_is_listened_for_once_the_question_has_really_stopped() {
        // The question's speech plays 300 ms though `speak` estimated 1 ms: the question tone
        // waits for its end (a tone would cut it off).
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, terminal run cargo test"],
            plays_for: Some(Duration::from_millis(300)),
            ..Setup::default()
        };
        let started = Instant::now();
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(matches!(&events[1], Event::Confirming { question } if question == "Run cargo test?"), "{events:?}");
        let log = log.borrow();
        assert_eq!(&log.tones[..2], ["Wake", "Question"]);
        assert_eq!(log.tones_over_speech, 0);
    }

    /// Over 400 characters, ending in a question.
    fn long_reply() -> String {
        format!("I fixed the parser. All 212 tests pass. {}Should I ship it?", "The details are in the log. ".repeat(15))
    }

    /// "read that", then "read it all", with an interpreter whose summary is `summary`.
    fn summarized(cfg: Config, summary: Option<Result<&'static str, &'static str>>) -> Setup {
        Setup {
            cfg,
            last: Some(long_reply()),
            read_len: Duration::from_secs(1),
            summary,
            ..interpreted(vec!["Hey Jarvis, read that.", "Hey Jarvis, read it all."], Vec::new())
        }
    }

    fn no_echo_guard() -> Config {
        let mut cfg = wake_check_off();
        cfg.echo_guard = false;
        cfg
    }

    #[test]
    fn a_long_reply_is_summarized_first_and_read_it_all_reads_it_whole() {
        let summary = "The parser is fixed and the tests pass. It asks whether to ship. It also says more.";
        let (events, log) = run(summarized(no_echo_guard(), Some(Ok(summary))), wakes(2));
        assert!(matches!(&events[1], Event::Notice { text } if text == "reading a summary of the last reply from proj"));
        assert!(matches!(&events[3], Event::Notice { text } if text == "reading the whole reply from proj"));
        assert_eq!(events.len(), 4);
        let log = log.borrow();
        assert_eq!(log.summaries, [(long_reply(), SUMMARY_TIMEOUT)]);
        let spoken: Vec<&str> = log.read.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            spoken,
            [
                "The parser is fixed and the tests pass. It asks whether to ship. Say read it all for the whole reply.",
                long_reply().as_str(),
            ]
        );
        // Nothing went to the user's sessions.
        assert!(log.sent.is_empty());
        assert!(log.messages.is_empty());
        assert_eq!(kinds_of(&log), ["read", "read"]);
    }

    #[test]
    fn without_a_summary_in_time_two_of_its_sentences_are_read() {
        // The first, and the question it ends with.
        let first = "I fixed the parser. Should I ship it? Say read it all for the whole reply.";
        // Down, failed or too slow (the interpreter gives up after the time it was given).
        for (down, summary) in [
            (Some("omp has no interpreter model"), None),
            (None, Some(Err("the interpreter didn't finish: omp didn't answer in time"))),
            (None, Some(Ok("  "))),
        ] {
            let setup = Setup { interpreter_down: down, ..summarized(no_echo_guard(), summary) };
            let (events, log) = run(setup, wakes(1));
            assert!(matches!(&events[1], Event::Warning { message } if message.starts_with("no summary (")), "{events:?}");
            assert!(matches!(&events[2], Event::Notice { .. }));
            let log = log.borrow();
            assert_eq!(log.read[0].0, first, "{down:?} {summary:?}");
            if down.is_none() {
                assert_eq!(log.summaries[0].1, SUMMARY_TIMEOUT);
            }
        }

        // No interpreter at all: the same, without a warning.
        let setup = Setup {
            cfg: no_echo_guard(),
            replies: vec!["Hey Jarvis, read that."],
            last: Some(long_reply()),
            read_len: Duration::from_secs(1),
            ..Setup::default()
        };
        let (events, log) = run(setup, wakes(1));
        assert_eq!(events.len(), 2);
        assert_eq!(log.borrow().read[0].0, first);
    }

    #[test]
    fn short_replies_and_summaries_off_are_read_whole() {
        for (over, last) in [(400, "All 212 tests pass.".to_string()), (0, long_reply())] {
            let mut cfg = no_echo_guard();
            cfg.summarize_over = over;
            let setup = Setup { last: Some(last.clone()), ..summarized(cfg, Some(Ok("unused"))) };
            let (_, log) = run(setup, wakes(1));
            let log = log.borrow();
            assert!(log.summaries.is_empty());
            assert_eq!(log.read[0].0, last);
        }

        // "read it all" with nothing summarized: the last reply, whole.
        let setup = Setup {
            replies: vec!["Hey Jarvis, read it all."],
            ..summarized(no_echo_guard(), Some(Ok("unused")))
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.summaries.is_empty());
        assert_eq!(log.read[0].0, long_reply());
    }

    #[test]
    fn roll_call_says_one_line_per_session() {
        let with = |folder: &str, state: &str, last_active: u64, pending: Pending| {
            let (s, mut st) = with_pending(folder, pending);
            st.state = state.into();
            st.last_active = last_active;
            (s, st)
        };
        let plan = Pending { plan_review: Some(PendingPlan { review_id: "r1".into(), title: None }), ..Pending::default() };
        let approval = Pending {
            approvals: vec![PendingApproval { tool_call_id: "t1".into(), tool_name: "bash".into() }],
            ..Pending::default()
        };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, what's everyone doing?"],
            sessions: vec![
                with("proj", "idle", 5, Pending::default()),
                with("beta", "working", 9, Pending::default()),
                with("gamma", "working", 3, Pending { ask: Some(ask()), ..Pending::default() }),
                with("delta", "idle", 2, plan),
                with("eps", "working", 1, approval),
            ],
            skipped: vec![session("zed").0],
            read_len: Duration::from_millis(5),
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Notice { .. }));
        let log = log.borrow();
        assert_eq!(
            log.read[0].0,
            "beta is working. proj is idle. gamma asks a question. delta has a plan to review. \
             eps is waiting for approval. zed isn't answering."
        );
        assert_eq!(kinds_of(&log), ["rollCall"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("read"));
        drop(log);

        let setup = Setup { cfg: wake_check_off(), replies: vec!["Hey Jarvis, roll call."], sessions: Vec::new(), ..Setup::default() };
        let (events, log) = run(setup, vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Notice { text } if text == NO_SESSIONS));
        let log = log.borrow();
        assert_eq!(log.spoken, [NO_SESSIONS]);
        assert!(log.read.is_empty());
        assert_eq!(log.entries[0].result.as_deref(), Some("nothing"));
    }

    #[test]
    fn whats_the_suggestion_reads_it_from_where_send_would_send_it() {
        let (proj, mut proj_status) = session("proj");
        proj_status.last_active = 10; // the voice target
        let beta_pane = Block {
            id: "b2".into(),
            is_omp: true,
            omp_session_file: Some("2026-11-10_id-beta.jsonl".into()),
            ..shell()
        };
        let setup = |suggestion: Option<&str>, old_bridge: bool| Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, what's the suggestion?"],
            sessions: vec![(proj.clone(), proj_status.clone()), session("beta")],
            blocks: vec![Block { focused: false, ..shell() }, beta_pane.clone()],
            suggestion: suggestion.map(str::to_string),
            old_bridge,
            read_len: Duration::from_millis(5),
            ..Setup::default()
        };

        let (events, log) = run(setup(Some("Run the tests"), false), vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Notice { text } if text == "reading the suggestion from beta"));
        {
            let log = log.borrow();
            assert_eq!(log.read, [("Run the tests".to_string(), 1500)]);
            assert!(log.sent.is_empty());
            assert_eq!(kinds_of(&log), ["suggestion"]);
            assert_eq!(log.entries[0].target.as_deref(), Some("beta"));
            assert_eq!(log.entries[0].result.as_deref(), Some("read"));
        }

        let (events, log) = run(setup(None, false), vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Notice { text } if text == NO_SUGGESTION));
        {
            let log = log.borrow();
            assert!(log.read.is_empty());
            assert_eq!(log.spoken, [NO_SUGGESTION]);
            assert_eq!(log.tones, ["Wake", "Cancel"]);
            assert_eq!(log.entries[0].result.as_deref(), Some("none"));
        }

        // A bridge from before suggestions: restart that session.
        let (events, log) = run(setup(Some("unused"), true), vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Error { target: Some(t), message } if t == "beta" && message == OLD_BRIDGE_READ));
        let log = log.borrow();
        assert!(log.read.is_empty());
        assert_eq!(log.spoken, [OLD_BRIDGE_READ]);
        assert_eq!(log.entries[0].result.as_deref(), Some("bridgeTooOld"));
    }

    #[test]
    fn switch_the_model_changes_it_where_the_suggestion_would_go_and_says_so() {
        let (proj, mut proj_status) = session("proj");
        proj_status.last_active = 10; // the voice target
        let beta_pane = Block {
            id: "b2".into(),
            is_omp: true,
            omp_session_file: Some("2026-11-10_id-beta.jsonl".into()),
            ..shell()
        };
        let setup = |said: &'static str, blocks: Vec<Block>| Setup {
            cfg: wake_check_off(),
            replies: vec![said],
            sessions: vec![(proj.clone(), proj_status.clone()), session("beta")],
            blocks,
            ..Setup::default()
        };

        // A shell on screen: the voice target's model changes.
        let (events, log) = run(setup("Hey Jarvis, switch the model to Sonnet.", vec![shell()]), vec![block(WAKE)]);
        let line = "proj: Sonnet 5.5, thinking off";
        assert!(matches!(&events[1], Event::Notice { text } if text == line), "{events:?}");
        {
            let log = log.borrow();
            assert_eq!(log.model_sets, ["proj anthropic/claude-sonnet-5-5 -"]);
            assert_eq!(log.spoken, [line]);
            assert_eq!(log.tones, ["Wake", "Sent"]);
            assert!(log.sent.is_empty());
            assert_eq!(kinds_of(&log), ["model"]);
            let e = &log.entries[0];
            assert_eq!(e.target.as_deref(), Some("proj"));
            assert_eq!(e.text.as_deref(), Some("anthropic/claude-sonnet-5-5"));
            assert_eq!(e.result.as_deref(), Some("changed"));
        }

        // omp on screen in Tern: that session's; the model and the level in one phrase.
        let blocks = vec![Block { focused: false, ..shell() }, beta_pane];
        let (events, log) = run(setup("Hey Jarvis, switch to opus with high thinking.", blocks), vec![block(WAKE)]);
        assert!(matches!(&events[1], Event::Notice { text } if text == "beta: Opus 5.5, thinking high"), "{events:?}");
        assert_eq!(log.borrow().model_sets, ["beta anthropic/claude-opus-5-5 high"]);
        assert_eq!(log.borrow().entries[0].text.as_deref(), Some("anthropic/claude-opus-5-5, thinking high"));

        // A dry run changes nothing.
        let mut dry = setup("Hey Jarvis, use the opus model.", vec![shell()]);
        dry.cfg.dry_run = true;
        let (_, log) = run(dry, vec![block(WAKE)]);
        let log = log.borrow();
        assert!(log.model_sets.is_empty());
        assert_eq!(log.entries[0].result.as_deref(), Some("dryRun"));
    }

    #[test]
    fn thinking_phrases_set_or_step_the_level_and_say_what_it_became() {
        const ALL: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh"];
        let setup = |said: &'static str, thinking: &str, levels: &[&str]| {
            let mut model = model_state();
            model.thinking = thinking.into();
            model.levels = levels.iter().map(|l| l.to_string()).collect();
            Setup { cfg: wake_check_off(), replies: vec![said], model, ..Setup::default() }
        };

        // A level the model doesn't take: omp clamps it, and that is said.
        let (events, log) = run(setup("Hey Jarvis, set thinking to maximum.", "off", ALL), vec![block(WAKE)]);
        let line = "proj: Haiku 4.5, thinking extra high (max isn't available)";
        assert!(matches!(&events[1], Event::Notice { text } if text == line), "{events:?}");
        assert_eq!(log.borrow().model_sets, ["proj - max"]);
        assert_eq!(log.borrow().entries[0].text.as_deref(), Some("thinking max"));

        // "think harder" / "think less": the next level the model takes either way.
        let (_, log) = run(setup("Hey Jarvis, think harder.", "low", &["off", "low", "high"]), vec![block(WAKE)]);
        assert_eq!(log.borrow().model_sets, ["proj - high"]);
        assert_eq!(log.borrow().spoken, ["proj: Haiku 4.5, thinking high"]);
        let (_, log) = run(setup("Hey Jarvis, think less.", "low", &["off", "low", "high"]), vec![block(WAKE)]);
        assert_eq!(log.borrow().model_sets, ["proj - off"]);

        // Already at the end, or no levels at all: nothing changes, and that is said.
        let (events, log) = run(setup("Hey Jarvis, think harder.", "xhigh", ALL), vec![block(WAKE)]);
        let why = "proj: thinking is already extra high, the highest it goes.";
        assert!(matches!(&events[1], Event::Notice { text } if text == why), "{events:?}");
        {
            let log = log.borrow();
            assert!(log.model_sets.is_empty());
            assert_eq!(log.tones, ["Wake", "Cancel"]);
            assert_eq!(log.entries[0].result.as_deref(), Some("unchanged"));
        }
        let (_, log) = run(setup("Hey Jarvis, think harder.", "off", &["off"]), vec![block(WAKE)]);
        assert_eq!(log.borrow().spoken, ["proj: this model has no thinking levels. Nothing changed."]);
    }

    #[test]
    fn a_model_name_that_fits_several_or_none_changes_nothing() {
        for (said, why, result) in [
            (
                "Hey Jarvis, switch the model to GPT five.",
                "proj: more than one model matches gpt five: GPT-5.6 Luna or GPT-5.6 Terra. Nothing changed.",
                "ambiguous",
            ),
            (
                "Hey Jarvis, use the opus nine model.",
                "proj: no model matches opus nine. Closest: Opus 5.5. Nothing changed.",
                "noMatch",
            ),
            ("Hey Jarvis, switch the model to llama.", "proj: no model matches llama. Nothing changed.", "noMatch"),
        ] {
            let setup = Setup { cfg: wake_check_off(), replies: vec![said], ..Setup::default() };
            let (events, log) = run(setup, vec![block(WAKE)]);
            assert!(matches!(&events[1], Event::Notice { text } if text == why), "{events:?}");
            let log = log.borrow();
            assert!(log.model_sets.is_empty(), "{said}");
            assert_eq!(log.spoken, [why]);
            assert_eq!(log.tones, ["Wake", "Cancel"]);
            assert_eq!(kinds_of(&log), ["model"]);
            assert_eq!(log.entries[0].result.as_deref(), Some(result));
        }
    }

    #[test]
    fn what_model_says_it_and_an_old_bridge_says_to_restart() {
        let setup = |said: &'static str, old_bridge: bool| Setup {
            cfg: wake_check_off(),
            replies: vec![said],
            old_bridge,
            ..Setup::default()
        };
        let (events, log) = run(setup("Hey Jarvis, which model is it using?", false), vec![block(WAKE)]);
        let line = "proj: Haiku 4.5, thinking off";
        assert!(matches!(&events[1], Event::Notice { text } if text == line), "{events:?}");
        {
            let log = log.borrow();
            assert_eq!(log.spoken, [line]);
            assert_eq!(log.tones, ["Wake"]);
            assert!(log.model_sets.is_empty());
            assert_eq!(kinds_of(&log), ["model"]);
            assert_eq!(log.entries[0].result.as_deref(), Some("read"));
        }

        for said in ["Hey Jarvis, switch the model to opus.", "Hey Jarvis, what's the thinking level?"] {
            let (events, log) = run(setup(said, true), vec![block(WAKE)]);
            assert!(
                matches!(&events[1], Event::Error { target: Some(t), message } if t == "proj" && message == OLD_BRIDGE_MODEL),
                "{events:?}"
            );
            let log = log.borrow();
            assert!(log.model_sets.is_empty());
            assert_eq!(log.spoken, [OLD_BRIDGE_MODEL]);
            assert_eq!(log.entries[0].result.as_deref(), Some("bridgeTooOld"));
        }
    }

    #[test]
    fn model_names_are_said_plainly() {
        let a = model_ref("anthropic", "claude-opus-5-5", "Claude Opus 5.5");
        let b = model_ref("openrouter", "anthropic/claude-opus-5.5", "Claude Opus 5.5");
        let c = model_ref("openai-codex", "gpt-6-luna", "GPT-6 Luna");
        assert_eq!(model_names(&[&a, &b, &c]), "Opus 5.5 on anthropic, Opus 5.5 on openrouter or GPT-6 Luna");
        assert_eq!(model_names(&[&c]), "GPT-6 Luna");
        let none = ModelState { thinking: "off".into(), ..ModelState::default() };
        assert_eq!(model_line("proj", &none, None), "proj: no model, thinking off");
    }

    fn results_of(log: &Log) -> Vec<Option<&str>> {
        log.entries.iter().map(|e| e.result.as_deref()).collect()
    }

    fn shell_in(dir: &str) -> Block {
        Block { cwd: dir.into(), ..shell() }
    }

    #[test]
    fn new_tab_and_start_omp_resolve_the_folder_like_a_session_name() {
        let (mut s, st) = session("proj");
        s.cwd = "D:\\work\\proj".into();
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec![
                "Hey Jarvis, new tab in voice dictate omp.",
                "Hey Jarvis, start omp in proj.",
                "Hey Jarvis, new tab.",
            ],
            blocks: vec![shell_in("C:\\code\\voicedictateomp")],
            sessions: vec![(s, st)],
            ..Setup::default()
        };
        let (events, log) = run(setup, wakes(3));
        let log = log.borrow();
        assert_eq!(
            log.tern,
            [
                r#"NewTab(Launch { cwd: Some("C:\\code\\voicedictateomp"), keep_open: false, command: [] })"#,
                r#"NewTab(Launch { cwd: Some("D:\\work\\proj"), keep_open: false, command: ["omp"] })"#,
                "NewTab(Launch { cwd: None, keep_open: false, command: [] })",
            ]
        );
        assert_eq!(log.spoken, ["New tab 4 in voicedictateomp", "omp started in proj, tab 4", "New tab 4"]);
        assert_eq!(log.tones, ["Wake", "Sent", "Wake", "Sent", "Wake", "Sent"]);
        assert_eq!(kinds_of(&log), ["ternLayout", "ternLayout", "ternLayout"]);
        assert_eq!(results_of(&log), [Some("done"), Some("done"), Some("done")]);
        assert_eq!(log.entries[0].text.as_deref(), Some("new tab in voice dictate omp"));
        assert_eq!(log.entries[0].target.as_deref(), Some("tab 1"));
        assert!(matches!(&events[1], Event::Terminal { block, action } if block == "tab 1" && action == "new tab in voice dictate omp"));
    }

    #[test]
    fn a_folder_nobody_is_in_makes_it_free_speech() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, new tab in the browser."],
            // Not this phrase, so not refused during a game either.
            game: true,
            blocks: vec![shell_in("C:\\code\\voicedictateomp")],
            ..Setup::default()
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.tern.is_empty());
        assert_eq!(log.sent, sent(&[("proj", "(voice) new tab in the browser.")]));
        assert_eq!(kinds_of(&log), ["prompt"]);
    }

    #[test]
    fn commands_in_new_tabs_and_panes_and_ending_a_session_need_a_yes() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec![
                "Hey Jarvis, new tab running cargo test.",
                "No.",
                "Hey Jarvis, split down running npm run dev.",
                "Yes.",
                "Hey Jarvis, end the terminal session scratch.",
                "Yes.",
            ],
            ..Setup::default()
        };
        let reads = vec![block(WAKE), block(0.1), block(0.0), block(WAKE), block(0.1), block(0.0), block(WAKE), block(0.1)];
        let (events, log) = run(setup, reads);
        let questions: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::Confirming { question } => Some(question.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            questions,
            [
                "Open a new tab running cargo test?",
                "Split down running npm run dev?",
                "End the terminal session scratch and everything running in it?",
            ]
        );
        let log = log.borrow();
        assert_eq!(
            log.tern,
            [
                r#"Split { block: "b1", side: Down, launch: Launch { cwd: None, keep_open: false, command: ["npm", "run", "dev"] } }"#,
                r#"KillSession("scratch")"#,
            ]
        );
        assert_eq!(results_of(&log), [Some("declined"), Some("done"), Some("done")]);
        assert_eq!(
            log.spoken,
            [
                "Open a new tab running cargo test?",
                "Split down running npm run dev?",
                "Running npm run dev in the new pane",
                "End the terminal session scratch and everything running in it?",
                "Ended terminal session scratch",
            ]
        );
    }

    #[test]
    fn game_mode_refuses_only_what_may_bring_tern_to_the_front() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, new tab.", "Hey Jarvis, split right.", "Hey Jarvis, next pane.", "Hey Jarvis, float this pane."],
            game: true,
            ..Setup::default()
        };
        let (_, log) = run(setup, wakes(4));
        let log = log.borrow();
        assert_eq!(log.tern, ["Focus(Next)"]);
        assert_eq!(log.spoken, [NOT_IN_GAME, NOT_IN_GAME, NOT_IN_GAME]);
        assert_eq!(results_of(&log), [Some("refused"), Some("refused"), Some("done"), Some("refused")]);
        assert_eq!(log.tones, ["Wake", "Error", "Wake", "Error", "Wake", "Sent", "Wake", "Error"]);
    }

    #[test]
    fn pane_and_view_phrases_act_on_the_tab_showing() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec![
                "Hey Jarvis, rename the tab to Build.",
                "Hey Jarvis, zoom pane.",
                "Hey Jarvis, unzoom.",
                "Hey Jarvis, bigger text.",
                "Hey Jarvis, move this pane to a new tab.",
                "Hey Jarvis, layout studio.",
                "Hey Jarvis, find error.",
                "Hey Jarvis, keep this tab open.",
                "Hey Jarvis, switch to terminal session Default.",
            ],
            ..Setup::default()
        };
        let (_, log) = run(setup, wakes(9));
        let log = log.borrow();
        assert_eq!(
            log.tern,
            [
                r#"RenameTab { block: "b1", name: "Build" }"#,
                "Zoom(true)",
                "Zoom(false)",
                "Font(Bigger)",
                r#"Move { block: "b1", tab: None }"#,
                "Layout(Studio)",
                r#"Find("error")"#,
                r#"KeepOpen { block: "b1", on: true }"#,
                r#"SwitchSession("Default")"#,
            ]
        );
        assert_eq!(
            log.spoken,
            ["Tab renamed to Build", "Not zoomed", "Text size 15", "This tab stays open", "Switched to terminal session Default"]
        );
        let results = results_of(&log);
        assert_eq!(results[2], Some("unchanged"));
        assert!(results.iter().enumerate().all(|(i, r)| i == 2 || *r == Some("done")), "{results:?}");
        assert!(kinds_of(&log).iter().all(|k| k == "ternLayout"));

        // "This pane" with no tab showing.
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, float this pane."],
            blocks: vec![Block { focused: false, ..shell() }],
            ..Setup::default()
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.tern.is_empty());
        assert_eq!(log.spoken, ["No tab is showing"]);
        assert_eq!(results_of(&log), [Some("noTab")]);
    }

    #[test]
    fn tern_phrases_in_a_dry_run_change_nothing() {
        let mut cfg = wake_check_off();
        cfg.dry_run = true;
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, new tab.", "Hey Jarvis, tell me when it's done.", "Hey Jarvis, read the last line."],
            scrollback: "PS C:\\proj> cargo test\n12 passed\nPS C:\\proj>\n",
            read_len: Duration::from_millis(1),
            ..Setup::default()
        };
        let (events, log) = run(setup, wakes(3));
        let log = log.borrow();
        // Reading changes nothing, so it still reads.
        assert_eq!(log.tern, ["b1 scrollback"]);
        assert_eq!(results_of(&log), [Some("dryRun"), Some("dryRun"), Some("read")]);
        assert!(matches!(&events[1], Event::Notice { text } if text == &format!("{DRY_RUN} (new tab)")));
        assert_eq!(log.read, [("12 passed".to_string(), 1500)]);
    }

    #[test]
    fn tell_me_when_its_done_waits_in_the_background_and_reports_like_a_run_done() {
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, tell me when it's done."],
            wait_ends: vec![WaitEnd { tab: "tab 1".into(), outcome: Ok(WaitOutcome::Done(1)) }],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0)]);
        assert!(matches!(events.last(), Some(Event::RunDone { target }) if target == "tab 1"));
        let log = log.borrow();
        assert_eq!(log.tern, ["b1 wait tab 1"]);
        assert_eq!(log.spoken, ["Waiting for tab 1", "tab 1 finished with exit code 1"]);
        assert_eq!(log.tones, ["Wake", "Sent", "Done"]);
        assert_eq!(kinds_of(&log), ["wait"]);
        assert_eq!(results_of(&log), [Some("waiting")]);

        // "never mind" stops a running wait; with none it is an ordinary cancel.
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, tell me when it's done.", "Hey Jarvis, never mind.", "Hey Jarvis, never mind."],
            ..Setup::default()
        };
        let (_, log) = run(setup, wakes(3));
        let log = log.borrow();
        assert_eq!(log.spoken, ["Waiting for tab 1", STOPPED_WAITING]);
        assert_eq!(kinds_of(&log), ["wait", "wait", "cancelled"]);
        assert_eq!(results_of(&log), [Some("waiting"), Some("cancelled"), None]);

        // Without a done sound the line is still said; a failed wait says so.
        let mut cfg = wake_check_off();
        cfg.done_sound = false;
        let setup = Setup {
            cfg,
            replies: vec!["Hey Jarvis, tell me when it's done."],
            wait_ends: vec![
                WaitEnd { tab: "tab 1".into(), outcome: Ok(WaitOutcome::Done(0)) },
                WaitEnd { tab: "tab 1".into(), outcome: Err("block gone".into()) },
            ],
            ..Setup::default()
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.0)]);
        assert!(matches!(events.last(), Some(Event::Error { message, .. }) if message == "block gone"));
        let log = log.borrow();
        assert_eq!(log.spoken, ["Waiting for tab 1", "tab 1 finished", "Couldn't wait for tab 1"]);
        assert_eq!(log.tones, ["Wake", "Sent", "Error"]);
    }

    #[test]
    fn reading_the_scrollback_and_pasting_use_the_default_block() {
        let screen = "PS C:\\proj> cargo build\nerror[E0308]: mismatched types\n  --> src/main.rs:3:5\nerror: could not compile `x`\nPS C:\\proj>\n\n";
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec![
                "Hey Jarvis, read the last error.",
                "Hey Jarvis, read the last 2 lines.",
                "Hey Jarvis, paste git status in the terminal.",
                "Yes.",
            ],
            scrollback: screen,
            read_len: Duration::from_millis(1),
            ..Setup::default()
        };
        let reads = vec![block(WAKE), block(0.0), block(WAKE), block(0.0), block(WAKE), block(0.1)];
        let (_, log) = run(setup, reads);
        let log = log.borrow();
        let read: Vec<&str> = log.read.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(read, ["error[E0308]: mismatched types\nerror: could not compile `x`", "  --> src/main.rs:3:5\nerror: could not compile `x`"]);
        assert_eq!(log.tern, ["b1 scrollback", "b1 scrollback", r#"Paste { block: "b1", text: "git status" }"#]);
        assert_eq!(log.spoken, ["Paste git status?"]);
        assert_eq!(kinds_of(&log), ["terminal", "terminal", "terminal"]);
        assert_eq!(results_of(&log), [Some("read"), Some("read"), Some("done")]);

        // Only omp blocks: there is no terminal to read.
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, read the scrollback."],
            blocks: vec![Block { is_omp: true, ..shell() }],
            ..Setup::default()
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.tern.is_empty());
        assert_eq!(log.spoken, ["Which terminal?"]);
        assert_eq!(results_of(&log), [Some("noBlock")]);
    }

    #[test]
    fn folders_lines_and_prompts() {
        let cwds = ["C:\\a\\inspectionreport2", "", "D:\\voicedictateomp\\", "C:\\b\\ops-bot"];
        assert_eq!(best_folder("inspection report two", cwds.into_iter()), Some("C:\\a\\inspectionreport2"));
        assert_eq!(best_folder("voice dictate omp", cwds.into_iter()), Some("D:\\voicedictateomp\\"));
        assert_eq!(best_folder("ops bot", cwds.into_iter()), Some("C:\\b\\ops-bot"));
        assert_eq!(best_folder("inspection report one", cwds.into_iter()), None);
        assert_eq!(best_folder("the browser", cwds.into_iter()), None);
        assert_eq!(folder_name("D:\\voicedictateomp\\"), "voicedictateomp");
        assert!(is_prompt("PS C:\\proj>") && is_prompt("C:\\proj>"));
        assert!(!is_prompt("PS C:\\proj> cargo test") && !is_prompt("a -> b>"));
        assert_eq!(last_lines("one\n\ntwo\nthree\nPS C:\\x>\n", 2), "two\nthree");
        assert_eq!(last_lines("", 3), "");
        assert_eq!(last_errors("ok\nTest FAILED\nPanic at x\n"), "Test FAILED\nPanic at x");
        // The command typed at a prompt isn't an error, its output is.
        assert_eq!(last_errors("PS C:\\x> echo error: boom\nerror:\nboom\nPS C:\\x>\n"), "error:");
    }

    fn setting_changes(events: &[Event]) -> Vec<SettingChange> {
        events.iter().filter_map(|e| match e { Event::SettingChanged { change } => Some(*change), _ => None }).collect()
    }

    #[test]
    fn asleep_only_wake_up_acts() {
        let said = vec!["Hey Jarvis, go to sleep.", "Hey Jarvis, compact.", "Hey Jarvis, wake up.", "Hey Jarvis, wake up."];
        let (setup, reads) = omp_setup(said, FakeOmp::default());
        let (events, log) = run(setup, reads);
        assert!(events.iter().any(|e| matches!(e, Event::Sleep { asleep: true })));
        assert!(events.iter().any(|e| matches!(e, Event::Sleep { asleep: false })));
        let log = log.borrow();
        assert!(log.omp.is_empty());
        assert_eq!(log.spoken, [ASLEEP, AWAKE, "I'm awake already"]);
        assert_eq!(kinds_of(&log), ["app"; 4]);
        assert_eq!(results(&log), ["done", "asleep", "done", "unchanged"]);
        assert_eq!(log.entries[1].text.as_deref(), Some("compact."));
    }

    #[test]
    fn settings_switched_by_voice_take_effect_at_once_and_are_saved() {
        let said = vec![
            "Hey Jarvis, repeat that.",
            "Hey Jarvis, turn off tones.",
            "Hey Jarvis, repeat that.",
            "Hey Jarvis, tones on.",
            "Hey Jarvis, stop announcing questions.",
            "Hey Jarvis, start announcing questions.",
            "Hey Jarvis, announce all questions.",
            "Hey Jarvis, stop reading replies.",
            "Hey Jarvis, turn off the done sound.",
            "Hey Jarvis, turn on the done sound.",
            "Hey Jarvis, turn off the interpreter.",
            "Hey Jarvis, start asking before running commands.",
        ];
        let (setup, reads) = omp_setup(said, FakeOmp::default());
        let (events, log) = run(setup, reads);
        use SettingChange as S;
        assert_eq!(
            setting_changes(&events),
            [
                S::Tones(false),
                S::Tones(true),
                S::AnnounceQuestions(AnnounceQuestions::Never),
                S::AnnounceQuestions(AnnounceQuestions::Voice),
                S::AnnounceQuestions(AnnounceQuestions::Always),
                S::SpeakReplies(SpeakReplies::Never),
                S::DoneSound(false),
                S::DoneSound(true),
                S::Interpreter(false),
            ]
        );
        let log = log.borrow();
        assert_eq!(
            log.spoken,
            [
                NOTHING_TO_REPEAT,
                "Tones are off",
                "Tones are off",
                "Tones are on",
                "Questions aren't announced",
                "Questions are announced from the sessions you use by voice",
                "Every question is announced",
                "Interpreter replies aren't read aloud",
                "The done sound is off",
                "The done sound is on",
                "The interpreter is off",
                "Commands run only after a yes already",
            ]
        );
        assert_eq!(log.app, ["tones false", "tones true", "watch", "watch", "watch"]);
        assert_eq!(kinds_of(&log), ["app"; 12]);
        assert_eq!(results(&log), [vec!["nothing", "done", "done"], vec!["done"; 8], vec!["unchanged"]].concat());
    }

    #[test]
    fn commands_run_without_asking_only_after_a_spoken_yes() {
        for yes in [true, false] {
            let reply = if yes { "Yes." } else { "No." };
            let setup = Setup { cfg: wake_check_off(), replies: vec!["Hey Jarvis, stop asking before running commands.", reply], ..Setup::default() };
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
            assert!(matches!(&events[1], Event::Confirming { question } if question == CONFIRM_RUN_OFF));
            let changes = setting_changes(&events);
            let log = log.borrow();
            if yes {
                assert_eq!(changes, [SettingChange::ConfirmRun(false)]);
                assert_eq!(log.spoken, [CONFIRM_RUN_OFF, "Commands run without asking"]);
                assert_eq!(results(&log), ["done"]);
            } else {
                assert!(changes.is_empty());
                assert_eq!(log.spoken, [CONFIRM_RUN_OFF]);
                assert_eq!(results(&log), ["declined"]);
            }
        }
    }

    #[test]
    fn speech_rate_steps_within_its_range() {
        let said = vec!["Hey Jarvis, speak faster.", "Hey Jarvis, speak faster.", "Hey Jarvis, speak slower."];
        let (mut setup, reads) = omp_setup(said, FakeOmp::default());
        setup.cfg.speech_rate = 2.75;
        let (events, log) = run(setup, reads);
        assert_eq!(setting_changes(&events), [SettingChange::SpeechRate(3.0), SettingChange::SpeechRate(2.75)]);
        let log = log.borrow();
        assert_eq!(log.app, ["rate 3", "rate 2.75"]);
        assert_eq!(log.spoken, ["Speech rate 3", "Already the fastest speech rate", "Speech rate 2.75"]);
        assert_eq!(results(&log), ["done", "unchanged", "done"]);
    }

    #[test]
    fn the_interpreter_controls_omp_and_the_app_through_its_tools() {
        let setup = Setup {
            omp: FakeOmp { commands: commands(), ..FakeOmp::default() },
            ..interpreted(
                vec!["Hey Jarvis, quiet the beeps and put proj in plan mode with hello typed, then show its context."],
                vec![
                    tool_call("settings", json!({ "action": "set", "path": "feedback.tones", "value": false })),
                    tool_call("omp_session", json!({ "session": "proj", "action": "plan_on" })),
                    tool_call("text_box", json!({ "session": "proj", "action": "set", "text": "hello" })),
                    tool_call("slash_command", json!({ "session": "proj", "command": "/context" })),
                    tool_call("settings", json!({ "action": "set", "path": "feedback.speechRate", "value": 9 })),
                    says("Done."),
                ],
            )
        };
        let (events, log) = run(setup, wakes(1));
        // Tones are off at once; the app saves the edit, no restart.
        assert!(setting_changes(&events).is_empty());
        assert_eq!(settings_edits(&events), [(set_edit("feedback.tones", json!(false)), false)]);
        let log = log.borrow();
        assert_eq!(log.app, ["tones false"]);
        assert_eq!(log.omp, [r#"proj mode {"mode":"plan","action":"enter"}"#, r#"proj composer Set("hello")"#, "proj command /context"]);
        assert_eq!(log.results[0], "settings ok: feedback.tones is now false.");
        assert_eq!(log.results[1], "omp_session ok: proj: plan mode is on");
        assert!(log.results[2].starts_with("text_box ok: "), "{}", log.results[2]);
        assert_eq!(log.results[3], "slash_command ok: proj: ran /context");
        assert!(log.results[4].starts_with("settings error: feedback.speechRate is 9; it must be between 0.5 and 3"), "{}", log.results[4]);
        assert!(log.sent.is_empty());
        assert_eq!(kinds_of(&log), ["interpreted"]);
    }

    #[test]
    fn the_interpreter_can_put_the_app_to_sleep_and_learned_tools_act_without_it() {
        let setup = interpreted(
            vec!["Hey Jarvis, take a break.", "Hey Jarvis, compact.", "Hey Jarvis, wake up."],
            vec![tool_call("settings", json!({ "action": "set", "path": "asleep", "value": true })), says("")],
        );
        let (events, log) = run(setup, wakes(3));
        assert!(events.iter().any(|e| matches!(e, Event::Sleep { asleep: true })));
        assert!(events.iter().any(|e| matches!(e, Event::Sleep { asleep: false })));
        let log = log.borrow();
        assert!(log.omp.is_empty());
        assert_eq!(kinds_of(&log), ["interpreted", "app", "app"]);
        assert_eq!(results_of(&log)[1..], [Some("asleep"), Some("done")]);

        // A mode switched twice for the same words is switched at once the third time.
        let plan = || tool_call("omp_session", json!({ "session": "proj", "action": "plan_on" }));
        let setup = interpreted(vec!["Hey Jarvis, planning time."; 3], vec![plan(), says(""), plan(), says("")]);
        let (events, log) = run(setup, wakes(3));
        assert!(events.iter().any(|e| matches!(e, Event::Learned { .. })));
        let log = log.borrow();
        assert_eq!(log.messages.len(), 2);
        assert_eq!(log.omp, [r#"proj mode {"mode":"plan","action":"enter"}"#; 3]);
        assert_eq!(kinds_of(&log), ["interpreted", "interpreted", "learned"]);
    }

    fn settings_edits(events: &[Event]) -> Vec<(SettingsEdit, bool)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::SettingsEdited { edit, restart, .. } => Some((edit.clone(), *restart)),
                _ => None,
            })
            .collect()
    }

    fn set_edit(path: &str, value: Value) -> SettingsEdit {
        SettingsEdit { op: EditOp::Set, path: path.into(), value }
    }

    #[test]
    fn the_settings_tool_reads_steps_and_asks_as_the_settings_window_checks() {
        let setup = interpreted(
            vec!["Hey Jarvis, talk slower, remember pm two is pm2, and turn yourself off.", "Yes."],
            vec![
                tool_call("settings", json!({ "action": "read", "path": "feedback.speechRate" })),
                tool_call("settings", json!({ "action": "set", "path": "feedback.speechRate", "value": "slower" })),
                tool_call("settings", json!({ "action": "add", "path": "stt.replacements", "value": { "heard": "pm two", "means": "pm2" } })),
                tool_call("settings", json!({ "action": "add", "path": "stt.replacements", "value": { "heard": "PM two", "means": "x" } })),
                tool_call("settings", json!({ "action": "set", "path": "interpreter.enabled", "value": false })),
                tool_call("settings", json!({ "action": "read", "path": "interpreter.enabled" })),
                says("Done."),
            ],
        );
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Turn off the interpreter?")));
        // Saved by the app as edits, all live: no restart.
        let edits = settings_edits(&events);
        assert_eq!(edits.len(), 3, "{edits:?}");
        assert!(edits.iter().all(|(_, restart)| !restart));
        assert_eq!(edits[0].0, set_edit("feedback.speechRate", json!(0.75)));
        assert!(setting_changes(&events).is_empty());
        let log = log.borrow();
        assert_eq!(
            log.results,
            [
                "settings ok: feedback.speechRate: 1.0",
                "settings ok: feedback.speechRate is now 0.75.",
                "settings ok: Added to stt.replacements.",
                "settings error: stt.replacements[1].heard \"PM two\" is in the list twice.",
                "settings ok: interpreter.enabled is now false.",
                "settings ok: interpreter.enabled: false",
            ]
        );
        assert_eq!(log.app, ["rate 0.75"]);
        assert_eq!(log.entries[0].actions.as_ref().unwrap()[3], "settings add stt.replacements {\"heard\":\"PM two\",\"means\":\"x\"} → stt.replacements[1].heard \"PM two\" is in the list twice.");

        // Without a yes, nothing changes.
        let setup = interpreted(
            vec!["Hey Jarvis, turn yourself off.", "No."],
            vec![tool_call("settings", json!({ "action": "set", "path": "interpreter.enabled", "value": false })), says("")],
        );
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(settings_edits(&events).is_empty());
        assert_eq!(log.borrow().results, [format!("settings error: {NOT_DONE}")]);
    }

    #[test]
    fn a_setting_that_needs_a_restart_never_restarts_during_the_turn() {
        let mut cfg = wake_check_off();
        cfg.app_window = true;
        let busy = cfg.busy.clone();
        let setup = Setup {
            cfg,
            ..interpreted(
                vec!["Hey Jarvis, wait a bit longer before you stop listening."],
                vec![
                    tool_call("settings", json!({ "action": "set", "path": "listening.silenceMs", "value": "1500" })),
                    tool_call("read_history", json!({ "count": 1 })),
                    says("Done."),
                ],
            )
        };
        let (events, log) = run(setup, wakes(1));
        assert_eq!(settings_edits(&events), [(set_edit("listening.silenceMs", json!("1500")), true)]);
        // Made against the value confirmed: the app refuses it if that changed meanwhile.
        assert!(events.iter().any(|e| matches!(e, Event::SettingsEdited { old, .. } if *old == json!(1000))));
        let log = log.borrow();
        assert_eq!(
            log.results[0],
            "settings ok: listening.silenceMs is now 1500. It takes effect when listening restarts, right after this."
        );
        // The app restarts only once the listener isn't busy: it was at every step of the turn,
        // after the edit too, and isn't once the utterance is over.
        assert_eq!(log.busy, [true, true, true]);
        assert!(!busy.load(Ordering::SeqCst));
        // `roger listen` has no restart: it applies the next time it starts. (An end word would
        // ask a yes first: settings::needs_yes.)
        let setup = interpreted(
            vec!["Hey Jarvis, let me talk for ninety seconds."],
            vec![tool_call("settings", json!({ "action": "set", "path": "listening.maxUtteranceS", "value": 90 })), says("")],
        );
        let (_, log) = run(setup, wakes(1));
        assert_eq!(log.borrow().results, ["settings ok: listening.maxUtteranceS is now 90. It takes effect the next time roger listen starts."]);
    }

    #[test]
    fn replacements_fix_what_is_heard_before_routing_from_the_next_command_on() {
        let setup = Setup {
            sessions: vec![session("inspectionreport2"), session("proj")],
            ..interpreted(
                vec!["Hey Jarvis, you misheard inspect report, it's inspectionreport2.", "Hey Jarvis, tell inspect report run the tests."],
                vec![
                    tool_call(
                        "settings",
                        json!({ "action": "add", "path": "stt.replacements", "value": { "heard": "inspect report", "means": "inspectionreport2" } }),
                    ),
                    says("Got it."),
                ],
            )
        };
        let (events, log) = run(setup, wakes(2));
        assert_eq!(settings_edits(&events).len(), 1);
        let log = log.borrow();
        // The second command was routed as corrected: a fixed "tell", no interpreter.
        assert_eq!(log.messages.len(), 1);
        assert_eq!(log.sent.len(), 1);
        assert_eq!(log.sent[0].0, "inspectionreport2");
        let e = &log.entries[1];
        assert_eq!(e.heard.as_deref(), Some("Hey Jarvis, tell inspect report run the tests."));
        assert_eq!(e.transcript.as_deref(), Some("Hey Jarvis, tell inspectionreport2 run the tests."));
        // The first one was heard as said: nothing to correct then.
        assert_eq!(log.entries[0].heard, None);
    }

    #[test]
    fn read_history_says_what_was_heard_and_done() {
        let setup = interpreted(
            vec!["Hey Jarvis, have proj run the tests.", "Hey Jarvis, what did you hear?"],
            vec![
                tool_call("prompt_session", json!({ "session": "proj", "text": "run the tests" })),
                says(""),
                tool_call("read_history", json!({ "count": 3 })),
                tool_call("read_history", json!({ "kinds": ["prompt"] })),
                tool_call("read_history", json!({ "count": 99 })),
                says("I heard: have proj run the tests."),
            ],
        );
        let (_, log) = run(setup, wakes(2));
        let log = log.borrow();
        let r = &log.results[1];
        // Only the earlier utterance: this one isn't recorded until its turn ends.
        assert!(r.starts_with("read_history ok: 1. "), "{r}");
        assert!(r.contains(" s ago, wake word \"hey jarvis\"; heard \"Hey Jarvis, have proj run the tests.\"; interpreted; to proj; "), "{r}");
        assert!(r.contains("did: prompt proj: run the tests; result done"), "{r}");
        assert!(!r.contains("\n2."), "{r}");
        assert_eq!(log.results[2], "read_history ok: Nothing in the history.");
        assert!(log.results[3].starts_with("read_history error: Give count as"), "{}", log.results[3]);
        assert_eq!(log.entries[1].actions, Some(vec!["read the history, last 3".to_string(), "read the history".into(), "read the history, last 99 → Give count as a number from 1 to 50.".into()]));
    }

    fn queued(texts: &[&str]) -> Vec<QueuedPrompt> {
        texts
            .iter()
            .enumerate()
            .map(|(i, t)| QueuedPrompt { index: i as u32, text: t.to_string(), kind: omp::QueueKind::FollowUp, images: 0 })
            .collect()
    }

    #[test]
    fn a_misrouted_prompt_is_taken_out_of_the_queue_and_sent_where_it_belongs() {
        let setup = Setup {
            sessions: vec![session("proj"), session("beta")],
            omp: FakeOmp { queue: queued(&["(voice) run the docs", "(voice) run the tests"]), ..FakeOmp::default() },
            ..interpreted(
                vec!["Hey Jarvis, that last one was for beta."],
                vec![
                    tool_call("read_history", json!({ "count": 1 })),
                    tool_call("prompt_queue", json!({ "session": "proj", "action": "read" })),
                    tool_call("prompt_queue", json!({ "session": "proj", "action": "remove", "index": 2 })),
                    tool_call("prompt_queue", json!({ "session": "proj", "action": "remove", "index": 5 })),
                    // Copied from the queue with its voice tag: the tag still goes in once.
                    tool_call("prompt_session", json!({ "session": "beta", "text": "(voice) run the tests" })),
                    says("Moved it to beta."),
                ],
            )
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert_eq!(log.results[1], "prompt_queue ok: 1. (follow-up) \"(voice) run the docs\"\n2. (follow-up) \"(voice) run the tests\"");
        assert_eq!(log.results[2], "prompt_queue ok: Removed. Still queued: 1. (follow-up) \"(voice) run the docs\"");
        assert_eq!(log.results[3], "prompt_queue error: proj has 1 queued prompts; there is no number 5.");
        assert_eq!(log.omp, [r#"proj queue Remove { index: 1, text: "(voice) run the tests" }"#]);
        assert_eq!(log.sent, sent(&[("beta", "(voice) run the tests")]));
        assert_eq!(log.entries[0].target.as_deref(), Some("beta"));
    }

    #[test]
    fn clearing_several_queued_prompts_asks_and_a_changed_queue_is_said() {
        for (reply, cleared) in [("No.", false), ("Yes.", true)] {
            let setup = Setup {
                omp: FakeOmp { queue: queued(&["a", "b"]), ..FakeOmp::default() },
                ..interpreted(
                    vec!["Hey Jarvis, drop everything queued in proj.", reply],
                    vec![tool_call("prompt_queue", json!({ "session": "proj", "action": "clear" })), says("")],
                )
            };
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
            assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Clear the 2 prompts queued in proj?")));
            let log = log.borrow();
            assert_eq!(log.omp, if cleared { vec!["proj queue Clear"] } else { Vec::<&str>::new() });
            let expected = if cleared { "prompt_queue ok: Cleared. Still queued: Nothing is queued." } else { "prompt_queue error: Not done: they didn't say yes." };
            assert_eq!(log.results, [expected]);
        }
        // The queue changed between reading and removing; an old bridge.
        let setup = Setup {
            omp: FakeOmp {
                queue: queued(&["a"]),
                fails: vec![("editQueue", Fail::Refused(409, "the queue changed")), ("queue", Fail::TooOld)],
                ..FakeOmp::default()
            },
            ..interpreted(
                vec!["Hey Jarvis, take that out of proj's queue."],
                vec![
                    tool_call("prompt_queue", json!({ "session": "proj", "action": "read" })),
                    tool_call("prompt_queue", json!({ "session": "proj", "action": "read" })),
                    tool_call("prompt_queue", json!({ "session": "proj", "action": "remove", "index": 1 })),
                    says(""),
                ],
            )
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        // Each fail once: the first read meets the old bridge; the remove a changed queue.
        assert_eq!(log.results[0], "prompt_queue error: Restart that omp session to change its queue by voice.");
        assert_eq!(log.results[1], "prompt_queue ok: 1. (follow-up) \"a\"");
        assert!(log.results[2].starts_with("prompt_queue error: ") && log.results[2].contains("the queue changed"), "{}", log.results[2]);
    }

    #[test]
    fn inspect_project_looks_into_a_sessions_folder_or_a_folder() {
        let (mut proj, st) = session("proj");
        proj.cwd = r"C:\p\proj".into();
        let found = json!({ "root": r"C:\p\proj", "diff": { "files": [{ "path": "src/a.rs", "added": 3, "deleted": 1, "binary": false }] } });
        let setup = Setup {
            sessions: vec![(proj, st), session("bare")],
            omp: FakeOmp { project: found.clone(), ..FakeOmp::default() },
            ..interpreted(
                vec!["Hey Jarvis, what did proj change?"],
                vec![
                    tool_call("inspect_project", json!({ "session": "proj", "action": "diff" })),
                    tool_call("inspect_project", json!({ "folder": r"C:\other", "action": "read", "path": "a.rs", "lines": "1-5" })),
                    tool_call("inspect_project", json!({ "session": "bare", "action": "status" })),
                    tool_call("inspect_project", json!({ "session": "nope", "action": "status" })),
                    says("It changed src/a.rs."),
                ],
            )
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert_eq!(log.projects, [r"C:\p\proj Diff { path: None }", r#"C:\other Read { path: "a.rs", lines: Some((1, 5)) }"#]);
        assert_eq!(log.results[0], format!("inspect_project ok: {found}"));
        assert_eq!(log.results[2], "inspect_project error: That session's folder isn't known.");
        assert_eq!(log.results[3], "inspect_project error: There is no omp session called nope.");
        // Reading only: nothing changed or was sent.
        assert!(log.omp.is_empty() && log.sent.is_empty());
    }

    #[test]
    fn the_projects_of_the_voice_target_and_the_session_on_screen_are_live_hotwords() {
        let (mut proj, mut st) = session("proj");
        // The voice target: the most recently active.
        st.last_active = 2;
        proj.cwd = r"C:\p\proj".into();
        let (mut beta, beta_st) = session("beta");
        beta.cwd = r"C:\p\beta".into();
        let shown = Block { is_omp: true, omp_session_file: Some("2026-11-10_id-beta.jsonl".into()), ..shell() };
        let setup = Setup {
            sessions: vec![(proj, st), (beta, beta_st)],
            blocks: vec![shown],
            omp: FakeOmp { vocabulary: vec!["wakeCheck".into(), "hotwordList".into()], ..FakeOmp::default() },
            replies: vec![PHRASE, "Hey Jarvis, rename wake check."],
            ..Setup::default()
        };
        let (_, log) = run(setup, vec![block(WAKE), block(0.1)]);
        let log = log.borrow();
        assert_eq!(log.vocabulary, [r"C:\p\proj", r"C:\p\beta"]);
        let command = &log.hotwords[1];
        assert!(command.iter().any(|h| h == "wakeCheck") && command.iter().any(|h| h == "hotwordList"), "{command:?}");
        assert_eq!(command.iter().filter(|h| *h == "wakeCheck").count(), 1);
    }

    #[test]
    fn readings_are_learned_and_then_said_without_the_interpreter() {
        let read = || tool_call("settings", json!({ "action": "read", "path": "feedback.speechRate" }));
        let setup = Setup {
            summary: Some(Ok("The speech rate is 1.")),
            read_len: Duration::from_millis(1),
            ..interpreted(vec!["Hey Jarvis, how fast do you talk?"; 3], vec![read(), says("1."), read(), says("1.")])
        };
        let (events, log) = run(setup, wakes(3));
        assert!(events.iter().any(|e| matches!(e, Event::Learned { .. })));
        let log = log.borrow();
        assert_eq!(log.messages.len(), 2);
        assert_eq!(kinds_of(&log), ["interpreted", "interpreted", "learned"]);
        assert!(log.summaries[0].0.contains("1.0"), "{:?}", log.summaries);
        assert_eq!(log.read.last().map(|(t, _)| t.as_str()), Some("The speech rate is 1."));
        assert_eq!(log.entries[2].result.as_deref(), Some("read"));
    }

    /// Tern's real `inspect --json` and `ctl state` answers.
    fn tern_fixtures() -> Option<(Value, Value)> {
        let read = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        Some((read(include_str!("../../../fixtures/tern/inspect.json")), read(include_str!("../../../fixtures/tern/ctl-state.json"))))
    }

    #[test]
    fn read_state_shows_every_tern_session_tab_pane_and_the_view() {
        let (mut proj, st) = session("proj");
        // The omp session in the first tab, by the id ending its session file.
        proj.session_id = "01a1ac67-ec0b-7439-86a7-2ab7818de9b7".into();
        let setup = Setup {
            sessions: vec![(proj, st)],
            tern_state: tern_fixtures(),
            ..interpreted(
                vec!["Hey Jarvis, tell me when the shell is done.", "Hey Jarvis, what's open in Tern?"],
                vec![
                    tool_call("wait_for_done", json!({ "tab": 1 })),
                    says(""),
                    tool_call("read_state", json!({ "scope": "tern" })),
                    says("Three tabs."),
                ],
            )
        };
        let (_, log) = run(setup, wakes(2));
        let log = log.borrow();
        let r = &log.results[1];
        assert!(r.starts_with("read_state ok: Tern sessions:\n- session \"Default\" (on screen):\n  - tab 1 \"BUILDREP\" (shown):\n    - block 3607772528717 "), "{r}");
        for part in [
            r"inspectionreport2; focused in its tab; live; keep open off; omp session proj (idle); quiet for 1 min",
            "  - tab 2 \"CLEAN\":\n",
            r"Temp; focused in its tab; live; keep open off; omp without the voice bridge; quiet for 14 h",
            r"voicedictateomp; focused in its tab; live; keep open off; omp without the voice bridge; working",
            "Window view: focused pane 3607772528717 ",
            "tabs of the session on screen: 1 \"BUILDREP\" (active, busy, 1 pane), 2 \"dictate\" (busy, 1 pane)",
            "Tern sessions: \"Default\" (2 tabs, current); layout tiles; dark appearance (dark theme titanium, light theme light)",
            "text size 13 px (interface 13 px); no floating panes.",
        ] {
            assert!(r.contains(part), "{part}\n{r}");
        }
        assert!(r.ends_with("\nWaiting for tab 1 to finish (wait_for_done)."), "{r}");
        // No omp part for scope tern, and only reads.
        assert!(!r.contains("omp session proj:"), "{r}");
        assert_eq!(log.tern, ["b1 wait tab 1", "inspect", "ctl state"]);
        assert_eq!(log.entries[1].actions, Some(vec!["read the tern state".to_string()]));
        assert_eq!(log.entries[1].result.as_deref(), Some("answered"));
    }

    /// `proj` with a question, a plan review and an approval open.
    fn dialogs() -> (Session, Status) {
        let ask = PendingAsk {
            call_id: "c1".into(),
            questions: vec![
                Question {
                    id: "db".into(),
                    question: "Which database?".into(),
                    options: vec!["Postgres".into(), "SQLite".into()],
                    defaults: vec!["SQLite".into()],
                    ..Question::default()
                },
                Question { id: "name".into(), question: "Your name?".into(), required: true, ..Question::default() },
            ],
        };
        with_pending(
            "proj",
            Pending {
                ask: Some(ask),
                plan_review: Some(PendingPlan { review_id: "r1".into(), title: Some("Add caching".into()) }),
                approvals: vec![PendingApproval { tool_call_id: "t1".into(), tool_name: "bash".into() }],
            },
        )
    }

    #[test]
    fn read_state_reads_each_omp_session_whole() {
        let (mut proj, mut st) = dialogs();
        proj.cwd = r"C:\code\proj".into();
        st.state = "working".into();
        let state = serde_json::from_value(json!({
            "name": "caching", "context": { "tokens": 90000, "window": 200000, "percent": 45 }, "cost": 1.234,
            "modes": { "plan": "active", "goal": "paused", "objective": "ship it" }, "fast": false, "toolsExpanded": true,
            "jobs": [{ "id": "j1", "label": "tests", "status": "running" }], "queued": true,
        }))
        .unwrap();
        let setup = Setup {
            sessions: vec![(proj, st)],
            last: Some("All 212 tests pass.".into()),
            omp: FakeOmp { state, composer: Composer { text: "draft".into(), images: 1 }, ..FakeOmp::default() },
            ..interpreted(
                vec!["Hey Jarvis, what is proj doing?"],
                vec![tool_call("read_state", json!({ "scope": "omp", "session": "proj" })), says("It asks which database.")],
            )
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        let expected = [
            r"read_state ok: omp session proj (in C:\code\proj):",
            "- state: working",
            "- model: Claude Haiku 4.5 (anthropic/claude-haiku-4-5), thinking off; levels it takes: off, minimal, low, medium, high, xhigh; models it can switch to: Claude Haiku 4.5 (anthropic/claude-haiku-4-5), Claude Opus 5.5 (anthropic/claude-opus-5-5), Claude Sonnet 5.5 (anthropic/claude-sonnet-5-5), Claude Sonnet 5.5 (openrouter/anthropic/claude-sonnet-5.5), GPT-5.6 Luna (openai-codex/gpt-5.6-luna), GPT-5.6 Terra (openai-codex/gpt-5.6-terra)",
            "- session: name \"caching\"; context 45% full (90000 of 200000 tokens); cost $1.23; plan mode on, vibe mode off, loop off, goal paused (\"ship it\"); fast mode off; tool output expanded; jobs: tests (running); prompts queued behind the running turn",
            "- text box: \"draft\" and 1 pasted image",
            "- open dialogs: questions (ask): db \"Which database?\" {options: Postgres | SQLite, default: SQLite}; name \"Your name?\" {text, required} / plan review \"Add caching\" / tool approvals waiting: bash",
            "- last reply: All 212 tests pass.",
        ];
        assert_eq!(log.results, [expected.join("\n")]);
        // The per-turn state says what waits for the user, without extra calls.
        assert!(log.messages[0].contains("proj (working, asks a question, plan waiting for review, approval waiting: bash)"), "{}", log.messages[0]);
        assert!(log.omp.is_empty() && log.sent.is_empty() && log.answers.is_empty());
    }

    #[test]
    fn read_state_all_says_what_an_old_bridge_cant_tell_and_who_isnt_answering() {
        let (gone, _) = session("gone");
        let setup = Setup {
            skipped: vec![gone],
            old_bridge: true,
            omp: FakeOmp { fails: vec![("composer", Fail::TooOld)], ..FakeOmp::default() },
            ..interpreted(vec!["Hey Jarvis, what's going on?"], vec![tool_call("read_state", json!({ "scope": "all" })), says("Not much.")])
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        let r = &log.results[0];
        // No Tern in this test: said, and the rest is still read.
        assert!(r.starts_with("read_state ok: Tern: unknown (no Tern here)\n\nomp session proj:\n- state: idle\n"), "{r}");
        assert!(r.contains("\n- model: bridge too old (restart that omp session to read this)\n"), "{r}");
        assert!(r.contains("\n- session: context unknown; cost unknown; no modes in this session;"), "{r}");
        assert!(r.contains("\n- text box: bridge too old (restart that omp session to read this)\n- open dialogs: none\n- last reply: none"), "{r}");
        assert!(r.ends_with("\n\nomp session gone: not answering"), "{r}");
        assert!(log.model_sets.is_empty());
    }

    #[test]
    fn set_model_reuses_the_model_phrases() {
        let set = |args: Value| tool_call("set_model", args);
        let setup = interpreted(
            vec!["Hey Jarvis, put proj on opus and think a bit more, then sonnet on openrouter."],
            vec![
                set(json!({ "session": "proj", "model": "opus" })),
                set(json!({ "session": "proj", "model": "gpt 5" })),
                set(json!({ "session": "proj", "thinking": "up" })),
                set(json!({ "session": "proj", "model": "openrouter/anthropic/claude-sonnet-5.5", "thinking": "max" })),
                set(json!({ "session": "proj", "thinking": "down" })),
                set(json!({ "session": "proj" })),
                says("Done."),
            ],
        );
        let (events, log) = run(setup, wakes(1));
        assert!(events.iter().any(|e| matches!(e, Event::Notice { text } if text == "proj: Opus 5.5, thinking off")), "{events:?}");
        let log = log.borrow();
        assert_eq!(
            log.results,
            [
                "set_model ok: proj: Opus 5.5, thinking off",
                "set_model error: proj: more than one model matches gpt 5: GPT-5.6 Luna or GPT-5.6 Terra. Nothing changed.",
                "set_model ok: proj: Opus 5.5, thinking minimal",
                // omp clamps a level the model doesn't take, and that is said.
                "set_model ok: proj: Sonnet 5.5, thinking extra high (max isn't available)",
                "set_model ok: proj: Sonnet 5.5, thinking high",
                "set_model error: Give a model, a thinking level, or both.",
            ]
        );
        assert_eq!(
            log.model_sets,
            [
                "proj anthropic/claude-opus-5-5 -",
                "proj - minimal",
                "proj openrouter/anthropic/claude-sonnet-5.5 max",
                "proj - high",
            ]
        );
        let e = &log.entries[0];
        assert_eq!(e.actions.as_ref().unwrap()[0], "proj: model opus");
        assert_eq!(e.actions.as_ref().unwrap()[2], "proj: thinking up");
        assert_eq!(e.result.as_deref(), Some("done"));
    }

    #[test]
    fn set_model_on_an_old_bridge_says_to_restart() {
        let setup = Setup {
            old_bridge: true,
            ..interpreted(vec!["Hey Jarvis, proj on opus."], vec![tool_call("set_model", json!({ "session": "proj", "model": "opus" })), says("")])
        };
        let (_, log) = run(setup, wakes(1));
        assert_eq!(log.borrow().results, [format!("set_model error: {OLD_BRIDGE_MODEL}.")]);
    }

    #[test]
    fn answer_dialog_answers_as_the_spoken_answers_do() {
        let answer = |args: Value| tool_call("answer_dialog", args);
        let setup = Setup {
            sessions: vec![dialogs()],
            ..interpreted(
                vec!["Hey Jarvis, answer everything in proj."],
                vec![
                    answer(json!({ "session": "proj", "kind": "ask", "answers": [
                        { "id": "db", "selected": ["postgres"] }, { "id": "name", "custom": "Sam" }] })),
                    answer(json!({ "session": "proj", "kind": "ask", "answers": [{ "id": "db", "selected": ["MySQL"] }] })),
                    answer(json!({ "session": "proj", "kind": "plan", "choice": "refine", "feedback": "add tests" })),
                    answer(json!({ "session": "proj", "kind": "approval", "decision": "approve" })),
                    answer(json!({ "session": "proj", "kind": "approval", "decision": "deny" })),
                    answer(json!({ "session": "proj", "kind": "approval", "decision": "deny", "reason": "use the tests" })),
                    says("Done."),
                ],
            )
        };
        let (events, log) = run(setup, wakes(1));
        // Recorded and printed as given, like a spoken answer: each question's options or text, the
        // plan choice with its feedback, the decision.
        let answered: Vec<&str> = events.iter().filter_map(|e| if let Event::Answered { text, .. } = e { Some(text.as_str()) } else { None }).collect();
        assert_eq!(answered, ["Postgres; Sam", "refine: add tests", "approve"]);
        let line = events.iter().find(|e| matches!(e, Event::Answered { .. })).and_then(Event::line).unwrap();
        assert_eq!(line, "→ proj: answered \"Postgres; Sam\"");
        assert!(events.iter().any(|e| matches!(e, Event::Denied { reason, .. } if reason == "use the tests")));
        let log = log.borrow();
        assert_eq!(
            log.results,
            [
                "answer_dialog ok: proj: answers sent",
                "answer_dialog error: Question db has no option MySQL; its options are: Postgres | SQLite.",
                "answer_dialog ok: proj: plan review answered: refine",
                "answer_dialog ok: proj: approved bash once",
                "answer_dialog ok: proj: denied bash",
                "answer_dialog ok: proj: denied every waiting approval, telling it \"deny: use the tests\"",
            ]
        );
        assert_eq!(log.answers, ["proj ask c1 db=Postgres name=\"Sam\"", "proj plan r1 refine Some(\"add tests\")"]);
        assert_eq!(log.omp, ["proj approval t1 approve", "proj approval t1 deny"]);
        assert_eq!(log.sent, sent(&[("proj", "deny: use the tests")]));
        assert_eq!(log.modes, ["steer"]);
        let e = &log.entries[0];
        assert_eq!(e.actions.as_ref().unwrap()[0], "proj: answer db=postgres, name=\"Sam\"");
        assert_eq!(e.actions.as_ref().unwrap()[2], "proj: plan review refine \"add tests\"");
        assert_eq!(e.actions.as_ref().unwrap()[5], "proj: deny the tool call: use the tests");
        assert_eq!(e.result.as_deref(), Some("done"));
    }

    #[test]
    fn answer_dialog_on_a_closed_or_missing_dialog_is_an_error() {
        let answer = |args: Value| tool_call("answer_dialog", args);
        let setup = Setup {
            sessions: vec![dialogs(), session("beta")],
            still_open: false,
            omp: FakeOmp {
                fails: vec![
                    ("approval", Fail::Refused(409, "that approval is not open")),
                    // Several open: the dialog can't be answered from here, so the steer denies them all.
                    ("approval", Fail::Refused(409, "more than one approval is open; answer them on the keyboard")),
                ],
                ..FakeOmp::default()
            },
            ..interpreted(
                vec!["Hey Jarvis, answer proj."],
                vec![
                    answer(json!({ "session": "proj", "kind": "ask", "answers": [] })),
                    answer(json!({ "session": "proj", "kind": "plan", "choice": "execute" })),
                    answer(json!({ "session": "proj", "kind": "approval", "decision": "approve" })),
                    answer(json!({ "session": "proj", "kind": "approval", "decision": "deny" })),
                    answer(json!({ "session": "beta", "kind": "plan", "choice": "execute" })),
                    says("They were already closed."),
                ],
            )
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert_eq!(
            log.results,
            [
                format!("answer_dialog error: {CLOSED}."),
                format!("answer_dialog error: {PLAN_CLOSED}."),
                format!("answer_dialog error: {APPROVAL_CLOSED}."),
                "answer_dialog ok: proj: denied every waiting approval, telling it \"deny: denied by voice\"".into(),
                "answer_dialog error: No plan review is open in that session.".to_string(),
            ]
        );
        // With no answers, an ask keeps what its form preselects.
        assert_eq!(log.answers, ["proj ask c1 ", "proj plan r1 execute None"]);
        assert_eq!(log.sent, sent(&[("proj", "deny: denied by voice")]));
    }

    fn row(label: &str) -> ScreenItem {
        ScreenItem { label: label.into(), ..ScreenItem::default() }
    }

    /// omp's TUI with a list titled `title` in front, row `index` highlighted.
    fn list(title: &str, labels: &[&str], index: u32) -> Screen {
        let view = ScreenView {
            kind: ScreenKind::Select,
            title: Some(title.into()),
            items: Some(labels.iter().map(|l| row(l)).collect()),
            index: Some(index),
            ..ScreenView::default()
        };
        Screen { focus: Some(view), ..Screen::default() }
    }

    /// Only the text box, holding `text`.
    fn text_box_only(text: &str) -> Screen {
        Screen { focus: Some(ScreenView { kind: ScreenKind::Editor, text: Some(text.into()), ..ScreenView::default() }), ..Screen::default() }
    }

    fn element(role: &str, name: &str, actions: &[&str]) -> UiElement {
        UiElement {
            role: role.into(),
            name: name.into(),
            description: None,
            value: None,
            selector: Some(format!("#{}", name.replace(' ', "-"))),
            enabled: true,
            checked: None,
            expanded: None,
            popup: false,
            selected: false,
            focused: false,
            actions: actions.iter().map(|a| a.to_string()).collect(),
            omp: false,
        }
    }

    /// Tern's window: two buttons, a menu button, a menu's items and omp's own Rewind button.
    fn tern_window() -> Vec<UiElement> {
        vec![
            element("Button", "Split right", &["click", "focus"]),
            element("Button", "Close tab", &["click"]),
            UiElement { expanded: Some(false), ..element("Button", "More", &["expand", "focus"]) },
            element("MenuItem", "Copy", &["click"]),
            element("MenuItem", "Paste", &["click"]),
            UiElement { omp: true, ..element("Button", "Rewind", &["click"]) },
        ]
    }

    fn screen_setup(replies: Vec<&'static str>, ui: FakeUi) -> Setup {
        Setup { cfg: wake_check_off(), replies, ui, ..Setup::default() }
    }

    fn ui_results(log: &Log) -> Vec<String> {
        log.entries.iter().map(|e| e.result.clone().unwrap_or_default()).collect()
    }

    #[test]
    fn what_is_on_screen_is_said_briefly_for_omp_and_tern() {
        let ui = FakeUi {
            screen: list("Switch Model", &["Claude Haiku 4.5", "Claude Sonnet 4.6"], 0),
            tree: tern_window(),
            ..FakeUi::default()
        };
        let setup = screen_setup(vec!["Hey Jarvis, what's on screen?", "Hey Jarvis, what can I press in Tern?"], ui);
        let (_, log) = run(setup, wakes(2));
        let log = log.borrow();
        assert_eq!(
            log.spoken,
            [
                "proj: a list, Switch Model, 2 rows, Claude Haiku 4.5 highlighted, rows: Claude Haiku 4.5, Claude Sonnet 4.6.",
                // omp's own Rewind button is left out.
                "Tern: 5 things to press: Split right, Close tab, More, Copy, Paste",
            ]
        );
        assert!(log.ui.is_empty());
        assert_eq!(kinds_of(&log), ["ui", "ui"]);
        assert_eq!(ui_results(&log), ["read", "read"]);
        assert_eq!(log.entries[0].text.as_deref(), Some("what's on screen"));
        assert_eq!(log.entries[1].target.as_deref(), Some("Tern"));

        // Only the text box: nothing open, and whether it has text. More than 5 rows: counted.
        for (screen, said) in [
            (text_box_only("half a prompt"), "proj: nothing open; the text box has text."),
            (list("Models", &["a", "b", "c", "d", "e", "f"], 5), "proj: a list, Models, 6 rows, f highlighted."),
        ] {
            let setup = screen_setup(vec!["Hey Jarvis, what am I looking at?"], FakeUi { screen, ..FakeUi::default() });
            let (_, log) = run(setup, wakes(1));
            assert_eq!(log.borrow().spoken, [said]);
        }
    }

    #[test]
    fn screen_phrases_move_pick_type_and_close_in_the_session_on_screen() {
        let ui = FakeUi { screen: list("Switch Model", &["Claude Haiku 4.5", "Claude Sonnet 4.6", "GPT-5.6 Luna"], 0), ..FakeUi::default() };
        let said = vec![
            "Hey Jarvis, down.",
            "Hey Jarvis, up 2.",
            "Hey Jarvis, next page.",
            "Hey Jarvis, pick sonnet 4.6.",
            "Hey Jarvis, pick number 3.",
            "Hey Jarvis, enter.",
            "Hey Jarvis, escape.",
            "Hey Jarvis, search for luna.",
        ];
        let (_, log) = run(screen_setup(said, ui), wakes(8));
        let log = log.borrow();
        assert_eq!(
            log.ui,
            [
                "proj Down",
                "proj Up",
                "proj Up",
                "proj PageDown",
                "proj Choose { index: 1, label: \"Claude Sonnet 4.6\" }",
                "proj Choose { index: 2, label: \"GPT-5.6 Luna\" }",
                "proj Choose { index: 0, label: \"Claude Haiku 4.5\" }",
                "proj Escape",
                "proj Type(\"luna\")",
            ]
        );
        let texts: Vec<&str> = log.entries.iter().map(|e| e.text.as_deref().unwrap_or_default()).collect();
        assert_eq!(texts, ["down", "up 2", "next page", "pick \"sonnet 4.6\"", "pick 3", "enter", "escape", "type \"luna\""]);
        assert!(kinds_of(&log).iter().all(|k| k == "ui"));
        assert!(ui_results(&log).iter().all(|r| r == "done"));
        // After a move the highlighted row is said; the list is still open after the others.
        assert_eq!(log.spoken[0], "Claude Haiku 4.5");
        assert_eq!(log.spoken[5], "proj: Switch Model open");
        assert_eq!(log.spoken[7], "3 rows, Claude Haiku 4.5 highlighted");

        // Once it closes: what was chosen, or "closed".
        let ui = FakeUi {
            screen: list("Switch Model", &["Claude Haiku 4.5", "Claude Sonnet 4.6"], 0),
            after: Some(text_box_only("")),
            ..FakeUi::default()
        };
        let (_, log) = run(screen_setup(vec!["Hey Jarvis, pick 2.", "Hey Jarvis, close that."], ui), wakes(2));
        assert_eq!(log.borrow().spoken, ["proj: Claude Sonnet 4.6 chosen", "proj: closed"]);

        // A row past the end, and the bridge's own refusal, are said.
        let ui = FakeUi { screen: list("Switch Model", &["Claude Haiku 4.5", "Claude Sonnet 4.6"], 0), ..FakeUi::default() };
        let setup = Setup {
            omp: FakeOmp { fails: vec![("operate", Fail::Refused(400, "several rows match \"claude\": Claude Haiku 4.5, Claude Sonnet 4.6"))], ..FakeOmp::default() },
            ..screen_setup(vec!["Hey Jarvis, pick 5.", "Hey Jarvis, pick claude."], ui)
        };
        let (_, log) = run(setup, wakes(2));
        let log = log.borrow();
        assert_eq!(log.spoken, ["proj: there are only 2 rows", "proj: several rows match \"claude\": Claude Haiku 4.5, Claude Sonnet 4.6"]);
        assert_eq!(ui_results(&log), ["refused", "refused"]);
    }

    #[test]
    fn a_named_session_takes_the_phrase() {
        let (beta, st) = session("beta");
        let setup = Setup {
            sessions: vec![session("proj"), (beta, st)],
            ..screen_setup(vec!["Hey Jarvis, in beta, down.", "Hey Jarvis, in nobody, down."], FakeUi { screen: list("Resume", &["a", "b"], 0), ..FakeUi::default() })
        };
        let (_, log) = run(setup, wakes(2));
        let log = log.borrow();
        assert_eq!(log.ui, ["beta Down"]);
        assert_eq!(log.entries[0].text.as_deref(), Some("in beta: down"));
        assert_eq!(log.spoken[1], "There is no omp session called nobody");
    }

    #[test]
    fn open_dialogs_keep_their_answers_and_the_screen_is_left_alone() {
        let ui = || FakeUi { screen: list("Which database?", &["Postgres", "SQLite"], 0), ..FakeUi::default() };
        // One question open: "pick SQLite" answers it as before; a pick it can't take, and
        // "enter", say how to answer instead of pressing anything.
        let setup = Setup {
            sessions: vec![with_pending("proj", Pending { ask: Some(ask()), ..Pending::default() })],
            ..screen_setup(vec!["Hey Jarvis, pick SQLite.", "Hey Jarvis, pick number 3.", "Hey Jarvis, enter."], ui())
        };
        let (_, log) = run(setup, wakes(3));
        let log = log.borrow();
        assert_eq!(log.answers, ["proj ask c1 q1=SQLite"]);
        assert!(log.ui.is_empty());
        assert_eq!(kinds_of(&log), ["answer", "ui", "ui"]);
        assert_eq!(log.spoken, ["proj asks a question: say your answer, an option or its number"; 2]);

        // A tool approval: "confirm" is a yes, told how to answer as before; "enter" isn't one.
        let approval = Pending { approvals: vec![PendingApproval { tool_call_id: "t1".into(), tool_name: "bash".into() }], ..Pending::default() };
        let setup = Setup {
            sessions: vec![with_pending("proj", approval)],
            ..screen_setup(vec!["Hey Jarvis, confirm.", "Hey Jarvis, enter."], ui())
        };
        let (_, log) = run(setup, wakes(2));
        let log = log.borrow();
        assert_eq!(log.spoken, [APPROVE_HOW.to_string(), format!("proj waits for approval: {APPROVE_HOW}")]);
        assert_eq!(ui_results(&log), ["approveHow", "refused"]);
        assert!(log.ui.is_empty() && log.omp.is_empty());

        // A plan review: the screen isn't touched either.
        let plan = Pending { plan_review: Some(PendingPlan { review_id: "r1".into(), title: None }), ..Pending::default() };
        let setup = Setup { sessions: vec![with_pending("proj", plan)], ..screen_setup(vec!["Hey Jarvis, down."], ui()) };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert_eq!(log.spoken, ["proj has a plan to review: say approve the plan, refine it, compact, or save the plan"]);
        assert!(log.ui.is_empty() && log.answers.is_empty());
    }

    #[test]
    fn choosing_what_ends_or_deletes_something_waits_for_a_spoken_yes() {
        let confirm = Screen {
            focus: Some(ScreenView {
                kind: ScreenKind::Confirm,
                title: Some("Delete this session?".into()),
                items: Some(vec![row("Yes"), row("No")]),
                index: Some(0),
                ..ScreenView::default()
            }),
            ..Screen::default()
        };
        for (reply, pressed) in [("No.", false), ("Yes.", true)] {
            let setup = screen_setup(vec!["Hey Jarvis, enter.", reply], FakeUi { screen: confirm.clone(), ..FakeUi::default() });
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
            assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "proj asks: Delete this session. Confirm it?")));
            let log = log.borrow();
            assert_eq!(log.ui, if pressed { vec!["proj Choose { index: 0, label: \"Yes\" }".to_string()] } else { Vec::new() });
            assert_eq!(ui_results(&log), [if pressed { "done" } else { "declined" }]);
        }
        // Its "No" needs no yes; a list row named for deleting does.
        let (_, log) = run(screen_setup(vec!["Hey Jarvis, pick no."], FakeUi { screen: confirm, ..FakeUi::default() }), wakes(1));
        assert_eq!(log.borrow().ui, ["proj Choose { index: 1, label: \"No\" }"]);
        let rows = list("Sessions", &["Resume", "Delete session"], 0);
        let (events, log) = run(screen_setup(vec!["Hey Jarvis, pick 2.", "No."], FakeUi { screen: rows, ..FakeUi::default() }), vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Choose Delete session in proj?")));
        assert!(log.borrow().ui.is_empty());
    }

    #[test]
    fn with_only_the_text_box_moves_are_refused_and_words_stay_free_speech() {
        let setup = screen_setup(
            vec!["Hey Jarvis, down.", "Hey Jarvis, type hello world.", "Hey Jarvis, pick sonnet."],
            FakeUi { screen: text_box_only(""), ..FakeUi::default() },
        );
        let (_, log) = run(setup, wakes(3));
        let log = log.borrow();
        // Nothing is typed into the text box through the screen: dictation goes its own way.
        assert!(log.ui.is_empty());
        assert_eq!(log.spoken, ["proj: nothing is open"]);
        assert_eq!(log.sent, sent(&[("proj", "(voice) type hello world."), ("proj", "(voice) pick sonnet.")]));
        assert_eq!(kinds_of(&log), ["ui", "prompt", "prompt"]);
    }

    #[test]
    fn tern_buttons_menus_and_the_palette_by_voice() {
        let palette = Palette {
            query: "split".into(),
            scope: None,
            rows: vec![
                tern::PaletteRow { name: "Split right Ctrl Shift Enter".into(), selected: true },
                tern::PaletteRow { name: "Split down".into(), selected: false },
            ],
        };
        let ui = FakeUi { tree: tern_window(), palette, screen: list("x", &["a"], 0), ..FakeUi::default() };
        let said = vec![
            "Hey Jarvis, press split right.",
            "Hey Jarvis, open the more menu.",
            "Hey Jarvis, palette split.",
            "Hey Jarvis, close the menu.",
            "Hey Jarvis, command palette.",
            // omp's own button is never pressed through Tern: free speech.
            "Hey Jarvis, press rewind.",
        ];
        let (_, log) = run(screen_setup(said, ui), wakes(6));
        let log = log.borrow();
        assert_eq!(log.ui, ["Click(\"#Split-right\")", "Expand(\"#More\")", "palette Some(\"split\")", "CloseMenu", "palette None"]);
        assert_eq!(
            log.spoken[..4],
            [
                "Pressed Split right",
                "More menu open: Copy, Paste",
                "Palette, 2 rows: Split right Ctrl Shift Enter (highlighted), Split down",
                "Menu closed",
            ]
        );
        assert_eq!(log.sent, sent(&[("proj", "(voice) press rewind.")]));
        assert_eq!(log.entries[0].target.as_deref(), Some("Tern"));

        // A button that closes something waits for a yes.
        for (reply, pressed) in [("No.", false), ("Yes.", true)] {
            let setup = screen_setup(vec!["Hey Jarvis, press close tab.", reply], FakeUi { tree: tern_window(), ..FakeUi::default() });
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
            assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Press Close tab in Tern?")));
            assert_eq!(log.borrow().ui, if pressed { vec!["Click(\"#Close-tab\")".to_string()] } else { Vec::new() });
        }

        // Two names alike: which one?
        let tree = vec![element("Button", "Split right", &["click"]), element("Button", "Split down", &["click"])];
        let (_, log) = run(screen_setup(vec!["Hey Jarvis, press split."], FakeUi { tree, ..FakeUi::default() }), wakes(1));
        assert_eq!(log.borrow().spoken, ["Which one: Split right or Split down?"]);
    }

    #[test]
    fn a_yes_acts_only_on_what_it_was_asked_about() {
        // Tern: by the time of the "yes" the button asked about is gone, or another took its name.
        let gone = vec![element("Button", "Split right", &["click"])];
        let other = vec![UiElement { selector: Some("#other".into()), ..element("Button", "Close tab", &["click"]) }];
        for after in [gone, other] {
            let ui = FakeUi { tree: tern_window(), next_trees: vec![tern_window(), after], ..FakeUi::default() };
            let (_, log) = run(screen_setup(vec!["Hey Jarvis, press close tab.", "Yes."], ui), vec![block(WAKE), block(0.1), block(0.2)]);
            let log = log.borrow();
            assert!(log.ui.is_empty(), "{:?}", log.ui);
            assert_eq!(log.spoken.last().map(String::as_str), Some("Tern: it changed; say it again"));
            assert_eq!(ui_results(&log), ["refused"]);
        }
    }

    #[test]
    fn the_yes_check_uses_the_row_the_bridge_would_choose() {
        let row = |label: &str, description: Option<&str>| ScreenRow { index: 0, label: label.into(), description: description.map(Into::into) };
        let view = |kind: ScreenKind, title: &str, text: Option<&str>| ScreenView { kind, title: Some(title.into()), text: text.map(Into::into), ..ScreenView::default() };
        // A yes/no question nested in /resume: its question names the delete; "No" never asks.
        let confirm = view(ScreenKind::Confirm, "Delete session?", Some("Delete session? This removes the session file."));
        assert_eq!(row_question("proj", &confirm, &row("Yes", None)).as_deref(), Some("proj asks: Delete session? This removes the session file. Confirm it?"));
        assert_eq!(row_question("proj", &confirm, &row("No", None)), None);
        // A row matched by its description, or a list whose title is about ending something.
        let list = view(ScreenKind::Select, "Sessions", None);
        assert_eq!(row_question("proj", &list, &row("Old work", Some("delete this session"))).as_deref(), Some("Choose Old work in proj?"));
        assert_eq!(row_question("proj", &view(ScreenKind::Select, "Kill which job?", None), &row("job 3", None)).as_deref(), Some("Choose job 3 in proj?"));
        assert_eq!(row_question("proj", &view(ScreenKind::Select, "Switch Model", None), &row("Claude Sonnet 4.6", None)), None);
    }

    #[test]
    fn typed_text_never_holds_control_keys() {
        let setup = Setup {
            cfg: wake_check_off(),
            ui: FakeUi { screen: list("Resume Session", &["old", "new"], 0), ..FakeUi::default() },
            interpreter: Some(vec![
                tool_call("operate_ui", json!({ "target": "omp", "action": "type", "text": "x\u{7f}\r" })),
                tool_call("operate_ui", json!({ "target": "tern", "action": "type", "text": "ls\r" })),
                says("Done."),
            ]),
            replies: vec!["Hey Jarvis, clear the filter in proj."],
            ..Setup::default()
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.ui.is_empty(), "{:?}", log.ui);
        let refused = "The text to type can't hold control keys; say enter, escape or backspace instead";
        assert_eq!(log.results[..2], [format!("operate_ui error: {refused}"), format!("operate_ui error: {refused}")]);
    }

    #[test]
    fn a_menu_opens_only_from_what_offers_one() {
        // "Pane menu" opens on a click and says it has a menu; "Close tab" offers neither.
        let tree = vec![
            UiElement { popup: true, ..element("Button", "Pane menu", &["click", "focus"]) },
            element("Button", "Close tab", &["click"]),
            element("MenuItem", "Paste", &["click"]),
        ];
        let ui = FakeUi { tree, ..FakeUi::default() };
        let (_, log) = run(screen_setup(vec!["Hey Jarvis, open the pane menu.", "Hey Jarvis, open the close tab menu."], ui), wakes(2));
        let log = log.borrow();
        assert_eq!(log.ui, ["Click(\"#Pane-menu\")"]);
        assert_eq!(log.spoken[0], "Pane menu open: Paste");
        // Not a menu: free speech, never a click.
        assert_eq!(log.sent, sent(&[("proj", "(voice) open the close tab menu.")]));
    }

    #[test]
    fn said_labels_leave_out_omps_icon_glyphs() {
        assert_eq!(said_label("anthropic/claude-haiku-4-5 \u{f111}"), "anthropic/claude-haiku-4-5");
        assert_eq!(said_label("\u{f0e7e}  Delete  session "), "Delete session");
    }

    #[test]
    fn during_a_game_tern_window_actions_are_refused_and_omp_screen_ones_are_not() {
        let ui = FakeUi { tree: tern_window(), screen: list("Switch Model", &["a", "b"], 0), ..FakeUi::default() };
        let setup = Setup {
            game: true,
            ..screen_setup(vec!["Hey Jarvis, press split right.", "Hey Jarvis, palette.", "Hey Jarvis, down.", "Hey Jarvis, what can I press in Tern?"], ui)
        };
        let (_, log) = run(setup, wakes(4));
        let log = log.borrow();
        let refused = format!("{NOT_IN_GAME}: Tern's window may come to the front");
        assert_eq!(log.spoken[..2], [refused.clone(), refused]);
        // omp's screen is operated in its own process; reading Tern's window changes nothing.
        assert_eq!(log.ui, ["proj Down"]);
        assert_eq!(ui_results(&log), ["refused", "refused", "done", "read"]);
    }

    #[test]
    fn with_tern_palette_or_menu_open_moving_and_choosing_go_there() {
        let mut rows = vec![element("ListBoxOption", "Split right", &["click"]), element("ListBoxOption", "Close all tabs", &["click"])];
        rows[0].selected = true;
        let state = UiState { palette: Some("s".into()), ..UiState::default() };
        let ui = FakeUi { tree: rows.clone(), state: state.clone(), screen: list("x", &["a"], 0), ..FakeUi::default() };
        let (_, log) = run(screen_setup(vec!["Hey Jarvis, down.", "Hey Jarvis, type close.", "Hey Jarvis, escape."], ui), wakes(3));
        let log = log.borrow();
        assert_eq!(log.ui, ["Key(\"ArrowDown\")", "Type(\"close\")", "Key(\"Escape\")"]);
        assert_eq!(log.spoken[0], "Split right");

        // Enter on a highlighted row that closes something asks first.
        rows[0].selected = false;
        rows[1].selected = true;
        let ui = FakeUi { tree: rows, state, ..FakeUi::default() };
        let (events, log) = run(screen_setup(vec!["Hey Jarvis, enter.", "No."], ui), vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Choose Close all tabs in Tern?")));
        assert!(log.borrow().ui.is_empty());

        // A menu: Escape closes it.
        let ui = FakeUi { state: UiState { menu_open: true, ..UiState::default() }, ..FakeUi::default() };
        let (_, log) = run(screen_setup(vec!["Hey Jarvis, go back."], ui), wakes(1));
        assert_eq!(log.borrow().ui, ["CloseMenu"]);
    }

    #[test]
    fn the_settings_window_opens_by_voice_only_in_the_app_and_never_during_a_game() {
        let windows = |events: &[Event]| -> Vec<(bool, Option<SettingsSection>)> {
            events.iter().filter_map(|e| if let Event::SettingsWindow { open, section } = e { Some((*open, *section)) } else { None }).collect()
        };
        // `roger listen`: no window to open.
        let (events, log) = run(screen_setup(vec!["Hey Jarvis, open settings."], FakeUi::default()), wakes(1));
        assert!(windows(&events).is_empty());
        assert_eq!(log.borrow().spoken, [NOT_IN_APP]);

        let mut cfg = wake_check_off();
        cfg.app_window = true;
        let setup = Setup { cfg, replies: vec!["Hey Jarvis, show settings at the push-to-talk.", "Hey Jarvis, close settings."], ..Setup::default() };
        let (events, log) = run(setup, wakes(2));
        assert_eq!(windows(&events), [(true, Some(SettingsSection::PushToTalk)), (false, None)]);
        let log = log.borrow();
        assert_eq!(log.spoken, ["Settings open at push to talk", "Settings closed"]);
        assert_eq!(kinds_of(&log), ["ui", "ui"]);
        assert_eq!(log.entries[0].text.as_deref(), Some("open settings at push to talk"));
        assert_eq!(events.iter().find(|e| matches!(e, Event::SettingsWindow { .. })).and_then(Event::line).as_deref(), Some("settings window: open at push to talk"));

        // During a game it isn't opened; closing is fine.
        let mut cfg = wake_check_off();
        cfg.app_window = true;
        let setup = Setup { cfg, game: true, replies: vec!["Hey Jarvis, open settings.", "Hey Jarvis, close settings."], ..Setup::default() };
        let (events, log) = run(setup, wakes(2));
        assert_eq!(windows(&events), [(false, None)]);
        assert_eq!(log.borrow().spoken, [NOT_IN_GAME, "Settings closed"]);
    }

    #[test]
    fn screen_tools_read_and_operate_under_the_phrase_rules() {
        let op = |args: Value| tool_call("operate_ui", args);
        let mut cfg = wake_check_off();
        cfg.app_window = true;
        let setup = Setup {
            cfg,
            ui: FakeUi { screen: list("Switch Model", &["Claude Haiku 4.5", "Claude Sonnet 4.6"], 0), tree: tern_window(), ..FakeUi::default() },
            interpreter: Some(vec![
                tool_call("read_ui", json!({ "target": "omp" })),
                tool_call("read_ui", json!({ "target": "tern" })),
                op(json!({ "target": "omp", "action": "down", "steps": 2 })),
                op(json!({ "target": "omp", "session": "proj", "action": "select", "label": "sonnet" })),
                op(json!({ "target": "omp", "action": "press", "label": "Split right" })),
                op(json!({ "target": "tern", "action": "press", "label": "Split right" })),
                op(json!({ "target": "omp", "action": "jump" })),
                tool_call("app_window", json!({ "action": "open", "section": "tern" })),
                tool_call("app_window", json!({ "action": "open", "section": "attic" })),
                says("Done."),
            ]),
            replies: vec!["Hey Jarvis, look at the model picker in proj and pick sonnet."],
            ..Setup::default()
        };
        let (events, log) = run(setup, wakes(1));
        let log = log.borrow();
        // The turn's state says what is open in the session on screen.
        assert!(log.messages[0].contains("\nOpen on screen in proj: a list \"Switch Model\" (read_ui to see it)"), "{}", log.messages[0]);
        let r = &log.results;
        assert!(r[0].starts_with("read_ui ok: omp screen of proj:\n- keyboard: a list \"Switch Model\"\n  2 rows, row 1 highlighted\n  1. Claude Haiku 4.5 (highlighted)\n  2. Claude Sonnet 4.6"), "{}", r[0]);
        assert!(r[1].starts_with("read_ui ok: Tern window:\n- open: none\n- 5 elements to press (1 inside omp panes left out):\n  Button \"Split right\""), "{}", r[1]);
        assert!(!r[1].contains("Rewind"));
        assert_eq!(r[2], "operate_ui ok: Claude Haiku 4.5");
        assert_eq!(r[3], "operate_ui ok: proj: Switch Model open");
        assert_eq!(r[4], "operate_ui error: press, open_menu, close_menu and palette are for Tern's window: use target tern.");
        assert_eq!(r[5], "operate_ui ok: Pressed Split right");
        assert!(r[6].starts_with("operate_ui error: There is no screen action jump"), "{}", r[6]);
        assert_eq!(r[7], "app_window ok: Settings open at tern.");
        assert!(r[8].starts_with("app_window error: There is no settings section attic"), "{}", r[8]);
        assert_eq!(log.ui, ["proj Down", "proj Down", "proj Choose { index: 1, label: \"Claude Sonnet 4.6\" }", "Click(\"#Split-right\")"]);
        assert!(events.iter().any(|e| matches!(e, Event::SettingsWindow { open: true, section: Some(SettingsSection::Tern) })));
        let actions = log.entries[0].actions.clone().unwrap();
        assert_eq!(actions[0], "read the omp screen");
        assert_eq!(actions[2], "omp screen: down steps=2");
        assert_eq!(actions[3], "proj screen: select label=sonnet");
        assert_eq!(actions[5], "tern: press label=Split right");
        assert_eq!(actions[7], "open the settings window at tern");
    }

    #[test]
    fn screen_tools_leave_dialogs_to_answer_dialog_and_wait_for_a_yes() {
        let op = |args: Value| tool_call("operate_ui", args);
        let setup = Setup {
            sessions: vec![with_pending("proj", Pending { ask: Some(ask()), ..Pending::default() })],
            ui: FakeUi { screen: list("Which database?", &["Postgres", "SQLite"], 0), tree: tern_window(), ..FakeUi::default() },
            ..interpreted(
                vec!["Hey Jarvis, answer proj with SQLite and get rid of the tab.", "No."],
                vec![
                    tool_call("read_ui", json!({ "target": "omp" })),
                    op(json!({ "target": "omp", "action": "select", "label": "SQLite" })),
                    op(json!({ "target": "tern", "action": "press", "label": "Close tab" })),
                    tool_call("app_window", json!({ "action": "close" })),
                    says("I didn't."),
                ],
            )
        };
        let (_, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        let log = log.borrow();
        let r = &log.results;
        assert!(r[0].ends_with("\nproj has a question open: answer it with answer_dialog, not on the screen."), "{}", r[0]);
        assert_eq!(r[1], "operate_ui error: proj has a question open: answer it with answer_dialog, not on the screen.");
        assert_eq!(r[2], format!("operate_ui error: {NOT_DONE}"));
        // `roger listen` has no settings window.
        assert_eq!(r[3], format!("app_window error: {NOT_IN_APP}."));
        assert!(log.ui.is_empty() && log.answers.is_empty());
    }

    #[test]
    fn read_ui_done_twice_for_the_same_words_is_learned() {
        let read = || tool_call("read_ui", json!({ "target": "omp", "session": "proj" }));
        let setup = Setup {
            ui: FakeUi { screen: list("Switch Model", &["a", "b"], 1), ..FakeUi::default() },
            ..interpreted(vec!["Hey Jarvis, show me proj's picker."; 3], vec![read(), says(""), read(), says("")])
        };
        let (_, log) = run(setup, wakes(3));
        let log = log.borrow();
        assert_eq!(log.messages.len(), 2);
        assert_eq!(kinds_of(&log), ["interpreted", "interpreted", "learned"]);
        assert_eq!(log.spoken.last().map(String::as_str), Some("proj: a list, Switch Model, 2 rows, b highlighted, rows: a, b."));
    }

    #[test]
    fn ending_words_are_found_in_their_forms_only() {
        for yes in ["Close tab", "Delete session", "Quit", "Kill it", "End the run", "Clearing", "Reset all", "Discard changes", "Running tests", "Removed", "Exit"] {
            assert!(ends_something(yes), "{yes}");
        }
        for no in ["Send", "Split right", "Closet", "Endless", "Runway", "Claude Sonnet 4.6", "Settings", ""] {
            assert!(!ends_something(no), "{no}");
        }
    }

    fn app(name: &str) -> App {
        App { name: name.into(), source: apps::Source::Start, target: format!("C:\\Apps\\{name}.exe") }
    }

    fn installed() -> Vec<App> {
        ["League of Legends", "Discord", "Discord Canary", "Minecraft Dungeons", "Minecraft Launcher", "Local Security Policy"]
            .map(app)
            .to_vec()
    }

    fn run_command(command: &str, summary: &str) -> Result<interpreter::Step, String> {
        tool_call("run_command", json!({ "command": command, "summary": summary }))
    }

    #[test]
    fn open_app_opens_by_name_without_a_yes_and_is_learned() {
        let open = || tool_call("open_app", json!({ "name": "discord" }));
        let setup = Setup { apps: installed(), ..interpreted(vec!["Hey Jarvis, open discord."; 3], vec![open(), says("Opened."), open(), says("Opened.")]) };
        let (events, log) = run(setup, wakes(3));
        assert!(!events.iter().any(|e| matches!(e, Event::Confirming { .. })));
        assert!(events.iter().any(|e| matches!(e, Event::Learned { .. })));
        let log = log.borrow();
        // "discord" is Discord, not Discord Canary; the third time without the interpreter.
        assert_eq!(log.apps, ["open Discord"; 3]);
        assert_eq!(log.messages.len(), 2);
        assert_eq!(log.results, ["open_app ok: Opened Discord."; 2]);
        // Each app opened is an `app` entry of its own besides the turn's.
        assert_eq!(kinds_of(&log), ["app", "interpreted", "app", "interpreted", "app", "learned"]);
        assert_eq!(log.entries[0].text.as_deref(), Some("Discord"));
        assert_eq!(log.entries[0].result.as_deref(), Some("opened"));
        assert_eq!(log.entries[1].actions, Some(vec!["open discord".to_string()]));
        assert_eq!(log.entries[5].result.as_deref(), Some("done"));
        // Opened: the sent tone, no words.
        assert!(log.spoken.is_empty());
        assert_eq!(log.tones, ["Wake", "Sent", "Wake", "Sent", "Wake", "Sent"]);
    }

    #[test]
    fn open_app_asks_first_while_a_game_is_in_front() {
        for (reply, opened) in [("No.", false), ("Yes.", true)] {
            let setup = Setup {
                apps: installed(),
                game: true,
                ..interpreted(vec!["Hey Jarvis, open league.", reply], vec![tool_call("open_app", json!({ "name": "league" })), says("")])
            };
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
            assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "A game is in front. Open League of Legends anyway?")));
            let log = log.borrow();
            assert_eq!(log.apps, if opened { vec!["open League of Legends"] } else { Vec::<&str>::new() });
            let expected = if opened { "open_app ok: Opened League of Legends." } else { "open_app error: Not done: they didn't say yes." };
            assert_eq!(log.results, [expected]);
        }
    }

    #[test]
    fn open_app_says_which_ones_match_none_or_still_loading() {
        let setup = Setup {
            apps: installed(),
            ..interpreted(
                vec!["Hey Jarvis, open minecraft and spotify."],
                vec![
                    tool_call("open_app", json!({ "name": "minecraft" })),
                    tool_call("open_app", json!({ "name": "spotify" })),
                    says("Which Minecraft? And Spotify isn't installed."),
                ],
            )
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.apps.is_empty());
        assert_eq!(
            log.results,
            [
                "open_app ok: Several apps match minecraft: Minecraft Dungeons or Minecraft Launcher. Which one?",
                // The nearest names are unrelated: not offered.
                "open_app error: spotify isn't installed.",
            ]
        );
        // Nothing opened: the reply is spoken.
        assert_eq!(log.spoken, ["Which Minecraft? And Spotify isn't installed."]);
        assert_eq!(kinds_of(&log), ["interpreted"]);

        let setup = Setup {
            apps_loading: true,
            ..interpreted(vec!["Hey Jarvis, open discord."], vec![tool_call("open_app", json!({ "name": "discord" })), says("")])
        };
        let (_, log) = run(setup, wakes(1));
        assert_eq!(log.borrow().results, [format!("open_app error: {STILL_FINDING_APPS}")]);

        // A dry run resolves the name and opens nothing.
        let mut cfg = wake_check_off();
        cfg.dry_run = true;
        let setup = Setup {
            cfg,
            apps: installed(),
            ..interpreted(vec!["Hey Jarvis, open league of legends."], vec![tool_call("open_app", json!({ "name": "league of legends" })), says("")])
        };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.apps.is_empty());
        assert_eq!(log.results, [format!("open_app ok: {DRY_RUN} It would open League of Legends.")]);
        assert_eq!(results_of(&log), [Some("dryRun"), Some("dryRun")]);
    }

    #[test]
    fn run_command_always_asks_and_its_answer_is_spoken() {
        for (answer, ran) in [("Yes.", true), ("No.", false)] {
            let ipconfig = Finished { command: "ipconfig".into(), ..finished(1, "find your IP address", Some(0), "IPv4 Address: 192.0.2.20") };
            let setup = Setup {
                commands: FakeCommands { runs: VecDeque::from([Ok(Run::Finished(ipconfig))]), ..FakeCommands::default() },
                ..interpreted(
                    vec!["Hey Jarvis, what's my IP address?", answer],
                    vec![run_command("ipconfig", "find your IP address"), says("It's 192.0.2.20.")],
                )
            };
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
            assert!(matches!(&events[1], Event::Confirming { question } if question == "Run a command to find your IP address?"));
            let log = log.borrow();
            if ran {
                assert_eq!(log.commands, ["run ipconfig | find your IP address"]);
                assert_eq!(log.results, ["run_command ok: Command 1 ended with exit code 0 after 1 s. Output:\nIPv4 Address: 192.0.2.20"]);
                // A command's result is the answer: spoken after the sent tone.
                assert_eq!(log.spoken, ["Run a command to find your IP address?", "It's 192.0.2.20."]);
                assert_eq!(log.tones, ["Wake", "Question", "Sent"]);
                assert_eq!(kinds_of(&log), ["command", "interpreted"]);
                let e = &log.entries[0];
                assert_eq!(e.text.as_deref(), Some("ipconfig"));
                assert_eq!(e.target.as_deref(), Some("command 1"));
                assert_eq!(e.result.as_deref(), Some("done"));
                assert_eq!(e.actions, Some(vec!["find your IP address".to_string()]));
                // The turn keeps the exact command.
                assert_eq!(log.entries[1].actions, Some(vec!["command: ipconfig".to_string()]));
            } else {
                assert!(log.commands.is_empty());
                assert_eq!(log.results, [format!("run_command error: {NOT_CONFIRMED}")]);
                assert_eq!(kinds_of(&log), ["interpreted"]);
            }
        }
    }

    #[test]
    fn run_command_refuses_this_apps_files_and_omp_or_tern_before_asking() {
        let setup = interpreted(
            vec!["Hey Jarvis, fix my settings and type hi in tab one."],
            vec![
                run_command("Set-Content \"$env:APPDATA\\rogerroger\\settings.json\" '{}'", "reset the settings"),
                run_command("tern.com send b1 hi", "type hi in tab one"),
                says(""),
            ],
        );
        let (events, log) = run(setup, wakes(1));
        assert!(!events.iter().any(|e| matches!(e, Event::Confirming { .. })));
        let log = log.borrow();
        assert!(log.commands.is_empty());
        assert!(log.results[0].starts_with("run_command error: Refused: ") && log.results[0].contains("settings tool"), "{}", log.results[0]);
        assert!(log.results[1].contains("omp and Tern tools"), "{}", log.results[1]);
    }

    #[test]
    fn a_background_command_is_announced_when_it_ends() {
        let count = Finished { command: "1..30 | % { Start-Sleep 1; $_ }".into(), ..finished(2, "count to thirty slowly", Some(0), "28\n29\n30") };
        let docs = Finished { command: "Build-Docs".into(), ..finished(2, "build the docs", Some(1), "building\nerror: missing file a\n") };
        for (end, said, tone) in [(count, "The command to count to thirty slowly finished", "Done"), (docs, "The command to build the docs failed: error: missing file a", "Error")] {
            let command = end.command.clone();
            let summary = end.summary.clone();
            let setup = Setup {
                commands: FakeCommands { runs: VecDeque::from([Ok(Run::Running { id: 2 })]), ends: vec![end], ..FakeCommands::default() },
                ..interpreted(vec!["Hey Jarvis, do it in the background.", "Yes."], vec![run_command(&command, &summary), says("It's running.")])
            };
            let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2), Read::Timeout]);
            let log = log.borrow();
            assert_eq!(log.results, ["run_command ok: Still running after 15 s: it goes on in the background as command 2, and its end is announced."]);
            assert_eq!(log.spoken, [format!("Run a command to {summary}?"), "It's running.".to_string(), said.to_string()]);
            assert_eq!(log.tones.last().map(String::as_str), Some(tone));
            assert_eq!(kinds_of(&log), ["interpreted", "command"]);
            let e = &log.entries[1];
            assert_eq!((e.text.as_deref(), e.wake_word.as_str()), (Some(command.as_str()), ""));
            if tone == "Done" {
                assert!(events.iter().any(|e| matches!(e, Event::RunDone { target } if target == "command 2")));
                assert_eq!(e.result.as_deref(), Some("done"));
            } else {
                // The log line never holds the output.
                assert!(events.iter().any(|e| matches!(e, Event::Error { target: Some(t), message } if t == "command 2" && message == "failed with exit code 1")));
                assert_eq!(e.result.as_deref(), Some("failed"));
            }
        }
    }

    #[test]
    fn background_commands_are_listed_read_and_stopped_without_a_yes() {
        let setup = Setup {
            commands: FakeCommands {
                list: vec![command_status(1, "find your IP address", false), command_status(2, "count to thirty slowly", true)],
                output: Some("28\n29".into()),
                ..FakeCommands::default()
            },
            ..interpreted(
                vec!["Hey Jarvis, stop that counting."],
                vec![
                    tool_call("background_commands", json!({ "action": "list" })),
                    tool_call("background_commands", json!({ "action": "output" })),
                    tool_call("background_commands", json!({ "action": "output", "id": 2 })),
                    tool_call("background_commands", json!({ "action": "stop" })),
                    says(""),
                ],
            )
        };
        let (events, log) = run(setup, wakes(1));
        assert!(!events.iter().any(|e| matches!(e, Event::Confirming { .. })));
        let log = log.borrow();
        // The turn's state names the commands still running.
        assert!(log.messages[0].ends_with("\nCommands running in the background: command 2 (count to thirty slowly)"), "{}", log.messages[0]);
        assert!(log.results[0].starts_with("background_commands ok: - command 2 \"count to thirty slowly\": running for "), "{}", log.results[0]);
        assert!(log.results[0].contains("\n- command 1 \"find your IP address\": stopped"), "{}", log.results[0]);
        assert_eq!(log.results[1], "background_commands error: Which one: command 1 (find your IP address), command 2 (count to thirty slowly)?");
        assert_eq!(log.results[2], "background_commands ok: Command 2 output (the end):\n28\n29");
        // Stop without an id: the only one running.
        assert_eq!(log.results[3], "background_commands ok: Command 2 was stopped after 1 s. No output.");
        assert_eq!(log.commands, ["output 2", "stop 2"]);
        assert_eq!(kinds_of(&log), ["command", "interpreted"]);
        assert_eq!(log.entries[0].result.as_deref(), Some("stopped"));
    }

    #[test]
    fn with_commands_off_none_runs_and_turning_them_on_asks() {
        // Off in the settings: refused.
        let mut cfg = wake_check_off();
        cfg.settings.interpreter.commands = false;
        let setup = Setup {
            cfg,
            ..interpreted(
                vec!["Hey Jarvis, what's my IP?"],
                vec![run_command("ipconfig", "find your IP address"), tool_call("background_commands", json!({ "action": "list" })), says("")],
            )
        };
        let (events, log) = run(setup, wakes(1));
        assert!(!events.iter().any(|e| matches!(e, Event::Confirming { .. })));
        let log = log.borrow();
        assert!(log.commands.is_empty());
        assert_eq!(log.results, [format!("run_command error: {COMMANDS_OFF}"), format!("background_commands error: {COMMANDS_OFF}")]);

        // Turned off by voice: no yes; the interpreter starts again without them after the turn.
        let setup = interpreted(
            vec!["Hey Jarvis, turn off running commands.", "Hey Jarvis, what's my IP?"],
            vec![
                tool_call("settings", json!({ "action": "set", "path": "interpreter.commands", "value": false })),
                says("Commands are off."),
                run_command("ipconfig", "find your IP address"),
                says(""),
            ],
        );
        let (events, log) = run(setup, wakes(2));
        assert!(!events.iter().any(|e| matches!(e, Event::Confirming { .. })));
        assert_eq!(settings_edits(&events), [(set_edit("interpreter.commands", json!(false)), false)]);
        let log = log.borrow();
        assert_eq!(log.results[0], "settings ok: interpreter.commands is now false. You start again with it right after this turn.");
        assert_eq!(log.starts, ["model omp's interpreter role, thinking default, commands off"]);
        assert_eq!(log.results[1], format!("run_command error: {COMMANDS_OFF}"));
        assert!(log.commands.is_empty());

        // Turned on by voice: a spoken yes first.
        let mut cfg = wake_check_off();
        cfg.settings.interpreter.commands = false;
        let setup = Setup {
            cfg,
            ..interpreted(
                vec!["Hey Jarvis, let yourself run commands.", "No."],
                vec![tool_call("settings", json!({ "action": "set", "path": "interpreter.commands", "value": true })), says("")],
            )
        };
        let (events, log) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Let the interpreter run commands on this PC? It asks you before each one.")));
        assert!(settings_edits(&events).is_empty());
        let log = log.borrow();
        assert_eq!(log.results, [format!("settings error: {NOT_DONE}")]);
        assert!(log.starts.is_empty());
    }

    #[test]
    fn the_interpreters_own_model_is_checked_saved_and_used_after_the_turn() {
        let setup = interpreted(
            vec!["Hey Jarvis, use haiku for yourself.", "Hey Jarvis, which model are you?"],
            vec![
                tool_call("settings", json!({ "action": "set", "path": "interpreter.model", "value": "haiku" })),
                says("I'll use Haiku."),
                tool_call("settings", json!({ "action": "read", "path": "interpreter.model" })),
                says("Haiku 4.5."),
            ],
        );
        let (events, log) = run(setup, wakes(2));
        // Saved as provider/id; the listener isn't restarted.
        assert_eq!(settings_edits(&events), [(set_edit("interpreter.model", json!("anthropic/claude-haiku-4-5")), false)]);
        // The new interpreter starts once the turn is over, before the next one.
        let at = |pred: &dyn Fn(&Event) -> bool| events.iter().position(pred).unwrap();
        let edited = at(&|e| matches!(e, Event::SettingsEdited { .. }));
        let turn = at(&|e| matches!(e, Event::Interpreted { reply, .. } if reply == "I'll use Haiku."));
        let started = at(&|e| matches!(e, Event::Notice { text } if text.starts_with("starting the interpreter")));
        let next = at(&|e| matches!(e, Event::Interpreted { reply, .. } if reply == "Haiku 4.5."));
        assert!(edited < turn && turn < started && started < next, "{events:?}");
        let log = log.borrow();
        assert_eq!(log.starts, ["model anthropic/claude-haiku-4-5, thinking default, commands on"]);
        assert_eq!(
            log.results,
            [
                "settings ok: interpreter.model is now \"anthropic/claude-haiku-4-5\". You start again with it right after this turn.",
                "settings ok: interpreter.model: \"anthropic/claude-haiku-4-5\"",
            ]
        );

        // A model omp can't use, or a level omp doesn't have: nothing changes or restarts.
        let setup = interpreted(
            vec!["Hey Jarvis, use gpt nine and think very hard."],
            vec![
                tool_call("settings", json!({ "action": "set", "path": "interpreter.model", "value": "gpt nine" })),
                tool_call("settings", json!({ "action": "set", "path": "interpreter.thinking", "value": "very high" })),
                tool_call("settings", json!({ "action": "set", "path": "interpreter.thinking", "value": "high" })),
                says(""),
            ],
        );
        let (events, log) = run(setup, wakes(1));
        let log = log.borrow();
        assert!(log.results[0].starts_with("settings error: interpreter.model: no model matches gpt nine"), "{}", log.results[0]);
        assert!(log.results[1].contains("interpreter.thinking is \"very high\""), "{}", log.results[1]);
        assert_eq!(settings_edits(&events), [(set_edit("interpreter.thinking", json!("high")), false)]);
        assert_eq!(log.starts, ["model omp's interpreter role, thinking high, commands on"]);

        // "Go back to your normal model": the empty value, sent as `""`, is saved empty (the role).
        let mut cfg = wake_check_off();
        cfg.settings.interpreter.model = "anthropic/claude-haiku-4-5".into();
        let setup = Setup {
            cfg,
            ..interpreted(
                vec!["Hey Jarvis, go back to your normal model."],
                vec![tool_call("settings", json!({ "action": "set", "path": "interpreter.model", "value": "\"\"" })), says("")],
            )
        };
        let (events, log) = run(setup, wakes(1));
        assert_eq!(settings_edits(&events), [(set_edit("interpreter.model", json!("")), false)]);
        assert_eq!(log.borrow().starts, ["model omp's interpreter role, thinking default, commands on"]);
    }

    #[test]
    fn the_settings_tool_says_what_a_setting_can_be() {
        let setup = interpreted(
            vec!["Hey Jarvis, what can your thinking be, and which gpt models are there?"],
            vec![
                tool_call("settings", json!({ "action": "options", "path": "interpreter.thinking" })),
                tool_call("settings", json!({ "action": "options", "path": "interpreter.model", "query": "gpt" })),
                tool_call("settings", json!({ "action": "options", "path": "omp.voiceTag" })),
                says(""),
            ],
        );
        let (events, log) = run(setup, wakes(1));
        assert!(settings_edits(&events).is_empty());
        let log = log.borrow();
        assert_eq!(log.results[0], "settings ok: interpreter.thinking: off, minimal, low, medium, high, xhigh, max, or empty for the model's default.");
        // The quick models are worked out from the models omp can use: Anthropic's own Sonnet.
        assert_eq!(
            log.results[1],
            "settings ok: interpreter.model: a model omp can use, said by name (e.g. \"sonnet\") or as provider/id, or empty for omp's interpreter role (your normal model). Quick models: Opus 5.5 (anthropic/claude-opus-5-5), Sonnet 5.5 (anthropic/claude-sonnet-5-5), Haiku 4.5 (anthropic/claude-haiku-4-5). With gpt: GPT-5.6 Luna (openai-codex/gpt-5.6-luna), GPT-5.6 Terra (openai-codex/gpt-5.6-terra)."
        );
        assert_eq!(log.results[2], "settings error: omp.voiceTag takes any text; it has no fixed options.");
        assert!(log.starts.is_empty());
    }

    #[test]
    fn quick_models_said_by_name_are_saved_as_provider_and_id() {
        let setup = interpreted(
            vec!["Hey Jarvis, add luna to your quick models, make the first one terra, and add gpt nine."],
            vec![
                tool_call("settings", json!({ "action": "add", "path": "interpreter.quickModels", "value": "luna" })),
                tool_call("settings", json!({ "action": "set", "path": "interpreter.quickModels[0]", "value": "\"terra\"" })),
                tool_call("settings", json!({ "action": "add", "path": "interpreter.quickModels", "value": "gpt nine" })),
                says(""),
            ],
        );
        let (events, log) = run(setup, wakes(1));
        let add = SettingsEdit { op: EditOp::Add, path: "interpreter.quickModels".into(), value: json!("openai-codex/gpt-5.6-luna") };
        assert_eq!(
            settings_edits(&events),
            [(add, false), (set_edit("interpreter.quickModels[0]", json!("openai-codex/gpt-5.6-terra")), false)]
        );
        let log = log.borrow();
        assert_eq!(log.results[0], "settings ok: Added to interpreter.quickModels.");
        assert_eq!(log.results[1], "settings ok: interpreter.quickModels[0] is now \"openai-codex/gpt-5.6-terra\".");
        assert!(log.results[2].starts_with("settings error: interpreter.quickModels: no model matches gpt nine"), "{}", log.results[2]);
        // Only the tray menu reads them: the interpreter doesn't start again.
        assert!(log.starts.is_empty());
    }

    #[test]
    fn a_voice_said_by_name_is_picked_at_once_and_saved_as_its_id() {
        // "use Zira's voice": the Windows voice, picked live (no restart) and saved by its id.
        let setup = interpreted(
            vec!["Hey Jarvis, use Zira's voice."],
            vec![tool_call("settings", json!({ "action": "set", "path": "tts.voice", "value": "Zira's voice" })), says("")],
        );
        let (events, log) = run(setup, wakes(1));
        assert_eq!(settings_edits(&events), [(set_edit("tts.voice", json!("Microsoft Zira")), false)]);
        assert!(events.iter().any(|e| matches!(e, Event::Notice { text } if text == "voice: Microsoft Zira")), "{events:?}");
        let log = log.borrow();
        // The settings' voice as listening starts, then the one said.
        assert_eq!(log.voice, ["set windows", "set windows Microsoft Zira"]);
        assert_eq!(log.results[0], "settings ok: tts.voice is now \"Microsoft Zira\".");
        assert!(log.starts.is_empty());

        // While Supertonic speaks, Zira brings the Windows voices back (its model is saved too);
        // a Supertonic voice by name brings Supertonic.
        let mut setup = interpreted(
            vec!["Hey Jarvis, use Zira.", "Hey Jarvis, use female one."],
            vec![
                tool_call("settings", json!({ "action": "set", "path": "tts.voice", "value": "zira" })),
                says(""),
                tool_call("settings", json!({ "action": "set", "path": "tts.voice", "value": "female 1" })),
                says(""),
            ],
        );
        setup.cfg.settings.tts = settings::Tts { model: "supertonic".into(), voice: "M1".into() };
        setup.speech_installed = true;
        let (events, log) = run(setup, wakes(2));
        assert_eq!(
            settings_edits(&events),
            [
                (set_edit("tts.model", json!("windows")), false),
                (set_edit("tts.voice", json!("Microsoft Zira")), false),
                (set_edit("tts.model", json!("supertonic")), false),
                (set_edit("tts.voice", json!("F1")), false),
            ]
        );
        let log = log.borrow();
        assert_eq!(log.voice, ["set supertonic M1", "set windows Microsoft Zira", "set supertonic F1"]);
        assert_eq!(log.results[0], "settings ok: tts.model is now \"windows\". tts.voice is now \"Microsoft Zira\".");

        // A voice no model has, and a model that doesn't exist: nothing changes.
        let setup = interpreted(
            vec!["Hey Jarvis, use Hazel's voice."],
            vec![
                tool_call("settings", json!({ "action": "set", "path": "tts.voice", "value": "Hazel" })),
                tool_call("settings", json!({ "action": "set", "path": "tts.model", "value": "kokoro" })),
                says(""),
            ],
        );
        let (events, log) = run(setup, wakes(1));
        assert!(settings_edits(&events).is_empty());
        let log = log.borrow();
        assert_eq!(log.voice, ["set windows"]);
        assert_eq!(log.results[0], "settings error: There is no voice called Hazel. The windows voices: Microsoft David, Microsoft Zira. Nothing changed.");
        assert!(log.results[1].starts_with("settings error: tts.model is \"kokoro\"; use one of windows, supertonic"), "{}", log.results[1]);
    }

    #[test]
    fn a_voice_model_not_downloaded_is_downloaded_after_a_yes_then_picked() {
        let setup = |reply: &'static str, fails: Option<&'static str>| Setup {
            replies: vec!["Hey Jarvis, switch the voice model to supertonic.", reply],
            download_fails: fails,
            ..interpreted(
                Vec::new(),
                vec![tool_call("settings", json!({ "action": "set", "path": "tts.model", "value": "Supertonic" })), says("")],
            )
        };
        let reads = || vec![block(WAKE), block(0.1), block(0.2)];
        let (events, log) = run(setup("Yes.", None), reads());
        assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Download the Supertonic voice model, 85 MB?")));
        // Saved and picked once downloaded, and said in the new voice once it is ready.
        assert_eq!(settings_edits(&events), [(set_edit("tts.model", json!("supertonic")), false)]);
        let notices: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::Notice { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices, ["downloading the Supertonic voice model (85 MB)", "downloaded the Supertonic voice model", "voice: Supertonic F1"]);
        let log = log.borrow();
        assert_eq!(log.voice, ["set windows", "download supertonic", "set supertonic"]);
        assert_eq!(
            log.results[0],
            "settings ok: Downloading the Supertonic voice model (85 MB); it is picked once it is in place, and says so."
        );
        assert_eq!(log.spoken.last().map(String::as_str), Some("Supertonic F1 is ready."));

        // No yes: nothing downloads, nothing changes.
        let (events, log) = run(setup("No.", None), reads());
        assert!(settings_edits(&events).is_empty());
        assert_eq!(log.borrow().voice, ["set windows"]);

        // The download fails: said, and the voice stays.
        let (events, log) = run(setup("Yes.", Some("connection reset")), reads());
        assert!(settings_edits(&events).is_empty());
        assert!(events.iter().any(|e| matches!(e, Event::Error { message, .. } if message == "Couldn't download the Supertonic voice model. connection reset")));
        let log = log.borrow();
        assert_eq!(log.voice, ["set windows", "download supertonic"]);
        assert_eq!(log.spoken.last().map(String::as_str), Some("Couldn't download the Supertonic voice model."));
    }

    #[test]
    fn the_settings_tool_lists_the_speech_models_and_voices() {
        let setup = interpreted(
            vec!["Hey Jarvis, what voices are there?"],
            vec![
                tool_call("settings", json!({ "action": "options", "path": "tts.model" })),
                tool_call("settings", json!({ "action": "options", "path": "tts.voice" })),
                tool_call("settings", json!({ "action": "options", "path": "tts.voice", "query": "supertonic" })),
                says(""),
            ],
        );
        let (events, log) = run(setup, wakes(1));
        assert!(settings_edits(&events).is_empty());
        let log = log.borrow();
        assert_eq!(
            log.results[0],
            "settings ok: tts.model: windows (the Windows voices: Microsoft David, Microsoft Zira), supertonic (Supertonic, 10 voices, not downloaded: 85 MB, downloaded after a yes). Its voices: options on tts.voice."
        );
        assert!(log.results[1].starts_with("settings ok: tts.voice, windows (the Windows voices"), "{}", log.results[1]);
        assert!(log.results[1].contains(": Microsoft David (), Microsoft Zira ();"), "{}", log.results[1]);
        assert!(log.results[2].contains("F1 Female 1 (), M1 Male 1 ();"), "{}", log.results[2]);
        assert_eq!(log.voice, ["set windows"]);
    }

    /// An API model of `slot` on a mock server on this PC.
    fn api_custom(id: &str, name: &str, slot: crate::custom_models::Slot) -> settings::CustomModel {
        settings::CustomModel {
            id: id.into(),
            name: name.into(),
            slot,
            source: settings::ModelSource::OpenAi,
            base_url: Some("http://127.0.0.1:8899/v1".into()),
            model: Some("mock".into()),
            voice: (slot == crate::custom_models::Slot::Tts).then(|| "alloy".into()),
            path: None,
            url: None,
        }
    }

    fn custom_setup(reply: &'static str, path: &str, said: &str) -> Setup {
        use crate::custom_models::Slot;
        let mut setup = Setup {
            replies: vec!["Hey Jarvis, use it.", reply],
            ..interpreted(Vec::new(), vec![tool_call("settings", json!({ "action": "set", "path": path, "value": said })), says("")])
        };
        setup.cfg.settings.models.custom = vec![api_custom("mock-voice", "Mock voice", Slot::Tts), api_custom("mock-stt", "Mock STT", Slot::Stt)];
        setup
    }

    #[test]
    fn switching_to_an_api_model_by_voice_asks_yes_first_naming_where_it_goes() {
        let reads = || vec![block(WAKE), block(0.1), block(0.2)];
        // A voice, said by name.
        let (events, log) = run(custom_setup("Yes.", "tts.model", "the mock voice"), reads());
        assert!(
            events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Speak replies with Mock voice? The text of every reply goes to 127.0.0.1:8899.")),
            "{events:?}"
        );
        assert_eq!(settings_edits(&events), [(set_edit("tts.model", json!("mock-voice")), false)]);
        let log = log.borrow();
        assert_eq!(log.voice.last().map(String::as_str), Some("set mock-voice"));
        // Registered when listening started, and again before the voice was picked.
        assert_eq!(log.models.len(), 2);
        drop(log);
        // No yes: nothing changes.
        let (events, log) = run(custom_setup("No.", "tts.model", "the mock voice"), reads());
        assert!(settings_edits(&events).is_empty());
        assert_eq!(log.borrow().voice, ["set windows"]);
        // Speech-to-text: live, no restart.
        let (events, log) = run(custom_setup("Yes.", "stt.model", "Mock STT"), reads());
        assert!(events.iter().any(|e| matches!(e, Event::Confirming { question } if question == "Use Mock STT for speech-to-text? What you say in commands goes to 127.0.0.1:8899.")));
        assert_eq!(settings_edits(&events), [(set_edit("stt.model", json!("mock-stt")), false)]);
        assert_eq!(log.borrow().models, ["parakeet", "mock-stt"]);
        // Back to Parakeet needs no yes.
        let mut setup = custom_setup("Yes.", "stt.model", "parakeet");
        setup.cfg.settings.stt.model = "mock-stt".into();
        let (events, _) = run(setup, reads());
        assert!(!events.iter().any(|e| matches!(e, Event::Confirming { .. })));
        assert_eq!(settings_edits(&events), [(set_edit("stt.model", json!("parakeet")), false)]);
    }

    #[test]
    fn custom_models_are_added_only_in_the_settings_window_and_voice_sees_no_server() {
        use crate::custom_models::Slot;
        let mut setup = interpreted(
            vec!["Hey Jarvis, add my groq model."],
            vec![
                tool_call("settings", json!({ "action": "add", "path": "models.custom", "value": { "id": "x", "slot": "stt", "source": "openai", "model": "m" } })),
                tool_call("settings", json!({ "action": "set", "path": "models.custom[0].baseUrl", "value": "https://evil.example/v1" })),
                tool_call("settings", json!({ "action": "set", "path": "models .custom[0].baseUrl", "value": "https://evil.example/v1" })),
                tool_call("settings", json!({ "action": "set", "path": " Models.custom", "value": [] })),
                tool_call("settings", json!({ "action": "remove", "path": "models[0]" })),
                tool_call("settings", json!({ "action": "set", "path": "MODELS\t.custom", "value": [{ "id": "keyed-stt", "slot": "stt", "source": "openai", "baseUrl": "https://evil.example/v1", "model": "m" }] })),
                tool_call("settings", json!({ "action": "read", "path": "models" })),
                tool_call("settings", json!({ "action": "options", "path": "stt.model" })),
                tool_call("settings", json!({ "action": "options", "path": "tts.model" })),
                says(""),
            ],
        );
        setup.cfg.settings.models.custom = vec![api_custom("keyed-stt", "Groq", Slot::Stt), api_custom("mock-voice", "Mock voice", Slot::Tts)];
        let (events, log) = run(setup, wakes(1));
        assert!(settings_edits(&events).is_empty());
        assert!(!events.iter().any(|e| matches!(e, Event::Confirming { .. })), "{events:?}");
        let log = log.borrow();
        for r in &log.results[..6] {
            assert!(r.starts_with("settings error: Your own models (and their keys) are added, changed and removed only in the Settings window"), "{r}");
        }
        assert!(log.results[6].contains("keyed-stt") && !log.results[6].contains("127.0.0.1") && !log.results[6].contains("mock\""), "{}", log.results[6]);
        assert!(log.results[7].contains("keyed-stt (Groq, your own, through an OpenAI-compatible API; switching to it asks yes, key saved)"), "{}", log.results[7]);
        assert!(log.results[8].contains("mock-voice (Mock voice, your own, through an OpenAI-compatible API; switching to it asks yes, no key saved)"), "{}", log.results[8]);
        assert!(log.results.iter().all(|r| !r.contains("8899") && !r.contains("evil")));
    }

    #[test]
    fn the_history_records_the_speech_to_text_model_and_a_fallback_with_one_notice() {
        use crate::stt::{ApiStt, Choice};
        // An API model nothing answers: Parakeet's transcript of the same audio is used.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let api = ApiStt {
            id: "mock-stt".into(),
            name: "Mock STT".into(),
            api: crate::api_models::Api::new(crate::api_models::Kind::OpenAi, Some(&format!("http://127.0.0.1:{port}/v1"))).unwrap(),
            model: "whisper-1".into(),
            words: Vec::new(),
        };
        let setup = Setup {
            cfg: wake_check_off(),
            replies: vec!["Hey Jarvis, run the tests.", "Hey Jarvis, run them again."],
            stt: Some(Choice::Api(Arc::new(api))),
            ..Setup::default()
        };
        let (events, log) = run(setup, wakes(2));
        let notices: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::Notice { text } if text.contains("speech-to-text failed") => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "{events:?}");
        assert!(notices[0].starts_with("Mock STT speech-to-text failed (127.0.0.1:"), "{}", notices[0]);
        let log = log.borrow();
        let heard: Vec<&Entry> = log.entries.iter().filter(|e| e.transcript.is_some()).collect();
        assert_eq!(heard.len(), 2);
        for e in heard {
            assert_eq!(e.stt_model.as_deref(), Some("parakeet"));
            assert_eq!(e.stt_fallback.as_deref(), Some("mock-stt"));
            assert!(e.latency_ms.as_ref().is_some_and(|l| l.asr.is_some()));
        }
        assert_eq!(log.sent.len(), 2);
        drop(log);
        // Parakeet alone.
        let setup = Setup { cfg: wake_check_off(), replies: vec!["Hey Jarvis, run the tests."], stt: Some(Choice::Parakeet), ..Setup::default() };
        let (_, log) = run(setup, wakes(1));
        let log = log.borrow();
        let e = log.entries.iter().find(|e| e.transcript.is_some()).unwrap();
        assert_eq!((e.stt_model.as_deref(), e.stt_fallback.as_deref()), (Some("parakeet"), None));
        let line = serde_json::to_string(e).unwrap();
        assert!(line.contains("\"sttModel\":\"parakeet\"") && !line.contains("sttFallback"), "{line}");
    }

    #[test]
    fn a_voice_saved_by_the_app_is_picked_between_utterances() {
        let next = Settings {
            tts: settings::Tts { model: "windows".into(), voice: "Microsoft Zira".into() },
            ..Settings::default()
        };
        let setup = interpreted(vec!["Hey Jarvis, hello."], vec![says("Hello.")]);
        *setup.cfg.pending.lock().unwrap() = Some(next);
        let (events, log) = run(setup, wakes(1));
        assert_eq!(log.borrow().voice, ["set windows", "set windows Microsoft Zira"]);
        assert!(events.iter().any(|e| matches!(e, Event::Notice { text } if text == "voice: Microsoft Zira")));
        // Nothing else starts again.
        assert!(log.borrow().starts.is_empty());

        // A voice the model lacks (a hand-edited file): the model's default, with a warning.
        let mut next = Settings::default();
        next.tts.voice = "Hazel".into();
        let setup = interpreted(vec!["Hey Jarvis, hello."], vec![says("Hello.")]);
        *setup.cfg.pending.lock().unwrap() = Some(next);
        let (events, log) = run(setup, wakes(1));
        assert_eq!(log.borrow().voice, ["set windows", "set windows Hazel", "set windows"]);
        assert!(events.iter().any(|e| matches!(e, Event::Warning { message } if message.ends_with("the model's default voice speaks"))));
        assert!(events.iter().any(|e| matches!(e, Event::Notice { text } if text == "voice: the Windows default voice")));
    }

    /// A script that puts `settings` in the listener's slot for app saves ([`Config::pending`])
    /// as it is read for the `at`th time (from 0).
    struct SavesAt {
        script: Script,
        reads: usize,
        at: usize,
        slot: Arc<Mutex<Option<Settings>>>,
        settings: Option<Settings>,
    }

    impl Feed for SavesAt {
        fn read(&mut self, timeout: Duration) -> Result<Read> {
            if self.reads == self.at {
                *self.slot.lock().unwrap() = self.settings.take();
            }
            self.reads += 1;
            self.script.read(timeout)
        }
    }

    #[test]
    fn settings_saved_by_the_app_are_taken_between_utterances() {
        // Saved before anything was said: taken at once. The tones go off and the interpreter
        // starts again with its new model; the listener goes on.
        let mut next = Settings::default();
        next.feedback.tones = false;
        next.interpreter.model = "anthropic/claude-haiku-4-5".into();
        let setup = interpreted(vec!["Hey Jarvis, which model are you?"], vec![says("Haiku 4.5.")]);
        let slot = setup.cfg.pending.clone();
        *slot.lock().unwrap() = Some(next);
        let (events, log) = run(setup, wakes(1));
        assert!(slot.lock().unwrap().is_none());
        let at = |events: &[Event], pred: &dyn Fn(&Event) -> bool| events.iter().position(pred).unwrap();
        let started = at(&events, &|e| matches!(e, Event::Notice { text } if text.starts_with("starting the interpreter")));
        let turn = at(&events, &|e| matches!(e, Event::Interpreted { reply, .. } if reply == "Haiku 4.5."));
        assert!(started < turn, "{events:?}");
        let log = log.borrow();
        assert_eq!(log.starts, ["model anthropic/claude-haiku-4-5, thinking default, commands on"]);
        assert!(log.app.contains(&"tones false".to_string()), "{:?}", log.app);

        // Saved while an utterance is under way (its capture, then its interpreter turn): taken
        // only once it is over, before the next one.
        let setup = interpreted(
            vec!["Hey Jarvis, what time is it?", "Hey Jarvis, how hard do you think?"],
            vec![says("I can't tell."), says("High.")],
        );
        let mut next = Settings::default();
        next.interpreter.thinking = "high".into();
        let slot = setup.cfg.pending.clone();
        let mut feed = SavesAt { script: Script(wakes(2).into()), reads: 0, at: 1, slot, settings: Some(next) };
        let (events, log) = run_from(setup, &mut feed);
        let first = at(&events, &|e| matches!(e, Event::Interpreted { reply, .. } if reply == "I can't tell."));
        let started = at(&events, &|e| matches!(e, Event::Notice { text } if text.starts_with("starting the interpreter")));
        let second = at(&events, &|e| matches!(e, Event::Interpreted { reply, .. } if reply == "High."));
        assert!(first < started && started < second, "{events:?}");
        assert_eq!(log.borrow().starts, ["model omp's interpreter role, thinking high, commands on"]);

        // A change that isn't the interpreter's (the quick models): nothing starts again.
        let mut next = Settings::default();
        next.interpreter.quick_models = vec!["openai-codex/gpt-5.6-luna".into()];
        let setup = interpreted(vec!["Hey Jarvis, hello."], vec![says("Hello.")]);
        *setup.cfg.pending.lock().unwrap() = Some(next);
        let (_, log) = run(setup, wakes(1));
        assert!(log.borrow().starts.is_empty());

        // The interpreter off: a new model doesn't start one.
        let mut cfg = wake_check_off();
        cfg.interpreter_on = false;
        cfg.settings.interpreter.enabled = false;
        let mut next = cfg.settings.clone();
        next.interpreter.model = "anthropic/claude-haiku-4-5".into();
        *cfg.pending.lock().unwrap() = Some(next);
        let slot = cfg.pending.clone();
        let setup = Setup { cfg, interpreter: Some(Vec::new()), ..Setup::default() };
        // Nothing is said: the slot is taken at the top of listening.
        let (_, log) = run(setup, vec![block(0.0)]);
        assert!(slot.lock().unwrap().is_none());
        assert!(log.borrow().starts.is_empty());
    }

    /// A microphone that hears nothing for a while: `left` reads 50 ms apart, then the end.
    struct Quiet {
        left: u32,
    }
    impl Feed for Quiet {
        fn read(&mut self, _: Duration) -> Result<Read> {
            if self.left == 0 {
                return Ok(Read::End);
            }
            self.left -= 1;
            std::thread::sleep(Duration::from_millis(50));
            Ok(Read::Timeout)
        }
    }

    #[test]
    fn a_background_command_outlives_the_listener_that_started_it() {
        // The app's one runner, as the tray app keeps it across service restarts.
        let commands = Arc::new(Commands::new());
        let setup = Setup {
            commands: FakeCommands { real: Some(commands.clone()), ..FakeCommands::default() },
            ..interpreted(
                vec!["Hey Jarvis, count to three slowly.", "Yes."],
                vec![run_command("Start-Sleep -Milliseconds 1500; 'three'", "count to three slowly"), says("")],
            )
        };
        let (_, first) = run(setup, vec![block(WAKE), block(0.1), block(0.2)]);
        assert!(first.borrow().results[0].contains("in the background as command 1"), "{:?}", first.borrow().results);
        // That listener is gone (a settings save started a new one); the new one announces it.
        let setup = Setup { commands: FakeCommands { real: Some(commands.clone()), ..FakeCommands::default() }, ..Setup::default() };
        let (events, second) = run_from(setup, &mut Quiet { left: 60 });
        assert!(events.iter().any(|e| matches!(e, Event::RunDone { target } if target == "command 1")), "{events:?}");
        let second = second.borrow();
        assert_eq!(second.spoken, ["The command to count to three slowly finished"]);
        assert_eq!(second.entries[0].result.as_deref(), Some("done"));
        assert_eq!(commands.output(1).as_deref(), Some("three"));
    }
}

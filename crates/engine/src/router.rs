//! Router: normalizes transcripts, checks that the wake phrase
//! was really said, strips it, and decides what the rest is: one of the user's own phrases, a
//! prompt, a cancel, nothing, a built-in command (stop, read that, read it all, send or read the
//! suggestion, roll call, change or read the model and thinking level, omp session controls,
//! slash commands and the text box, what is on screen in omp and Tern and moving, picking and
//! pressing there, the settings window, switch to, tell, terminal …, Tern tabs, panes, view and
//! output), a spoken yes/no, or an answer to an open omp dialog (one question at a time for an
//! ask with several).

use crate::dialog::{Answer, AskAnswer, Pending, PendingAsk, PendingPlan, Question};
use crate::omp::{Mode, ModeAction};
use crate::settings::{AnnounceQuestions, Phrase, SettingChange, SettingsSection, SpeakReplies};
use crate::tern::{Direction, Layout, Side, SplitSide, TabTo};

/// Most edits allowed per character of the wake phrase.
const MAX_DISTANCE: f64 = 0.34;

/// Normalized texts that are dropped instead of sent (Parakeet's guesses on noise or a tail).
const JUNK: &[&str] = &["", "you", "thank you", "thanks", "bye", "okay", "um", "uh"];

/// Normalized endings that cancel the whole utterance.
const CANCEL_TAILS: &[&str] = &["never mind", "nevermind", "cancel that", "scratch that"];

/// Separators left between the wake phrase and the prompt (`Hey Jarvis, run…`).
const LEADING_PUNCT: &[char] = &[',', '.', ';', ':', '!', '?', '…', '-', '–', '—'];

/// Whole normalized texts that abort the omp run (after `spoken_core`: "please" before or after
/// dropped, repeated words collapsed, so "stop, stop!" and "please stop" count).
const STOP: &[&str] = &[
    "stop", "stop it", "stop that", "stop now", "stop the run", "abort", "abort it",
    "abort the run", "cancel the run",
];

/// Whole normalized texts (optionally with "please" before or after) that read omp's last reply
/// aloud.
const READ_THAT: &[&str] = &[
    "read that",
    "read it",
    "read that back",
    "read it back",
    "read the answer",
    "read the reply",
    "read me the answer",
    "what did it say",
    "what did they say",
];

/// Whole normalized texts (after `spoken_core`) that send omp's composer prediction, the grey
/// suggested next prompt, as a prompt.
const SEND_SUGGESTION: &[&str] = &[
    "send the suggestion",
    "send suggestion",
    "accept the suggestion",
    "accept suggestion",
    "send that suggestion",
    "use the suggestion",
    "take the suggestion",
];

/// Whole normalized texts (after `spoken_core`) that speak omp's composer prediction instead of
/// sending it.
const READ_SUGGESTION: &[&str] = &[
    "what's the suggestion",
    "what is the suggestion",
    "read the suggestion",
    "read suggestion",
    "read me the suggestion",
    "what does it suggest",
];

/// Whole normalized texts (after `spoken_core`) that read the whole reply last summarized, not
/// its summary.
const READ_ALL: &[&str] = &[
    "read it all",
    "read it all out",
    "read all of it",
    "read the whole thing",
    "read the whole reply",
    "read the whole answer",
    "read the whole message",
];

/// Whole normalized texts (after `spoken_core`) that say in one line per omp session what each
/// is doing.
const ROLL_CALL: &[&str] = &[
    "roll call",
    "what's everyone doing",
    "what is everyone doing",
    "what's everybody doing",
    "what is everybody doing",
    "how is everyone doing",
    "how's everyone doing",
    "how is everybody doing",
    "how's everybody doing",
];

/// Whole normalized texts (after `spoken_core`) that say the model and thinking level aloud.
const READ_MODEL: &[&str] = &[
    "what model",
    "which model",
    "what model is it",
    "which model is it",
    "what model is it using",
    "which model is it using",
    "what model are you using",
    "which model are you using",
    "what model is this",
    "what's the model",
    "what is the model",
    "what thinking level",
    "what's the thinking level",
    "what is the thinking level",
    "what's the reasoning level",
    "what is the reasoning level",
];

/// Words for omp's thinking in "set thinking to high", "with high reasoning".
const THINK: &[&str] = &["thinking", "reasoning"];

/// Verbs of "set (the) thinking to …" and "switch (the) model to …".
const SET_VERBS: &[&str] = &["set", "change", "switch", "put"];

/// Most words a spoken model name has ("gpt five point five pro").
const MODEL_WORDS: usize = 6;

/// First words after "tell" that are not a session name ("tell me what changed" is a prompt).
pub(crate) const NOT_NAMES: &[&str] = &["me", "us", "him", "her", "them", "it"];

/// Normalized replies for `is_yes` / `is_no`.
const YES: &[&str] = &[
    "yes", "yeah", "yep", "yup", "okay", "ok", "do it", "go ahead", "confirm", "correct",
    "that's right", "sure", "run it",
];
const NO: &[&str] = &[
    "no", "nope", "don't", "dont", "do not", "cancel", "stop", "never mind", "nevermind",
];

/// Normalized replies that forget the shortcut just used ([`is_not_that`]).
const NOT_THAT: &[&str] = &[
    "not that", "not that one", "no not that", "no not that one", "wrong", "wrong one",
    "that's wrong", "no that's wrong", "wrong shortcut", "forget that", "forget that one",
    "forget that shortcut",
];

/// Words ignored when an `ask` answer is given by number ("the second one", "options one and
/// three").
const NUMBER_FILLER: &[&str] = &[
    "the", "option", "options", "number", "numbers", "choice", "answer", "and", "pick", "choose",
    "select", "please", "both",
];

/// Leading words dropped before an `ask` answer is matched against option labels.
const LABEL_LEAD: &[&str] = &["option", "pick", "choose", "select"];

/// Spoken reasons that mean "no reason given" in "deny it".
const NO_REASON: &[&str] = &["it", "that", "this", "them", "all"];

/// Whole replies (after `spoken_core`) that approve the one tool call waiting for approval.
const APPROVE: &[&str] = &["approve", "approve it", "approve that", "approved", "allow it", "allow that", "allow"];

/// Whole replies (after `spoken_core`) that take a question's recommended or preselected answer.
const RECOMMENDED: &[&str] = &[
    "the recommended one", "the recommended option", "the recommended answer", "recommended",
    "the recommendation", "default", "the default", "the default one", "use the default",
    "keep the default", "keep that",
];

/// Whole replies (after `spoken_core`) that skip a question of a form read aloud: it keeps what
/// the form preselects.
const SKIP: &[&str] = &["skip", "skip it", "skip that", "skip this one", "next", "next question", "keep it"];

/// Whole replies (after `spoken_core`) that keep what the form preselects for every question
/// still to come and send it.
const KEEP_REST: &[&str] = &[
    "use the recommendations for the rest", "use the recommended ones for the rest",
    "the recommendations for the rest", "use the defaults for the rest", "defaults for the rest",
    "keep the rest", "skip the rest",
];

/// Whole replies (after `spoken_core`) that read the current question of a form again.
const REPEAT_QUESTION: &[&str] = &[
    "read the question again", "read that question again", "repeat the question",
    "what was the question", "what's the question", "what is the question",
];

/// Ways to say omp's input box, normalized (many call it the text box).
const BOX: &[&str] = &[
    "the text box", "text box", "the textbox", "textbox", "the input box", "input box", "the box",
];

/// Whole normalized texts (after `spoken_core`) that read what omp shows in the session on
/// screen ([`ScreenCommand::Read`]).
const READ_SCREEN: &[&str] = &[
    "what's on screen", "what's on the screen", "what is on screen", "what is on the screen", "what's on my screen",
    "what's open", "what is open", "what am i looking at", "what's showing", "what is showing",
];

/// Whole normalized texts (after `spoken_core`) that read what can be pressed in Tern's own
/// window ([`ScreenCommand::ReadTern`]). Speech-to-text often writes Tern as "turn".
const READ_TERN: &[&str] = &[
    "what's on tern's screen", "what is on tern's screen", "what's on terns screen", "what's on turn's screen",
    "what can i press in tern", "what can i press in turn", "what can i click in tern",
];

/// Whole normalized texts (after `spoken_core`) that press Enter on what is open. "okay" isn't
/// one: it stays junk (Parakeet hears it in noise), so only "OK" written as such counts.
const SCREEN_ENTER: &[&str] = &["enter", "press enter", "hit enter", "confirm", "confirm that", "ok"];

/// Whole normalized texts (after `spoken_core`) that press Escape on what is open. Not "cancel":
/// that ends the utterance.
const SCREEN_ESCAPE: &[&str] = &["escape", "press escape", "hit escape", "close that", "close this", "go back"];

/// Whole normalized texts (after `spoken_core`) that open Tern's command palette empty.
const OPEN_PALETTE: &[&str] =
    &["palette", "command palette", "open the palette", "open the command palette", "open command palette", "open palette"];

/// Most rows "up <n>" / "down <n>" moves.
pub const MAX_MOVE: i32 = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// Free speech: no fixed phrase matched. The interpreter's, when it is on; else a prompt
    /// for the voice target (original casing and punctuation, wake phrase removed).
    Prompt(String),
    /// One of the user's phrases whose action is a sentence rather than a built-in: always a
    /// prompt for the voice target, as written.
    FixedPrompt(String),
    /// The utterance ended with "never mind", "cancel that" or "scratch that", or was just
    /// "cancel".
    Cancel,
    /// Nothing worth sending: empty or junk, or a "terminal …" command with nothing usable.
    Empty,
    /// The whole text was a `STOP` phrase ("stop", "stop it", "abort the run", …), also with
    /// "please" or repeated ("stop, stop!").
    Stop,
    /// The whole text was "read that", "read it (back)", "read the answer", "what did it say" or
    /// another phrase in `READ_THAT`, optionally with "please" before or after.
    ReadThat,
    /// The whole text was "send the suggestion", "accept the suggestion" or another phrase in
    /// `SEND_SUGGESTION`, optionally with "please" before or after: omp's composer prediction
    /// (the grey suggested next prompt) is sent as a prompt.
    SendSuggestion,
    /// "what's the suggestion", "read the suggestion" or another phrase in `READ_SUGGESTION`:
    /// omp's composer prediction is spoken, not sent.
    ReadSuggestion,
    /// "read it all", "read the whole thing" or another phrase in `READ_ALL`: the whole reply
    /// that was last summarized aloud.
    ReadAll,
    /// "roll call", "what's everyone doing", "how is everyone doing" or another phrase in
    /// `ROLL_CALL`: one spoken line per omp session.
    RollCall,
    /// "switch / change / set (the) model to <model>", "use the <model> model", "switch to
    /// <model> with high thinking"; "set thinking / reasoning (level) to <level>", "thinking
    /// <level>", "turn thinking off", "think harder", "think less" ([`model_change`]).
    Model(ModelChange),
    /// "what model", "which model is it using", "what's the thinking level" or another phrase in
    /// `READ_MODEL`: the model and thinking level are said aloud.
    ReadModel,
    /// "switch to <name>": the normalized spoken name, for `omp::find_by_name`.
    SwitchTo(String),
    /// "tell <name> <text>". The name is the normalized words between "tell" and the first
    /// comma when there are 1–4 of them (`tell ops bot, run the tests`), else the first word
    /// only (`tell ops run the tests` → name `ops`). `text` is the rest with its original
    /// casing. "tell me/us/him/her/them/it …" stays a prompt.
    Tell { name: String, text: String },
    /// "terminal run|type|press …", "tab <n>" (also "go to / switch to / show tab <n>"),
    /// "close tab <n>" and "scroll …" ([`scroll_of`]).
    Terminal(TernCommand),
    /// The other Tern phrases: tabs and sessions, panes, view, "tell me when it's done",
    /// reading the scrollback, pasting ([`tern_op`]).
    TernOp(TernOp),
    /// "compact", "plan mode", "rename the session to …", "slash …", "in the text box: …" and the
    /// other omp session phrases ([`omp_command`]).
    Omp(OmpCommand),
    /// "go to sleep", "wake up", "repeat that", "speak faster", the settings toggles and the
    /// settings window ([`app_command`]).
    App(AppCommand),
    /// What is on screen: omp's TUI in the session on screen in Tern (or `session`, said as "in
    /// <session>, …"), or Tern's own window ([`screen_command`]). `session` is normalized.
    Screen { session: Option<String>, cmd: ScreenCommand },
}

/// A Tern phrase of [`Route::TernOp`], said whole ("please" before or after allowed). Names and
/// text keep their spoken casing; a folder is its normalized words, for matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TernOp {
    /// "new tab" / "open a new tab", "new tab in <folder>" (1–4 words), "new tab running
    /// <command>" (as "terminal run" writes it).
    NewTab { folder: Option<String>, command: Option<String> },
    /// "start omp in <folder>" (1–4 words): a new tab there running omp.
    StartOmp(String),
    /// "new terminal session <name>" (1–4 words).
    NewSession(String),
    /// "switch to (the) terminal session <name>" (1–4 words).
    SwitchSession(String),
    /// "rename the / this tab to <name>" (1–5 words).
    RenameTab(String),
    /// "rename the / this terminal session to <name>" (1–4 words).
    RenameSession(String),
    /// "end / kill / close the terminal session <name>" (1–4 words).
    EndSession(String),
    /// "keep this tab open" (true), "don't keep this tab open" (false).
    KeepOpen(bool),
    /// "split right|down", "split right|down running <command>".
    Split { side: SplitSide, command: Option<String> },
    /// "move this pane to tab <n>" (`Some(n)`), "move this pane to a new tab" (`None`).
    MovePane(Option<u32>),
    /// "float this pane".
    Float,
    /// "dock it" / "dock this pane", optionally "left|right|up|down".
    Dock(Option<Side>),
    /// "zoom pane" / "zoom this pane" (true), "unzoom" (false).
    Zoom(bool),
    /// "equalize panes".
    Equalize,
    /// "next pane", "previous pane", "pane left|right|up|down".
    FocusPane(Direction),
    /// "next tab", "previous tab".
    Tab(TabTo),
    /// Scrollback search: "find <text> in the scrollback", "search the scrollback for <text>",
    /// or "find <text>" with 1–3 words that don't start like a sentence ("find the bug in
    /// utils.rs" stays a prompt; see `FIND_NOT`).
    Find(String),
    /// "bigger text" / "make the text bigger", "smaller text", "text size <n>" (6–40 px).
    Font(FontSize),
    /// "layout tiles|float|rail|studio", "tiles layout".
    Layout(Layout),
    /// "copy the selection".
    Copy,
    /// "tell me when it's done" / "let me know when it's finished".
    WaitDone,
    /// "read the scrollback" (`None`), "read the last <n> lines" (1–100), "read the last line".
    ReadScrollback(Option<u32>),
    /// "read the last error".
    ReadError,
    /// "paste <text> in / into the terminal".
    Paste(String),
}

/// A phrase about what is on screen ([`Route::Screen`]), said whole ("please" before or after
/// allowed). Labels and text keep their spoken casing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScreenCommand {
    /// "what's on screen", "what's open", "what am I looking at": omp's.
    Read,
    /// "what's on Tern's screen", "what can I press in Tern".
    ReadTern,
    /// "up", "down", "up 3", "down five" (1..=`MAX_MOVE` rows; negative is up).
    Move(i32),
    /// "next page" (`true`), "previous page". Not "page up/down": those scroll Tern's pane.
    Page(bool),
    /// "pick X", "choose X", "select X": the row whose label matches.
    Pick(String),
    /// "pick 3", "pick number 3": the row at that 1-based position.
    PickNumber(u32),
    /// "enter", "confirm", "OK".
    Enter,
    /// "escape", "close that", "go back".
    Escape,
    /// "search for X", "type X": into a list's filter or a text question.
    Type(String),
    /// "open the <name> menu": one of Tern's menus.
    OpenMenu(String),
    /// "close the menu".
    CloseMenu,
    /// "palette", "command palette <query>": Tern's command palette.
    Palette(Option<String>),
    /// "press <name>": a button or menu item of Tern's window.
    Press(String),
}

impl ScreenCommand {
    /// Whether it acts on omp's screen (the rest are Tern's window).
    pub fn on_omp(&self) -> bool {
        !matches!(self, ScreenCommand::ReadTern | ScreenCommand::OpenMenu(_) | ScreenCommand::CloseMenu | ScreenCommand::Palette(_) | ScreenCommand::Press(_))
    }
}

/// What an omp session phrase asks for. Each acts on the omp session on screen in Tern, else on
/// the voice target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OmpCommand {
    /// "compact", "compact it", "compact the session"; "compact focusing on <focus>".
    Compact(Option<String>),
    /// Plan or vibe mode on or off ("plan mode", "turn off vibe mode", …), "stop the loop",
    /// "pause / resume / drop the goal".
    Mode(Mode, ModeAction),
    /// "start a loop", "start a loop: <prompt>" (the text repeated after each turn).
    Loop(Option<String>),
    /// "set the goal to <objective>", "start a goal: <objective>".
    Goal(String),
    /// "what's the goal".
    ReadGoal,
    /// "fast mode on/off", "turn on/off fast mode".
    Fast(bool),
    /// "rename the session to <name>", "call this session <name>".
    Rename(String),
    /// "how full is the context", "how much context is left", "context usage".
    ReadContext,
    /// "what has it cost", "how much has this session cost".
    ReadCost,
    /// "any background jobs", "what jobs are running".
    ReadJobs,
    /// "expand tool output" (true), "collapse tool output".
    ToolOutput(bool),
    /// "side question: <text>", "quick question: <text>", "by the way, <text>": omp's `/btw`.
    SideQuestion(String),
    /// "quit the session", "end the session", "exit omp".
    Quit,
    /// "slash <words>", "run slash <words>", "slash command <words>": the words as said; the
    /// first 1-3 name the command, the rest are its arguments.
    Slash(String),
    /// omp's input box ("the text box").
    TextBox(TextBox),
}

/// What to do with omp's input box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextBox {
    /// "in the text box: <text>", "type <text> in the text box": replaces what is there.
    Set(String),
    /// "add <text> to the text box".
    Append(String),
    /// "read the text box", "what's in the text box".
    Read,
    /// "clear the text box".
    Clear,
    /// "send the text box", "send what's in the text box": what Enter does.
    Send,
}

/// What a reply does to the question of a form being read aloud one question at a time
/// ([`form_step`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormStep {
    /// Its answer.
    Answer(AskAnswer),
    /// "skip", "default", "keep that" …: it keeps what the form preselects.
    Keep,
    /// "use the recommendations for the rest": every question left keeps what the form
    /// preselects, and the form is sent.
    KeepRest,
    /// "read the question again".
    Repeat,
}

/// How "bigger text" and the like change Tern's terminal font size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontSize {
    Bigger,
    Smaller,
    Set(u16),
}

/// What an app phrase asks for ([`Route::App`]), said whole ("please" before or after allowed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppCommand {
    /// "go to sleep": nothing said acts until "wake up" (the wake word still listens).
    Sleep,
    /// "wake up".
    Wake,
    /// "repeat that", "say that again": the last thing said aloud, again.
    Repeat,
    /// "speak faster" / "talk faster".
    Faster,
    /// "speak slower" / "talk slower".
    Slower,
    /// "turn off tones", "stop announcing questions" and the other settings switched by voice.
    Set(Toggle),
    /// "open settings", "show settings", "open settings at <section>": the tray app's settings
    /// window, that section scrolled into view.
    OpenSettings(Option<SettingsSection>),
    /// "close settings".
    CloseSettings,
}

/// A setting switched on (`true`) or off by voice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    /// "stop announcing questions" (`never`), "start announcing questions" (`voice`: from the
    /// sessions used by voice), "announce all questions" (`always`) (`omp.announceQuestions`).
    AnnounceQuestions(AnnounceQuestions),
    /// "start / stop reading replies": the interpreter's replies (`interpreter.speak` `answers`
    /// or `never`).
    ReadReplies(bool),
    /// "turn on / off the interpreter" (`interpreter.enabled`).
    Interpreter(bool),
    /// "turn on / off the done sound" (`omp.doneSound`).
    DoneSound(bool),
    /// "turn on / off tones" (`feedback.tones`).
    Tones(bool),
    /// "start / stop asking before running commands" (`tern.confirmRun`).
    ConfirmRun(bool),
}

impl Toggle {
    /// The settings change it makes.
    pub fn change(self) -> SettingChange {
        match self {
            Toggle::AnnounceQuestions(when) => SettingChange::AnnounceQuestions(when),
            Toggle::ReadReplies(on) => SettingChange::SpeakReplies(if on { SpeakReplies::Answers } else { SpeakReplies::Never }),
            Toggle::Interpreter(on) => SettingChange::Interpreter(on),
            Toggle::DoneSound(on) => SettingChange::DoneSound(on),
            Toggle::Tones(on) => SettingChange::Tones(on),
            Toggle::ConfirmRun(on) => SettingChange::ConfirmRun(on),
        }
    }
}

/// A change to an omp session's model and/or thinking level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChange {
    /// The model's name as said, normalized ("opus 5 5"), for [`crate::model_match::find`].
    pub model: Option<String>,
    pub thinking: Option<Thinking>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thinking {
    /// One of [`crate::model_match::LEVELS`].
    Set(&'static str),
    /// "think harder": the next level the model takes.
    Up,
    /// "think less": the level below.
    Down,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TernCommand {
    /// "terminal run <cmd>": the command, lower case, spoken punctuation turned into symbols
    /// ("dash dash release" → `--release`, "readme dot md" → `readme.md`).
    Run(String),
    /// "terminal type <text>": the text as said, without a trailing period or comma.
    Type(String),
    /// "terminal press <keys>": Tern key combos in order, e.g. `ctrl+c`, `enter`.
    Press(Vec<String>),
    /// "tab <n>": Tern shows tab `n` (1 = first) of the session on screen, in the background.
    ShowTab(u32),
    /// "close tab <n>": closes every block of tab `n` of the session on screen, ending what
    /// runs there (after a spoken "yes"). As a command for one block: close that block.
    CloseTab(u32),
    /// "scroll up|down …": Tern scrolls the pane on screen; its view only, so omp panes too.
    Scroll(Scroll),
}

/// How far "scroll …" moves the pane on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scroll {
    /// A screenful back: "scroll up", "scroll back", "page up".
    PageUp,
    /// A screenful towards the live end: "scroll down", "page down".
    PageDown,
    /// Lines back, negative towards the live end: "scroll up 10", "scroll down five lines".
    Lines(i32),
    /// "scroll to the top": as far back as Tern scrolls in one go.
    Top,
    /// "scroll to the bottom", "back to the bottom": the live end.
    Bottom,
}

/// Lower case, apostrophes kept inside words (`don't`), every other non-alphanumeric character
/// treated as a space, whitespace collapsed, trimmed.
pub fn normalize(s: &str) -> String {
    words(s)
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// True if some run of consecutive words in `transcript` is close enough to `phrase`
/// (edit distance / phrase length ≤ 0.34).
pub fn wake_heard(transcript: &str, phrase: &str) -> bool {
    let Some(target) = Target::new(phrase) else {
        return false;
    };
    let words = words(transcript);
    let shortest = target.words.saturating_sub(1).max(1);
    (shortest..=target.words + 1).any(|len| {
        words
            .windows(len)
            .any(|run| target.score(run) <= MAX_DISTANCE)
    })
}

/// Removes the first wake phrase and everything said before it (the transcript starts about a
/// second before the wake word, so game audio or other speech may come first), then decides
/// what the rest is. Without a wake phrase in the transcript, or with `phrase == ""` (push-to-
/// talk), the whole transcript is kept. The user's `phrases` come first: a match routes its
/// `does` text as if that had been said (built-ins only, so phrases can't loop).
pub fn route(transcript: &str, phrase: &str, phrases: &[Phrase]) -> Route {
    let rest = spoken(transcript, phrase);
    let key = phrase_key(rest);
    if !key.is_empty()
        && let Some(p) = phrases.iter().find(|p| phrase_key(&p.say) == key)
    {
        return match built_in(clean(&p.does)) {
            Route::Prompt(text) => Route::FixedPrompt(text),
            other => other,
        };
    }
    built_in(rest)
}

/// What `route` decides on: the transcript after the first wake phrase (the whole transcript
/// without one, or with `phrase == ""`), cleaned.
pub fn spoken<'a>(transcript: &'a str, phrase: &str) -> &'a str {
    let words = words(transcript);
    let start = Target::new(phrase)
        .and_then(|t| wake_end(&words, &t))
        .unwrap_or(0);
    clean(&transcript[start..])
}

/// True when all that was said after the wake phrase is a cancel: "never mind", "cancel",
/// "cancel that", "scratch that" (also with "please"). It also stops "tell me when it's done".
pub fn only_cancel(transcript: &str, phrase: &str) -> bool {
    let core = spoken_core(&normalize(spoken(transcript, phrase)));
    core == "cancel" || CANCEL_TAILS.contains(&core.as_str())
}

/// What a user phrase is matched on: the normalized words, repeats collapsed, "please" before
/// or after dropped ("Kill it, please!" and "kill it" are the same phrase).
pub fn phrase_key(said: &str) -> String {
    spoken_core(&normalize(said))
}

/// False when saying `does` would do nothing: empty, junk, a cancel, or a "terminal …" command
/// with nothing usable. Checks a user phrase's action.
pub fn does_something(does: &str) -> bool {
    !matches!(built_in(clean(does)), Route::Empty | Route::Cancel)
}

/// The built-in phrases, else a prompt.
fn built_in(rest: &str) -> Route {
    let norm = normalize(rest);
    let core = spoken_core(&norm);
    if is_cancel(&norm) {
        Route::Cancel
    } else if JUNK.contains(&norm.as_str()) {
        Route::Empty
    } else if STOP.contains(&core.as_str()) {
        Route::Stop
    } else if is_read_that(&norm) {
        Route::ReadThat
    } else if SEND_SUGGESTION.contains(&core.as_str()) {
        Route::SendSuggestion
    } else if READ_SUGGESTION.contains(&core.as_str()) {
        Route::ReadSuggestion
    } else if READ_ALL.contains(&core.as_str()) {
        Route::ReadAll
    } else if ROLL_CALL.contains(&core.as_str()) {
        Route::RollCall
    } else if READ_MODEL.contains(&core.as_str()) {
        Route::ReadModel
    } else if let Some(cmd) = app_command(&core) {
        Route::App(cmd)
    } else if let Some(change) = model_change(&norm) {
        Route::Model(change)
    } else if let Some(n) = tab_number(&core) {
        Route::Terminal(TernCommand::ShowTab(n))
    } else if let Some(n) = close_tab_number(&core) {
        Route::Terminal(TernCommand::CloseTab(n))
    } else if let Some(s) = scroll_of(&core) {
        Route::Terminal(TernCommand::Scroll(s))
    } else if let Some(op) = tern_op(rest) {
        Route::TernOp(op)
    } else if let Some(cmd) = omp_command(rest, &core) {
        Route::Omp(cmd)
    } else if let Some(route) = screen_phrase(rest, &core) {
        route
    } else {
        command(rest).unwrap_or_else(|| Route::Prompt(rest.to_string()))
    }
}

/// The screen phrases of [`Route::Screen`]: [`screen_command`], or "in <session>, <phrase>" for
/// one of omp's (a name of 1-3 words before the comma).
fn screen_phrase(rest: &str, core: &str) -> Option<Route> {
    if let Some(cmd) = screen_command(rest, core) {
        return Some(Route::Screen { session: None, cmd });
    }
    let ws = words(rest);
    let skip = usize::from(ws.first().is_some_and(|w| w.text == "please"));
    if ws.get(skip)?.text != "in" {
        return None;
    }
    let comma = ws[skip].end + rest[ws[skip].end..].find(',')?;
    let named: Vec<&str> = ws[skip + 1..].iter().take_while(|w| w.end <= comma).map(|w| w.text.as_str()).collect();
    if !(1..=3).contains(&named.len()) {
        return None;
    }
    let tail = clean(&rest[comma + 1..]);
    let cmd = screen_command(tail, &spoken_core(&normalize(tail))).filter(ScreenCommand::on_omp)?;
    Some(Route::Screen { session: Some(named.join(" ")), cmd })
}

/// The phrases about what is on screen ([`ScreenCommand`]), said whole: `core` is the normalized
/// text without "please", `rest` as said. "pick", "choose" and "select" followed by an ordinal
/// ("choose the second option") are the interpreter's: it reads the screen first.
fn screen_command(rest: &str, core: &str) -> Option<ScreenCommand> {
    use ScreenCommand as S;
    if READ_SCREEN.contains(&core) {
        return Some(S::Read);
    }
    if READ_TERN.contains(&core) {
        return Some(S::ReadTern);
    }
    if SCREEN_ENTER.contains(&core) {
        return Some(S::Enter);
    }
    if SCREEN_ESCAPE.contains(&core) {
        return Some(S::Escape);
    }
    if OPEN_PALETTE.contains(&core) {
        return Some(S::Palette(None));
    }
    match core {
        "next page" => return Some(S::Page(true)),
        "previous page" => return Some(S::Page(false)),
        "close the menu" | "close menu" | "close that menu" => return Some(S::CloseMenu),
        _ => {}
    }
    let cw: Vec<&str> = core.split(' ').collect();
    let way = |d: &str| if d == "up" { -1 } else { 1 };
    match cw.as_slice() {
        [d @ ("up" | "down")] | ["move" | "go", d @ ("up" | "down")] => return Some(S::Move(way(d))),
        [d @ ("up" | "down"), n] | ["move" | "go", d @ ("up" | "down"), n] => {
            let (n, false) = spoken_number(n)? else { return None };
            let n = i32::try_from(n).ok().filter(|n| (1..=MAX_MOVE).contains(n))?;
            return Some(S::Move(way(d) * n));
        }
        ["open", "the", name @ .., "menu"] | ["open", name @ .., "menu"] if (1..=4).contains(&name.len()) => {
            return Some(S::OpenMenu(name.join(" ")));
        }
        _ => {}
    }
    let ws = words(rest);
    let said = |leads: &[&str]| after_lead(rest, &ws, leads).map(|t| t.trim_end_matches(['.', '!', '?']).trim_end().to_string());
    if let Some(what) = said(&["pick", "choose", "select"]) {
        let norm = normalize(&what);
        let nw: Vec<&str> = norm.split(' ').collect();
        if let [n] | ["number" | "row" | "item", n] = nw.as_slice()
            && let Some((n, false)) = spoken_number(n)
        {
            return u32::try_from(n).ok().filter(|n| *n >= 1).map(S::PickNumber);
        }
        if nw.iter().any(|w| spoken_number(w).is_some_and(|(_, ordinal)| ordinal)) {
            return None;
        }
        return (!norm.is_empty()).then_some(S::Pick(what));
    }
    if let Some(text) = said(&["search for", "type", "filter by", "filter for"]) {
        // "type the text box component": about the text box, so the interpreter's.
        let norm = format!(" {} ", normalize(&text));
        let about_box = BOX.iter().any(|b| norm.contains(&format!(" {b} ")));
        return (!norm.trim().is_empty() && !about_box).then_some(S::Type(text));
    }
    if let Some(query) = said(&["command palette", "palette"]) {
        return (!normalize(&query).is_empty()).then_some(S::Palette(Some(query)));
    }
    if let Some(name) = said(&["press"]) {
        return (!normalize(&name).is_empty()).then_some(S::Press(name));
    }
    None
}

/// "open settings", "show settings", "open the settings window", each optionally "at <section>"
/// ([`SettingsSection::named`]); "close settings". Anything else is None.
fn settings_window(core: &str) -> Option<AppCommand> {
    const OPEN: &[&str] = &["open settings", "show settings", "open the settings", "show the settings", "open the settings window", "show the settings window", "open settings window"];
    const CLOSE: &[&str] = &["close settings", "close the settings", "close the settings window", "close settings window", "hide settings", "hide the settings"];
    if CLOSE.contains(&core) {
        return Some(AppCommand::CloseSettings);
    }
    OPEN.iter().find_map(|open| {
        let tail = core.strip_prefix(open)?;
        if tail.is_empty() {
            return Some(AppCommand::OpenSettings(None));
        }
        let section = tail.strip_prefix(" at ").or_else(|| tail.strip_prefix(" on "))?;
        SettingsSection::named(section).map(|s| AppCommand::OpenSettings(Some(s)))
    })
}

/// The app phrases of `Route::App` on the normalized text without "please": sleep and wake,
/// "repeat that", the speech rate and the settings switched by voice. Anything else is None.
fn app_command(core: &str) -> Option<AppCommand> {
    use AppCommand as A;
    Some(match core {
        "go to sleep" | "go to sleep now" | "sleep" | "sleep now" | "time to sleep" => A::Sleep,
        "wake up" | "wake up now" | "start listening" | "start listening again" => A::Wake,
        "repeat that" | "repeat it" | "repeat" | "repeat yourself" | "say that again" | "say it again" | "come again"
        | "what did you say" | "pardon" => A::Repeat,
        "speak faster" | "talk faster" | "speak quicker" | "talk quicker" | "speak more quickly" => A::Faster,
        "speak slower" | "talk slower" | "speak more slowly" | "talk more slowly" => A::Slower,
        "stop announcing questions" | "don't announce questions" | "do not announce questions" => {
            A::Set(Toggle::AnnounceQuestions(AnnounceQuestions::Never))
        }
        "start announcing questions" | "announce questions" => A::Set(Toggle::AnnounceQuestions(AnnounceQuestions::Voice)),
        "announce all questions" | "always announce questions" | "announce every question" => {
            A::Set(Toggle::AnnounceQuestions(AnnounceQuestions::Always))
        }
        "stop reading replies" | "stop reading the replies" | "don't read replies" | "do not read replies"
        | "don't read the replies" => A::Set(Toggle::ReadReplies(false)),
        "start reading replies" | "start reading the replies" | "read replies" | "read the replies" => {
            A::Set(Toggle::ReadReplies(true))
        }
        "stop asking before running commands" | "don't ask before running commands"
        | "do not ask before running commands" => A::Set(Toggle::ConfirmRun(false)),
        "start asking before running commands" | "ask before running commands" => A::Set(Toggle::ConfirmRun(true)),
        _ => {
            if let Some(window) = settings_window(core) {
                return Some(window);
            }
            const INTERPRETER: &[&str] = &["the interpreter", "interpreter"];
            const DONE_SOUND: &[&str] = &["the done sound", "done sound", "the done tone", "done tone"];
            const TONES: &[&str] = &["tones", "the tones", "sounds", "the sounds"];
            if let Some(on) = switched(core, INTERPRETER) {
                A::Set(Toggle::Interpreter(on))
            } else if let Some(on) = switched(core, DONE_SOUND) {
                A::Set(Toggle::DoneSound(on))
            } else {
                A::Set(Toggle::Tones(switched(core, TONES)?))
            }
        }
    })
}

/// "turn off the interpreter", "turn the interpreter off", "interpreter off", "switch on tones",
/// "enable the done sound" …: on (`true`) or off, for one of `names`.
fn switched(core: &str, names: &[&str]) -> Option<bool> {
    names.iter().find_map(|name| {
        [("on", true), ("off", false)].into_iter().find_map(|(word, on)| {
            let verb = if on { "enable" } else { "disable" };
            let said = [
                format!("turn {word} {name}"),
                format!("turn {name} {word}"),
                format!("switch {word} {name}"),
                format!("switch {name} {word}"),
                format!("{name} {word}"),
                format!("{verb} {name}"),
            ];
            said.iter().any(|s| s == core).then_some(on)
        })
    })
}

/// The omp session phrases of `Route::Omp`, said whole ("please" before or after allowed): the
/// fixed ones on `core`, and those with words of their own (a focus, a name, a question, a
/// command, text for the box) taken as said from `rest`. Anything else is None.
fn omp_command(rest: &str, core: &str) -> Option<OmpCommand> {
    use OmpCommand as C;
    if let Some(cmd) = omp_fixed(core) {
        return Some(cmd);
    }
    let ws = words(rest);
    let said = |leads: &[&str]| after_lead(rest, &ws, leads);
    if let Some(focus) = said(&["compact focusing on", "compact it focusing on", "compact the session focusing on"]) {
        return Some(C::Compact(Some(focus.to_string())));
    }
    if let Some(prompt) = said(&["start a loop"]) {
        return Some(C::Loop(Some(prompt.to_string())));
    }
    if let Some(objective) = said(&["set the goal to", "set a goal to", "start a goal"]) {
        return Some(C::Goal(objective.to_string()));
    }
    if let Some(name) = said(&["rename the session to", "rename this session to", "rename session to", "call this session", "call the session"]) {
        let name = name.trim_end_matches(['.', '!', '?']).trim_matches(['"', '\'', '\u{201c}', '\u{201d}']).trim();
        return (!normalize(name).is_empty()).then(|| C::Rename(name.to_string()));
    }
    if let Some(question) = said(&["side question", "quick question", "by the way"]) {
        return Some(C::SideQuestion(question.to_string()));
    }
    if let Some(command) = said(&["run slash command", "run slash", "slash command", "slash"]) {
        return Some(C::Slash(command.to_string()));
    }
    text_box(rest, &ws, core).map(C::TextBox)
}

/// The omp session phrases without words of their own, on the normalized text without "please".
fn omp_fixed(core: &str) -> Option<OmpCommand> {
    use OmpCommand as C;
    Some(match core {
        "compact" | "compact it" | "compact the session" | "compact this session" => C::Compact(None),
        "start a loop" => C::Loop(None),
        "stop the loop" | "end the loop" | "exit the loop" => C::Mode(Mode::Loop, ModeAction::Exit),
        "pause the goal" => C::Mode(Mode::Goal, ModeAction::Pause),
        "resume the goal" | "unpause the goal" => C::Mode(Mode::Goal, ModeAction::Resume),
        "drop the goal" => C::Mode(Mode::Goal, ModeAction::Drop),
        "what's the goal" | "what is the goal" => C::ReadGoal,
        "how full is the context" | "how full is the context window" | "how much context is left"
        | "context usage" | "what's the context usage" => C::ReadContext,
        "what has it cost" | "what has this session cost" | "how much has this session cost"
        | "how much has it cost" => C::ReadCost,
        "any background jobs" | "are there any background jobs" | "what jobs are running" => C::ReadJobs,
        "expand tool output" | "expand the tool output" => C::ToolOutput(true),
        "collapse tool output" | "collapse the tool output" => C::ToolOutput(false),
        "quit the session" | "end the session" | "exit omp" | "quit omp" => C::Quit,
        _ => return mode_phrase(core),
    })
}

/// "plan mode", "turn on vibe mode", "exit plan mode", "fast mode off", "exit loop mode" …:
/// plan and vibe on or off, fast mode on or off, loop mode off ("start a loop" turns it on).
fn mode_phrase(core: &str) -> Option<OmpCommand> {
    let ws: Vec<&str> = core.split(' ').collect();
    let (name, on) = match ws.as_slice() {
        [m, "mode"] | [m, "mode", "on"] | ["turn", "on", m, "mode"] | ["turn", m, "mode", "on"]
        | ["enter", m, "mode"] | ["start", m, "mode"] => (*m, true),
        [m, "mode", "off"] | ["turn", "off", m, "mode"] | ["turn", m, "mode", "off"] | ["exit", m, "mode"]
        | ["leave", m, "mode"] | ["stop", m, "mode"] => (*m, false),
        _ => return None,
    };
    let action = if on { ModeAction::Enter } else { ModeAction::Exit };
    Some(match name {
        "plan" => OmpCommand::Mode(Mode::Plan, action),
        "vibe" => OmpCommand::Mode(Mode::Vibe, action),
        "fast" => OmpCommand::Fast(on),
        "loop" if !on => OmpCommand::Mode(Mode::Loop, ModeAction::Exit),
        _ => return None,
    })
}

/// The text box phrases: "read / clear / send the text box", "send what's in the text box",
/// "in the text box: <text>", "type <text> in the text box", "add <text> to the text box" (also
/// "input box", "the box").
fn text_box(rest: &str, ws: &[Word], core: &str) -> Option<TextBox> {
    for b in BOX {
        let Some(head) = core.strip_suffix(b).and_then(|h| h.strip_suffix(' ')) else {
            continue;
        };
        match head {
            "read" | "read me" | "what's in" | "what is in" => return Some(TextBox::Read),
            "clear" | "empty" => return Some(TextBox::Clear),
            "send" | "send what's in" | "send what is in" => return Some(TextBox::Send),
            _ => {}
        }
    }
    let in_box: Vec<String> = BOX.iter().map(|b| format!("in {b}")).collect();
    let in_box: Vec<&str> = in_box.iter().map(String::as_str).collect();
    if let Some(text) = after_lead(rest, ws, &in_box) {
        return Some(TextBox::Set(text.to_string()));
    }
    // "<type|put> <text> in|into <box>", "add <text> to <box>".
    let skip = usize::from(ws.first().is_some_and(|w| w.text == "please"));
    let end = ws.len() - usize::from(ws.len() > skip + 1 && ws[ws.len() - 1].text == "please");
    let append = match ws.get(skip)?.text.as_str() {
        "type" | "put" | "write" => false,
        "add" => true,
        _ => return None,
    };
    for b in BOX {
        let named: Vec<&str> = b.split(' ').collect();
        // The verb, a word at least, "in"/"to", the box.
        let Some(at) = end.checked_sub(named.len()).filter(|&at| at >= skip + 3) else {
            continue;
        };
        let joins = ws[at - 1].text.as_str();
        let joined = if append { joins == "to" } else { matches!(joins, "in" | "into") };
        if !joined || !ws[at..end].iter().zip(&named).all(|(w, n)| w.text == *n) {
            continue;
        }
        let text = clean(&rest[ws[skip].end..ws[at - 2].end]);
        let text = text.trim_end_matches([',', ';', ':']).trim_end();
        if normalize(text).is_empty() {
            continue;
        }
        return Some(if append { TextBox::Append(text.to_string()) } else { TextBox::Set(text.to_string()) });
    }
    None
}

/// The text said after the first of `leads` (normalized words; "please" before allowed) that
/// starts it, as said and cleaned; None when nothing follows.
fn after_lead<'a>(rest: &'a str, ws: &[Word], leads: &[&str]) -> Option<&'a str> {
    let skip = usize::from(ws.first().is_some_and(|w| w.text == "please"));
    leads.iter().find_map(|lead| {
        let lead: Vec<&str> = lead.split(' ').collect();
        let n = skip + lead.len();
        let starts = ws.len() > n && ws[skip..n].iter().zip(&lead).all(|(w, l)| w.text == *l);
        starts.then(|| after(rest, ws, n - 1)).filter(|t| !normalize(t).is_empty())
    })
}

/// The text of `s` after its first `n` words (as `normalize` counts them), cleaned: the
/// arguments of a slash command after the words that name it.
pub fn after_words(s: &str, n: usize) -> &str {
    match n.checked_sub(1) {
        None => clean(s),
        Some(last) => {
            let ws = words(s);
            if last < ws.len() { after(s, &ws, last) } else { "" }
        }
    }
}

/// "cancel", or an ending "never mind", "cancel that" or "scratch that" (normalized text).
fn is_cancel(norm: &str) -> bool {
    spoken_core(norm) == "cancel"
        || CANCEL_TAILS.iter().any(|tail| {
            norm.strip_suffix(tail)
                .is_some_and(|head| head.is_empty() || head.ends_with(' '))
        })
}

/// `text` without the end word `end` (normalized) said last: "Run the tests. Over." → "Run the
/// tests". `None` when it doesn't end with it.
pub fn without_end_word<'a>(text: &'a str, end: &str) -> Option<&'a str> {
    let end: Vec<&str> = end.split(' ').filter(|w| !w.is_empty()).collect();
    let ws = words(text);
    let at = ws.len().checked_sub(end.len()).filter(|_| !end.is_empty())?;
    ws[at..]
        .iter()
        .zip(&end)
        .all(|(w, e)| w.text == *e)
        .then(|| if at == 0 { "" } else { &text[..ws[at - 1].end] })
}

/// Whether speech ends a command when an end word is set: it ends with the end word `end`
/// (normalized), or with "never mind" and the like.
pub fn ends_command(text: &str, end: &str) -> bool {
    without_end_word(text, end).is_some() || is_cancel(&normalize(text))
}

/// The normalized text with repeated words collapsed ("stop stop" → "stop") and "please" before
/// or after dropped.
fn spoken_core(norm: &str) -> String {
    let mut ws: Vec<&str> = norm.split(' ').collect();
    ws.dedup();
    let core = ws.join(" ");
    let core = core.strip_prefix("please ").unwrap_or(&core);
    core.strip_suffix(" please").unwrap_or(core).to_string()
}

/// "switch the model to opus", "set thinking to high", "think harder" and the other phrases of
/// `Route::Model`, said whole (normalized text, "please" before or after allowed); else None.
/// The model's words aren't collapsed like `spoken_core` does: "opus five five" stays.
fn model_change(norm: &str) -> Option<ModelChange> {
    let mut ws: Vec<&str> = norm.split(' ').collect();
    if ws.first() == Some(&"please") {
        ws.remove(0);
    }
    if ws.len() > 1 && ws.last() == Some(&"please") {
        ws.pop();
    }
    let thinking = |t| Some(ModelChange { model: None, thinking: Some(t) });
    match ws.as_slice() {
        ["think", "harder"] => return thinking(Thinking::Up),
        ["think", "less"] => return thinking(Thinking::Down),
        _ => {}
    }
    if let Some(level) = thinking_level(&ws) {
        return thinking(Thinking::Set(level));
    }
    let (rest, level) = thinking_tail(&ws);
    let model = model_words(rest, level.is_some())?;
    Some(ModelChange { model: Some(model.join(" ")), thinking: level.map(Thinking::Set) })
}

/// "set (the) thinking (level) to <level>", "thinking <level>", "reasoning at <level>", "turn
/// thinking off", "turn off thinking": the level.
fn thinking_level(ws: &[&str]) -> Option<&'static str> {
    match ws {
        ["turn", t, "off"] | ["turn", "off", t] | ["turn", "off", "the", t] | ["turn", "the", t, "off"]
            if THINK.contains(t) =>
        {
            return Some("off");
        }
        _ => {}
    }
    let mut ws = ws;
    if let [verb, rest @ ..] = ws
        && SET_VERBS.contains(verb)
    {
        ws = rest;
    }
    if let ["the", rest @ ..] = ws {
        ws = rest;
    }
    let [think, rest @ ..] = ws else {
        return None;
    };
    if !THINK.contains(think) {
        return None;
    }
    ws = rest;
    if let ["level" | "effort", rest @ ..] = ws {
        ws = rest;
    }
    if let ["to" | "at", rest @ ..] = ws {
        ws = rest;
    }
    level(ws)
}

/// A model phrase's thinking part at its end, after "with" or "and" ("… with high thinking",
/// "… and thinking off"): the words before it and the level; else all words and None.
fn thinking_tail<'a>(ws: &'a [&'a str]) -> (&'a [&'a str], Option<&'static str>) {
    for at in (1..ws.len()).rev() {
        if !matches!(ws[at], "with" | "and") {
            continue;
        }
        let tail = &ws[at + 1..];
        let found = match tail.split_last() {
            Some((last, head)) if THINK.contains(last) => level(head),
            _ => thinking_level(tail),
        };
        if found.is_some() {
            return (&ws[..at], found);
        }
    }
    (ws, None)
}

/// The model's words in "switch / change / set (the) model to <model>", "switch to (the)
/// <model> model" and "use (the) <model> model"; with a thinking part also "switch to <model>"
/// and "use <model>". At most `MODEL_WORDS`, without a leading "the".
fn model_words<'a>(ws: &'a [&'a str], with_thinking: bool) -> Option<&'a [&'a str]> {
    let named: &[&str] = match ws {
        [verb, "the", "model" | "models", "to", rest @ ..] | [verb, "model" | "models", "to", rest @ ..]
            if SET_VERBS.contains(verb) =>
        {
            rest
        }
        ["switch" | "change", "to", rest @ .., "model"] | ["use", rest @ .., "model"] => rest,
        ["switch" | "change", "to", rest @ ..] | ["use", rest @ ..] if with_thinking => rest,
        _ => return None,
    };
    let named = named.strip_prefix(&["the"]).unwrap_or(named);
    // "… to opus and run the tests" is a prompt, not a model called that.
    let plausible = !named.iter().any(|w| matches!(*w, "model" | "and" | "with" | "then" | "to"));
    (!named.is_empty() && named.len() <= MODEL_WORDS && plausible).then_some(named)
}

/// Spoken thinking levels: "off", "minimal", "low", "medium", "high", "extra high" / "x high"
/// (xhigh), "max" / "maximum".
fn level(ws: &[&str]) -> Option<&'static str> {
    Some(match ws {
        ["off"] | ["none"] => "off",
        ["minimal"] | ["minimum"] => "minimal",
        ["low"] => "low",
        ["medium"] => "medium",
        ["high"] => "high",
        ["xhigh"] | ["extra" | "x" | "ex", "high"] => "xhigh",
        ["max"] | ["maximum"] => "max",
        _ => return None,
    })
}

/// True if the normalized text is a `READ_THAT` phrase, optionally with "please" before or after.
fn is_read_that(norm: &str) -> bool {
    let core = norm.strip_prefix("please ").unwrap_or(norm);
    let core = core.strip_suffix(" please").unwrap_or(core);
    READ_THAT.contains(&core)
}

/// The tab number when the whole text is "tab <n>", optionally after "terminal" and then
/// "go to", "switch to", "show" or "open": "tab two", "Tab 2.", "go to tab 3". Anything else
/// after the number makes it a prompt ("open tab 2 in the browser").
fn tab_number(core: &str) -> Option<u32> {
    let rest = core.strip_prefix("terminal ").unwrap_or(core);
    let rest = ["go to ", "switch to ", "show ", "open "]
        .iter()
        .find_map(|lead| rest.strip_prefix(lead))
        .unwrap_or(rest);
    tab_words(rest)
}

/// The tab number when the whole text is "close tab <n>", optionally after "terminal".
fn close_tab_number(core: &str) -> Option<u32> {
    let rest = core.strip_prefix("terminal ").unwrap_or(core);
    tab_words(rest.strip_prefix("close ")?)
}

/// The longest "scroll up|down <n>": further is "scroll to the top|bottom".
pub const MAX_SCROLL_LINES: i32 = 10_000;

/// The scroll when the whole text is one, optionally after "terminal": "scroll up|back|down",
/// "page up|down", "scroll up|down <n> [lines]" (1..=`MAX_SCROLL_LINES`), "scroll to the
/// top|start|bottom|end", "back to the bottom|end". Anything after it makes it a prompt
/// ("scroll up in the browser").
fn scroll_of(core: &str) -> Option<Scroll> {
    let rest = core.strip_prefix("terminal ").unwrap_or(core);
    // Speech-to-text often hears "scroll down" as "scrolled down".
    let heard_as_scrolled = rest.strip_prefix("scrolled ").map(|r| format!("scroll {r}"));
    let rest = heard_as_scrolled.as_deref().unwrap_or(rest);
    match rest {
        "scroll up" | "scroll back" | "page up" => return Some(Scroll::PageUp),
        "scroll down" | "page down" => return Some(Scroll::PageDown),
        "scroll to the top" | "scroll to top" | "scroll to the start" => return Some(Scroll::Top),
        "scroll to the bottom" | "scroll to bottom" | "scroll to the end" | "back to the bottom"
        | "back to the end" => return Some(Scroll::Bottom),
        _ => {}
    }
    let rest = rest.strip_prefix("scroll ")?;
    let (sign, rest) = if let Some(r) = rest.strip_prefix("up ") {
        (1, r)
    } else {
        (-1, rest.strip_prefix("down ")?)
    };
    let n = rest.strip_suffix(" lines").or_else(|| rest.strip_suffix(" line")).unwrap_or(rest);
    let (n, false) = spoken_number(n)? else { return None };
    let n = i32::try_from(n).ok().filter(|n| (1..=MAX_SCROLL_LINES).contains(n))?;
    Some(Scroll::Lines(sign * n))
}

/// "tab <n>" with nothing after the number. "to"/"too", "for" and "won" count as 2, 4 and 1
/// (how "tab two" is often heard).
fn tab_words(text: &str) -> Option<u32> {
    let n = text.strip_prefix("tab ")?;
    let n = match n {
        "to" | "too" => 2,
        "for" => 4,
        "won" => 1,
        _ => spoken_number(n)?.0,
    };
    u32::try_from(n).ok().filter(|&n| n >= 1)
}

/// First words after "find" that start a sentence rather than a scrollback search: "find the
/// bug in utils.rs" and "find out why it fails" stay prompts.
const FIND_NOT: &[&str] = &[
    "the", "a", "an", "out", "me", "us", "where", "why", "how", "what", "which", "who", "when",
    "all", "any", "some", "every", "it", "that", "this", "these", "those", "my", "our", "your",
    "and", "if", "whether",
];

/// The Tern phrases of [`TernOp`], said whole with "please" before or after allowed; else None
/// (a prompt). Names and text are cut from `rest` as said; folders are normalized words.
fn tern_op(rest: &str) -> Option<TernOp> {
    let all = words(rest);
    let first = usize::from(all.first().is_some_and(|w| w.text == "please"));
    let mut last = all.len();
    if last > first + 1 && all[last - 1].text == "please" {
        last -= 1;
    }
    let said = &all[first..last];
    let ws: Vec<&str> = said.iter().map(|w| w.text.as_str()).collect();
    let n = ws.len();
    // Words `from..to` as said (1 ≤ from < to), without quotes around them; None if empty.
    let text = |from: usize, to: usize| -> Option<String> {
        let t = clean(&rest[said[from - 1].end..said[to - 1].end]);
        let t = t.trim_matches(|c: char| matches!(c, '"' | '\u{201c}' | '\u{201d}')).trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    // A shell command from word `from` on, as "terminal run" writes it.
    let shell = |from: usize| -> Option<String> {
        Some(spoken_command(&rest[said[from - 1].end..said[n - 1].end])).filter(|c| !c.is_empty())
    };
    let words_1_to = |f: &[&str], max: usize| (1..=max).contains(&f.len());
    Some(match ws.as_slice() {
        ["new", "tab"] | ["open", "a", "new", "tab"] => TernOp::NewTab { folder: None, command: None },
        ["new", "tab", "in", f @ ..] if words_1_to(f, 4) => TernOp::NewTab { folder: Some(f.join(" ")), command: None },
        ["new", "tab", "running", _, ..] => TernOp::NewTab { folder: None, command: Some(shell(3)?) },
        ["start", "omp", "in", f @ ..] if words_1_to(f, 4) => TernOp::StartOmp(f.join(" ")),
        ["new", "terminal", "session", f @ ..] if words_1_to(f, 4) => TernOp::NewSession(text(3, n)?),
        ["switch", "to", "terminal", "session", f @ ..] if words_1_to(f, 4) => TernOp::SwitchSession(text(4, n)?),
        ["switch", "to", "the", "terminal", "session", f @ ..] if words_1_to(f, 4) => {
            TernOp::SwitchSession(text(5, n)?)
        }
        ["rename", "the" | "this", "tab", "to", f @ ..] if words_1_to(f, 5) => TernOp::RenameTab(text(4, n)?),
        ["rename", "the" | "this", "terminal", "session", "to", f @ ..] if words_1_to(f, 4) => {
            TernOp::RenameSession(text(5, n)?)
        }
        ["end" | "kill" | "close", "the", "terminal", "session", f @ ..] if words_1_to(f, 4) => {
            TernOp::EndSession(text(4, n)?)
        }
        ["keep", "this" | "the", "tab", "open"] => TernOp::KeepOpen(true),
        ["don't" | "dont", "keep", "this" | "the", "tab", "open"]
        | ["do", "not", "keep", "this" | "the", "tab", "open"] => TernOp::KeepOpen(false),
        ["split", side @ ("right" | "down")] => TernOp::Split { side: split_side(side), command: None },
        ["split", side @ ("right" | "down"), "running", _, ..] => {
            TernOp::Split { side: split_side(side), command: Some(shell(3)?) }
        }
        ["move", "this" | "the", "pane", "to", "a", "new", "tab"] | ["move", "this" | "the", "pane", "to", "new", "tab"] => {
            TernOp::MovePane(None)
        }
        ["move", "this" | "the", "pane", "to", "tab", t] => TernOp::MovePane(Some(tab_words(&format!("tab {t}"))?)),
        ["float", "this" | "the", "pane"] | ["float", "it"] => TernOp::Float,
        ["dock", "it"] | ["dock", "this" | "the", "pane"] => TernOp::Dock(None),
        ["dock", "it", s] | ["dock", "this" | "the", "pane", s] => TernOp::Dock(Some(side_word(s)?)),
        ["zoom", "pane"] | ["zoom", "this" | "the", "pane"] => TernOp::Zoom(true),
        ["unzoom"] | ["unzoom", "pane"] | ["unzoom", "this" | "the", "pane"] => TernOp::Zoom(false),
        ["equalize" | "equalise", "panes"] | ["equalize" | "equalise", "the", "panes"] => TernOp::Equalize,
        ["next", "pane"] => TernOp::FocusPane(Direction::Next),
        ["previous", "pane"] => TernOp::FocusPane(Direction::Prev),
        ["pane", d] => TernOp::FocusPane(match *d {
            "left" => Direction::Left,
            "right" => Direction::Right,
            "up" => Direction::Up,
            "down" => Direction::Down,
            _ => return None,
        }),
        ["next", "tab"] => TernOp::Tab(TabTo::Next),
        ["previous", "tab"] => TernOp::Tab(TabTo::Prev),
        ["find", _, .., "in", "the", "scrollback"] => TernOp::Find(text(1, n - 3)?),
        ["search", "the", "scrollback", "for", _, ..] => TernOp::Find(text(4, n)?),
        ["find", first, ..] if n <= 4 && !FIND_NOT.contains(first) => TernOp::Find(text(1, n)?),
        ["bigger", "text"] | ["make", "the", "text", "bigger"] => TernOp::Font(FontSize::Bigger),
        ["smaller", "text"] | ["make", "the", "text", "smaller"] => TernOp::Font(FontSize::Smaller),
        ["text", "size", px] | ["set", "the", "text", "size", "to", px] => TernOp::Font(FontSize::Set(text_px(px)?)),
        ["layout", l] | [l, "layout"] => TernOp::Layout(layout_word(l)?),
        ["copy", "the", "selection"] | ["copy", "selection"] => TernOp::Copy,
        ["tell", "me", when @ ..] | ["let", "me", "know", when @ ..] if is_when_done(when) => TernOp::WaitDone,
        ["read", "the", "scrollback"] => TernOp::ReadScrollback(None),
        ["read", "the", "last", "line"] => TernOp::ReadScrollback(Some(1)),
        ["read", "the", "last", k, "lines"] => TernOp::ReadScrollback(Some(line_count(k)?)),
        ["read", "the", "last", "error"] => TernOp::ReadError,
        ["paste", _, .., "in" | "into", "the", "terminal"] => TernOp::Paste(text(1, n - 3)?),
        _ => return None,
    })
}

/// "when it's done", "when it is finished", "when that's done", "when it finishes".
fn is_when_done(ws: &[&str]) -> bool {
    matches!(
        ws,
        ["when", "it's" | "its" | "that's", "done" | "finished"]
            | ["when", "it" | "that", "is", "done" | "finished"]
            | ["when", "it" | "that", "finishes"]
    )
}

fn split_side(w: &str) -> SplitSide {
    if w == "right" { SplitSide::Right } else { SplitSide::Down }
}

fn side_word(w: &str) -> Option<Side> {
    Some(match w {
        "left" => Side::Left,
        "right" => Side::Right,
        "up" => Side::Up,
        "down" => Side::Down,
        _ => return None,
    })
}

fn layout_word(w: &str) -> Option<Layout> {
    Some(match w {
        "tiles" | "tile" | "tiled" => Layout::Tiles,
        "float" | "floating" => Layout::Float,
        "rail" => Layout::Rail,
        "studio" => Layout::Studio,
        _ => return None,
    })
}

/// A spoken terminal font size: 6 to 40 px.
fn text_px(w: &str) -> Option<u16> {
    let (n, false) = spoken_number(w)? else { return None };
    u16::try_from(n).ok().filter(|n| (6..=40).contains(n))
}

/// How many lines "read the last <n> lines" reads: 1 to 100.
fn line_count(w: &str) -> Option<u32> {
    let (n, false) = spoken_number(w)? else { return None };
    u32::try_from(n).ok().filter(|n| (1..=100).contains(n))
}

/// What a spoken reply means for the dialogs open in a session, or None if it isn't an answer
/// (it then goes through `route` as usual). An open `ask` is tried first (only one with a single
/// question: several are read and answered one at a time, [`form_step`]), then an open plan
/// review; "deny …" and "approve" only count when nothing but tool approvals is open.
pub fn parse_answer(text: &str, pending: &Pending) -> Option<Answer> {
    let norm = normalize(text);
    if norm.is_empty() {
        return None;
    }
    if let Some(answer) = pending.ask.as_ref().and_then(|a| ask_answer(text, &norm, a)) {
        return Some(answer);
    }
    if let Some(plan) = &pending.plan_review {
        return plan_answer(text, &norm, plan);
    }
    if pending.ask.is_none() {
        return approval_answer(text, &norm, pending);
    }
    None
}

/// A reply as the text of an open `ask` whose one question is a text field (no options): its
/// words, without the full stop speech-to-text ends them with. Any words would do, so only for a
/// reply meant for that session (said in its answer window, or sent to it as a prompt).
pub fn text_answer(text: &str, pending: &Pending) -> Option<Answer> {
    let ask = pending.ask.as_ref()?;
    let [q] = ask.questions.as_slice() else {
        return None;
    };
    let answer = q.options.is_empty().then(|| typed_answer(text, q)).flatten()?;
    Some(Answer::Ask { call_id: ask.call_id.clone(), answers: vec![answer] })
}

/// The words of a reply as a text field's answer, without the full stop speech-to-text ends
/// them with; None when nothing is left.
fn typed_answer(text: &str, q: &Question) -> Option<AskAnswer> {
    let text = text.trim();
    let text = text.strip_suffix('.').unwrap_or(text).trim_end();
    (!text.is_empty()).then(|| AskAnswer { id: q.id.clone(), selected: Vec::new(), custom: Some(text.to_string()) })
}

/// What a reply does to question `q` of an ask with several questions, read aloud one at a time:
/// "read the question again", "use the recommendations for the rest", "skip" (also "the
/// recommended one" / "default" when the question has nothing to pick: it keeps what the form
/// preselects), else its answer as for a single question. With `whole` (speech meant for that
/// session), a text field takes the words themselves.
pub fn form_step(text: &str, q: &Question, whole: bool) -> Option<FormStep> {
    let norm = normalize(text);
    if norm.is_empty() {
        return None;
    }
    let core = spoken_core(&norm);
    if REPEAT_QUESTION.contains(&core.as_str()) {
        return Some(FormStep::Repeat);
    }
    if KEEP_REST.contains(&core.as_str()) {
        return Some(FormStep::KeepRest);
    }
    if SKIP.contains(&core.as_str()) {
        return Some(FormStep::Keep);
    }
    if let Some(answer) = question_answer(text, &norm, q) {
        return Some(FormStep::Answer(answer));
    }
    if RECOMMENDED.contains(&core.as_str()) {
        return Some(FormStep::Keep);
    }
    (whole && q.options.is_empty()).then(|| typed_answer(text, q)).flatten().map(FormStep::Answer)
}

/// "yes", "yeah", "yep", "yup", "okay", "ok", "do it", "go ahead", "confirm", "correct",
/// "that's right", "sure", "run it" (also with "please", or two of them: "yeah sure").
pub fn is_yes(text: &str) -> bool {
    reply_in(text, YES)
}

/// "no", "nope", "don't", "cancel", "stop", "never mind" (also with "please", or two of them:
/// "no don't").
pub fn is_no(text: &str) -> bool {
    reply_in(text, NO)
}

/// "not that", "no, not that (one)", "wrong (one)", "that's wrong", "forget that (shortcut)"
/// (also with "please", or two of them).
pub fn is_not_that(text: &str) -> bool {
    reply_in(text, NOT_THAT)
}

fn reply_in(text: &str, set: &[&str]) -> bool {
    let norm = normalize(text);
    let core = norm
        .split(' ')
        .filter(|w| *w != "please")
        .collect::<Vec<_>>()
        .join(" ");
    set.contains(&core.as_str())
        || set.iter().any(|first| {
            core.strip_prefix(first)
                .and_then(|r| r.strip_prefix(' '))
                .is_some_and(|r| set.contains(&r))
        })
}

/// Separators and spaces removed from the start, spaces from the end.
fn clean(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_whitespace() || LEADING_PUNCT.contains(&c))
        .trim_end()
}

/// The original text after word `i`, cleaned.
fn after<'a>(s: &'a str, words: &[Word], i: usize) -> &'a str {
    clean(&s[words[i].end..])
}

/// Built-in commands other than stop, or None for a prompt.
fn command(rest: &str) -> Option<Route> {
    let ws = words(rest);
    match ws.first()?.text.as_str() {
        "switch" if ws.len() > 2 && ws[1].text == "to" => Some(Route::SwitchTo(
            ws[2..]
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        )),
        "tell" => tell(rest, &ws),
        "terminal" => terminal(rest, &ws),
        _ => None,
    }
}

/// "tell <name> <text>"; see `Route::Tell` for how the name is split off.
fn tell(rest: &str, ws: &[Word]) -> Option<Route> {
    let by_comma = rest[ws[0].end..].find(',').and_then(|at| {
        let comma = ws[0].end + at;
        let named: Vec<&str> = ws[1..]
            .iter()
            .take_while(|w| w.end <= comma)
            .map(|w| w.text.as_str())
            .collect();
        (1..=4)
            .contains(&named.len())
            .then(|| (named.join(" "), clean(&rest[comma + 1..])))
    });
    let (name, text) = match by_comma {
        Some(split) => split,
        None => (ws.get(1)?.text.clone(), after(rest, ws, 1)),
    };
    let first = name.split(' ').next().unwrap_or_default();
    if NOT_NAMES.contains(&first) || normalize(text).is_empty() {
        return None;
    }
    Some(Route::Tell {
        name,
        text: text.to_string(),
    })
}

/// "terminal run|type|press …"; None for other verbs (a prompt), `Empty` when the command has
/// nothing usable.
fn terminal(rest: &str, ws: &[Word]) -> Option<Route> {
    let verb = ws.get(1)?.text.as_str();
    let tail = if ws.len() > 2 { after(rest, ws, 1) } else { "" };
    let cmd = match verb {
        "run" => Some(spoken_command(tail))
            .filter(|c| !c.is_empty())
            .map(TernCommand::Run),
        "type" => Some(tail.trim_end_matches(['.', ',']).trim_end())
            .filter(|t| !t.is_empty())
            .map(|t| TernCommand::Type(t.to_string())),
        "press" => keys(&ws[2..]).map(TernCommand::Press),
        _ => return None,
    };
    Some(cmd.map_or(Route::Empty, Route::Terminal))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Glue {
    /// A plain word.
    None,
    /// Joins the next word: `-`, `--`.
    Right,
    /// Joins both neighbours, except on its left the program name, a flag (`rm -rf /tmp`) or
    /// anything when it is the last word (`git add .`): `.`, `/`, `_`.
    Both,
}

/// Lower-cases a spoken shell command and turns spoken punctuation into symbols: "dash dash"
/// or "double dash" → `--`, "dash" → `-`, "dot" → `.`, "slash" → `/`, "underscore" → `_`.
/// Commas after words and a sentence period at the very end are dropped; other words are kept.
fn spoken_command(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut toks: Vec<&str> = lower
        .split_whitespace()
        .map(|t| t.trim_end_matches(','))
        .filter(|t| !t.is_empty())
        .collect();
    if let Some(last) = toks.last_mut() {
        let mut rev = last.chars().rev();
        let period = matches!(rev.next(), Some('.' | '!' | '?'));
        if period && rev.next().is_some_and(char::is_alphanumeric) {
            *last = &last[..last.len() - 1];
        }
    }
    let mut out = String::new();
    // Byte offset where the current argument starts in `out`.
    let mut arg_start = 0;
    let mut pieces = 0;
    let mut glue_next = false;
    let mut i = 0;
    while i < toks.len() {
        let (piece, glue) = match (toks[i], toks.get(i + 1).copied()) {
            ("dash" | "double", Some("dash")) => {
                i += 1;
                ("--", Glue::Right)
            }
            ("dash", _) => ("-", Glue::Right),
            ("dot", _) => (".", Glue::Both),
            ("slash", _) => ("/", Glue::Both),
            ("underscore", _) => ("_", Glue::Both),
            (w, _) => (w, Glue::None),
        };
        i += 1;
        let join = match glue {
            // A dash always starts a new argument (`-- --nocapture`).
            Glue::Right => false,
            Glue::Both => {
                glue_next
                    || (pieces > 1 && i < toks.len() && !out[arg_start..].starts_with('-'))
            }
            Glue::None => glue_next,
        };
        if !join && !out.is_empty() {
            out.push(' ');
            arg_start = out.len();
        }
        out.push_str(piece);
        glue_next = glue != Glue::None;
        pieces += 1;
    }
    out
}

/// Spoken keys → Tern combos: modifiers ("control"/"ctrl", "alt", "shift") build up until a
/// key closes the combo (`ctrl+c`); "then"/"and" between combos, "arrow" and "key" are ignored.
/// None if a word isn't a key, a modifier has no key, or nothing was said.
fn keys(ws: &[Word]) -> Option<Vec<String>> {
    let mut combos = Vec::new();
    let mut mods: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < ws.len() {
        let w = ws[i].text.as_str();
        let next = ws.get(i + 1).map(|n| n.text.as_str());
        i += 1;
        let key = match w {
            "then" | "and" | "arrow" | "key" => continue,
            "control" | "ctrl" | "ctl" => {
                mods.push("ctrl");
                continue;
            }
            "alt" | "shift" => {
                mods.push(w);
                continue;
            }
            "page" if matches!(next, Some("up" | "down")) => {
                i += 1;
                if next == Some("up") { "pageup" } else { "pagedown" }
            }
            "enter" | "return" => "enter",
            "escape" | "esc" => "esc",
            "tab" | "up" | "down" | "left" | "right" | "backspace" | "space" | "delete" => w,
            _ => single_key(w)?,
        };
        let mut combo = mods.join("+");
        if !combo.is_empty() {
            combo.push('+');
        }
        combo.push_str(key);
        combos.push(combo);
        mods.clear();
    }
    (mods.is_empty() && !combos.is_empty()).then_some(combos)
}

/// A single letter or digit, or a digit said as a word.
fn single_key(w: &str) -> Option<&str> {
    const DIGITS: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    const DIGIT_KEYS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    if let Some(d) = DIGITS.iter().position(|&n| n == w) {
        return Some(DIGIT_KEYS[d]);
    }
    let mut chars = w.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(w),
        _ => None,
    }
}

/// An answer to an open `ask` with exactly one question ([`question_answer`]). None when it has
/// several questions: those are read and answered one at a time ([`form_step`]).
fn ask_answer(text: &str, norm: &str, ask: &PendingAsk) -> Option<Answer> {
    let [q] = ask.questions.as_slice() else {
        return None;
    };
    let answer = question_answer(text, norm, q)?;
    Some(Answer::Ask { call_id: ask.call_id.clone(), answers: vec![answer] })
}

/// One question's answer: an exact label, "the recommended one" / "default" ([`recommended`]),
/// "other <text>", option numbers ("option two", "the second one", "one and three" when
/// multi-select), or the closest label within the wake-check tolerance.
fn question_answer(text: &str, norm: &str, q: &Question) -> Option<AskAnswer> {
    let answer = |selected: Vec<String>, custom: Option<String>| AskAnswer { id: q.id.clone(), selected, custom };
    let label = best_label(norm, &q.options);
    if let Some((i, _)) = label.filter(|&(_, d)| d == 0.0) {
        return Some(answer(vec![q.options[i].clone()], None));
    }
    if RECOMMENDED.contains(&spoken_core(norm).as_str()) {
        return recommended(q);
    }
    let ws = words(text);
    if ws[0].text == "other" {
        let custom = after(text, &ws, 0);
        return (!normalize(custom).is_empty())
            .then(|| answer(Vec::new(), Some(custom.to_string())));
    }
    if let Some(picked) = option_numbers(norm, q.options.len()) {
        return (picked.len() == 1 || q.multi)
            .then(|| answer(picked.iter().map(|&i| q.options[i].clone()).collect(), None));
    }
    label.map(|(i, _)| answer(vec![q.options[i].clone()], None))
}

/// What "the recommended one" / "default" picks: the options the form preselects (a text field:
/// its preset text), else the one option whose label says "recommended"; None when there is
/// none.
fn recommended(q: &Question) -> Option<AskAnswer> {
    let answer = |selected: Vec<String>, custom: Option<String>| AskAnswer { id: q.id.clone(), selected, custom };
    if q.options.is_empty() {
        let preset = q.defaults.first().filter(|d| !d.trim().is_empty())?;
        return Some(answer(Vec::new(), Some(preset.clone())));
    }
    let preselected: Vec<String> = q.defaults.iter().filter(|d| q.options.contains(d)).cloned().collect();
    if !preselected.is_empty() {
        return Some(answer(preselected, None));
    }
    let mut marked = q.options.iter().filter(|o| o.to_lowercase().contains("recommended"));
    match (marked.next(), marked.next()) {
        (Some(o), None) => Some(answer(vec![o.clone()], None)),
        _ => None,
    }
}

/// Zero-based option indexes said as numbers, in display order; None unless every other word is
/// filler and every number is an option.
fn option_numbers(norm: &str, count: usize) -> Option<Vec<usize>> {
    let mut picked = Vec::new();
    let mut after_ordinal = false;
    for w in norm.split(' ') {
        // "the second one": "one" after an ordinal is filler.
        if w == "one" && after_ordinal {
            after_ordinal = false;
            continue;
        }
        after_ordinal = false;
        if NUMBER_FILLER.contains(&w) {
            continue;
        }
        let (n, ordinal) = spoken_number(w)?;
        after_ordinal = ordinal;
        if !(1..=count).contains(&n) {
            return None;
        }
        if !picked.contains(&(n - 1)) {
            picked.push(n - 1);
        }
    }
    picked.sort_unstable();
    (!picked.is_empty()).then_some(picked)
}

/// 1..=10 as a cardinal ("two", "2") or an ordinal ("second", "2nd"); true for ordinals.
fn spoken_number(w: &str) -> Option<(usize, bool)> {
    const CARDINALS: [&str; 10] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    ];
    const ORDINALS: [&str; 10] = [
        "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth",
        "tenth",
    ];
    if let Some(i) = CARDINALS.iter().position(|&c| c == w) {
        return Some((i + 1, false));
    }
    if let Some(i) = ORDINALS.iter().position(|&o| o == w) {
        return Some((i + 1, true));
    }
    if let Ok(n) = w.parse() {
        return Some((n, false));
    }
    let digits = ["st", "nd", "rd", "th"]
        .iter()
        .find_map(|s| w.strip_suffix(s))?;
    digits.parse().ok().map(|n| (n, true))
}

/// The option label closest to `norm` (also with a leading "option"/"pick"/… dropped, and
/// labels also without their "(…)" parts), as (index, edit distance per label character), if
/// within `MAX_DISTANCE`. The first of equally close labels wins.
fn best_label(norm: &str, options: &[String]) -> Option<(usize, f64)> {
    let spoken: Vec<char> = norm.chars().collect();
    let lead = norm.split(' ').take_while(|w| LABEL_LEAD.contains(w)).count();
    let trimmed: Vec<char> = norm
        .split(' ')
        .skip(lead)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .collect();
    let mut best: Option<(usize, f64)> = None;
    for (i, option) in options.iter().enumerate() {
        for label in [normalize(option), normalize(&without_parens(option))] {
            let label: Vec<char> = label.chars().collect();
            if label.is_empty() {
                continue;
            }
            for said in [&spoken, &trimmed] {
                let d = edit_distance(said, &label) as f64 / label.len() as f64;
                if d <= MAX_DISTANCE && best.is_none_or(|(_, b)| d < b) {
                    best = Some((i, d));
                }
            }
        }
    }
    best
}

/// `s` without its "(…)" parts ("Use SQLite (Recommended)" → "Use SQLite ").
fn without_parens(s: &str) -> String {
    let mut depth = 0usize;
    s.chars()
        .filter(|&c| match c {
            '(' => {
                depth += 1;
                false
            }
            ')' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        })
        .collect()
}

/// A plan-review choice: "approve" / "approve the plan" / "execute" / "go ahead" → execute,
/// "compact", "keep context", "refine <feedback>", "save the plan".
fn plan_answer(text: &str, norm: &str, plan: &PendingPlan) -> Option<Answer> {
    let choice = |choice: &str, feedback: Option<String>| {
        Some(Answer::Plan {
            review_id: plan.review_id.clone(),
            choice: choice.to_string(),
            feedback,
        })
    };
    let ws = words(text);
    if ws[0].text == "refine" {
        let feedback = after(text, &ws, 0);
        return if normalize(feedback).is_empty() {
            None
        } else {
            choice("refine", Some(feedback.to_string()))
        };
    }
    match norm {
        "approve" | "approve the plan" | "approve plan" | "approve it" | "execute"
        | "execute the plan" | "execute it" | "go ahead" => choice("execute", None),
        "compact" | "compact context" | "compact the context" => choice("compact", None),
        "keep context" | "keep the context" => choice("keep", None),
        "save the plan" | "save plan" => choice("save", None),
        _ => None,
    }
}

/// With only tool approvals open: "approve", "approve it", "allow it" approve the first one;
/// "deny" denies it, "deny <reason>" denies them all with that reason; a yes, or "approve …" with
/// more words, is told how to answer.
fn approval_answer(text: &str, norm: &str, pending: &Pending) -> Option<Answer> {
    let tool_call_id = pending.approvals.first()?.tool_call_id.clone();
    if APPROVE.contains(&spoken_core(norm).as_str()) {
        return Some(Answer::Approve(tool_call_id));
    }
    let ws = words(text);
    match ws[0].text.as_str() {
        "deny" => {
            let reason = after(text, &ws, 0);
            let said = normalize(reason);
            let given = !said.is_empty() && !NO_REASON.contains(&said.as_str());
            Some(Answer::Deny { tool_call_id, reason: given.then(|| reason.to_string()) })
        }
        "approve" | "approved" | "allow" => Some(Answer::ApproveHow),
        _ => is_yes(norm).then_some(Answer::ApproveHow),
    }
}

/// One normalized word and the byte offset just past its last character in the original text.
struct Word {
    text: String,
    end: usize,
}

/// The words `normalize` keeps, with their positions in `s`.
fn words(s: &str) -> Vec<Word> {
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut end = 0;
    for (i, &(at, c)) in chars.iter().enumerate() {
        if c.is_alphanumeric() {
            cur.extend(c.to_lowercase());
            end = at + c.len_utf8();
        } else if matches!(c, '\'' | '\u{2019}')
            && !cur.is_empty()
            && chars.get(i + 1).is_some_and(|&(_, n)| n.is_alphanumeric())
        {
            cur.push('\'');
        } else if !cur.is_empty() {
            out.push(Word {
                text: std::mem::take(&mut cur),
                end,
            });
        }
    }
    if !cur.is_empty() {
        out.push(Word { text: cur, end });
    }
    out
}

/// A normalized wake phrase, ready for fuzzy matching.
struct Target {
    spaced: Vec<char>,
    joined: Vec<char>,
    words: usize,
}

impl Target {
    fn new(phrase: &str) -> Option<Target> {
        let norm = normalize(phrase);
        if norm.is_empty() {
            return None;
        }
        Some(Target {
            spaced: norm.chars().collect(),
            joined: norm.chars().filter(|&c| c != ' ').collect(),
            words: norm.split(' ').count(),
        })
    }

    /// Edit distance per phrase character, the better of the run joined with spaces and the
    /// run joined without them (so `heyjarvis` matches `hey jarvis`).
    fn score(&self, run: &[Word]) -> f64 {
        let joined: Vec<char> = run.iter().flat_map(|w| w.text.chars()).collect();
        let mut spaced = Vec::with_capacity(joined.len() + run.len());
        for (i, w) in run.iter().enumerate() {
            if i > 0 {
                spaced.push(' ');
            }
            spaced.extend(w.text.chars());
        }
        let a = edit_distance(&spaced, &self.spaced) as f64 / self.spaced.len() as f64;
        let b = edit_distance(&joined, &self.joined) as f64 / self.joined.len() as f64;
        a.min(b)
    }
}

/// Byte offset just past the earliest wake-phrase match in `words`, or None if nothing matches.
/// The earliest start position with a match wins; at that position the best run wins, and ties
/// keep fewer words.
fn wake_end(words: &[Word], target: &Target) -> Option<usize> {
    for start in 0..words.len() {
        let mut best: Option<(f64, usize)> = None;
        for len in 1..=target.words + 1 {
            let Some(run) = words.get(start..start + len) else {
                break;
            };
            let score = target.score(run);
            if score <= MAX_DISTANCE && best.is_none_or(|(b, _)| score < b) {
                best = Some((score, run[len - 1].end));
            }
        }
        if let Some((_, end)) = best {
            return Some(end);
        }
    }
    None
}

/// Levenshtein distance in characters.
pub(crate) fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = prev[j] + usize::from(ca != cb);
            cur[j + 1] = substitute.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The built-in command phrases as said ("stop", "read that", "switch to", "terminal run", …),
/// the model families, the thinking levels and the omp session words: live hotwords for a
/// command's speech-to-text.
pub fn command_words() -> Vec<&'static str> {
    const LEADS: &[&str] = &[
        "cancel", "switch to", "tell", "terminal run", "terminal type", "terminal press",
        "close tab", "scroll up", "scroll down", "scroll to the top", "scroll to the bottom",
        "page up", "page down", "switch the model to", "set thinking to", "think harder",
        "think less", "turn thinking off",
    ];
    const MODELS: &[&str] = &[
        "model", "thinking", "reasoning", "claude", "opus", "sonnet", "haiku", "gpt", "gemini",
        "off", "minimal", "low", "medium", "high", "extra high", "x high", "max", "maximum",
    ];
    // The Tern phrases of `TernOp`.
    const TERN: &[&str] = &[
        "new tab", "new tab in", "new tab running", "start omp in", "new terminal session",
        "switch to terminal session", "rename the tab to", "rename the terminal session to",
        "end the terminal session", "keep this tab open", "don't keep this tab open", "split right",
        "split down", "running", "move this pane to tab", "move this pane to a new tab",
        "float this pane", "dock it", "zoom pane", "unzoom", "equalize panes", "next pane",
        "previous pane", "pane left", "pane right", "pane up", "pane down", "next tab",
        "previous tab", "find", "in the scrollback", "search the scrollback for", "bigger text",
        "smaller text", "text size", "layout", "tiles", "float", "rail", "studio",
        "copy the selection", "tell me when it's done", "let me know when it's done",
        "read the scrollback", "read the last", "lines", "read the last error", "paste",
        "in the terminal",
    ];
    // The omp session phrases of `OmpCommand`, and replies to dialogs.
    const OMP: &[&str] = &[
        "compact", "compact focusing on", "plan mode", "vibe mode", "fast mode", "exit plan mode",
        "stop the loop", "start a loop", "set the goal to", "start a goal", "pause the goal",
        "resume the goal", "drop the goal", "what's the goal", "rename the session to",
        "call this session", "how full is the context", "context usage",
        "how much has this session cost", "background jobs", "expand tool output",
        "collapse tool output", "side question", "quick question", "by the way",
        "quit the session", "end the session", "exit omp", "slash", "run slash", "slash command",
        "colon", "text box", "input box", "in the text box", "read the text box",
        "clear the text box", "send the text box", "approve", "approve it", "allow it", "deny",
        "skip", "the recommended one", "default", "use the recommendations for the rest",
        "read the question again",
    ];
    // The app phrases of `AppCommand`.
    const APP: &[&str] = &[
        "go to sleep", "wake up", "repeat that", "say that again", "speak faster", "speak slower",
        "stop announcing questions", "start announcing questions", "announce all questions", "stop reading replies",
        "start reading replies", "turn off the interpreter", "turn on the interpreter",
        "turn off the done sound", "turn on the done sound", "turn off tones", "turn on tones",
        "stop asking before running commands", "start asking before running commands",
    ];
    // What is on screen, and the settings window.
    const SCREEN: &[&str] = &[
        "what's on screen", "what's open", "what am I looking at", "what's on Tern's screen",
        "what can I press in Tern", "next page", "previous page", "pick", "choose", "select",
        "pick number", "enter", "confirm", "escape", "close that", "go back", "search for",
        "type", "menu", "close the menu", "command palette", "palette", "press",
        "open settings", "show settings", "close settings", "push to talk",
    ];
    [STOP, READ_THAT, SEND_SUGGESTION, READ_SUGGESTION, READ_ALL, ROLL_CALL, READ_MODEL, CANCEL_TAILS, LEADS, MODELS, TERN, OMP, APP, SCREEN]
        .concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialog::PendingApproval;

    fn prompt(s: &str) -> Route {
        Route::Prompt(s.to_string())
    }

    /// `super::route` without user phrases.
    fn route(transcript: &str, phrase: &str) -> Route {
        super::route(transcript, phrase, &[])
    }

    fn phrases(pairs: &[(&str, &str)]) -> Vec<Phrase> {
        pairs.iter().map(|(say, does)| Phrase { say: (*say).into(), does: (*does).into() }).collect()
    }

    #[test]
    fn user_phrases_come_first_and_route_as_their_action() {
        let mine = phrases(&[
            ("kill it", "stop"),
            ("bot tab", "tab 1"),
            ("test the bot", "tell inspectionreport2, run the tests"),
            ("status update", "Give me a one-line status."),
            ("stop", "read that"),
            ("loop", "loop"),
        ]);
        let r = |t: &str| super::route(t, "computer", &mine);
        // Case, punctuation, "please" and repeats don't matter; the wake phrase is removed first.
        assert_eq!(r("Computer, kill it!"), Route::Stop);
        assert_eq!(r("computer please kill it"), Route::Stop);
        assert_eq!(r("Computer, bot tab."), Route::Terminal(TernCommand::ShowTab(1)));
        assert_eq!(
            r("computer test the bot"),
            Route::Tell { name: "inspectionreport2".into(), text: "run the tests".into() }
        );
        // A sentence as the action is sent as written, never to the interpreter.
        assert_eq!(r("Computer, status update."), Route::FixedPrompt("Give me a one-line status.".into()));
        // A user phrase wins over a built-in with the same words.
        assert_eq!(r("computer, stop"), Route::ReadThat);
        // Actions are built-ins only: a phrase whose action is a phrase doesn't loop.
        assert_eq!(r("computer loop"), Route::FixedPrompt("loop".into()));
        // Only whole matches count: more words make it free speech.
        assert_eq!(r("Computer, kill it now."), prompt("kill it now."));
        assert_eq!(r("computer"), Route::Empty);
    }

    #[test]
    fn checks_phrase_actions() {
        assert_eq!(phrase_key("  Kill it, please! "), "kill it");
        // A repeated word counts once, as in "stop stop".
        assert_eq!(phrase_key("Status, status."), "status");
        assert_eq!(phrase_key("?!"), "");
        for does in ["stop", "tab 2", "read that", "tell bot hi", "terminal press control c", "rerun the tests"] {
            assert!(does_something(does), "{does}");
        }
        for does in ["", "  ", "thank you", "never mind", "cancel", "terminal run", "terminal press"] {
            assert!(!does_something(does), "{does}");
        }
    }

    #[test]
    fn normalizes() {
        assert_eq!(
            normalize("Hey Jarvis, run the tests."),
            "hey jarvis run the tests"
        );
        assert_eq!(normalize("Don't STOP!!"), "don't stop");
        assert_eq!(normalize("it\u{2019}s fine"), "it's fine");
        assert_eq!(normalize("'quoted'"), "quoted");
        assert_eq!(normalize("rock 'n' roll"), "rock n roll");
        assert_eq!(normalize("  re-run\tthe\n tests  "), "re run the tests");
        assert_eq!(normalize("cargo test --release"), "cargo test release");
        assert_eq!(normalize("Ünïcode Café"), "ünïcode café");
        assert_eq!(normalize("...,!"), "");
        assert_eq!(normalize(""), "");
    }

    #[test]
    fn edit_distances() {
        let d = |a: &str, b: &str| {
            edit_distance(
                &a.chars().collect::<Vec<_>>(),
                &b.chars().collect::<Vec<_>>(),
            )
        };
        assert_eq!(d("kitten", "sitting"), 3);
        assert_eq!(d("", "abc"), 3);
        assert_eq!(d("abc", ""), 3);
        assert_eq!(d("jarvis", "jarvis"), 0);
        assert_eq!(d("jervis", "jarvis"), 1);
    }

    #[test]
    fn hears_the_wake_phrase() {
        let p = "hey jarvis";
        assert!(wake_heard("Hey Jarvis, run the tests.", p));
        assert!(wake_heard("Hey, Jervis run the tests", p));
        assert!(wake_heard("Hey Jarvis.", p));
        assert!(wake_heard("heyjarvis", p));
        assert!(wake_heard("So I said hey jarvis and left.", p));
        assert!(wake_heard("hey jarvis", "Hey, Jarvis!"));
        assert!(wake_heard("Hey Jarvis", "heyjarvis"));
        // Dropping "hey" leaves 3 of the 9 letters: still within 0.34.
        assert!(wake_heard("Jarvis, stop.", p));
    }

    #[test]
    fn rejects_other_speech() {
        let p = "hey jarvis";
        assert!(!wake_heard("What is the weather today?", p));
        assert!(!wake_heard("Hey there, how are you?", p));
        assert!(!wake_heard("", p));
        assert!(!wake_heard("Hey Jarvis", ""));
        assert!(!wake_heard("Hey Jarvis", "?!"));
        assert!(!wake_heard("Thanks for watching.", "computer"));
    }

    #[test]
    fn single_word_wake_words() {
        assert!(wake_heard("Computer.", "computer"));
        assert!(wake_heard("Commuter, open the PR", "computer"));
        assert!(wake_heard("ok computer", "computer"));
        assert!(!wake_heard("compile it", "computer"));
        assert_eq!(
            route("Computer, open the PR.", "computer"),
            prompt("open the PR.")
        );
        assert_eq!(
            route("Um, computer: what's next?", "computer"),
            prompt("what's next?")
        );
        assert_eq!(route("Computer.", "computer"), Route::Empty);
    }

    #[test]
    fn strips_the_wake_phrase() {
        let p = "hey jarvis";
        assert_eq!(
            route("Hey Jarvis, run the tests.", p),
            prompt("run the tests.")
        );
        assert_eq!(
            route("Hey, Jervis run the tests", p),
            prompt("run the tests")
        );
        assert_eq!(
            route("Hey Jar this, run the tests", p),
            prompt("run the tests")
        );
        assert_eq!(route("heyjarvis run it", p), prompt("run it"));
        assert_eq!(
            route("Hey Jarvis, what's the status?", p),
            prompt("what's the status?")
        );
        assert_eq!(
            route("Hey Jarvis — Fix the CI, then push.", p),
            prompt("Fix the CI, then push.")
        );
    }

    #[test]
    fn drops_filler_before_the_wake_phrase() {
        assert_eq!(
            route("Okay, hey Jarvis, Run cargo test.", "hey jarvis"),
            prompt("Run cargo test.")
        );
        assert_eq!(
            route("Uh, um, hey Jarvis, run it.", "hey jarvis"),
            prompt("run it.")
        );
        // A filler that is part of the wake phrase stays part of it.
        assert_eq!(
            route("Okay computer, build it", "okay computer"),
            prompt("build it")
        );
    }

    #[test]
    fn drops_speech_before_the_wake_phrase() {
        let p = "hey jarvis";
        assert_eq!(
            route("Get to the chopper. Hey Jarvis, run the tests.", p),
            prompt("run the tests.")
        );
        assert_eq!(
            route("We need backup now, so uh hey Jervis: check the logs", p),
            prompt("check the logs")
        );
        assert_eq!(route("Get down! Hey Jarvis.", p), Route::Empty);
        assert_eq!(
            route("Get to the chopper. Hey Jarvis, never mind.", p),
            Route::Cancel
        );
    }

    #[test]
    fn earliest_wake_phrase_wins() {
        let p = "hey jarvis";
        assert_eq!(
            route("Hey Jarvis, ask hey jarvis to stop", p),
            prompt("ask hey jarvis to stop")
        );
        assert_eq!(
            route("Move out. Hey Jarvis, say hey Jarvis twice.", p),
            prompt("say hey Jarvis twice.")
        );
    }

    #[test]
    fn drops_speech_before_a_one_word_wake_word() {
        assert_eq!(
            route("Fire in the hole! Computer, open the logs.", "computer"),
            prompt("open the logs.")
        );
        assert_eq!(
            route("Fire in the hole! Computer, ask the computer.", "computer"),
            prompt("ask the computer.")
        );
    }

    #[test]
    fn keeps_text_without_a_wake_phrase() {
        assert_eq!(
            route("Run the tests.", "hey jarvis"),
            prompt("Run the tests.")
        );
        assert_eq!(
            route("Okay so run the tests", "hey jarvis"),
            prompt("Okay so run the tests")
        );
        assert_eq!(route("Run it", ""), prompt("Run it"));
    }

    #[test]
    fn phrase_only_is_empty() {
        let p = "hey jarvis";
        assert_eq!(route("Hey Jarvis.", p), Route::Empty);
        assert_eq!(route("Hey Jervis!", p), Route::Empty);
        assert_eq!(route("Hey Jarvis...", p), Route::Empty);
        assert_eq!(route("", p), Route::Empty);
    }

    #[test]
    fn junk_is_empty() {
        let p = "hey jarvis";
        assert_eq!(route("Hey Jarvis. Thank you.", p), Route::Empty);
        assert_eq!(route("Hey Jarvis, you", p), Route::Empty);
        assert_eq!(route("Thanks.", p), Route::Empty);
        assert_eq!(route("Bye!", p), Route::Empty);
        assert_eq!(route("Okay.", p), Route::Empty);
        assert_eq!(route("Um", p), Route::Empty);
        assert_eq!(route("Uh.", p), Route::Empty);
        assert_eq!(route("Thank you for the fix", p), prompt("Thank you for the fix"));
    }

    #[test]
    fn cancel_tails() {
        let p = "hey jarvis";
        assert_eq!(route("Hey Jarvis, never mind.", p), Route::Cancel);
        assert_eq!(route("Hey Jarvis, nevermind", p), Route::Cancel);
        assert_eq!(
            route("Hey Jarvis, delete the branch. Actually, cancel that.", p),
            Route::Cancel
        );
        assert_eq!(route("run the tests, scratch that!", p), Route::Cancel);
        assert_eq!(route("Never mind.", p), Route::Cancel);
        // Only the end counts, and only whole words.
        assert_eq!(
            route("Hey Jarvis, never mind the lint, run the tests.", p),
            prompt("never mind the lint, run the tests.")
        );
        assert_eq!(
            route("Hey Jarvis, rename it to dontcancel that", p),
            prompt("rename it to dontcancel that")
        );
    }

    fn tell(name: &str, text: &str) -> Route {
        Route::Tell {
            name: name.into(),
            text: text.into(),
        }
    }

    fn run(cmd: &str) -> Route {
        Route::Terminal(TernCommand::Run(cmd.into()))
    }

    fn press(keys: &[&str]) -> Route {
        Route::Terminal(TernCommand::Press(
            keys.iter().map(|k| k.to_string()).collect(),
        ))
    }

    #[test]
    fn stop() {
        let p = "hey jarvis";
        assert_eq!(route("Hey Jarvis, stop.", p), Route::Stop);
        assert_eq!(route("Abort!", p), Route::Stop);
        assert_eq!(route("Hey Jarvis, stop the run", p), Route::Stop);
        assert_eq!(route("Cancel the run.", p), Route::Stop);
        assert_eq!(route("Abort the run.", p), Route::Stop);
        for said in [
            "stop it",
            "Stop that!",
            "stop now",
            "Please stop.",
            "stop please",
            "Stop, stop!",
            "please, stop stop stop",
            "Abort it.",
            "abort, abort",
        ] {
            assert_eq!(route(said, p), Route::Stop, "{said}");
        }
        // Only the whole text counts.
        assert_eq!(
            route("stop the tests from running", p),
            prompt("stop the tests from running")
        );
        assert_eq!(
            route("stop the server and restart it", p),
            prompt("stop the server and restart it")
        );
        assert_eq!(
            route("Stop using unwrap in parser.rs.", p),
            prompt("Stop using unwrap in parser.rs.")
        );
        assert_eq!(route("Don't stop.", p), prompt("Don't stop."));
    }

    #[test]
    fn bare_cancel() {
        let p = "hey jarvis";
        assert_eq!(route("Hey Jarvis, cancel.", p), Route::Cancel);
        assert_eq!(route("Cancel!", ""), Route::Cancel);
        assert_eq!(route("cancel, cancel", p), Route::Cancel);
        assert_eq!(route("cancel the build", p), prompt("cancel the build"));
    }

    #[test]
    fn read_that() {
        let p = "hey jarvis";
        for said in [
            "Hey Jarvis, read that.",
            "Read it.",
            "read that back",
            "Read it back!",
            "Hey Jarvis, read the answer",
            "Read the reply.",
            "read me the answer",
            "What did it say?",
            "What did they say?",
            "Please read that.",
            "Read it back, please.",
            "Hey Jarvis, please, what did it say?",
        ] {
            assert_eq!(route(said, p), Route::ReadThat, "{said}");
        }
        // Only the whole text counts.
        assert_eq!(
            route("Read that file and fix it.", p),
            prompt("Read that file and fix it.")
        );
        assert_eq!(route("read it carefully", p), prompt("read it carefully"));
        assert_eq!(
            route("What did it say about the tests?", p),
            prompt("What did it say about the tests?")
        );
        assert_eq!(route("please please read it", p), prompt("please please read it"));
        assert_eq!(route("Read that, never mind.", p), Route::Cancel);
    }

    #[test]
    fn push_to_talk_strips_nothing() {
        // No wake phrase: the whole transcript is kept, even text that sounds like one.
        assert_eq!(
            route("Hey Jarvis, run the tests.", ""),
            prompt("Hey Jarvis, run the tests.")
        );
        assert_eq!(route("Run the tests.", ""), prompt("Run the tests."));
        assert_eq!(route("  , run it", ""), prompt("run it"));
        assert_eq!(route("Thank you.", ""), Route::Empty);
        assert_eq!(route("", ""), Route::Empty);
        assert_eq!(route("Stop.", ""), Route::Stop);
        assert_eq!(route("Read that.", ""), Route::ReadThat);
        assert_eq!(route("Run the tests, never mind.", ""), Route::Cancel);
        assert_eq!(
            route("Switch to ops bot.", ""),
            Route::SwitchTo("ops bot".into())
        );
        assert_eq!(
            route("Tell ops bot, run the tests.", ""),
            Route::Tell {
                name: "ops bot".into(),
                text: "run the tests.".into()
            }
        );
        assert_eq!(
            route("Terminal run cargo test", ""),
            Route::Terminal(TernCommand::Run("cargo test".into()))
        );
    }

    #[test]
    fn switch_to() {
        let p = "hey jarvis";
        assert_eq!(
            route("Hey Jarvis, switch to ops bot.", p),
            Route::SwitchTo("ops bot".into())
        );
        assert_eq!(
            route("Switch to inspectionreport2", p),
            Route::SwitchTo("inspectionreport2".into())
        );
        assert_eq!(
            route("Switch to Ops-Bot!", p),
            Route::SwitchTo("ops bot".into())
        );
        assert_eq!(route("switch to", p), prompt("switch to"));
        assert_eq!(
            route("Switch the branch to main", p),
            prompt("Switch the branch to main")
        );
    }

    #[test]
    fn tell_a_session() {
        let p = "hey jarvis";
        // Up to the comma when 1–4 words come before it.
        assert_eq!(
            route("Hey Jarvis, tell ops bot, run the tests.", p),
            tell("ops bot", "run the tests.")
        );
        assert_eq!(
            route("Hey Jarvis, tell beta, run the tests.", p),
            tell("beta", "run the tests.")
        );
        assert_eq!(route("Tell Ops-Bot, fix it", p), tell("ops bot", "fix it"));
        // Otherwise the first word only.
        assert_eq!(
            route("tell ops run the tests", p),
            tell("ops", "run the tests")
        );
        assert_eq!(
            route("Tell inspectionreport2 to check the logs.", p),
            tell("inspectionreport2", "to check the logs.")
        );
        assert_eq!(
            route("Tell ops to run the tests, then push", p),
            tell("ops", "to run the tests, then push")
        );
        // Not a session: a prompt.
        assert_eq!(
            route("Tell me what changed.", p),
            prompt("Tell me what changed.")
        );
        assert_eq!(
            route("Tell me, what changed?", p),
            prompt("Tell me, what changed?")
        );
        assert_eq!(route("tell ops", p), prompt("tell ops"));
        assert_eq!(route("Tell ops, .", p), prompt("Tell ops, ."));
    }

    #[test]
    fn terminal_run() {
        let p = "hey jarvis";
        assert_eq!(
            route("Hey Jarvis, terminal run cargo test", p),
            run("cargo test")
        );
        assert_eq!(
            route("Hey Jarvis, terminal run cargo test dash dash release.", p),
            run("cargo test --release")
        );
        assert_eq!(route("Terminal, run Cargo Build.", p), run("cargo build"));
        assert_eq!(
            route("terminal run cargo test --release", p),
            run("cargo test --release")
        );
        assert_eq!(
            route("terminal run cat readme dot md", p),
            run("cat readme.md")
        );
        assert_eq!(route("terminal run cd dot dot.", p), run("cd .."));
        assert_eq!(route("terminal run cd ..", p), run("cd .."));
        assert_eq!(
            route("terminal run dot slash build dot sh", p),
            run("./build.sh")
        );
        assert_eq!(
            route("terminal run python dash m pytest", p),
            run("python -m pytest")
        );
        assert_eq!(
            route("terminal run cargo test dash dash dash dash nocapture", p),
            run("cargo test -- --nocapture")
        );
        assert_eq!(
            route("terminal run cargo test double dash nocapture", p),
            run("cargo test --nocapture")
        );
        assert_eq!(route("terminal run ls slash tmp", p), run("ls /tmp"));
        assert_eq!(
            route("terminal run cat src slash main dot rs", p),
            run("cat src/main.rs")
        );
        assert_eq!(
            route("terminal run cat my underscore file", p),
            run("cat my_file")
        );
        assert_eq!(
            route("Terminal run git commit dash m fix, the bug.", p),
            run("git commit -m fix the bug")
        );
        assert_eq!(route("terminal run", p), Route::Empty);
        assert_eq!(route("Terminal run.", p), Route::Empty);
        assert_eq!(
            route("terminal run rm dash rf, never mind", p),
            Route::Cancel
        );
    }

    #[test]
    fn terminal_run_symbols_after_flags_and_at_the_end() {
        let p = "hey jarvis";
        assert_eq!(route("terminal run git add dot", p), run("git add ."));
        assert_eq!(route("terminal run git add dot.", p), run("git add ."));
        assert_eq!(
            route("terminal run rm dash rf slash tmp", p),
            run("rm -rf /tmp")
        );
        assert_eq!(
            route("terminal run ls dash la slash tmp", p),
            run("ls -la /tmp")
        );
        assert_eq!(route("terminal run cd dot dot", p), run("cd .."));
        assert_eq!(route("terminal run ls slash tmp", p), run("ls /tmp"));
        assert_eq!(
            route("terminal run cargo test dash dash quiet", p),
            run("cargo test --quiet")
        );
        assert_eq!(
            route("terminal run cat src slash main dot rs", p),
            run("cat src/main.rs")
        );
    }

    #[test]
    fn terminal_type() {
        let p = "hey jarvis";
        let typed = |t: &str| Route::Terminal(TernCommand::Type(t.into()));
        assert_eq!(
            route("Hey Jarvis, terminal type hello world.", p),
            typed("hello world")
        );
        assert_eq!(route("Terminal type: Yes", p), typed("Yes"));
        assert_eq!(route("terminal type are you sure?", p), typed("are you sure?"));
        assert_eq!(route("terminal type", p), Route::Empty);
    }

    #[test]
    fn terminal_press() {
        let p = "hey jarvis";
        assert_eq!(route("terminal press control c", p), press(&["ctrl+c"]));
        assert_eq!(route("Terminal, press Ctrl+C.", p), press(&["ctrl+c"]));
        assert_eq!(route("terminal press enter", p), press(&["enter"]));
        assert_eq!(route("terminal press return", p), press(&["enter"]));
        assert_eq!(route("terminal press escape", p), press(&["esc"]));
        assert_eq!(route("terminal press tab", p), press(&["tab"]));
        assert_eq!(
            route("terminal press up then up then enter", p),
            press(&["up", "up", "enter"])
        );
        assert_eq!(route("terminal press up arrow", p), press(&["up"]));
        assert_eq!(route("terminal press page up", p), press(&["pageup"]));
        assert_eq!(route("terminal press page down", p), press(&["pagedown"]));
        assert_eq!(
            route("terminal press control shift t", p),
            press(&["ctrl+shift+t"])
        );
        assert_eq!(route("terminal press alt one", p), press(&["alt+1"]));
        assert_eq!(route("terminal press alt 1", p), press(&["alt+1"]));
        assert_eq!(
            route("terminal press y then enter", p),
            press(&["y", "enter"])
        );
        assert_eq!(route("terminal press q enter", p), press(&["q", "enter"]));
        assert_eq!(
            route("terminal press left, right and backspace", p),
            press(&["left", "right", "backspace"])
        );
        // Nothing usable: dropped, not sent to omp.
        assert_eq!(route("terminal press control", p), Route::Empty);
        assert_eq!(route("terminal press banana", p), Route::Empty);
        assert_eq!(route("terminal press", p), Route::Empty);
        // Other verbs and plain mentions stay prompts.
        assert_eq!(
            route("terminal velocity is high", p),
            prompt("terminal velocity is high")
        );
        assert_eq!(route("Terminal.", p), prompt("Terminal."));
    }

    fn ask_pending(options: &[&str], multi: bool) -> Pending {
        use crate::dialog::Question;
        Pending {
            ask: Some(PendingAsk {
                call_id: "c1".into(),
                questions: vec![Question {
                    id: "q1".into(),
                    question: "Which database?".into(),
                    options: options.iter().map(|s| s.to_string()).collect(),
                    multi,
                    ..Default::default()
                }],
            }),
            ..Pending::default()
        }
    }

    fn picked(labels: &[&str]) -> Option<Answer> {
        Some(Answer::Ask {
            call_id: "c1".into(),
            answers: vec![AskAnswer {
                id: "q1".into(),
                selected: labels.iter().map(|s| s.to_string()).collect(),
                custom: None,
            }],
        })
    }

    fn custom(text: &str) -> Option<Answer> {
        Some(Answer::Ask {
            call_id: "c1".into(),
            answers: vec![AskAnswer {
                id: "q1".into(),
                selected: Vec::new(),
                custom: Some(text.into()),
            }],
        })
    }

    const DB: &[&str] = &["Use SQLite (Recommended)", "Use Postgres", "Skip the database"];

    #[test]
    fn answers_an_ask_by_number() {
        let single = ask_pending(DB, false);
        assert_eq!(parse_answer("option two", &single), picked(&["Use Postgres"]));
        let two = ask_pending(&["Postgres", "SQLite"], false);
        assert_eq!(parse_answer("option two.", &two), picked(&["SQLite"]));
        assert_eq!(parse_answer("Two.", &single), picked(&["Use Postgres"]));
        assert_eq!(parse_answer("the second one", &single), picked(&["Use Postgres"]));
        assert_eq!(parse_answer("the first one", &single), picked(&["Use SQLite (Recommended)"]));
        assert_eq!(parse_answer("Option 3", &single), picked(&["Skip the database"]));
        assert_eq!(parse_answer("the 3rd", &single), picked(&["Skip the database"]));
        assert_eq!(
            parse_answer("number one please", &single),
            picked(&["Use SQLite (Recommended)"])
        );
        // Out of range, or several for a single-select question: not an answer.
        assert_eq!(parse_answer("option four", &single), None);
        assert_eq!(parse_answer("one and three", &single), None);
    }

    #[test]
    fn answers_a_multi_select_ask() {
        let multi = ask_pending(DB, true);
        assert_eq!(
            parse_answer("one and three", &multi),
            picked(&["Use SQLite (Recommended)", "Skip the database"])
        );
        assert_eq!(
            parse_answer("Options one, two and three.", &multi),
            picked(DB)
        );
        assert_eq!(
            parse_answer("the third and the first one", &multi),
            picked(&["Use SQLite (Recommended)", "Skip the database"])
        );
        assert_eq!(parse_answer("two", &multi), picked(&["Use Postgres"]));
    }

    #[test]
    fn answers_an_ask_by_label() {
        let single = ask_pending(DB, false);
        assert_eq!(parse_answer("Use Postgres.", &single), picked(&["Use Postgres"]));
        assert_eq!(parse_answer("use postgress", &single), picked(&["Use Postgres"]));
        assert_eq!(parse_answer("use SQLite", &single), picked(&["Use SQLite (Recommended)"]));
        assert_eq!(parse_answer("pick use postgres", &single), picked(&["Use Postgres"]));
        assert_eq!(parse_answer("skip the database", &single), picked(&["Skip the database"]));
        // A label that starts with "other" is still a label.
        let other = ask_pending(&["Same approach", "Other approach"], false);
        assert_eq!(parse_answer("other approach", &other), picked(&["Other approach"]));
        assert_eq!(parse_answer("run the tests", &single), None);
    }

    #[test]
    fn answers_an_ask_with_other() {
        let single = ask_pending(DB, false);
        assert_eq!(parse_answer("Other: use MySQL.", &single), custom("use MySQL."));
        assert_eq!(parse_answer("other use MySQL", &single), custom("use MySQL"));
        assert_eq!(parse_answer("other", &single), None);
        let empty = Pending {
            ask: Some(PendingAsk {
                call_id: "c1".into(),
                questions: Vec::new(),
            }),
            ..Pending::default()
        };
        assert_eq!(parse_answer("option one", &empty), None);
    }

    #[test]
    fn ignores_an_ask_with_several_questions() {
        use crate::dialog::Question;
        let question = |id: &str| Question {
            id: id.into(),
            question: "Which database?".into(),
            options: vec!["Postgres".into(), "SQLite".into()],
            multi: false,
            ..Default::default()
        };
        let two = Pending {
            ask: Some(PendingAsk {
                call_id: "c1".into(),
                questions: vec![question("q1"), question("q2")],
            }),
            ..Pending::default()
        };
        for said in ["option one", "Postgres", "other: use MySQL"] {
            assert_eq!(parse_answer(said, &two), None, "{said}");
        }
    }

    #[test]
    fn a_text_question_takes_the_words_without_the_full_stop() {
        let text = ask_pending(&[], false);
        assert_eq!(text_answer(" Fix the login bug. ", &text), custom("Fix the login bug"));
        assert_eq!(text_answer("bump to v2.0", &text), custom("bump to v2.0"));
        assert_eq!(text_answer(" . ", &text), None);
        // Free words never answer it through parse_answer: only speech meant for the session does.
        assert_eq!(parse_answer("Fix the login bug.", &text), None);
        // Only a single text question: not one with options, nor one of several.
        assert_eq!(text_answer("Fix it.", &ask_pending(DB, false)), None);
        let mut two = ask_pending(&[], false);
        two.ask.as_mut().unwrap().questions.push(crate::dialog::Question { id: "q2".into(), ..Default::default() });
        assert_eq!(text_answer("Fix it.", &two), None);
    }

    fn plan_pending() -> Pending {
        Pending {
            plan_review: Some(PendingPlan {
                review_id: "r1".into(),
                title: Some("Plan".into()),
            }),
            ..Pending::default()
        }
    }

    fn plan(choice: &str, feedback: Option<&str>) -> Option<Answer> {
        Some(Answer::Plan {
            review_id: "r1".into(),
            choice: choice.into(),
            feedback: feedback.map(String::from),
        })
    }

    #[test]
    fn answers_a_plan_review() {
        let p = plan_pending();
        assert_eq!(parse_answer("approve", &p), plan("execute", None));
        assert_eq!(parse_answer("Approve the plan.", &p), plan("execute", None));
        assert_eq!(parse_answer("go ahead", &p), plan("execute", None));
        assert_eq!(parse_answer("Execute.", &p), plan("execute", None));
        assert_eq!(parse_answer("compact", &p), plan("compact", None));
        assert_eq!(parse_answer("Keep context.", &p), plan("keep", None));
        assert_eq!(
            parse_answer("Refine: add tests first.", &p),
            plan("refine", Some("add tests first."))
        );
        assert_eq!(parse_answer("refine", &p), None);
        assert_eq!(parse_answer("Save the plan.", &p), plan("save", None));
        assert_eq!(parse_answer("what does step two do", &p), None);
        // Approvals don't count while a plan review is open.
        let mut with_approval = plan_pending();
        with_approval.approvals.push(PendingApproval::default());
        assert_eq!(parse_answer("deny it", &with_approval), None);
        // An ask that doesn't match falls through to the plan review.
        let mut both = ask_pending(DB, false);
        both.plan_review = plan_pending().plan_review;
        assert_eq!(parse_answer("approve", &both), plan("execute", None));
        assert_eq!(parse_answer("two", &both), picked(&["Use Postgres"]));
    }

    #[test]
    fn answers_approvals() {
        let p = Pending {
            approvals: vec![PendingApproval {
                tool_call_id: "t1".into(),
                tool_name: "bash".into(),
            }],
            ..Pending::default()
        };
        let deny = |reason: Option<&str>| Some(Answer::Deny { tool_call_id: "t1".into(), reason: reason.map(String::from) });
        assert_eq!(parse_answer("Deny: use the staging DB.", &p), deny(Some("use the staging DB.")));
        assert_eq!(parse_answer("deny, use the tests instead.", &p), deny(Some("use the tests instead.")));
        assert_eq!(parse_answer("deny", &p), deny(None));
        assert_eq!(parse_answer("Deny it.", &p), deny(None));
        for said in ["approve", "Approve it.", "allow it", "Please allow that.", "approved"] {
            assert_eq!(parse_answer(said, &p), Some(Answer::Approve("t1".into())), "{said}");
        }
        // More words, or a yes: only told how, never approved.
        assert_eq!(parse_answer("Approve the npm install", &p), Some(Answer::ApproveHow));
        assert_eq!(parse_answer("allow it to delete the folder", &p), Some(Answer::ApproveHow));
        assert_eq!(parse_answer("Yes.", &p), Some(Answer::ApproveHow));
        assert_eq!(parse_answer("run the tests", &p), None);
        assert_eq!(parse_answer("", &p), None);
        // Only when nothing else is open.
        let mut with_ask = ask_pending(DB, false);
        with_ask.approvals = p.approvals.clone();
        assert_eq!(parse_answer("deny that", &with_ask), None);
        assert_eq!(parse_answer("approve", &with_ask), None);
        assert_eq!(parse_answer("approve", &Pending::default()), None);
        assert_eq!(parse_answer("deny it", &Pending::default()), None);
        // With a plan review open, "approve" is the plan's.
        let mut with_plan = plan_pending();
        with_plan.approvals = p.approvals.clone();
        assert_eq!(parse_answer("approve it", &with_plan), plan("execute", None));
        // Without an approval open, "approve" is free speech.
        assert_eq!(route("Computer, approve it.", "computer"), prompt("approve it."));
    }

    #[test]
    fn yes_and_no() {
        for yes in [
            "Yes.",
            "yeah",
            "Yep!",
            "do it",
            "Go ahead.",
            "confirm",
            "sure",
            "run it",
            "yes please",
            "Yes, do it.",
            "okay",
            "OK.",
            "yup",
            "Yeah, sure.",
            "correct",
            "That's right.",
            "okay go ahead",
        ] {
            assert!(is_yes(yes), "{yes}");
            assert!(!is_no(yes), "{yes}");
        }
        for no in [
            "No.",
            "nope",
            "Don't.",
            "dont",
            "do not",
            "cancel",
            "Stop!",
            "never mind",
            "No, never mind.",
            "no please",
        ] {
            assert!(is_no(no), "{no}");
            assert!(!is_yes(no), "{no}");
        }
        for neither in [
            "",
            "yesterday",
            "sure thing",
            "yes and no",
            "no problem",
            "run the tests",
        ] {
            assert!(!is_yes(neither), "{neither}");
            assert!(!is_no(neither), "{neither}");
        }
    }

    #[test]
    fn tab_shows_a_tern_tab() {
        let tab = |n| Route::Terminal(TernCommand::ShowTab(n));
        for (said, n) in [
            ("Computer, tab one.", 1),
            ("Computer tab 1.", 1),
            ("Computer, Tab 2.", 2),
            ("computer tab two please", 2),
            ("Computer, tab to.", 2),
            ("Computer, tab for.", 4),
            ("Computer, go to tab 3.", 3),
            ("Computer, switch to tab three.", 3),
            ("Computer, show tab 12.", 12),
            ("Computer, terminal tab five.", 5),
            ("Computer, open tab 2.", 2),
        ] {
            assert_eq!(route(said, "computer"), tab(n), "{said}");
        }
        // Push-to-talk: no wake phrase.
        assert_eq!(route("Tab 3.", ""), tab(3));
        // More after the number, or no number: an ordinary prompt (or a switch).
        for prompt in [
            "Computer, open tab 2 in the browser.",
            "Computer, tab completion is broken.",
            "Computer, add a tab.",
        ] {
            assert!(matches!(route(prompt, "computer"), Route::Prompt(_)), "{prompt}");
        }
        assert!(matches!(route("Computer, switch to tab zero.", "computer"), Route::SwitchTo(_)));
        assert_eq!(route("Computer, tab 2, never mind.", "computer"), Route::Cancel);
    }

    #[test]
    fn close_tab_closes_a_tern_tab() {
        let close = |n| Route::Terminal(TernCommand::CloseTab(n));
        for (said, n) in [
            ("Computer, close tab two.", 2),
            ("Computer close tab 3", 3),
            ("computer close tab to please", 2),
            ("Computer, terminal close tab 1.", 1),
        ] {
            assert_eq!(route(said, "computer"), close(n), "{said}");
        }
        for prompt in ["Computer, close tab 2 in the browser.", "Computer, close the tab.", "Computer, close tab."] {
            assert!(matches!(route(prompt, "computer"), Route::Prompt(_)), "{prompt}");
        }
    }

    #[test]
    fn send_the_suggestion() {
        for said in [
            "Computer, send the suggestion.",
            "computer accept the suggestion please",
            "Computer, please send that suggestion!",
            "Computer, use the suggestion.",
            "Computer, take the suggestion.",
            "Computer, send suggestion.",
            "Computer, accept suggestion.",
        ] {
            assert_eq!(route(said, "computer"), Route::SendSuggestion, "{said}");
        }
        for prompt in ["Computer, send the suggestion to the team.", "Computer, accept the suggestion and run it.", "Computer, suggestion."] {
            assert!(matches!(route(prompt, "computer"), Route::Prompt(_)), "{prompt}");
        }
        assert_eq!(route("Computer, send the suggestion, never mind.", "computer"), Route::Cancel);
    }

    #[test]
    fn read_the_suggestion_read_it_all_and_roll_call() {
        for (said, want) in [
            ("Computer, what's the suggestion?", Route::ReadSuggestion),
            ("computer what is the suggestion", Route::ReadSuggestion),
            ("Computer, read the suggestion, please.", Route::ReadSuggestion),
            ("Computer, what does it suggest?", Route::ReadSuggestion),
            ("Computer, read it all.", Route::ReadAll),
            ("Computer, please read the whole thing.", Route::ReadAll),
            ("Computer, read all of it!", Route::ReadAll),
            ("Computer, roll call.", Route::RollCall),
            ("Computer, what's everyone doing?", Route::RollCall),
            ("Computer, how is everyone doing?", Route::RollCall),
            ("computer how's everybody doing", Route::RollCall),
        ] {
            assert_eq!(route(said, "computer"), want, "{said}");
        }
        // "read it" alone is still "read that"; more words make a prompt.
        assert_eq!(route("Computer, read it.", "computer"), Route::ReadThat);
        for prompt in [
            "Computer, read the suggestion to the team.",
            "Computer, read it all to proj.",
            "Computer, what's everyone doing tonight?",
            "Computer, roll call the tests.",
        ] {
            assert!(matches!(route(prompt, "computer"), Route::Prompt(_)), "{prompt}");
        }
    }

    #[test]
    fn scroll_moves_the_view_of_the_pane_on_screen() {
        let scroll = |s| Route::Terminal(TernCommand::Scroll(s));
        for (said, s) in [
            ("Computer, scroll up.", Scroll::PageUp),
            ("computer scroll back please", Scroll::PageUp),
            ("Computer, page down.", Scroll::PageDown),
            ("Computer, terminal scroll down.", Scroll::PageDown),
            ("Computer, scrolled down.", Scroll::PageDown),
            ("Computer, scrolled up 10 lines.", Scroll::Lines(10)),
            ("Computer, scroll up 10.", Scroll::Lines(10)),
            ("Computer, scroll up ten lines.", Scroll::Lines(10)),
            ("Computer, scroll down one line.", Scroll::Lines(-1)),
            ("Computer, scroll down 250 lines.", Scroll::Lines(-250)),
            ("Computer, scroll to the top.", Scroll::Top),
            ("Computer, back to the bottom.", Scroll::Bottom),
            ("Computer, scroll to the end.", Scroll::Bottom),
        ] {
            assert_eq!(route(said, "computer"), scroll(s), "{said}");
        }
        for prompt in [
            "Computer, scroll up in the browser.",
            "Computer, scroll.",
            "Computer, scroll up 0 lines.",
            "Computer, scroll up 10001 lines.",
            "Computer, scroll down the second line.",
        ] {
            assert!(matches!(route(prompt, "computer"), Route::Prompt(_)), "{prompt}");
        }
    }

    #[test]
    fn an_end_word_ends_a_command_only_when_said_last() {
        assert_eq!(without_end_word("Computer, run the tests. Over.", "over"), Some("Computer, run the tests"));
        assert_eq!(without_end_word("Ship it, over and out!", "over and out"), Some("Ship it"));
        assert_eq!(without_end_word("Over.", "over"), Some(""));
        assert_eq!(without_end_word("Move it over there.", "over"), None);
        assert_eq!(without_end_word("Hangover", "over"), None);
        assert_eq!(without_end_word("anything", ""), None);
        assert!(ends_command("and then the docs, over", "over"));
        // A cancel ends it too; the router then cancels the whole command.
        assert!(ends_command("and then the docs, never mind.", "over"));
        assert!(!ends_command("and then the docs", "over"));
    }

    #[test]
    fn model_and_thinking_phrases() {
        let model = |m: &str, t: Option<Thinking>| Route::Model(ModelChange { model: Some(m.into()), thinking: t });
        let thinking = |t: Thinking| Route::Model(ModelChange { model: None, thinking: Some(t) });
        let set = Thinking::Set;
        for (said, want) in [
            ("Computer, switch the model to Sonnet.", model("sonnet", None)),
            ("Computer, switch model to opus five five.", model("opus five five", None)),
            ("Computer, change the model to Opus 5.5", model("opus 5 5", None)),
            ("Computer, set the model to GPT-5.", model("gpt 5", None)),
            ("Computer, please switch the model to the gemini pro.", model("gemini pro", None)),
            ("Computer, use the haiku model.", model("haiku", None)),
            ("Computer, use opus model", model("opus", None)),
            ("Computer, switch to the opus model.", model("opus", None)),
            ("Computer, switch to opus with high thinking.", model("opus", Some(set("high")))),
            ("Computer, switch the model to sonnet with thinking off.", model("sonnet", Some(set("off")))),
            ("Computer, use sonnet and extra high reasoning", model("sonnet", Some(set("xhigh")))),
            ("Computer, set thinking to high.", thinking(set("high"))),
            ("Computer, set the thinking level to x-high.", thinking(set("xhigh"))),
            ("Computer, set reasoning to maximum.", thinking(set("max"))),
            ("Computer, change thinking to medium, please.", thinking(set("medium"))),
            ("Computer, thinking low.", thinking(set("low"))),
            ("Computer, reasoning level minimal", thinking(set("minimal"))),
            ("Computer, thinking extra high.", thinking(set("xhigh"))),
            ("Computer, turn thinking off.", thinking(set("off"))),
            ("Computer, turn off reasoning.", thinking(set("off"))),
            ("Computer, think harder.", thinking(Thinking::Up)),
            ("Computer, please think less.", thinking(Thinking::Down)),
            ("Computer, what model?", Route::ReadModel),
            ("Computer, which model is it using?", Route::ReadModel),
            ("Computer, what's the thinking level?", Route::ReadModel),
            ("Computer, what model, please.", Route::ReadModel),
        ] {
            assert_eq!(route(said, "computer"), want, "{said}");
        }
        // Extra words make it a prompt; "switch to <name>" stays a session switch.
        for prompt in [
            "Computer, switch the model to opus and run the tests.",
            "Computer, set thinking to high and fix the bug.",
            "Computer, thinking about it, run the tests.",
            "Computer, think harder about the cache.",
            "Computer, use the model.",
            "Computer, switch the model to.",
            "Computer, set thinking to whatever.",
            "Computer, what model should we use for the parser?",
            "Computer, use the suggestion and then the model.",
        ] {
            assert!(matches!(route(prompt, "computer"), Route::Prompt(_)), "{prompt}");
        }
        assert_eq!(route("Computer, switch to opus.", "computer"), Route::SwitchTo("opus".into()));
        assert_eq!(route("Computer, switch to tab 2.", "computer"), Route::Terminal(TernCommand::ShowTab(2)));
        for w in ["opus", "sonnet", "haiku", "gpt", "gemini", "extra high", "x high", "maximum", "what model"] {
            assert!(command_words().contains(&w), "{w}");
        }
    }

    fn op(said: &str) -> Route {
        route(said, "computer")
    }

    fn tern(o: TernOp) -> Route {
        Route::TernOp(o)
    }

    #[test]
    fn tern_tab_and_session_phrases() {
        let new_tab = |folder: Option<&str>, command: Option<&str>| {
            tern(TernOp::NewTab { folder: folder.map(Into::into), command: command.map(Into::into) })
        };
        for (said, want) in [
            ("Computer, new tab.", new_tab(None, None)),
            ("computer please open a new tab", new_tab(None, None)),
            ("Computer, new tab in rogerroger.", new_tab(Some("rogerroger"), None)),
            ("Computer, new tab in inspection report two.", new_tab(Some("inspection report two"), None)),
            ("Computer, new tab running cargo test dash dash release.", new_tab(None, Some("cargo test --release"))),
            ("Computer, start omp in ops bot.", tern(TernOp::StartOmp("ops bot".into()))),
            ("Computer, new terminal session Scratch.", tern(TernOp::NewSession("Scratch".into()))),
            ("Computer, switch to terminal session Default.", tern(TernOp::SwitchSession("Default".into()))),
            ("Computer, switch to the terminal session my work.", tern(TernOp::SwitchSession("my work".into()))),
            ("Computer, rename the tab to \"build\".", tern(TernOp::RenameTab("build".into()))),
            ("Computer, rename this tab to Bot Logs, please.", tern(TernOp::RenameTab("Bot Logs".into()))),
            ("Computer, rename the terminal session to Night Run.", tern(TernOp::RenameSession("Night Run".into()))),
            ("Computer, end the terminal session scratch.", tern(TernOp::EndSession("scratch".into()))),
            ("Computer, kill the terminal session scratch.", tern(TernOp::EndSession("scratch".into()))),
            ("Computer, keep this tab open.", tern(TernOp::KeepOpen(true))),
            ("Computer, don't keep this tab open.", tern(TernOp::KeepOpen(false))),
        ] {
            assert_eq!(op(said), want, "{said}");
        }
        for prompt in [
            "Computer, new tab in the browser with the docs open.",
            "Computer, new tabs are broken.",
            "Computer, start omp.",
            "Computer, new terminal session.",
            "Computer, rename the tab.",
            "Computer, rename the tab to something that is far too long to be a name.",
            "Computer, keep this tab open until the build ends.",
            "Computer, end the terminal session.",
        ] {
            assert!(matches!(op(prompt), Route::Prompt(_)), "{prompt}");
        }
        // "switch to <name>" without "terminal session" is still an omp session switch.
        assert_eq!(op("Computer, switch to scratch."), Route::SwitchTo("scratch".into()));
        assert_eq!(op("Computer, new tab, never mind."), Route::Cancel);
    }

    #[test]
    fn tern_pane_phrases() {
        for (said, want) in [
            ("Computer, split right.", TernOp::Split { side: SplitSide::Right, command: None }),
            ("Computer, split down running npm run dev.", TernOp::Split { side: SplitSide::Down, command: Some("npm run dev".into()) }),
            ("Computer, move this pane to tab two.", TernOp::MovePane(Some(2))),
            ("Computer, move the pane to tab 3.", TernOp::MovePane(Some(3))),
            ("Computer, move this pane to a new tab.", TernOp::MovePane(None)),
            ("Computer, float this pane.", TernOp::Float),
            ("Computer, dock it.", TernOp::Dock(None)),
            ("Computer, dock it left.", TernOp::Dock(Some(Side::Left))),
            ("Computer, dock this pane down.", TernOp::Dock(Some(Side::Down))),
            ("Computer, zoom pane.", TernOp::Zoom(true)),
            ("Computer, zoom this pane.", TernOp::Zoom(true)),
            ("Computer, unzoom.", TernOp::Zoom(false)),
            ("Computer, equalize panes.", TernOp::Equalize),
            ("Computer, next pane.", TernOp::FocusPane(Direction::Next)),
            ("Computer, previous pane.", TernOp::FocusPane(Direction::Prev)),
            ("Computer, pane left.", TernOp::FocusPane(Direction::Left)),
            ("Computer, pane down, please.", TernOp::FocusPane(Direction::Down)),
            ("Computer, next tab.", TernOp::Tab(TabTo::Next)),
            ("Computer, previous tab.", TernOp::Tab(TabTo::Prev)),
        ] {
            assert_eq!(op(said), tern(want), "{said}");
        }
        for prompt in [
            "Computer, split right now and run the tests.",
            "Computer, split the function into two.",
            "Computer, move this pane to tab zero.",
            "Computer, float this idea to the team.",
            "Computer, dock it sideways.",
            "Computer, zoom in on the login bug.",
            "Computer, next pane of glass.",
            "Computer, pane sideways.",
            "Computer, next tab completion bug.",
        ] {
            assert!(matches!(op(prompt), Route::Prompt(_)), "{prompt}");
        }
    }

    #[test]
    fn tern_view_and_output_phrases() {
        for (said, want) in [
            ("Computer, find error.", TernOp::Find("error".into())),
            ("Computer, find cargo test.", TernOp::Find("cargo test".into())),
            ("Computer, find the panic in the scrollback.", TernOp::Find("the panic".into())),
            ("Computer, search the scrollback for exit code.", TernOp::Find("exit code".into())),
            ("Computer, bigger text.", TernOp::Font(FontSize::Bigger)),
            ("Computer, make the text smaller.", TernOp::Font(FontSize::Smaller)),
            ("Computer, text size 16.", TernOp::Font(FontSize::Set(16))),
            ("Computer, set the text size to ten.", TernOp::Font(FontSize::Set(10))),
            ("Computer, layout tiles.", TernOp::Layout(Layout::Tiles)),
            ("Computer, studio layout.", TernOp::Layout(Layout::Studio)),
            ("Computer, layout float.", TernOp::Layout(Layout::Float)),
            ("Computer, copy the selection.", TernOp::Copy),
            ("Computer, tell me when it's done.", TernOp::WaitDone),
            ("Computer, tell me when it is finished.", TernOp::WaitDone),
            ("Computer, let me know when it's done, please.", TernOp::WaitDone),
            ("Computer, read the scrollback.", TernOp::ReadScrollback(None)),
            ("Computer, read the last 20 lines.", TernOp::ReadScrollback(Some(20))),
            ("Computer, read the last five lines.", TernOp::ReadScrollback(Some(5))),
            ("Computer, read the last line.", TernOp::ReadScrollback(Some(1))),
            ("Computer, read the last error.", TernOp::ReadError),
            ("Computer, paste git status in the terminal.", TernOp::Paste("git status".into())),
            ("Computer, paste Hello, World into the terminal.", TernOp::Paste("Hello, World".into())),
        ] {
            assert_eq!(op(said), tern(want), "{said}");
        }
        for prompt in [
            "Computer, find the bug in utils.rs.",
            "Computer, find out why the build fails.",
            "Computer, find all callers of parse config.",
            "Computer, bigger text in the docs.",
            "Computer, text size 2.",
            "Computer, text size 99.",
            "Computer, the layout is broken.",
            "Computer, layout the page in two columns.",
            "Computer, copy the selection to the clipboard.",
            "Computer, tell me when it's done and then deploy.",
            "Computer, tell me what changed.",
            "Computer, read the last 500 lines.",
            "Computer, read the scrollback to proj.",
            "Computer, paste in the terminal.",
            "Computer, paste the diff into the PR.",
        ] {
            assert!(matches!(op(prompt), Route::Prompt(_)), "{prompt}");
        }
        // Only the theme picker exists in Tern, not a dark/light switch: these stay prompts.
        assert!(matches!(op("Computer, dark theme."), Route::Prompt(_)));
        // A bare cancel (it also stops a wait) versus a cancelled command.
        assert!(only_cancel("Computer, never mind.", "computer"));
        assert!(only_cancel("never mind please", ""));
        assert!(!only_cancel("Computer, tab 2, never mind.", "computer"));
        assert_eq!(spoken("Hey, computer, new tab.", "computer"), "new tab.");
        for w in ["new tab", "split right", "tell me when it's done", "read the last error", "zoom pane"] {
            assert!(command_words().contains(&w), "{w}");
        }
    }

    fn omp(cmd: OmpCommand) -> Route {
        Route::Omp(cmd)
    }

    /// Each must stay free speech: extra words never make an omp phrase.
    fn all_prompts(said: &[&str]) {
        for s in said {
            assert!(matches!(route(s, "computer"), Route::Prompt(_)), "{s}: {:?}", route(s, "computer"));
        }
    }

    #[test]
    fn session_control_phrases() {
        use OmpCommand as C;
        let (plan, vibe, goal, lp) = (Mode::Plan, Mode::Vibe, Mode::Goal, Mode::Loop);
        let (enter, exit) = (ModeAction::Enter, ModeAction::Exit);
        for (said, want) in [
            ("Computer, compact.", C::Compact(None)),
            ("Computer, compact the session, please.", C::Compact(None)),
            ("Computer, compact it.", C::Compact(None)),
            ("Computer, compact focusing on the parser changes.", C::Compact(Some("the parser changes.".into()))),
            ("Computer, plan mode.", C::Mode(plan, enter)),
            ("Computer, turn on plan mode.", C::Mode(plan, enter)),
            ("Computer, enter plan mode.", C::Mode(plan, enter)),
            ("Computer, exit plan mode.", C::Mode(plan, exit)),
            ("Computer, turn off plan mode.", C::Mode(plan, exit)),
            ("Computer, leave plan mode.", C::Mode(plan, exit)),
            ("Computer, plan mode off.", C::Mode(plan, exit)),
            ("Computer, vibe mode.", C::Mode(vibe, enter)),
            ("Computer, turn vibe mode off.", C::Mode(vibe, exit)),
            ("Computer, stop the loop.", C::Mode(lp, exit)),
            ("Computer, exit loop mode.", C::Mode(lp, exit)),
            ("Computer, start a loop: run the tests and fix one failure.", C::Loop(Some("run the tests and fix one failure.".into()))),
            ("Computer, start a loop.", C::Loop(None)),
            ("Computer, set the goal to ship the parser.", C::Goal("ship the parser.".into())),
            ("Computer, start a goal: green CI.", C::Goal("green CI.".into())),
            ("Computer, pause the goal.", C::Mode(goal, ModeAction::Pause)),
            ("Computer, resume the goal.", C::Mode(goal, ModeAction::Resume)),
            ("Computer, drop the goal.", C::Mode(goal, ModeAction::Drop)),
            ("Computer, what's the goal?", C::ReadGoal),
            ("Computer, fast mode on.", C::Fast(true)),
            ("Computer, turn off fast mode.", C::Fast(false)),
            ("Computer, turn fast mode on.", C::Fast(true)),
            ("Computer, rename the session to Parser Fix.", C::Rename("Parser Fix".into())),
            ("Computer, call this session \"voice test\".", C::Rename("voice test".into())),
            ("Computer, how full is the context?", C::ReadContext),
            ("Computer, how much context is left?", C::ReadContext),
            ("Computer, context usage.", C::ReadContext),
            ("Computer, what has it cost?", C::ReadCost),
            ("Computer, how much has this session cost?", C::ReadCost),
            ("Computer, any background jobs?", C::ReadJobs),
            ("Computer, what jobs are running?", C::ReadJobs),
            ("Computer, expand tool output.", C::ToolOutput(true)),
            ("Computer, collapse the tool output.", C::ToolOutput(false)),
            ("Computer, side question: what does the parser return?", C::SideQuestion("what does the parser return?".into())),
            ("Computer, quick question, is CI green?", C::SideQuestion("is CI green?".into())),
            ("Computer, by the way, which file has the router?", C::SideQuestion("which file has the router?".into())),
            ("Computer, quit the session.", C::Quit),
            ("Computer, end the session.", C::Quit),
            ("Computer, exit omp.", C::Quit),
        ] {
            assert_eq!(route(said, "computer"), omp(want), "{said}");
        }
        all_prompts(&[
            "Computer, compact the code in utils.rs.",
            "Computer, compact focusing on.",
            "Computer, plan mode is confusing, explain it.",
            "Computer, dark mode.",
            "Computer, loop mode.",
            "Computer, loop over the files and fix them.",
            "Computer, stop the loop in main.rs from overflowing.",
            "Computer, set the goal.",
            "Computer, what's the goal of this function?",
            "Computer, rename the session to.",
            "Computer, rename the variable to count.",
            "Computer, how full is the context menu?",
            "Computer, what has it cost us in latency?",
            "Computer, expand tool output for the last call and explain it.",
            "Computer, side question.",
            "Computer, by the way.",
            "Computer, quit the session after the tests pass.",
            "Computer, end the session cleanly in the code.",
        ]);
    }

    #[test]
    fn slash_command_phrases() {
        let slash = |s: &str| omp(OmpCommand::Slash(s.into()));
        assert_eq!(route("Computer, slash context.", "computer"), slash("context."));
        assert_eq!(route("Computer, run slash compact focus on tests", "computer"), slash("compact focus on tests"));
        assert_eq!(route("Computer, slash command skill colon review this file", "computer"), slash("skill colon review this file"));
        assert_eq!(route("Computer, please slash model", "computer"), slash("model"));
        all_prompts(&["Computer, slash.", "Computer, slashing the budget is bad.", "Computer, run the slash command."]);
        // The arguments of a command are what follows its words, as said.
        assert_eq!(after_words("skill colon review this file", 3), "this file");
        assert_eq!(after_words("compact, focus on tests.", 1), "focus on tests.");
        assert_eq!(after_words("context.", 1), "");
        assert_eq!(after_words(" context", 0), "context");
    }

    #[test]
    fn text_box_phrases() {
        let tb = |t: TextBox| omp(OmpCommand::TextBox(t));
        for (said, want) in [
            ("Computer, in the text box: fix the login bug.", TextBox::Set("fix the login bug.".into())),
            ("Computer, in the input box, run the tests", TextBox::Set("run the tests".into())),
            ("Computer, type fix the login bug in the text box.", TextBox::Set("fix the login bug".into())),
            ("Computer, put hello, world into the box", TextBox::Set("hello, world".into())),
            ("Computer, add and the signup page to the text box.", TextBox::Append("and the signup page".into())),
            ("Computer, add please to the text box", TextBox::Append("please".into())),
            ("Computer, read the text box.", TextBox::Read),
            ("Computer, what's in the text box?", TextBox::Read),
            ("Computer, clear the text box, please.", TextBox::Clear),
            ("Computer, clear the input box.", TextBox::Clear),
            ("Computer, send the text box.", TextBox::Send),
            ("Computer, send what's in the text box.", TextBox::Send),
            ("Computer, send what is in the textbox", TextBox::Send),
        ] {
            assert_eq!(route(said, "computer"), tb(want), "{said}");
        }
        all_prompts(&[
            "Computer, type the text box component.",
            "Computer, type in the text box.",
            "Computer, add a text box to the form.",
            "Computer, clear the text box state when the form closes.",
            "Computer, send the text box value to the server.",
            "Computer, read the text box docs.",
            "Computer, type hello in the text box and send it.",
            "Computer, in the text box.",
        ]);
        // "terminal type" stays Tern's.
        assert_eq!(route("Computer, terminal type hello in the text box", "computer"), Route::Terminal(TernCommand::Type("hello in the text box".into())));
        for w in ["compact", "plan mode", "slash", "text box", "approve", "side question", "skip", "the recommended one"] {
            assert!(command_words().contains(&w), "{w}");
        }
    }

    #[test]
    fn app_phrases() {
        let app = |c: AppCommand| Route::App(c);
        let set = |t: Toggle| Route::App(AppCommand::Set(t));
        for (said, want) in [
            ("Computer, go to sleep.", app(AppCommand::Sleep)),
            ("Computer, please go to sleep", app(AppCommand::Sleep)),
            ("Computer, sleep now.", app(AppCommand::Sleep)),
            ("Computer, wake up!", app(AppCommand::Wake)),
            ("Computer, wake up, please.", app(AppCommand::Wake)),
            ("Computer, repeat that.", app(AppCommand::Repeat)),
            ("Computer, say that again?", app(AppCommand::Repeat)),
            ("Computer, what did you say?", app(AppCommand::Repeat)),
            ("Computer, speak faster.", app(AppCommand::Faster)),
            ("Computer, talk slower, please.", app(AppCommand::Slower)),
            ("Computer, speak more slowly.", app(AppCommand::Slower)),
            ("Computer, stop announcing questions.", set(Toggle::AnnounceQuestions(AnnounceQuestions::Never))),
            ("Computer, start announcing questions", set(Toggle::AnnounceQuestions(AnnounceQuestions::Voice))),
            ("Computer, announce all questions.", set(Toggle::AnnounceQuestions(AnnounceQuestions::Always))),
            ("Computer, always announce questions.", set(Toggle::AnnounceQuestions(AnnounceQuestions::Always))),
            ("Computer, stop reading replies.", set(Toggle::ReadReplies(false))),
            ("Computer, start reading the replies.", set(Toggle::ReadReplies(true))),
            ("Computer, turn off the interpreter.", set(Toggle::Interpreter(false))),
            ("Computer, turn the interpreter on.", set(Toggle::Interpreter(true))),
            ("Computer, interpreter off.", set(Toggle::Interpreter(false))),
            ("Computer, turn off the done sound.", set(Toggle::DoneSound(false))),
            ("Computer, turn on the done sound", set(Toggle::DoneSound(true))),
            ("Computer, turn off tones.", set(Toggle::Tones(false))),
            ("Computer, turn the sounds back on.", prompt("turn the sounds back on.")),
            ("Computer, tones on.", set(Toggle::Tones(true))),
            ("Computer, disable the tones.", set(Toggle::Tones(false))),
            ("Computer, stop asking before running commands.", set(Toggle::ConfirmRun(false))),
            ("Computer, start asking before running commands.", set(Toggle::ConfirmRun(true))),
        ] {
            assert_eq!(route(said, "computer"), want, "{said}");
        }
        // Whole utterances only: more words make it free speech.
        all_prompts(&[
            "Computer, go to sleep mode in the settings file.",
            "Computer, sleep for five seconds between retries.",
            "Computer, wake up the server.",
            "Computer, repeat that test three times.",
            "Computer, say that again in French.",
            "Computer, speak faster in the readme intro.",
            "Computer, turn off the interpreter pattern in utils.rs.",
            "Computer, turn off tones in the game settings.",
            "Computer, stop announcing questions in the docs.",
            "Computer, stop reading replies from the cache.",
            "Computer, stop asking before running commands in CI.",
            "Computer, turn off.",
        ]);
        // "read the question again" stays a form's word; "stop" stays stop.
        assert_eq!(route("Computer, stop.", "computer"), Route::Stop);
        assert_eq!(Toggle::ReadReplies(false).change(), SettingChange::SpeakReplies(SpeakReplies::Never));
        assert_eq!(Toggle::ReadReplies(true).change(), SettingChange::SpeakReplies(SpeakReplies::Answers));
        for w in ["go to sleep", "wake up", "repeat that", "speak faster", "turn off tones", "stop reading replies"] {
            assert!(command_words().contains(&w), "{w}");
        }
    }

    fn form_question(options: &[&str], defaults: &[&str]) -> Question {
        Question {
            id: "q1".into(),
            question: "Which database?".into(),
            options: options.iter().map(|s| s.to_string()).collect(),
            defaults: defaults.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn chose(labels: &[&str]) -> Option<FormStep> {
        Some(FormStep::Answer(AskAnswer { id: "q1".into(), selected: labels.iter().map(|s| s.to_string()).collect(), custom: None }))
    }

    #[test]
    fn a_single_question_takes_the_recommended_one() {
        let mut p = ask_pending(&["Postgres", "SQLite"], false);
        p.ask.as_mut().unwrap().questions[0].defaults = vec!["SQLite".into()];
        for said in ["the recommended one", "Default.", "the default", "keep that"] {
            assert_eq!(parse_answer(said, &p), picked(&["SQLite"]), "{said}");
        }
        // Nothing preselected: the one option labelled recommended.
        assert_eq!(parse_answer("the recommended one", &ask_pending(DB, false)), picked(&["Use SQLite (Recommended)"]));
        // Neither: not an answer.
        assert_eq!(parse_answer("default", &ask_pending(&["Postgres", "SQLite"], false)), None);
        // A text field's preset value.
        let mut text = ask_pending(&[], false);
        text.ask.as_mut().unwrap().questions[0].defaults = vec!["main".into()];
        assert_eq!(parse_answer("default", &text), custom("main"));
        // "skip" is a form's word only.
        assert_eq!(parse_answer("skip", &p), None);
    }

    #[test]
    fn form_steps() {
        let q = form_question(&["Postgres", "SQLite"], &["SQLite"]);
        assert_eq!(form_step("option one", &q, false), chose(&["Postgres"]));
        assert_eq!(form_step("SQLite.", &q, false), chose(&["SQLite"]));
        assert_eq!(form_step("the recommended one", &q, false), chose(&["SQLite"]));
        for said in ["skip", "Skip it.", "next", "keep it"] {
            assert_eq!(form_step(said, &q, false), Some(FormStep::Keep), "{said}");
        }
        // Nothing marked recommended: "default" keeps the form's own value.
        assert_eq!(form_step("default", &form_question(&["A", "B"], &[]), false), Some(FormStep::Keep));
        assert_eq!(form_step("Use the recommendations for the rest.", &q, false), Some(FormStep::KeepRest));
        assert_eq!(form_step("read the question again", &q, false), Some(FormStep::Repeat));
        assert_eq!(form_step("what was the question?", &q, false), Some(FormStep::Repeat));
        assert_eq!(form_step("run the tests", &q, true), None);
        assert_eq!(form_step("", &q, true), None);
        // A text field takes the words only when they are meant for that session.
        let name = Question { id: "q1".into(), question: "Your name?".into(), ..Default::default() };
        assert_eq!(form_step("Sam.", &name, false), None);
        assert_eq!(
            form_step("Sam.", &name, true),
            Some(FormStep::Answer(AskAnswer { id: "q1".into(), selected: Vec::new(), custom: Some("Sam".into()) }))
        );
        assert_eq!(form_step("skip", &name, true), Some(FormStep::Keep));
    }

    fn on_screen(cmd: ScreenCommand) -> Route {
        Route::Screen { session: None, cmd }
    }

    #[test]
    fn screen_phrases() {
        use ScreenCommand as S;
        let r = |s: &str| route(s, "computer");
        for said in ["Computer, what's on screen?", "computer what's open", "Computer, what am I looking at?", "Computer, please what's on the screen"] {
            assert_eq!(r(said), on_screen(S::Read), "{said}");
        }
        for said in ["Computer, what's on Tern's screen?", "Computer, what can I press in Tern?", "computer what can i press in turn"] {
            assert_eq!(r(said), on_screen(S::ReadTern), "{said}");
        }
        // Moving: a row, n rows (1 to 50), a page.
        assert_eq!(r("Computer, up."), on_screen(S::Move(-1)));
        assert_eq!(r("Computer, down."), on_screen(S::Move(1)));
        assert_eq!(r("Computer, up 3."), on_screen(S::Move(-3)));
        assert_eq!(r("Computer, down five."), on_screen(S::Move(5)));
        assert_eq!(r("Computer, go down 2."), on_screen(S::Move(2)));
        assert_eq!(r("Computer, next page."), on_screen(S::Page(true)));
        assert_eq!(r("Computer, previous page."), on_screen(S::Page(false)));
        // Choosing: by label as said, by number; enter and escape.
        assert_eq!(r("Computer, pick Sonnet 4.6."), on_screen(S::Pick("Sonnet 4.6".into())));
        assert_eq!(r("Computer, choose the dark theme."), on_screen(S::Pick("the dark theme".into())));
        assert_eq!(r("Computer, select all"), on_screen(S::Pick("all".into())));
        assert_eq!(r("Computer, pick 3."), on_screen(S::PickNumber(3)));
        assert_eq!(r("Computer, pick number three."), on_screen(S::PickNumber(3)));
        for said in ["Computer, enter.", "Computer, confirm.", "Computer, OK.", "Computer, press enter."] {
            assert_eq!(r(said), on_screen(S::Enter), "{said}");
        }
        for said in ["Computer, escape.", "Computer, close that.", "Computer, go back.", "Computer, press escape."] {
            assert_eq!(r(said), on_screen(S::Escape), "{said}");
        }
        // Filtering a list or answering a text question.
        assert_eq!(r("Computer, search for luna."), on_screen(S::Type("luna".into())));
        assert_eq!(r("Computer, type Postgres 16."), on_screen(S::Type("Postgres 16".into())));
        // Tern's window.
        assert_eq!(r("Computer, open the view menu."), on_screen(S::OpenMenu("view".into())));
        assert_eq!(r("Computer, open the split pane menu."), on_screen(S::OpenMenu("split pane".into())));
        assert_eq!(r("Computer, close the menu."), on_screen(S::CloseMenu));
        assert_eq!(r("Computer, palette split."), on_screen(S::Palette(Some("split".into()))));
        assert_eq!(r("Computer, command palette, even out."), on_screen(S::Palette(Some("even out".into()))));
        assert_eq!(r("Computer, open the command palette."), on_screen(S::Palette(None)));
        assert_eq!(r("Computer, press Split right."), on_screen(S::Press("Split right".into())));
        // A session by name, for omp's phrases only.
        assert_eq!(r("Computer, in inspectionreport2, pick 3."), Route::Screen { session: Some("inspectionreport2".into()), cmd: S::PickNumber(3) });
        assert_eq!(r("Computer, in ops bot, what's on screen?"), Route::Screen { session: Some("ops bot".into()), cmd: S::Read });
        assert!(matches!(r("Computer, in proj, press Split right."), Route::Prompt(_)));
        // As a user phrase's action.
        assert!(does_something("next page") && does_something("pick 2") && does_something("open settings"));
        for w in ["what's on screen", "next page", "command palette", "open settings", "close settings"] {
            assert!(command_words().contains(&w), "{w}");
        }
    }

    #[test]
    fn screen_phrases_leave_the_older_phrases_alone() {
        let r = |s: &str| route(s, "computer");
        // "cancel" still ends the utterance; "okay" is still junk (heard in noise).
        assert_eq!(r("Computer, cancel."), Route::Cancel);
        assert_eq!(r("Computer, okay."), Route::Empty);
        // "page up/down" scroll Tern's pane, as before.
        assert_eq!(r("Computer, page up."), Route::Terminal(TernCommand::Scroll(Scroll::PageUp)));
        assert_eq!(r("Computer, page down."), Route::Terminal(TernCommand::Scroll(Scroll::PageDown)));
        assert_eq!(r("Computer, scroll down 5."), Route::Terminal(TernCommand::Scroll(Scroll::Lines(-5))));
        // "terminal press/type" still send keys and text to a shell tab.
        assert_eq!(r("Computer, terminal press control c."), Route::Terminal(TernCommand::Press(vec!["ctrl+c".into()])));
        assert_eq!(r("Computer, terminal type hello."), Route::Terminal(TernCommand::Type("hello".into())));
        // The text box phrases win over "type …" and "in …, …".
        assert_eq!(r("Computer, type hello in the text box."), Route::Omp(OmpCommand::TextBox(TextBox::Set("hello".into()))));
        assert_eq!(r("Computer, in the text box: hello."), Route::Omp(OmpCommand::TextBox(TextBox::Set("hello.".into()))));
        // Panes and tabs keep their words.
        assert_eq!(r("Computer, pane down."), Route::TernOp(TernOp::FocusPane(Direction::Down)));
        assert_eq!(r("Computer, next tab."), Route::TernOp(TernOp::Tab(TabTo::Next)));
        // An ordinal is the interpreter's (it reads the screen first), as are longer sentences.
        for said in [
            "Computer, choose the second option.",
            "Computer, pick the third one.",
            "Computer, up 51.",
            "Computer, go up to the top of the file.",
            "Computer, open the PR in the browser.",
            "Computer, type the text box component.",
        ] {
            assert!(matches!(r(said), Route::Prompt(_)), "{said}: {:?}", r(said));
        }
        // An open ask still takes "pick X" as its answer (the listener tries it first).
        let pending = ask_pending(&["Postgres", "SQLite"], false);
        assert_eq!(parse_answer("pick SQLite", &pending), picked(&["SQLite"]));
    }

    #[test]
    fn settings_window_phrases() {
        let r = |s: &str| route(s, "computer");
        let open = |s| Route::App(AppCommand::OpenSettings(s));
        assert_eq!(r("Computer, open settings."), open(None));
        assert_eq!(r("Computer, show the settings window."), open(None));
        assert_eq!(r("Computer, open settings at the wake word."), open(Some(SettingsSection::WakeWord)));
        assert_eq!(r("Computer, open settings at microphone."), open(Some(SettingsSection::Microphone)));
        assert_eq!(r("Computer, show settings at push-to-talk."), open(Some(SettingsSection::PushToTalk)));
        assert_eq!(r("Computer, open settings at omp."), open(Some(SettingsSection::Omp)));
        assert_eq!(r("Computer, open settings at the interpreter."), open(Some(SettingsSection::Interpreter)));
        assert_eq!(r("Computer, open settings at my phrases."), open(Some(SettingsSection::Phrases)));
        assert_eq!(r("Computer, open settings at Tern."), open(Some(SettingsSection::Tern)));
        assert_eq!(r("Computer, open settings at app."), open(Some(SettingsSection::App)));
        assert_eq!(r("Computer, open settings at recent."), open(Some(SettingsSection::Recent)));
        assert_eq!(r("Computer, close settings."), Route::App(AppCommand::CloseSettings));
        assert_eq!(r("Computer, close the settings window please."), Route::App(AppCommand::CloseSettings));
        assert!(matches!(r("Computer, open settings at the attic."), Route::Prompt(_)));
        assert!(matches!(r("Computer, open the settings file in the editor."), Route::Prompt(_)));
    }
}

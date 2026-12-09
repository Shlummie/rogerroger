//! The tray app's engine: loads the models on its own thread, listens on the microphone and
//! reports what it is doing as an [`AppState`] plus short lines, and writes both to
//! the app log ([`applog`]). Also the model loading shared with `roger listen`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::asr::Transcriber;
use crate::capture::{CaptureInfo, Reopen, capitalized, short_name};
use crate::commands::Commands;
use crate::interpreter::{self, Interpreter};
use crate::kws::{Spotter, WakeWord};
use crate::pipeline::{self, Event, Listener, Memory};
use crate::settings::{PttMode, SettingChange, Settings, SettingsEdit, SettingsSection};
use crate::source::Source;
use crate::vad::Endpointer;
use crate::{applog, history, learned, ort, paths, speech, stt, tones};

/// How long to wait before opening the microphone again after it failed.
const RETRY: Duration = Duration::from_secs(5);
/// How long [`Service::stop`] waits for the engine thread.
const STOP_WAIT: Duration = Duration::from_secs(1);
/// History day files older than this are deleted when a service starts.
const HISTORY_DAYS: u32 = 30;

/// The listener's memory (the voice target, runs started by voice), one for the whole process:
/// every service passes it on, so a restart after a Settings save keeps it.
static MEMORY: LazyLock<Arc<Mutex<Memory>>> = LazyLock::new(Arc::default);

/// "go to sleep" (only "wake up" acts), one for the whole process: a restart after a Settings save
/// keeps it.
static ASLEEP: LazyLock<Arc<AtomicBool>> = LazyLock::new(Arc::default);

/// The chosen microphone whose fallback was said aloud (`(selector, name)`), one for the whole
/// process: a restart after a Settings save doesn't say it again (see [`mic_speech`]).
static MIC_SAID: Mutex<Option<(String, String)>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "camelCase")]
pub enum AppState {
    Loading,
    Listening,
    Capturing,
    Transcribing,
    Muted,
    /// "go to sleep": listening for the wake word, but only "wake up" acts.
    Asleep,
    NeedsSetup(String),
    Error(String),
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ServiceEvent {
    State { state: AppState },
    Line { text: String },
    /// The microphone in use changed: `fallback` is the note shown while the chosen microphone
    /// isn't connected ("Studio USB Mic isn't connected: using Gaming Headset"), else
    /// `None`.
    Microphone { fallback: Option<String> },
    /// A setting was changed by voice and is already in effect: the app saves it, without a
    /// restart.
    Setting { change: SettingChange },
    /// Any settings edit by voice, made against `old` (the value at its path then): the app
    /// writes it unless that value changed meanwhile, and when `restart` restarts the service
    /// once the utterance is over (its live part is already in effect).
    Edited { edit: SettingsEdit, old: serde_json::Value, restart: bool },
    /// "open settings" (`open`, with the `section` to scroll into view) or "close settings":
    /// the app opens its settings window without taking the keyboard, or destroys it.
    Window { open: bool, section: Option<SettingsSection> },
}

/// The three models the listener needs. `transcriber` is Parakeet for the wake check and as the
/// fallback, with commands going to `stt.model` ([`stt::Commands`]).
pub struct Models {
    pub spotter: Spotter,
    pub endpointer: Endpointer,
    pub transcriber: stt::Commands,
}

/// Model files missing from [`paths::models_dir`] (names as in `paths`).
pub fn missing_models() -> Vec<&'static str> {
    let models = paths::models_dir();
    [
        (models.join(paths::KWS_MODEL).is_dir(), paths::KWS_MODEL),
        (models.join(paths::ASR_MODEL).is_dir(), paths::ASR_MODEL),
        (models.join(paths::VAD_MODEL).is_file(), paths::VAD_MODEL),
    ]
    .into_iter()
    .filter(|(present, _)| !present)
    .map(|(_, name)| name)
    .collect()
}

/// The enabled wake words.
pub fn wake_words(settings: &Settings) -> Vec<WakeWord> {
    settings
        .wake_words
        .iter()
        .filter(|w| w.enabled)
        .map(|w| WakeWord { phrase: w.phrase.clone(), sensitivity: w.sensitivity })
        .collect()
}

/// Loads the wake word, VAD and speech-to-text models (the last one takes seconds).
pub fn load_models(settings: &Settings, words: &[WakeWord]) -> Result<Models> {
    let models = paths::models_dir();
    let provider = ort::provider()?;
    let spotter = Spotter::new(
        &models.join(paths::KWS_MODEL),
        &models.join(paths::KWS_MODEL_GIGASPEECH),
        words,
        &provider,
    )?;
    let l = &settings.listening;
    let endpointer = Endpointer::new(
        &models.join(paths::VAD_MODEL),
        &provider,
        l.silence_ms,
        l.no_speech_timeout_ms,
        l.max_utterance_s * 1000,
    )?;
    let threads = i32::try_from(settings.stt.threads).context("stt.threads")?;
    let parakeet =
        Transcriber::new(&models.join(paths::ASR_MODEL), threads, &settings.stt.hotwords, &provider)?;
    Ok(Models { spotter, endpointer, transcriber: stt::Commands::new(Box::new(parakeet)) })
}

/// The whole process, including ONNX Runtime's threads, below normal priority (hard rule 3).
pub fn below_normal_priority() -> Result<()> {
    use windows::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
    };
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
    unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) }
        .context("setting below-normal priority")
}

/// The state after an utterance's event; `None` if the event doesn't change it.
fn state_after(e: &Event, muted: bool, asleep: bool) -> Option<AppState> {
    Some(match e {
        Event::Wake { .. } | Event::PushToTalk | Event::FollowUp { .. } | Event::Confirming { .. } => {
            AppState::Capturing
        }
        Event::Transcribing => AppState::Transcribing,
        Event::Warning { .. }
        | Event::RunDone { .. }
        | Event::Question { .. }
        | Event::SettingChanged { .. }
        | Event::SettingsEdited { .. }
        | Event::SettingsWindow { .. } => return None,
        _ if muted => AppState::Muted,
        _ if asleep => AppState::Asleep,
        _ => AppState::Listening,
    })
}

/// The push-to-talk flag after a key press (`pressed`) or release, when it was `active`.
fn ptt_after(mode: PttMode, pressed: bool, active: bool) -> bool {
    match mode {
        PttMode::Hold => pressed,
        PttMode::Toggle if pressed => !active,
        PttMode::Toggle => active,
    }
}

struct Shared {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    asleep: Arc<AtomicBool>,
    ptt: Arc<AtomicBool>,
    /// The listener's [`pipeline::Config::busy`].
    busy: Arc<AtomicBool>,
    /// The listener's [`pipeline::Config::pending`]: settings saved by the app.
    pending: Arc<Mutex<Option<Settings>>>,
    ptt_mode: PttMode,
    state: Mutex<AppState>,
    on_event: Box<dyn Fn(ServiceEvent) + Send + Sync>,
    /// The fallback note last reported ([`ServiceEvent::Microphone`]).
    mic_note: Mutex<Option<String>>,
    /// Whether the engine thread has ended; with `cv`, wakes the retry wait and `stop`.
    finished: Mutex<bool>,
    cv: Condvar,
}

impl Shared {
    /// Reports `Loading` at once: a restarted service must not keep showing the old one's state.
    fn new(ptt_mode: PttMode, on_event: Box<dyn Fn(ServiceEvent) + Send + Sync>) -> Arc<Shared> {
        let shared = Arc::new(Shared {
            stop: Arc::default(),
            muted: Arc::default(),
            asleep: Arc::clone(&ASLEEP),
            ptt: Arc::default(),
            busy: Arc::default(),
            pending: Arc::default(),
            ptt_mode,
            state: Mutex::new(AppState::Loading),
            on_event,
            mic_note: Mutex::new(None),
            finished: Mutex::new(false),
            cv: Condvar::new(),
        });
        (shared.on_event)(ServiceEvent::State { state: AppState::Loading });
        shared
    }

    /// Ignored once stopping: a late event from an old engine thread must not overwrite the
    /// state of the service that replaced it. Logged.
    fn set_state(&self, state: AppState) {
        if self.stopping() {
            return;
        }
        {
            let mut current = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if *current == state {
                return;
            }
            *current = state.clone();
        }
        applog::write(&state_text(&state));
        (self.on_event)(ServiceEvent::State { state });
    }

    /// The service's own line (never one that quotes speech): logged and shown. Ignored once
    /// stopping, like `set_state`.
    fn line(&self, text: String) {
        if !self.stopping() {
            applog::write(&text);
            (self.on_event)(ServiceEvent::Line { text });
        }
    }

    /// A line that may quote speech (an utterance's event): shown, not logged.
    fn show(&self, text: String) {
        if !self.stopping() {
            (self.on_event)(ServiceEvent::Line { text });
        }
    }

    /// A setting changed by voice, for the app to save. Ignored once stopping, like `set_state`.
    fn setting(&self, change: SettingChange) {
        if !self.stopping() {
            (self.on_event)(ServiceEvent::Setting { change });
        }
    }

    /// A settings edit by voice, for the app to write. Ignored once stopping, like `set_state`.
    fn edited(&self, edit: SettingsEdit, old: serde_json::Value, restart: bool) {
        if !self.stopping() {
            (self.on_event)(ServiceEvent::Edited { edit, old, restart });
        }
    }

    /// The settings window asked for by voice. Ignored once stopping, like `set_state`.
    fn window(&self, open: bool, section: Option<SettingsSection>) {
        if !self.stopping() {
            (self.on_event)(ServiceEvent::Window { open, section });
        }
    }

    /// Reports the fallback note when it changes. Ignored once stopping.
    fn mic(&self, note: Option<String>) {
        if self.stopping() {
            return;
        }
        {
            let mut current = self.mic_note.lock().unwrap_or_else(|e| e.into_inner());
            if *current == note {
                return;
            }
            current.clone_from(&note);
        }
        (self.on_event)(ServiceEvent::Microphone { fallback: note });
    }

    /// The `Error` state, with no microphone note (nothing listens). A toggle-mode push-to-talk
    /// press is dropped: it must not start a capture minutes later, when the microphone is back.
    fn fail(&self, message: String) {
        self.ptt.store(false, Ordering::Relaxed);
        self.mic(None);
        self.set_state(AppState::Error(message));
    }

    fn idle_state(&self) -> AppState {
        if self.muted.load(Ordering::Relaxed) {
            AppState::Muted
        } else if self.asleep.load(Ordering::Relaxed) {
            AppState::Asleep
        } else {
            AppState::Listening
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Waits `d`, or less if `stop` is called. Returns false when stopping.
    fn wait(&self, d: Duration) -> bool {
        let guard = self.finished.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.cv.wait_timeout_while(guard, d, |_| !self.stopping());
        !self.stopping()
    }
}

/// Marks the engine thread finished, even if it panics.
struct Finish(Arc<Shared>);

impl Drop for Finish {
    fn drop(&mut self) {
        *self.0.finished.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.cv.notify_all();
    }
}

pub struct Service {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Service {
    /// Starts the engine thread and returns at once. Problems arrive as `NeedsSetup` or `Error`
    /// states. `commands`: the app's one set of the interpreter's commands, which outlives every
    /// service (a restart keeps them running and announced).
    pub fn start(settings: Settings, commands: Arc<Commands>, on_event: Box<dyn Fn(ServiceEvent) + Send + Sync>) -> Service {
        applog::write(&format!("service start (microphone {:?})", settings.audio.input_device));
        let shared = Shared::new(settings.hotkeys.push_to_talk_mode, on_event);
        let s = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("rogerroger-engine".into())
            .spawn(move || {
                let finish = Finish(s);
                engine(settings, commands, &finish.0);
            });
        let thread = match spawned {
            Ok(t) => Some(t),
            Err(e) => {
                shared.fail(format!("couldn't start the engine thread: {e}"));
                None
            }
        };
        Service { shared, thread }
    }

    /// While muted the microphone stays open but nothing it hears is used, and whatever is
    /// being read aloud stops.
    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
        if muted {
            speech::stop();
        }
        match (muted, self.state()) {
            (true, AppState::Listening | AppState::Asleep) => self.shared.set_state(AppState::Muted),
            (false, AppState::Muted) => self.shared.set_state(self.shared.idle_state()),
            _ => {}
        }
    }

    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }

    /// The push-to-talk key was pressed or released. Hold: talking while it is down. Toggle: each
    /// press starts or ends talking; releases do nothing.
    pub fn hotkey(&self, pressed: bool) {
        let ptt = &self.shared.ptt;
        ptt.store(ptt_after(self.shared.ptt_mode, pressed, ptt.load(Ordering::Relaxed)), Ordering::Relaxed);
    }

    /// Start/Stop talking in the tray: like a toggle-mode press, whatever the key's mode. During
    /// a wake word capture it ends the capture.
    pub fn talk(&self) {
        self.shared.ptt.fetch_xor(true, Ordering::Relaxed);
    }

    pub fn state(&self) -> AppState {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether the listener is handling an utterance now (from the wake word or push-to-talk
    /// press until its last action, an interpreter turn included): no restart then.
    pub fn busy(&self) -> bool {
        self.shared.busy.load(Ordering::SeqCst)
    }

    /// Settings the app saved whose change needs no listener restart
    /// ([`crate::settings::Effect::restart`] false): the listener takes them between utterances
    /// (never during one) and puts them into effect as an edit by voice is, the interpreter
    /// started again for a new model, thinking level or commands setting. While the models
    /// still load, the listener takes them as it starts.
    pub fn apply_settings(&self, settings: Settings) {
        *self.shared.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(settings);
    }

    /// Stops listening. Returns within about a second; a thread still busy (loading a model)
    /// then ends on its own.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let Some(thread) = self.thread.take() else { return };
        applog::write("service stop");
        {
            // Set under the lock so the retry wait can't miss the notification.
            let _guard = self.shared.finished.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.stop.store(true, Ordering::Relaxed);
        }
        self.shared.cv.notify_all();
        // Nothing keeps talking after the service is gone.
        speech::stop();
        let guard = self.shared.finished.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .shared
            .cv
            .wait_timeout_while(guard, STOP_WAIT, |finished| !*finished)
            .unwrap_or_else(|e| e.into_inner());
        if *guard {
            drop(guard);
            let _ = thread.join();
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The interpreter, started in the background as `options` say (the `interpreter` settings);
/// how its start went is a service line.
fn start_interpreter(shared: &Arc<Shared>, options: &interpreter::Options) -> Interpreter {
    let s = Arc::clone(shared);
    Interpreter::spawn(options.clone(), move |started| {
        s.line(match started {
            Ok(model) => format!("Interpreter: {model}"),
            Err(e) => format!("warning: no interpreter ({e}); free speech goes to the voice target as a prompt"),
        });
    })
}

/// The engine thread: setup checks, model loading (the interpreter starts alongside), then the
/// listener on the microphone (the Windows default while the chosen one isn't connected),
/// reopened every 5 s while it fails, and at once when the Windows default microphone changes,
/// the chosen one is back, or the one in use vanishes.
fn engine(settings: Settings, commands: Arc<Commands>, shared: &Arc<Shared>) {
    if let Err(e) = below_normal_priority() {
        shared.line(format!("warning: {e:#}"));
    }
    if let Err(e) = history::prune(HISTORY_DAYS) {
        shared.line(format!("warning: couldn't delete old history: {e:#}"));
    }
    if let Err(e) = settings.validate() {
        return shared.fail(format!("Settings: {e:#}"));
    }
    tones::set_enabled(settings.feedback.tones);
    speech::set_enabled(settings.feedback.speech);
    speech::set_rate(settings.feedback.speech_rate);
    if !missing_models().is_empty() {
        let dir = paths::models_dir();
        return shared.set_state(AppState::NeedsSetup(format!("Models missing in {}", dir.display())));
    }
    let words = wake_words(&settings);
    if words.is_empty() {
        return shared.set_state(AppState::NeedsSetup("Pick a wake word in Settings".into()));
    }
    // Started first, so it is ready about when the models are.
    let options = interpreter::Options::from(&settings.interpreter);
    let interpreter = settings.interpreter.enabled.then(|| start_interpreter(shared, &options));
    shared.set_state(AppState::Loading);
    let loading = Instant::now();
    let models = match load_models(&settings, &words) {
        Ok(m) => m,
        Err(e) => return shared.fail(format!("{e:#}")),
    };
    applog::write(&format!("models loaded in {:.1} s", loading.elapsed().as_secs_f64()));
    if shared.stopping() {
        return;
    }
    let mut cfg = pipeline::Config::from_settings(&settings);
    cfg.stop = shared.stop.clone();
    cfg.muted = shared.muted.clone();
    cfg.ptt = shared.ptt.clone();
    cfg.asleep = shared.asleep.clone();
    cfg.busy = shared.busy.clone();
    cfg.pending = shared.pending.clone();
    cfg.memory = Arc::clone(&MEMORY);
    cfg.learned = learned::shared();
    cfg.app_window = true;
    let watch = cfg.watches();
    let mut listener = Listener::new(
        cfg,
        Box::new(models.spotter),
        Box::new(models.endpointer),
        Box::new(models.transcriber),
        Box::new(pipeline::System::new(watch, commands)),
    );
    if let Some(interpreter) = interpreter {
        listener = listener.with_interpreter(Box::new(interpreter));
    }
    // "turn on the interpreter" starts one the same way, and so does a new model by voice.
    let s = Arc::clone(shared);
    listener = listener.with_interpreter_factory(Box::new(move |options| Box::new(start_interpreter(&s, options))));
    let phrases: Vec<String> = words.iter().map(|w| format!("\"{}\"", w.phrase)).collect();
    let mut on = |e: Event| {
        let (muted, asleep) = (shared.muted.load(Ordering::Relaxed), shared.asleep.load(Ordering::Relaxed));
        if let Some(state) = state_after(&e, muted, asleep) {
            shared.set_state(state);
        }
        applog::write(&log_text(&e));
        if let Some(text) = e.line() {
            shared.show(text);
        }
        match e {
            Event::SettingChanged { change } => shared.setting(change),
            Event::SettingsEdited { edit, old, restart } => shared.edited(edit, old, restart),
            Event::SettingsWindow { open, section } => shared.window(open, section),
            _ => {}
        }
    };
    let device = &settings.audio.input_device;
    loop {
        match Source::microphone(device) {
            Ok(mut source) => {
                let opened = Instant::now();
                let info = source.capture_info().cloned();
                if let Some(info) = &info {
                    log_open(info);
                    shared.mic(info.fallback_note());
                    let said = mic_speech(device, info, &mut MIC_SAID.lock().unwrap_or_else(|e| e.into_inner()));
                    if let Some(text) = said {
                        speech::speak(&text);
                    }
                }
                shared.line(format!("Listening for {} on {}", phrases.join(" or "), source.describe()));
                shared.set_state(shared.idle_state());
                match listener.run(&mut source, &mut on) {
                    Ok(()) => return,
                    Err(e) => match reopen_reason(&e) {
                        // A device that vanishes again right after opening waits like a failure.
                        Some(why) if why != Reopen::DeviceLost || opened.elapsed() >= RETRY => {
                            shared.line(reopen_line(why, info.as_ref()));
                            continue;
                        }
                        _ => shared.fail(format!("{e:#}")),
                    },
                }
            }
            Err(e) => shared.fail(format!("{e:#}")),
        }
        if !shared.wait(RETRY) {
            return;
        }
    }
}

/// Why the listener's microphone stream ended on its own, if it did: then it is opened again at
/// once, with no error state or wait.
fn reopen_reason(e: &anyhow::Error) -> Option<Reopen> {
    e.chain().find_map(|c| c.downcast_ref::<Reopen>().copied())
}

/// The line shown when the stream on `info` ended for `why` and is opened again.
fn reopen_line(why: Reopen, info: Option<&CaptureInfo>) -> String {
    let name = info.map_or("The microphone", |i| short_name(&i.device_name));
    match (why, info.and_then(|i| i.fallback.as_deref())) {
        (Reopen::DefaultChanged, _) => "The Windows default microphone changed: switching to it".into(),
        (Reopen::ChosenBack, Some(chosen)) => format!("{} is connected again: switching to it", capitalized(chosen)),
        (Reopen::ChosenBack, None) => "The chosen microphone is connected again: switching to it".into(),
        (Reopen::DeviceLost, _) => format!("{name} was disconnected: opening the microphone again"),
    }
}

/// Logs which microphone opened and how (no audio, no speech).
fn log_open(info: &CaptureInfo) {
    applog::write(&format!(
        "microphone open: {} ({}); conversion: {}",
        info.device_name, info.device_id, info.conversion
    ));
    if let Some(note) = info.fallback_note() {
        applog::write(&format!("microphone fallback: {note}"));
    }
    for note in &info.notes {
        applog::write(&format!("microphone warning: {note}"));
    }
}

/// What to say aloud after a microphone opened for `selector`: a fallback once ("Studio USB
/// Mic isn't connected. Using Gaming Headset."), and once the chosen one is open again after
/// that, "Studio USB Mic is connected again." `said` is the chosen microphone whose fallback
/// was said, as `(selector, name)`; it outlives the service so a Settings save doesn't repeat it.
fn mic_speech(selector: &str, info: &CaptureInfo, said: &mut Option<(String, String)>) -> Option<String> {
    match &info.fallback {
        Some(chosen) => {
            let key = (selector.to_string(), chosen.clone());
            if said.as_ref() == Some(&key) {
                return None;
            }
            *said = Some(key);
            Some(format!("{} isn't connected. Using {}.", capitalized(chosen), short_name(&info.device_name)))
        }
        None => match said.take() {
            Some((s, chosen)) if s == selector => Some(format!("{} is connected again.", capitalized(&chosen))),
            _ => None,
        },
    }
}

/// A state change as logged.
fn state_text(state: &AppState) -> String {
    match state {
        AppState::NeedsSetup(why) => format!("state: needs setup: {why}"),
        AppState::Error(why) => format!("state: error: {why}"),
        other => format!("state: {other:?}").to_lowercase(),
    }
}

/// What the log keeps of an utterance's event: what happened, the wake phrase, targets, timings
/// and the app's own error words; never what was said, sent, answered, asked or read aloud
/// (transcripts, prompts, replies and spoken text stay in the history).
fn log_text(e: &Event) -> String {
    match e {
        Event::Wake { phrase, wake_check_ms: Some(ms) } => format!("wake word \"{phrase}\" (wake check {ms} ms)"),
        Event::Wake { phrase, wake_check_ms: None } => format!("wake word \"{phrase}\""),
        Event::PushToTalk => "push-to-talk".into(),
        Event::WakeRejected { phrase, .. } => format!("wake word \"{phrase}\" not confirmed"),
        Event::Transcribing => "transcribing".into(),
        Event::NoSpeech => "nothing heard".into(),
        Event::Cancelled { .. } => "cancelled".into(),
        Event::Empty { .. } => "nothing to send".into(),
        Event::NoTarget { .. } => "no omp session with the voice bridge".into(),
        Event::Delivered { target, outcome, latency, .. } => {
            let ms = serde_json::to_string(latency).unwrap_or_default();
            format!("delivered to {target}: {outcome:?}, latency ms {ms}")
        }
        Event::Stopped { target } => format!("stopped the run in {target}"),
        Event::Switched { target } => format!("voice target: {target}"),
        Event::Confirming { .. } => "asking for yes or no".into(),
        Event::Declined { .. } => "not confirmed".into(),
        Event::Terminal { block, .. } => format!("terminal command in {block}"),
        Event::Answered { target, .. } => format!("answered a dialog in {target}"),
        Event::Denied { target, .. } => format!("denied approvals in {target}"),
        Event::Interpreted { ignored: true, .. } => "interpreter: ignored".into(),
        Event::Interpreted { .. } => "interpreter: done".into(),
        Event::Learned { .. } => "learned a shortcut".into(),
        Event::Shortcut { .. } => "used a learned shortcut".into(),
        Event::Forgot { .. } => "forgot a learned shortcut".into(),
        Event::RunDone { target } => format!("{target}: run finished"),
        Event::Question { target, .. } => format!("{target} asks a question"),
        Event::Notice { .. } => "notice (spoken)".into(),
        Event::Error { target: Some(t), message } => format!("error ({t}): {message}"),
        Event::Error { target: None, message } => format!("error: {message}"),
        Event::Warning { message } => format!("warning: {message}"),
        Event::Sleep { asleep: true } => "asleep".into(),
        Event::Sleep { asleep: false } => "awake".into(),
        Event::SettingChanged { change } => format!("setting changed by voice: {} = {}", change.field(), change.value()),
        // The path only: a value may be words the user said (a phrase, a hotword).
        Event::SettingsEdited { edit, restart, .. } => {
            let op = format!("{:?}", edit.op).to_lowercase();
            format!("settings edited by voice: {op} {}{}", edit.path, if *restart { " (restart)" } else { "" })
        }
        Event::SettingsWindow { open: true, .. } => "settings window opened by voice".into(),
        Event::SettingsWindow { open: false, .. } => "settings window closed by voice".into(),
        // An event added later is logged by its kind only, until it is listed above.
        #[allow(unreachable_patterns)]
        other => format!("{other:?}").split([' ', '{', '(']).next().unwrap_or_default().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Latency;
    use crate::pipeline::Outcome;

    #[test]
    fn states_follow_the_utterance() {
        let wake = Event::Wake { phrase: "hey jarvis".into(), wake_check_ms: None };
        assert_eq!(state_after(&wake, false, false), Some(AppState::Capturing));
        assert_eq!(state_after(&Event::Transcribing, false, false), Some(AppState::Transcribing));
        let confirming = Event::Confirming { question: "Run ls?".into() };
        assert_eq!(state_after(&confirming, false, false), Some(AppState::Capturing));
        let delivered = Event::Delivered {
            target: "proj".into(),
            text: "run it".into(),
            outcome: Outcome::Now,
            latency: Latency::default(),
        };
        assert_eq!(state_after(&delivered, false, false), Some(AppState::Listening));
        assert_eq!(state_after(&delivered, true, false), Some(AppState::Muted));
        assert_eq!(state_after(&Event::NoSpeech, false, false), Some(AppState::Listening));
        assert_eq!(state_after(&Event::RunDone { target: "proj".into() }, false, false), None);
        assert_eq!(state_after(&Event::Warning { message: "x".into() }, false, false), None);
        assert_eq!(state_after(&Event::PushToTalk, true, false), Some(AppState::Capturing));
        assert_eq!(state_after(&Event::FollowUp { target: "proj".into() }, false, false), Some(AppState::Capturing));
        // Asleep: the tray shows it between utterances; muted wins.
        assert_eq!(state_after(&Event::Sleep { asleep: true }, false, true), Some(AppState::Asleep));
        assert_eq!(state_after(&Event::NoSpeech, false, true), Some(AppState::Asleep));
        assert_eq!(state_after(&wake, false, true), Some(AppState::Capturing));
        assert_eq!(state_after(&Event::Sleep { asleep: false }, false, false), Some(AppState::Listening));
        assert_eq!(state_after(&Event::NoSpeech, true, true), Some(AppState::Muted));
        let saved = Event::SettingChanged { change: SettingChange::Tones(false) };
        assert_eq!(state_after(&saved, false, false), None);
    }

    #[test]
    fn a_voice_setting_reaches_the_app_to_be_saved() {
        let (shared, seen) = shared();
        shared.setting(SettingChange::SpeechRate(1.25));
        let json = serde_json::to_value(seen.lock().unwrap().last().unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({ "kind": "setting", "change": { "name": "speechRate", "value": 1.25 } }));
        assert_eq!(serde_json::to_value(AppState::Asleep).unwrap(), serde_json::json!({ "kind": "asleep" }));
        assert_eq!(
            log_text(&Event::SettingChanged { change: SettingChange::Tones(false) }),
            "setting changed by voice: feedback.tones = false"
        );
        // A replaced service's late change isn't reported.
        shared.stop.store(true, Ordering::Relaxed);
        let before = seen.lock().unwrap().len();
        shared.setting(SettingChange::Tones(true));
        assert_eq!(seen.lock().unwrap().len(), before);
    }

    #[test]
    fn push_to_talk_hold_and_toggle() {
        assert!(ptt_after(PttMode::Hold, true, false));
        assert!(!ptt_after(PttMode::Hold, false, true));
        // The listener cleared it (max length) while the key is still down.
        assert!(!ptt_after(PttMode::Hold, false, false));
        assert!(ptt_after(PttMode::Toggle, true, false));
        assert!(!ptt_after(PttMode::Toggle, true, true));
        assert!(ptt_after(PttMode::Toggle, false, true));
        assert!(!ptt_after(PttMode::Toggle, false, false));
    }

    #[test]
    fn json_shapes() {
        let state = serde_json::to_value(ServiceEvent::State { state: AppState::NeedsSetup("x".into()) }).unwrap();
        assert_eq!(state, serde_json::json!({"kind": "state", "state": {"kind": "needsSetup", "detail": "x"}}));
        let line = serde_json::to_value(ServiceEvent::Line { text: "hi".into() }).unwrap();
        assert_eq!(line, serde_json::json!({"kind": "line", "text": "hi"}));
        let mic = serde_json::to_value(ServiceEvent::Microphone { fallback: Some("x".into()) }).unwrap();
        assert_eq!(mic, serde_json::json!({"kind": "microphone", "fallback": "x"}));
        let idle = serde_json::to_value(AppState::Listening).unwrap();
        assert_eq!(idle, serde_json::json!({"kind": "listening"}));
        let window = serde_json::to_value(ServiceEvent::Window { open: true, section: Some(SettingsSection::PushToTalk) }).unwrap();
        assert_eq!(window, serde_json::json!({"kind": "window", "open": true, "section": "pushToTalk"}));
        let closed = serde_json::to_value(ServiceEvent::Window { open: false, section: None }).unwrap();
        assert_eq!(closed, serde_json::json!({"kind": "window", "open": false, "section": null}));
    }

    #[test]
    fn the_settings_window_event_reaches_the_app_and_the_log() {
        let (shared, seen) = shared();
        shared.window(true, Some(SettingsSection::Tern));
        assert!(matches!(seen.lock().unwrap().last(), Some(ServiceEvent::Window { open: true, section: Some(SettingsSection::Tern) })));
        let e = Event::SettingsWindow { open: false, section: None };
        assert_eq!(state_after(&e, false, false), None);
        assert_eq!(log_text(&e), "settings window closed by voice");
        // A replaced service's late request isn't reported.
        shared.stop.store(true, Ordering::Relaxed);
        shared.window(false, None);
        assert!(matches!(seen.lock().unwrap().last(), Some(ServiceEvent::Window { open: true, .. })));
    }

    /// A `Shared` whose events are collected.
    fn shared() -> (Arc<Shared>, Arc<Mutex<Vec<ServiceEvent>>>) {
        let seen: Arc<Mutex<Vec<ServiceEvent>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let shared = Shared::new(PttMode::Toggle, Box::new(move |e| sink.lock().unwrap().push(e)));
        (shared, seen)
    }

    #[test]
    fn a_new_service_reports_loading_at_once_and_an_old_one_goes_quiet() {
        let (shared, seen) = shared();
        assert!(matches!(&seen.lock().unwrap()[..], [ServiceEvent::State { state: AppState::Loading }]));
        shared.set_state(AppState::Listening);
        shared.line("hi".into());
        assert_eq!(seen.lock().unwrap().len(), 3);
        // Stopped (replaced by a new service): late events from its engine thread are dropped.
        shared.stop.store(true, Ordering::Relaxed);
        shared.set_state(AppState::Error("late".into()));
        shared.line("late".into());
        assert_eq!(*shared.state.lock().unwrap(), AppState::Listening);
        shared.mic(Some("late".into()));
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn the_fallback_note_is_reported_when_it_changes() {
        let (shared, seen) = shared();
        let note = || Some("Studio USB Mic isn't connected: using Gaming Headset".to_string());
        shared.mic(None);
        shared.mic(note());
        shared.mic(note());
        shared.mic(None);
        let mics: Vec<Option<String>> = seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ServiceEvent::Microphone { fallback } => Some(fallback.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(mics, [note(), None]);
    }

    #[test]
    fn an_error_drops_a_pending_push_to_talk_press() {
        let (shared, seen) = shared();
        shared.ptt.store(true, Ordering::Relaxed);
        shared.fail("mic in use".into());
        assert!(!shared.ptt.load(Ordering::Relaxed));
        assert!(matches!(seen.lock().unwrap().last(), Some(ServiceEvent::State { state: AppState::Error(m) }) if m == "mic in use"));
    }

    #[test]
    fn the_mic_reopens_at_once_only_for_a_reopen_reason() {
        let wrapped = anyhow::Error::new(Reopen::ChosenBack).context("reading the microphone");
        assert_eq!(reopen_reason(&wrapped), Some(Reopen::ChosenBack));
        assert_eq!(reopen_reason(&anyhow::Error::new(Reopen::DefaultChanged)), Some(Reopen::DefaultChanged));
        assert_eq!(reopen_reason(&anyhow::anyhow!("the microphone is in use by another app")), None);
    }

    fn info(name: &str, fallback: Option<&str>) -> CaptureInfo {
        CaptureInfo {
            device_id: "{id}".into(),
            device_name: name.into(),
            conversion: String::new(),
            notes: Vec::new(),
            fallback: fallback.map(String::from),
        }
    }

    #[test]
    fn reopen_lines_say_what_changed() {
        let on_fallback = info("Microphone (Gaming Headset)", Some("Studio USB Mic"));
        assert_eq!(
            reopen_line(Reopen::ChosenBack, Some(&on_fallback)),
            "Studio USB Mic is connected again: switching to it"
        );
        assert_eq!(
            reopen_line(Reopen::DefaultChanged, Some(&on_fallback)),
            "The Windows default microphone changed: switching to it"
        );
        let studio = info("Mic/Inst (Studio USB Mic)", None);
        assert_eq!(
            reopen_line(Reopen::DeviceLost, Some(&studio)),
            "Studio USB Mic was disconnected: opening the microphone again"
        );
    }

    #[test]
    fn the_fallback_is_said_once_and_its_end_once() {
        let studio = "{studio}";
        let headset = info("Microphone (Gaming Headset)", Some("Studio USB Mic"));
        let realtek = info("Microphone (Realtek(R) Audio)", Some("Studio USB Mic"));
        let back = info("Mic/Inst (Studio USB Mic)", None);
        let mut said = None;
        assert_eq!(
            mic_speech(studio, &headset, &mut said).as_deref(),
            Some("Studio USB Mic isn't connected. Using Gaming Headset.")
        );
        // Reopened on the fallback (default changed, Settings saved): not again.
        assert_eq!(mic_speech(studio, &headset, &mut said), None);
        assert_eq!(mic_speech(studio, &realtek, &mut said), None);
        assert_eq!(mic_speech(studio, &back, &mut said).as_deref(), Some("Studio USB Mic is connected again."));
        assert_eq!(mic_speech(studio, &back, &mut said), None);
        // Gone again: said again.
        assert!(mic_speech(studio, &headset, &mut said).is_some());
        // Settings now pick another microphone: nothing is "back".
        assert_eq!(mic_speech("default", &info("Microphone (Gaming Headset)", None), &mut said), None);
        assert_eq!(said, None);
    }

    #[test]
    fn the_log_keeps_transcripts_prompts_replies_and_spoken_text_out() {
        const S: &str = "SECRET words";
        let s = || S.to_string();
        let speech = [
            Event::WakeRejected { phrase: "computer".into(), heard: s() },
            Event::Empty { transcript: s() },
            Event::Delivered { target: "proj".into(), text: s(), outcome: Outcome::Now, latency: Latency::default() },
            Event::Confirming { question: s() },
            Event::Declined { action: s() },
            Event::Terminal { block: "b1".into(), action: s() },
            Event::Answered { target: "proj".into(), text: s() },
            Event::Denied { target: "proj".into(), reason: s() },
            Event::Interpreted { said: s(), reply: s(), ignored: false },
            Event::Interpreted { said: s(), reply: s(), ignored: true },
            Event::Learned { said: s(), action: s() },
            Event::Shortcut { said: s(), action: s() },
            Event::Forgot { said: s() },
            Event::Question { target: "proj".into(), text: s() },
            Event::Notice { text: s() },
        ];
        for e in &speech {
            // The line shown on screen quotes it; the log doesn't.
            assert!(e.line().is_some_and(|l| l.contains(S)), "{e:?}");
            let logged = log_text(e);
            assert!(!logged.contains(S), "{logged}");
            assert!(!logged.is_empty(), "{e:?}");
        }
        for e in [Event::NoTarget { text: s() }, Event::Cancelled { transcript: s() }] {
            assert!(!log_text(&e).contains(S), "{e:?}");
        }
        let delivered = &speech[2];
        assert!(log_text(delivered).starts_with("delivered to proj: Now"), "{}", log_text(delivered));
        let wake = Event::Wake { phrase: "computer".into(), wake_check_ms: Some(120) };
        assert_eq!(log_text(&wake), "wake word \"computer\" (wake check 120 ms)");
        let error = Event::Error { target: Some("proj".into()), message: "proj isn't answering".into() };
        assert_eq!(log_text(&error), "error (proj): proj isn't answering");
    }

    #[test]
    fn state_changes_are_logged_plainly() {
        assert_eq!(state_text(&AppState::Listening), "state: listening");
        assert_eq!(state_text(&AppState::Error("mic in use".into())), "state: error: mic in use");
        assert_eq!(state_text(&AppState::NeedsSetup("models".into())), "state: needs setup: models");
    }

    #[test]
    fn a_settings_edit_reaches_the_app_and_the_log_keeps_its_value_out() {
        use crate::settings::EditOp;
        let edit = |op, path: &str, value| SettingsEdit { op, path: path.into(), value };
        let phrase = serde_json::json!({ "say": "SECRET words", "does": "stop" });
        let e = Event::SettingsEdited { edit: edit(EditOp::Add, "phrases", phrase.clone()), old: serde_json::json!([]), restart: true };
        assert_eq!(state_after(&e, false, false), None);
        assert_eq!(log_text(&e), "settings edited by voice: add phrases (restart)");
        // The line shown on screen quotes it; the log doesn't.
        let line = e.line().unwrap();
        assert!(line.starts_with("setting phrases: added {") && line.contains("\"say\":\"SECRET words\""), "{line}");
        let rate = Event::SettingsEdited { edit: edit(EditOp::Set, "feedback.speechRate", serde_json::json!(1.5)), old: serde_json::json!(1.0), restart: false };
        assert_eq!(log_text(&rate), "settings edited by voice: set feedback.speechRate");
        assert_eq!(rate.line().as_deref(), Some("setting feedback.speechRate = 1.5"));
        let gone = Event::SettingsEdited { edit: edit(EditOp::Remove, "phrases[0]", serde_json::Value::Null), old: phrase.clone(), restart: true };
        // Not even the old value is logged.
        assert_eq!(log_text(&gone), "settings edited by voice: remove phrases[0] (restart)");
        assert_eq!(gone.line().as_deref(), Some("setting phrases[0]: removed"));
        let some = Event::SettingsEdited { edit: edit(EditOp::Remove, "stt.hotwords", serde_json::json!("cargo")), old: serde_json::json!(["cargo"]), restart: true };
        assert_eq!(some.line().as_deref(), Some("setting stt.hotwords: removed \"cargo\""));

        let (shared, seen) = shared();
        shared.edited(edit(EditOp::Add, "phrases", phrase.clone()), serde_json::json!([]), true);
        let json = serde_json::to_value(seen.lock().unwrap().last().unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "kind": "edited", "edit": { "op": "add", "path": "phrases", "value": phrase }, "old": [], "restart": true })
        );
        // A replaced service's late edit isn't reported.
        shared.stop.store(true, Ordering::Relaxed);
        let before = seen.lock().unwrap().len();
        shared.edited(edit(EditOp::Set, "feedback.tones", serde_json::json!(false)), serde_json::json!(true), false);
        assert_eq!(seen.lock().unwrap().len(), before);
    }
}

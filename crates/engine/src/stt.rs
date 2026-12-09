//! Speech-to-text for commands (`stt.model`): Parakeet on this PC, or one of the
//! user's own models ([`crate::settings::CustomModel`], slot "stt"): an API (the command's audio
//! goes there, with only the configured hotwords and the replacements' words as the prompt that
//! biases it: never the live ones, which hold tab titles, session names and project words)
//! or a local sherpa-onnx folder that passed its check ([`crate::model_check`]), loaded on a
//! background thread while Parakeet transcribes. The wake check always stays on Parakeet, which
//! is loaded anyway: when the chosen model fails or takes too long, Parakeet's transcript of the
//! same audio is used, with a notice once per failure streak, and the chosen model is skipped
//! for the next 30 s.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use crate::api_models::{self, Api};
use crate::asr::Transcriber;
use crate::pipeline::{SttUsed, Transcribe};
use crate::settings::{self, ModelSource, PARAKEET, Settings};
use crate::{applog, custom_models, model_check, ort, secrets};

/// How long after the chosen model failed commands go straight to Parakeet.
const PAUSE: Duration = Duration::from_secs(30);
/// Longest prompt sent to an API (OpenAI's Whisper takes the last 224 tokens of it).
const PROMPT_MAX_CHARS: usize = 700;
/// Speech-to-text threads of a custom local model.
const LOCAL_THREADS: i32 = 4;

/// An API speech-to-text model.
#[derive(Debug)]
pub struct ApiStt {
    pub id: String,
    pub name: String,
    pub api: Api,
    pub model: String,
    /// The configured hotwords and the replacements' words: always in the prompt.
    pub words: Vec<String>,
}

/// A local custom model, loaded.
pub struct LocalStt {
    pub id: String,
    pub name: String,
    folder: PathBuf,
    transcriber: Transcriber,
}

/// What transcribes commands.
#[derive(Clone)]
pub enum Choice {
    Parakeet,
    Api(Arc<ApiStt>),
    Local(Arc<LocalStt>),
}

impl Choice {
    pub fn id(&self) -> &str {
        match self {
            Choice::Parakeet => PARAKEET,
            Choice::Api(m) => &m.id,
            Choice::Local(m) => &m.id,
        }
    }

    fn name(&self) -> &str {
        match self {
            Choice::Parakeet => "Parakeet",
            Choice::Api(m) => &m.name,
            Choice::Local(m) => &m.name,
        }
    }
}

struct State {
    choice: Choice,
    /// The local model being loaded (id, folder).
    loading: Option<(String, PathBuf)>,
    /// Counts loads; only the latest one is used.
    load: u64,
    error: Option<String>,
}

static STATE: LazyLock<Mutex<State>> =
    LazyLock::new(|| Mutex::new(State { choice: Choice::Parakeet, loading: None, load: 0, error: None }));

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// What transcribes commands now (Parakeet while a local model loads).
pub fn current() -> Choice {
    state().choice.clone()
}

/// The id of the local model being loaded.
pub fn loading() -> Option<String> {
    state().loading.as_ref().map(|(id, _)| id.clone())
}

/// Why the last local model couldn't be loaded.
pub fn load_error() -> Option<String> {
    state().error.clone()
}

/// Picks `settings.stt.model`: Parakeet, an API model at once, or a local model that passed its
/// check (loaded on a background thread; Parakeet transcribes meanwhile; one already loaded
/// from the same folder is kept). A local model that hasn't passed its check stays unused
/// (the caller runs the check and picks again). Returns a line for the log when something
/// couldn't be picked.
pub fn select(settings: &Settings, models_dir: &Path) -> Option<String> {
    let wanted = settings.stt.model.trim();
    let Some(m) = settings.custom_model(wanted, custom_models::Slot::Stt) else {
        let mut s = state();
        s.choice = Choice::Parakeet;
        s.loading = None;
        s.error = None;
        return None;
    };
    match m.source {
        ModelSource::OpenAi | ModelSource::ElevenLabs => {
            let api = match m.api() {
                Some(Ok(api)) => api,
                Some(Err(e)) => return Some(format!("couldn't use {}: {e:#}", m.display_name())),
                None => return None,
            };
            let mut words: Vec<String> = settings.stt.hotwords.clone();
            words.extend(settings.stt.replacements.iter().map(|r| r.means.trim().to_string()));
            let mut s = state();
            s.choice = Choice::Api(Arc::new(ApiStt {
                id: m.id.clone(),
                name: m.display_name().to_string(),
                api,
                model: m.api_model().to_string(),
                words,
            }));
            s.loading = None;
            s.error = None;
            None
        }
        ModelSource::Local => {
            let Some(folder) = m.installed_folder(models_dir) else {
                let mut s = state();
                s.choice = Choice::Parakeet;
                s.loading = None;
                s.error = None;
                return Some(format!("{} isn't in place (download it, or check its folder)", m.display_name()));
            };
            let threads = i32::try_from(settings.stt.threads.min(LOCAL_THREADS as u32)).unwrap_or(LOCAL_THREADS);
            let hotwords = settings.stt.hotwords.clone();
            load_local(m.id.clone(), m.display_name().to_string(), folder, threads, hotwords)
        }
    }
}

fn load_local(id: String, name: String, folder: PathBuf, threads: i32, hotwords: Vec<String>) -> Option<String> {
    let mut s = state();
    if let Choice::Local(l) = &s.choice
        && l.id == id
        && l.folder == folder
    {
        s.loading = None;
        return None;
    }
    if s.loading.as_ref().is_some_and(|(i, f)| *i == id && *f == folder) {
        return None;
    }
    // Parakeet until the new one is ready.
    s.choice = Choice::Parakeet;
    s.error = None;
    if !model_check::passed(&folder) {
        s.loading = None;
        return Some(format!("{name} isn't used until it passes its check"));
    }
    s.load += 1;
    let load = s.load;
    s.loading = Some((id.clone(), folder.clone()));
    drop(s);
    let spawned = std::thread::Builder::new().name("stt-load".into()).spawn(move || {
        let loaded = (|| -> Result<LocalStt> {
            let detected = custom_models::inspect(&folder)?;
            let provider = ort::provider()?;
            let transcriber = Transcriber::from_detected(&detected, threads, &hotwords, &provider)?;
            Ok(LocalStt { id: id.clone(), name: name.clone(), folder: folder.clone(), transcriber })
        })();
        let mut s = state();
        if s.load != load {
            return;
        }
        s.loading = None;
        match loaded {
            Ok(l) => {
                applog::write(&format!("speech-to-text: {name} is loaded"));
                s.choice = Choice::Local(Arc::new(l));
            }
            Err(e) => {
                let text = format!("couldn't load the {name} speech-to-text model: {e:#}");
                applog::write(&text);
                s.error = Some(text);
            }
        }
    });
    if let Err(e) = spawned {
        let mut s = state();
        s.loading = None;
        return Some(format!("couldn't start loading {}: {e}", s.choice.name()));
    }
    None
}

/// The prompt for an API: the configured hotwords and the replacements' words, each once (any
/// case), as "a, b, c", at most 700 characters (whole words). Never the live hotwords: tab
/// titles, session names and project words stay on this PC.
pub fn prompt(words: &[String]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = String::new();
    for w in words {
        let w = w.split_whitespace().collect::<Vec<_>>().join(" ");
        if w.is_empty() || !seen.insert(w.to_lowercase()) {
            continue;
        }
        let add = if out.is_empty() { w.chars().count() } else { w.chars().count() + 2 };
        if out.chars().count() + add > PROMPT_MAX_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&w);
    }
    out
}

/// How the chosen model is doing.
#[derive(Default)]
struct Health {
    /// The model that failed and when.
    failed: Option<(String, Instant)>,
    /// A failure streak is on (its notice was given).
    streak: bool,
}

/// The listener's speech-to-text: Parakeet for the wake check and as the fallback; commands
/// (`transcribe_live`) go to the model `stt.model` picked ([`select`]).
pub struct Commands {
    parakeet: Box<dyn Transcribe>,
    health: Health,
    used: Option<SttUsed>,
    /// Tests pin the choice instead of the global one.
    pinned: Option<Choice>,
}

impl Commands {
    pub fn new(parakeet: Box<dyn Transcribe>) -> Commands {
        Commands { parakeet, health: Health::default(), used: None, pinned: None }
    }

    /// Commands always go to `choice` (tests).
    #[cfg(test)]
    pub(crate) fn pinned(parakeet: Box<dyn Transcribe>, choice: Choice) -> Commands {
        Commands { pinned: Some(choice), ..Commands::new(parakeet) }
    }

    fn choice(&self) -> Choice {
        self.pinned.clone().unwrap_or_else(current)
    }

    /// `samples` through the chosen model; Parakeet's transcript when it fails.
    fn command(&mut self, samples: &[f32], live: &[&str]) -> Result<String> {
        let choice = self.choice();
        let id = choice.id().to_string();
        let paused = self.health.failed.as_ref().is_some_and(|(f, at)| *f == id && at.elapsed() < PAUSE);
        if matches!(choice, Choice::Parakeet) || samples.is_empty() {
            self.used = Some(SttUsed { model: PARAKEET.into(), ..SttUsed::default() });
            return self.parakeet.transcribe_live(samples, live);
        }
        let tried = if paused { Err(anyhow!("it failed less than {} s ago", PAUSE.as_secs())) } else { run(&choice, samples, live) };
        match tried {
            Ok(text) => {
                self.health.streak = false;
                self.health.failed = None;
                self.used = Some(SttUsed { model: id, ..SttUsed::default() });
                Ok(text)
            }
            Err(e) => {
                let notice = (!self.health.streak).then(|| {
                    format!("{} speech-to-text failed ({e:#}); Parakeet's transcript was used", choice.name())
                });
                if !paused {
                    self.health.failed = Some((id.clone(), Instant::now()));
                }
                self.health.streak = true;
                self.used = Some(SttUsed { model: PARAKEET.into(), fallback: Some(id), notice });
                self.parakeet.transcribe_live(samples, live)
            }
        }
    }
}

/// One command through an API or a local custom model. The key is read for this request and
/// dropped right after. `live` reaches only a local model (on this PC).
fn run(choice: &Choice, samples: &[f32], live: &[&str]) -> Result<String> {
    match choice {
        Choice::Parakeet => Err(anyhow!("Parakeet isn't a custom model")),
        Choice::Api(m) => {
            let key = secrets::get(&m.id).context("reading its key")?;
            let text = api_models::transcribe(&m.api, key.as_ref(), &m.model, samples, &prompt(&m.words))?;
            Ok(text.trim().to_string())
        }
        Choice::Local(m) => m.transcriber.transcribe_live(samples, live),
    }
}

impl Transcribe for Commands {
    fn transcribe_with(&mut self, samples: &[f32], hotwords: &[&str]) -> Result<String> {
        self.parakeet.transcribe_with(samples, hotwords)
    }

    fn transcribe_live(&mut self, samples: &[f32], live: &[&str]) -> Result<String> {
        self.command(samples, live)
    }

    fn used(&mut self) -> Option<SttUsed> {
        self.used.take()
    }
}

/// An API model for the Settings window's Test.
pub(crate) fn api_choice(m: &settings::CustomModel) -> Result<Arc<ApiStt>> {
    let api = m.api().context("not an API model")??;
    Ok(Arc::new(ApiStt { id: m.id.clone(), name: m.display_name().to_string(), api, model: m.api_model().to_string(), words: Vec::new() }))
}

/// One clip through an API model (the Settings window's Test).
pub(crate) fn transcribe_api(m: Arc<ApiStt>, samples: &[f32]) -> Result<String> {
    run(&Choice::Api(m), samples, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// Parakeet stand-in: says what it was given.
    struct Fake;

    impl Transcribe for Fake {
        fn transcribe_with(&mut self, samples: &[f32], hotwords: &[&str]) -> Result<String> {
            Ok(format!("wake {} {}", samples.len(), hotwords.join("/")))
        }
        fn transcribe_live(&mut self, samples: &[f32], live: &[&str]) -> Result<String> {
            Ok(format!("parakeet {} {}", samples.len(), live.join("/")))
        }
    }

    /// A one-shot OpenAI-compatible server on 127.0.0.1: answers each request with `reply`
    /// (status, body) and sends the request text back.
    fn server(replies: Vec<(u16, &'static str)>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in replies {
                let Ok((mut s, _)) = listener.accept() else { return };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body_in = vec![0; len];
                let _ = r.read_exact(&mut body_in);
                let _ = tx.send(format!("{head}\n{}", String::from_utf8_lossy(&body_in)));
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        (base, rx)
    }

    fn api_model(base: &str) -> Arc<ApiStt> {
        Arc::new(ApiStt {
            id: "mock-stt".into(),
            name: "Mock STT".into(),
            api: Api::new(api_models::Kind::OpenAi, Some(base)).unwrap(),
            model: "whisper-1".into(),
            words: vec!["omp".into(), "Tern".into()],
        })
    }

    fn commands(choice: Choice) -> Commands {
        let mut c = Commands::new(Box::new(Fake));
        c.pinned = Some(choice);
        c
    }

    #[test]
    fn the_wake_check_stays_on_parakeet_and_parakeet_transcribes_by_default() {
        let mut c = commands(Choice::Parakeet);
        assert_eq!(c.transcribe_with(&[0.0; 3], &["hey"]).unwrap(), "wake 3 hey");
        assert_eq!(c.transcribe_live(&[0.0; 4], &["tab one"]).unwrap(), "parakeet 4 tab one");
        assert_eq!(c.used(), Some(SttUsed { model: "parakeet".into(), ..SttUsed::default() }));
        assert_eq!(c.used(), None);
    }

    #[test]
    fn an_api_model_gets_the_command_with_only_the_configured_words_as_its_prompt() {
        let (base, requests) = server(vec![(200, r#"{"text":" open the tab "}"#)]);
        let mut c = commands(Choice::Api(api_model(&base)));
        // The wake check never goes to the API.
        assert!(c.transcribe_with(&[0.0; 3], &[]).unwrap().starts_with("wake"));
        let text = c.transcribe_live(&[0.1; 1600], &["tab one", "OMP", "inspectionreport2", "Fix the router"]).unwrap();
        assert_eq!(text, "open the tab");
        assert_eq!(c.used(), Some(SttUsed { model: "mock-stt".into(), ..SttUsed::default() }));
        let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(request.starts_with("POST /v1/audio/transcriptions"), "{request}");
        assert!(request.contains("omp, Tern"), "{request}");
        // Tab titles, session names and project words never leave this PC.
        for live in ["tab one", "inspectionreport2", "Fix the router"] {
            assert!(!request.contains(live), "{live}: {request}");
        }
        assert!(!request.to_lowercase().contains("authorization"), "no key saved: none sent");
    }

    #[test]
    fn a_failing_api_falls_back_to_parakeet_with_one_notice_per_streak() {
        let (base, _requests) = server(vec![(500, r#"{"error":{"message":"down"}}"#)]);
        let mut c = commands(Choice::Api(api_model(&base)));
        let text = c.transcribe_live(&[0.1; 1600], &["tab one"]).unwrap();
        assert_eq!(text, "parakeet 1600 tab one");
        let used = c.used().unwrap();
        assert_eq!(used.model, "parakeet");
        assert_eq!(used.fallback.as_deref(), Some("mock-stt"));
        let notice = used.notice.unwrap();
        assert!(notice.starts_with("Mock STT speech-to-text failed") && notice.contains("500"), "{notice}");
        // The next command within 30 s skips the API: Parakeet at once, no second notice.
        let started = Instant::now();
        assert_eq!(c.transcribe_live(&[0.1; 10], &[]).unwrap(), "parakeet 10 ");
        assert!(started.elapsed() < Duration::from_secs(1));
        let used = c.used().unwrap();
        assert_eq!(used.fallback.as_deref(), Some("mock-stt"));
        assert_eq!(used.notice, None);
    }

    #[test]
    fn a_server_that_is_gone_falls_back_too() {
        // A port nothing listens on.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut c = commands(Choice::Api(api_model(&format!("http://127.0.0.1:{port}/v1"))));
        assert_eq!(c.transcribe_live(&[0.1; 5], &[]).unwrap(), "parakeet 5 ");
        let used = c.used().unwrap();
        assert!(used.notice.is_some_and(|n| n.contains("couldn't connect")));
    }

    #[test]
    fn the_prompt_has_each_word_once_and_stays_short() {
        let words = vec!["omp".to_string(), "Tern".into(), "  ".into(), "tern".into(), "tab  one".into()];
        assert_eq!(prompt(&words), "omp, Tern, tab one");
        let many: Vec<String> = (0..500).map(|i| format!("word{i}")).collect();
        let p = prompt(&many);
        assert!(p.chars().count() <= PROMPT_MAX_CHARS);
        assert!(p.ends_with(|c: char| c.is_ascii_digit()));
    }

    #[test]
    fn stt_model_picks_parakeet_an_api_or_waits_for_a_local_check() {
        let mut s = Settings::default();
        let dir = std::env::temp_dir();
        assert!(select(&s, &dir).is_none());
        assert!(matches!(current(), Choice::Parakeet));
        s.models.custom.push(settings::CustomModel {
            id: "never-checked".into(),
            name: "Never checked".into(),
            slot: custom_models::Slot::Stt,
            source: ModelSource::Local,
            base_url: None,
            model: None,
            voice: None,
            path: Some(dir.join("roger-no-such-model").to_string_lossy().into_owned()),
            url: None,
        });
        s.stt.model = "never-checked".into();
        let why = select(&s, &dir).unwrap();
        assert!(why.contains("isn't in place"), "{why}");
        assert!(matches!(current(), Choice::Parakeet));
        // Downloaded files from another link than the model has now aren't its own.
        let models = dir.join(format!("roger-stt-select-{}", std::process::id()));
        let home = models.join(custom_models::DIR).join("never-checked");
        std::fs::create_dir_all(&home).unwrap();
        let source = r#"{"url":"https://example.com/old.tar.bz2","sha256":"00","bytes":1,"downloaded":"2026-11-11T00:00:00Z"}"#;
        std::fs::write(home.join(custom_models::SOURCE_FILE), source).unwrap();
        s.models.custom[0].path = None;
        s.models.custom[0].url = Some("https://example.com/new.tar.bz2".into());
        let why = select(&s, &models).unwrap();
        assert!(why.contains("isn't in place"), "{why}");
        // From its own link: in place, and waits for its check.
        s.models.custom[0].url = Some("https://example.com/old.tar.bz2?token=x".into());
        let why = select(&s, &models).unwrap();
        std::fs::remove_dir_all(&models).unwrap();
        assert!(why.contains("isn't used until it passes its check"), "{why}");
        assert!(matches!(current(), Choice::Parakeet));
        s.stt.model = PARAKEET.into();
        select(&s, &dir);
    }
}

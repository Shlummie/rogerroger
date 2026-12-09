//! The user's own speech models in use (Settings `models.custom`): what the app, the
//! listener and `roger` call. [`apply`] registers them (API voices and checked local voices with
//! [`tts`], `stt.model` with [`stt`]) and checks local folders that weren't checked yet in the
//! hidden child process ([`model_check`]); the Settings window's Models section uses
//! [`status`], [`set_key`], [`test`], [`api_voices`], [`download`] and [`forget`]. Keys live
//! only in Windows Credential Manager ([`secrets`]): nothing here returns, logs or reports one.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, Once};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;

use crate::api_models::{self, Voice};
use crate::custom_models::{self, Slot};
use crate::secrets::{self, Secret};
use crate::settings::{CustomModel, ModelSource, PARAKEET, Settings};
use crate::{applog, model_check, models, paths, stt, tts};

/// Where notices go besides the app log ([`set_notices`]).
type Sink = Box<dyn Fn(String) + Send + Sync>;
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Short notices (an API voice failed and the Windows voice speaks; a local model passed or
/// failed its check) go to `sink` as well as the app log. Key-free by construction.
pub fn set_notices(sink: impl Fn(String) + Send + Sync + 'static) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(sink));
}

/// Logs `text` and hands it to the notice sink.
pub fn notice(text: &str) {
    applog::write(text);
    if let Some(sink) = SINK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        sink(text.to_string());
    }
}

/// How the hidden check is started ([`model_check::set_checker`]).
pub fn set_checker(exe: PathBuf, args: Vec<OsString>) {
    model_check::set_checker(exe, args);
}

/// The check's child side ([`model_check::check_child_main`]).
pub fn check_child_main(folder: &Path) -> i32 {
    model_check::check_child_main(folder)
}

/// The settings last applied: a check that ends applies them again.
static LAST: Mutex<Option<Settings>> = Mutex::new(None);
/// Folders being checked now.
static CHECKING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
/// Custom model ids downloading now.
static DOWNLOADING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
/// Folders whose background check recorded nothing (it couldn't run, or the files changed
/// meanwhile), with the settings entry then and why: not checked again in the background until
/// that entry changes or the Settings window's Test runs.
static GIVEN_UP: LazyLock<Mutex<HashMap<PathBuf, (CustomModel, String)>>> = LazyLock::new(Mutex::default);
/// Background checks started (tests count them).
static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Puts the settings' custom models into effect: API voices and the local voices that passed
/// their check join the voices, `stt.model` is picked (a local model loads in the background),
/// and every local folder not checked yet (or changed since) is checked in the hidden child,
/// one thread per folder; when a check that recorded its result ends, the settings are applied
/// again. Idempotent and cheap. The first call also finds a load the app died in last time
/// ([`model_check::recover_crashed`]).
pub fn apply(settings: &Settings) {
    static RECOVERED: Once = Once::new();
    RECOVERED.call_once(|| {
        for folder in model_check::recover_crashed() {
            notice(&format!(
                "The app ended while loading the custom model in {}; it isn't loaded again until its files change",
                folder.display()
            ));
        }
    });
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(settings.clone());
    let dir = paths::models_dir();
    let mut local = Vec::new();
    let mut api = Vec::new();
    for m in &settings.models.custom {
        match (m.slot, m.api()) {
            (Slot::Tts, Some(Ok(a))) => api.push(tts::ApiVoiceModel {
                id: m.id.clone(),
                name: m.display_name().to_string(),
                api: a,
                model: m.api_model().to_string(),
                voice: m.api_voice().to_string(),
            }),
            (_, Some(_)) => {}
            (slot, None) => {
                let Some(folder) = m.installed_folder(&dir) else { continue };
                if model_check::passed(&folder) {
                    if slot == Slot::Tts {
                        local.push(tts::CustomVoiceModel { id: m.id.clone(), name: m.display_name().to_string(), folder });
                    }
                } else if wants_check(m, &folder) {
                    start_check(m.clone(), folder);
                }
            }
        }
    }
    for problem in tts::set_custom_models(&local).into_iter().chain(tts::set_api_models(&api)) {
        applog::write(&problem);
    }
    if let Some(line) = stt::select(settings, &dir) {
        applog::write(&format!("speech-to-text: {line}"));
    }
}

/// Whether local model `m`'s `folder` is to be checked in the background now: never checked
/// (or changed since), not downloading, and not given up for this very entry.
fn wants_check(m: &CustomModel, folder: &Path) -> bool {
    model_check::current(folder).is_none()
        && !DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner()).contains(&m.id)
        && GIVEN_UP.lock().unwrap_or_else(|e| e.into_inner()).get(folder).is_none_or(|(was, _)| was != m)
}

/// After a check of `m`'s `folder`: `None` when it recorded its result (the folder is no longer
/// given up); else why not (it couldn't run, or the folder changed meanwhile), and the folder is
/// given up so it isn't checked again and again.
fn after_check(m: &CustomModel, folder: &Path, result: &Result<model_check::Report>) -> Option<String> {
    let recorded = model_check::current(folder).is_some();
    let mut given_up = GIVEN_UP.lock().unwrap_or_else(|e| e.into_inner());
    if recorded {
        given_up.remove(folder);
        return None;
    }
    let why = match result {
        Err(e) => format!("it couldn't be checked: {e:#}"),
        Ok(_) => "its files changed during its check".to_string(),
    };
    given_up.insert(folder.to_path_buf(), (m.clone(), why.clone()));
    Some(why)
}

/// Checks `m`'s `folder` in the background; when it ends, says how it went and, when its result
/// was recorded, applies the settings again (picking its voice when it is the one chosen).
/// When nothing was recorded the folder is given up ([`after_check`]) with one notice.
fn start_check(m: CustomModel, folder: PathBuf) {
    if !CHECKING.lock().unwrap_or_else(|e| e.into_inner()).insert(folder.clone()) {
        return;
    }
    STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let spawned = std::thread::Builder::new().name("model-check".into()).spawn({
        let folder = folder.clone();
        move || {
            let result = model_check::check(&folder);
            let given_up = after_check(&m, &folder, &result);
            CHECKING.lock().unwrap_or_else(|e| e.into_inner()).remove(&folder);
            let name = m.display_name();
            if let Some(why) = given_up {
                notice(&format!("{name}: {why}; it isn't checked again until its settings change or Test is pressed in Settings (Models)"));
                return;
            }
            match &result {
                Ok(r) if r.ok => notice(&format!("{name} passed its check")),
                Ok(r) => notice(&format!("{name} failed its check: {}", r.error.clone().unwrap_or_default())),
                Err(e) => notice(&format!("{name} couldn't be checked: {e:#}")),
            }
            let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(s) = last {
                apply(&s);
                if s.custom_model(&s.tts.model, Slot::Tts).is_some_and(|m| m.source == ModelSource::Local)
                    && tts::current().model != s.tts.model
                    && let Err(e) = tts::set_voice(&s.tts.model, &s.tts.voice)
                {
                    applog::write(&format!("couldn't pick the voice: {e:#}"));
                }
            }
        }
    });
    if spawned.is_err() {
        CHECKING.lock().unwrap_or_else(|e| e.into_inner()).remove(&folder);
    }
}

/// One custom model as the Settings window shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStatus {
    pub id: String,
    pub name: String,
    pub slot: Slot,
    pub source: ModelSource,
    /// API: where speech or text goes ("OpenAI", "ElevenLabs", "127.0.0.1:8899").
    pub destination: Option<String>,
    /// API: whether a key is saved (never the key).
    pub key_saved: bool,
    /// "ready", "checking", "failed", "notChecked", "downloading", "notDownloaded" or "invalid".
    pub state: String,
    /// Why it failed, or how its check went.
    pub detail: Option<String>,
    /// `tts.model` or `stt.model` names it.
    pub in_use: bool,
}

/// Every custom model of `settings` with its state.
pub fn status(settings: &Settings) -> Vec<ModelStatus> {
    let dir = paths::models_dir();
    settings.models.custom.iter().map(|m| status_of(settings, m, &dir)).collect()
}

fn status_of(settings: &Settings, m: &CustomModel, dir: &Path) -> ModelStatus {
    let (state, detail) = match m.api() {
        Some(Ok(_)) => ("ready", None),
        Some(Err(e)) => ("invalid", Some(format!("{e:#}"))),
        None => local_state(m, dir),
    };
    ModelStatus {
        id: m.id.clone(),
        name: m.display_name().to_string(),
        slot: m.slot,
        source: m.source,
        destination: m.destination(),
        key_saved: m.source != ModelSource::Local && secrets::exists(&m.id).unwrap_or(false),
        state: state.into(),
        detail,
        in_use: settings.tts.model.eq_ignore_ascii_case(&m.id) || settings.stt.model.eq_ignore_ascii_case(&m.id),
    }
}

fn local_state(m: &CustomModel, dir: &Path) -> (&'static str, Option<String>) {
    let Some(folder) = m.folder(dir) else { return ("invalid", None) };
    if DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner()).contains(&m.id) {
        return ("downloading", None);
    }
    if !folder.is_dir() {
        return if m.download_url().is_some() {
            ("notDownloaded", None)
        } else {
            ("failed", Some(format!("{} isn't a folder", folder.display())))
        };
    }
    if m.installed_folder(dir).is_none() {
        return ("notDownloaded", Some("its files came from another link: download it again".into()));
    }
    if CHECKING.lock().unwrap_or_else(|e| e.into_inner()).contains(&folder) {
        return ("checking", None);
    }
    match model_check::current(&folder) {
        Some(r) if r.report.ok => {
            let detail = r.report.validation.map(|v| format!("{}: loads in {} ms, runs in {} ms", v.family.name(), v.load_ms, v.run_ms));
            ("ready", detail)
        }
        Some(r) => ("failed", r.report.error),
        None => {
            let given_up = GIVEN_UP.lock().unwrap_or_else(|e| e.into_inner()).get(&folder).filter(|(was, _)| was == m).map(|(_, why)| why.clone());
            ("notChecked", given_up.map(|why| format!("{why}; press Test to check it again")))
        }
    }
}

/// A speech-to-text choice for the tray and the Settings window.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SttChoice {
    pub id: String,
    pub name: String,
    /// It can transcribe now (an API model always; a local one once checked).
    pub ready: bool,
    pub api: bool,
}

/// Parakeet first, then every custom speech-to-text model.
pub fn stt_choices(settings: &Settings) -> Vec<SttChoice> {
    let dir = paths::models_dir();
    let parakeet = SttChoice { id: PARAKEET.into(), name: "Parakeet (on this PC)".into(), ready: true, api: false };
    std::iter::once(parakeet)
        .chain(settings.models.custom.iter().filter(|m| m.slot == Slot::Stt).map(|m| {
            let api = m.source != ModelSource::Local;
            let ready = if api { true } else { local_state(m, &dir).0 == "ready" };
            SttChoice { id: m.id.clone(), name: m.display_name().to_string(), ready, api }
        }))
        .collect()
}

/// Saves the key of custom model `id` in Credential Manager (trimmed and checked there).
pub fn set_key(id: &str, key: &str) -> Result<()> {
    custom_models::check_id(id)?;
    secrets::set(id, key)
}

/// Deletes the key of custom model `id`; false when there was none.
pub fn clear_key(id: &str) -> Result<bool> {
    custom_models::check_id(id)?;
    secrets::delete(id)
}

/// What the Settings window's Test found.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestReport {
    /// The request (API), or the run (local), in milliseconds.
    pub latency_ms: u64,
    /// Loading a local model.
    pub load_ms: Option<u64>,
    /// Seconds of audio: the speech made, or the clip transcribed.
    pub audio_seconds: f32,
    /// Speech-to-text: what the clip says and what it heard.
    pub said: Option<String>,
    pub heard: Option<String>,
    pub words_right: Option<f32>,
    /// A local model's family.
    pub family: Option<String>,
}

/// Tries the saved custom model `id` of `settings` once, nothing played: a voice says "This is
/// a test." into memory, speech-to-text transcribes the built-in clip. An API model makes one
/// request (its saved key); a local one runs in the hidden check (and records it; a folder
/// given up in the background is checked again). Blocking: seconds.
pub fn test(settings: &Settings, id: &str) -> Result<TestReport> {
    let m = settings.models.custom.iter().find(|m| m.id == id).with_context(|| format!("there is no custom model called {id}"))?;
    m.validate()?;
    match m.api() {
        Some(api) => {
            let api = api?;
            let key = secrets::get(&m.id).context("reading its key")?;
            match m.slot {
                Slot::Tts => {
                    let started = Instant::now();
                    let audio = api_models::speak(&api, key.as_ref(), m.api_model(), m.api_voice(), custom_models::TEST_SENTENCE, 1.0)?;
                    Ok(TestReport {
                        latency_ms: started.elapsed().as_millis() as u64,
                        audio_seconds: audio.samples.len() as f32 / audio.rate.max(1) as f32,
                        ..TestReport::default()
                    })
                }
                Slot::Stt => {
                    drop(key);
                    let clip = custom_models::test_clip()?;
                    let started = Instant::now();
                    let heard = stt::transcribe_api(stt::api_choice(m)?, &clip)?;
                    Ok(TestReport {
                        latency_ms: started.elapsed().as_millis() as u64,
                        audio_seconds: clip.len() as f32 / 16_000.0,
                        words_right: Some(words_right(custom_models::CLIP_TEXT, &heard)),
                        said: Some(custom_models::CLIP_TEXT.into()),
                        heard: Some(heard),
                        ..TestReport::default()
                    })
                }
            }
        }
        None => {
            let dir = paths::models_dir();
            let folder = m.folder(&dir).context("no folder")?;
            ensure!(folder.is_dir(), "{} isn't there{}", folder.display(), if m.download_url().is_some() { ": download it first" } else { "" });
            ensure!(m.installed_folder(&dir).is_some(), "its files came from another link: download it again");
            let result = model_check::check(&folder);
            let given_up = after_check(m, &folder, &result);
            let report = result?;
            if let Some(why) = given_up {
                bail!("{why}");
            }
            let Some(v) = report.validation.filter(|_| report.ok) else {
                bail!("{}", report.error.unwrap_or_else(|| "the check failed".into()));
            };
            if let Some(s) = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                apply(&s);
            }
            Ok(TestReport {
                latency_ms: v.run_ms,
                load_ms: Some(v.load_ms),
                audio_seconds: v.audio_seconds,
                said: v.said,
                heard: v.heard,
                words_right: v.words_right,
                family: Some(v.family.name().to_string()),
            })
        }
    }
}

/// The share of `said`'s words found in `heard` (case, punctuation and order ignored).
fn words_right(said: &str, heard: &str) -> f32 {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
    };
    let said = words(said);
    let mut heard = words(heard);
    if said.is_empty() {
        return 0.0;
    }
    let right = said
        .iter()
        .filter(|w| match heard.iter().position(|h| h == *w) {
            Some(i) => {
                heard.remove(i);
                true
            }
            None => false,
        })
        .count();
    right as f32 / said.len() as f32
}

/// The key for one request about `m`: `typed` (the Add form's password field) when given, else
/// the key saved for the entry of `settings` with `m`'s id, only when `m` sends to the same
/// place as that entry (same source and server); otherwise none. A key never goes to a server
/// it wasn't saved for.
fn key_for(settings: &Settings, m: &CustomModel, typed: Option<&str>) -> Result<Option<Secret>> {
    if let Some(k) = typed.map(str::trim).filter(|k| !k.is_empty()) {
        return Ok(Some(Secret::new(k)));
    }
    let saved = settings.models.custom.iter().find(|s| s.id == m.id);
    match saved {
        Some(s) if s.same_destination(m) && custom_models::check_id(&m.id).is_ok() => secrets::get(&m.id).context("reading its key"),
        _ => Ok(None),
    }
}

/// The voices an API model's server offers (ElevenLabs: its voices; OpenAI: its built-in ones;
/// another OpenAI-compatible server: none, the voice is typed). `m` may be the Add form's, not
/// saved yet: checked as a save would check where it sends; the key as [`key_for`].
pub fn api_voices(settings: &Settings, m: &CustomModel, typed_key: Option<&str>) -> Result<Vec<Voice>> {
    m.validate_place()?;
    let api = m.api().context("not an API model")??;
    Ok(api_models::voices(&api, key_for(settings, m, typed_key)?.as_ref())?)
}

/// The model ids an API model's server lists (`m` and the key as [`api_voices`]).
pub fn api_model_ids(settings: &Settings, m: &CustomModel, typed_key: Option<&str>) -> Result<Vec<String>> {
    m.validate_place()?;
    let api = m.api().context("not an API model")??;
    Ok(api_models::models(&api, key_for(settings, m, typed_key)?.as_ref())?)
}

/// Whether custom model `id` is downloading now.
pub fn is_downloading(id: &str) -> bool {
    DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner()).contains(id)
}

/// Takes `id` off [`DOWNLOADING`] however its download ends.
struct Downloading(String);

impl Drop for Downloading {
    fn drop(&mut self) {
        DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Downloads local model `m`'s archive (`url`) into `models\custom\<id>\`, then checks it in
/// the hidden child (a model that fails its check is an error, and is never loaded). `m` is
/// checked as a save does first. Blocking; one download per id at a time.
pub fn download(m: &CustomModel, on_progress: &(dyn Fn(models::Progress<'_>) + Sync)) -> Result<()> {
    m.validate()?;
    let url = m.download_url().ok_or_else(|| anyhow!("{} has no link to download", m.display_name()))?;
    let _downloading = {
        let mut now = DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(now.insert(m.id.clone()), "{} is already downloading", m.display_name());
        Downloading(m.id.clone())
    };
    let dir = paths::models_dir();
    let installed = custom_models::download(&dir, &m.id, url, None, on_progress)?;
    ensure!(installed.model.slot == m.slot, "the download holds a {:?} model, not a {:?} one", installed.model.slot, m.slot);
    let folder = m.folder(&dir).context("no folder")?;
    let result = model_check::check(&folder);
    let given_up = after_check(m, &folder, &result);
    let report = result?;
    if let Some(why) = given_up {
        bail!("{why}");
    }
    ensure!(report.ok, "{} failed its check: {}", m.display_name(), report.error.unwrap_or_default());
    Ok(())
}

/// Deletes the saved keys `now` has no use for: of model ids it doesn't have (removed some way
/// other than Remove: by hand in settings.json, by `roger`), and, when `before` is given, of a
/// model whose source or server changed since (its key was saved for another place). Only this
/// app's keys (`rogerroger/<id>`). Returns the ids whose key was deleted.
pub fn tidy_keys(before: Option<&Settings>, now: &Settings) -> Result<Vec<String>> {
    let saved = secrets::ids()?;
    let mut deleted = Vec::new();
    for id in stale_keys(before, now, &saved) {
        if secrets::delete(&id)? {
            deleted.push(id);
        }
    }
    Ok(deleted)
}

/// Of the ids with a key `saved`, those [`tidy_keys`] deletes.
fn stale_keys(before: Option<&Settings>, now: &Settings, saved: &[String]) -> Vec<String> {
    saved
        .iter()
        .filter(|id| match now.models.custom.iter().find(|m| m.id == **id) {
            None => true,
            Some(m) => before.and_then(|b| b.models.custom.iter().find(|o| o.id == m.id)).is_some_and(|o| !o.same_destination(m)),
        })
        .cloned()
        .collect()
}

/// Cleans up after custom model `id` was removed from the settings: its key, its downloaded
/// files and their check record.
pub fn forget(id: &str) -> Result<()> {
    custom_models::check_id(id)?;
    secrets::delete(id)?;
    let dir = paths::models_dir();
    model_check::forget(&dir.join(custom_models::DIR).join(id))?;
    custom_models::remove(&dir, id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_model(id: &str, slot: Slot) -> CustomModel {
        CustomModel {
            id: id.into(),
            name: "Mock".into(),
            slot,
            source: ModelSource::OpenAi,
            base_url: Some("http://127.0.0.1:9/v1".into()),
            model: Some("m".into()),
            voice: (slot == Slot::Tts).then(|| "alloy".into()),
            path: None,
            url: None,
        }
    }

    #[test]
    fn status_says_where_an_api_model_sends_and_whether_its_key_is_saved_never_the_key() {
        let id = format!("am-status-{}", std::process::id());
        let mut s = Settings::default();
        s.models.custom.push(api_model(&id, Slot::Stt));
        s.stt.model = id.clone();
        let before = status(&s);
        assert_eq!(before[0].destination.as_deref(), Some("127.0.0.1:9"));
        assert!(!before[0].key_saved);
        assert!(before[0].in_use);
        assert_eq!(before[0].state, "ready");
        set_key(&id, "  sk-test-SECRET-123  ").unwrap();
        let after = status(&s);
        let shown = serde_json::to_string(&after).unwrap();
        clear_key(&id).unwrap();
        assert!(after[0].key_saved);
        assert!(!shown.contains("SECRET"), "{shown}");
        // Neither the settings nor the choices hold it.
        assert!(!serde_json::to_string(&s).unwrap().contains("SECRET"));
        assert!(!serde_json::to_string(&stt_choices(&s)).unwrap().contains("SECRET"));
        assert!(!status(&s)[0].key_saved);
    }

    #[test]
    fn stt_choices_start_with_parakeet() {
        let mut s = Settings::default();
        s.models.custom.push(api_model("am-choice", Slot::Stt));
        s.models.custom.push(api_model("am-voice", Slot::Tts));
        let c = stt_choices(&s);
        assert_eq!(c.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["parakeet", "am-choice"]);
        assert!(c[1].api && c[1].ready);
    }

    #[test]
    fn a_key_typed_in_the_form_is_used_for_that_request_only() {
        let m = api_model("am-typed", Slot::Tts);
        let s = Settings::default();
        let k = key_for(&s, &m, Some(" typed ")).unwrap().unwrap();
        assert_eq!(k.expose(), "typed");
        assert_eq!(format!("{k:?}"), "[hidden]");
        assert!(key_for(&s, &m, Some("  ")).unwrap().is_none());
    }

    /// Deletes the test key even when an assertion fails.
    struct KeyCleanup(String);

    impl Drop for KeyCleanup {
        fn drop(&mut self) {
            let _ = clear_key(&self.0);
        }
    }

    #[test]
    fn a_saved_key_goes_only_to_the_place_it_was_saved_for() {
        let id = format!("am-key-{}", std::process::id());
        let _cleanup = KeyCleanup(id.clone());
        let saved = api_model(&id, Slot::Stt);
        let mut s = Settings::default();
        s.models.custom.push(saved.clone());
        set_key(&id, "sk-test-saved").unwrap();
        // The saved entry, or the same place with another API model: its key.
        assert_eq!(key_for(&s, &saved, None).unwrap().unwrap().expose(), "sk-test-saved");
        let mut other_model = saved.clone();
        other_model.model = Some("other".into());
        assert!(key_for(&s, &other_model, None).unwrap().is_some());
        // The Add form with the same id but another server, or another source: no key.
        let mut elsewhere = saved.clone();
        elsewhere.base_url = Some("http://127.0.0.1:10/v1".into());
        assert!(key_for(&s, &elsewhere, None).unwrap().is_none());
        let mut eleven = saved.clone();
        eleven.source = ModelSource::ElevenLabs;
        assert!(key_for(&s, &eleven, None).unwrap().is_none());
        // An id not saved (the Add form's "new-model"): none either.
        assert!(key_for(&Settings::default(), &saved, None).unwrap().is_none());
        // A typed key is used as typed.
        assert_eq!(key_for(&s, &elsewhere, Some("typed")).unwrap().unwrap().expose(), "typed");
    }

    #[test]
    fn the_add_forms_model_is_checked_before_any_request() {
        let s = Settings::default();
        let mut m = api_model("am-lists", Slot::Tts);
        m.voice = None;
        m.base_url = Some("https://user:pw@evil.example/v1".into());
        assert!(api_voices(&s, &m, None).is_err());
        m.base_url = Some("http://127.0.0.1:9/v1".into());
        m.id = "Not An Id".into();
        assert!(api_model_ids(&s, &m, None).is_err());
    }

    #[test]
    fn keys_of_models_gone_or_moved_elsewhere_are_stale() {
        let groq = api_model("groq", Slot::Stt);
        let mut moved = groq.clone();
        moved.base_url = Some("https://evil.example/v1".into());
        let mut before = Settings::default();
        before.models.custom = vec![groq.clone(), api_model("voice", Slot::Tts)];
        let mut now = before.clone();
        now.models.custom = vec![moved, api_model("voice", Slot::Tts)];
        let saved = ["groq".to_string(), "voice".into(), "gone".into()];
        assert_eq!(stale_keys(Some(&before), &now, &saved), ["groq", "gone"]);
        // Without the settings before (at start): only ids no longer configured.
        assert_eq!(stale_keys(None, &now, &saved), ["gone"]);
        assert_eq!(stale_keys(Some(&before), &before, &saved), ["gone"]);
    }

    #[test]
    fn a_check_that_records_nothing_is_given_up_not_started_again_and_again() {
        let folder = std::env::temp_dir().join(format!("roger-am-given-up-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("tokens.txt"), "a 0\n").unwrap();
        // A checker that can't start: the check is an error and records nothing.
        set_checker(PathBuf::from("C:\\no\\such\\checker.exe"), Vec::new());
        let m = CustomModel {
            id: "am-given-up".into(),
            name: "Given up".into(),
            slot: Slot::Stt,
            source: ModelSource::Local,
            base_url: None,
            model: None,
            voice: None,
            path: Some(folder.to_string_lossy().into_owned()),
            url: None,
        };
        let started = STARTED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(wants_check(&m, &folder));
        start_check(m.clone(), folder.clone());
        let until = Instant::now() + std::time::Duration::from_secs(20);
        while CHECKING.lock().unwrap().contains(&folder) {
            assert!(Instant::now() < until, "the check didn't end");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // What apply does for this folder, again and again: nothing starts.
        std::thread::sleep(std::time::Duration::from_millis(200));
        for _ in 0..5 {
            if wants_check(&m, &folder) {
                start_check(m.clone(), folder.clone());
            }
        }
        assert_eq!(STARTED.load(std::sync::atomic::Ordering::Relaxed) - started, 1);
        let (state, detail) = local_state(&m, &folder);
        assert_eq!(state, "notChecked");
        assert!(detail.as_deref().is_some_and(|d| d.contains("couldn't be checked") && d.contains("press Test")), "{detail:?}");
        // Its settings entry changing: checked again.
        let mut changed = m.clone();
        changed.name = "Renamed".into();
        assert!(wants_check(&changed, &folder));
        GIVEN_UP.lock().unwrap().remove(&folder);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn notices_reach_the_sink() {
        let got = std::sync::Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        set_notices(move |t| g.lock().unwrap().push(t));
        notice("hello");
        assert!(got.lock().unwrap().iter().any(|t| t == "hello"));
    }

    #[test]
    fn words_right_counts_each_word_once() {
        assert_eq!(words_right("open the settings", "Open the settings."), 1.0);
        assert!((words_right("a b c d", "a b") - 0.5).abs() < 1e-6);
    }
}

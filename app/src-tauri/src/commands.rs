//! Commands the settings window calls (`window.__TAURI__.core.invoke`). Anything that may block
//! (files, devices, HTTP to omp sessions, restarting the service) runs off the main thread.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use engine::any_models::{self, ModelStatus, SttChoice, TestReport};
use engine::api_models;
use engine::capture::{self, Flow};
use engine::custom_models::Slot;
use engine::service::AppState;
use engine::settings::{self, CustomModel, Interpreter, ModelSource, Settings};
use engine::{history, install, learned, models, omp, paths, speech, tts};
use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, async_runtime};

use crate::Core;

/// Most history entries one call returns.
const MAX_RECENT: usize = 200;
/// Model download progress for the settings window: [`DownloadProgress`].
const MODELS_EVENT: &str = "models-download";
/// One model download at a time.
static DOWNLOADING: AtomicBool = AtomicBool::new(false);
/// A custom model's download progress for the settings window: [`CustomDownloadProgress`].
const CUSTOM_EVENT: &str = "custom-model-download";
/// The custom models downloading now (by id): one download per model at a time.
static CUSTOM_DOWNLOADS: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedSettings {
    settings: Settings,
    /// Why `settings.json` couldn't be used (then `settings` are the defaults).
    error: Option<String>,
    /// Why the push-to-talk key isn't active.
    hotkey_error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Microphone {
    id: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileStatus {
    name: String,
    installed: bool,
    /// Installed and identical to this build's bridge.
    current: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    folder: String,
    title: Option<String>,
    state: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OmpStatus {
    profiles: Vec<ProfileStatus>,
    sessions: Vec<SessionStatus>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LearnedShortcut {
    id: String,
    said: String,
    action: String,
    uses: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsStatus {
    /// What each missing model is ("speech-to-text model").
    missing: Vec<String>,
    /// Their download size.
    bytes: u64,
    downloading: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadProgress {
    done: u64,
    total: u64,
}

/// A model omp can use, for the settings window's model box.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    /// `provider/id`, as `interpreter.model` takes it.
    key: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InterpreterModels {
    /// The models omp can use as the tray menu last read them; `None` while no omp session could
    /// list them.
    models: Option<Vec<ModelOption>>,
    /// The quick models an empty `interpreter.quickModels` stands for now.
    newest: Vec<String>,
}

/// Runs `f` on a blocking thread and flattens the join error into the command's error.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("internal error: {e}"))?
}

#[tauri::command]
pub fn get_settings(app: AppHandle) -> LoadedSettings {
    let core = app.state::<Core>();
    LoadedSettings {
        settings: core.settings.lock().unwrap().clone(),
        error: core.load_error.lock().unwrap().clone(),
        hotkey_error: core.hotkey_error.lock().unwrap().clone(),
    }
}

/// The models omp can use (the tray menu's list, read in the background: no request here) and
/// the quick models an empty list stands for.
#[tauri::command]
pub fn interpreter_models(app: AppHandle) -> InterpreterModels {
    let core = app.state::<Core>();
    let models = core.models.lock().unwrap().clone();
    let newest = Interpreter::default().quick(models.as_deref());
    InterpreterModels {
        models: models.map(|ms| ms.iter().map(|m| ModelOption { key: settings::model_key(m), name: m.name.clone() }).collect()),
        newest,
    }
}

/// A speech model for the settings window's Voice model box.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechModel {
    /// What `tts.model` takes.
    id: String,
    name: String,
    /// Its download size (0 for the Windows voices, always there, and custom models).
    bytes: u64,
    /// On this PC and usable: a custom local model once it passed its check; an API one always.
    installed: bool,
    downloading: bool,
    /// One of `models.custom` (downloaded and removed in the Models section, not here).
    custom: bool,
    /// A custom model that sends the text to a cloud API (its voice may be typed in).
    api: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechVoices {
    models: Vec<SpeechModel>,
    voices: Vec<tts::Voice>,
}

/// A custom model's name as menus and boxes show it (empty: its id).
fn shown_name(m: &CustomModel) -> String {
    let name = m.name.trim();
    if name.is_empty() { m.id.clone() } else { name.to_string() }
}

/// Whether custom model `id` is downloading now.
fn custom_downloading(id: &str) -> bool {
    CUSTOM_DOWNLOADS.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|d| d == id)
}

/// The speech models (Windows, the built-in neural ones downloaded or not, then the custom
/// speech output models of the settings held) and every voice of each, for the settings
/// window's Voice model and Voice boxes.
#[tauri::command]
pub async fn speech_voices(app: AppHandle) -> Result<SpeechVoices, String> {
    blocking(move || {
        let voices = tts::voices();
        let custom = {
            let core = app.state::<Core>();
            *core.voices.lock().unwrap() = voices.clone();
            core.settings.lock().unwrap().models.custom.clone()
        };
        let installed = |id: &str| voices.iter().any(|v| v.model == id && v.installed);
        let windows = SpeechModel {
            id: tts::WINDOWS.into(),
            name: "Windows voices".into(),
            bytes: 0,
            installed: true,
            downloading: false,
            custom: false,
            api: false,
        };
        let models = std::iter::once(windows)
            .chain(tts::MODELS.iter().map(|m| SpeechModel {
                id: m.id.into(),
                name: m.name.into(),
                bytes: m.download.bytes,
                installed: installed(m.id),
                downloading: tts::downloading(m.id),
                custom: false,
                api: false,
            }))
            .chain(custom.iter().filter(|m| m.slot == Slot::Tts).map(|m| {
                let api = m.source != ModelSource::Local;
                SpeechModel {
                    id: m.id.clone(),
                    name: shown_name(m),
                    bytes: 0,
                    installed: api || installed(&m.id),
                    downloading: custom_downloading(&m.id),
                    custom: true,
                    api,
                }
            }))
            .collect();
        Ok(SpeechVoices { models, voices })
    })
    .await
}

/// Downloads speech model `model` (`voice-download` events show progress), then picks it with
/// `voice` ("" its default) and saves that, as the tray's Voice menu does.
#[tauri::command]
pub async fn download_voice(app: AppHandle, model: String, voice: String) -> Result<(), String> {
    blocking(move || crate::download_voice(&app, &model, &voice)).await
}

/// Says one sentence in voice `voice` of `model` without picking it: the Preview button,
/// pressed to hear a voice (it plays even with spoken replies off).
#[tauri::command]
pub async fn preview_voice(model: String, voice: String) -> Result<(), String> {
    blocking(move || speech::preview(&model, &voice).map_err(|e| format!("{e:#}"))).await
}

/// Checks the push-to-talk key, validates, saves, updates the login entry, restarts the service
/// and registers the key. `base` is what the window's form started from: the save is refused
/// when the settings changed since (by voice). An error that starts with "Saved." means the
/// settings were saved.
#[tauri::command]
pub async fn save_settings(app: AppHandle, settings: Settings, base: Settings) -> Result<(), String> {
    blocking(move || crate::apply_settings(&app, settings, Some(&base))).await
}

/// The custom models of the settings held, with their state, and the speech-to-text choices.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomModels {
    models: Vec<ModelStatus>,
    stt: Vec<SttChoice>,
}

/// The custom models of the settings held (state, where an API one sends to, whether its key
/// is saved: never the key) and the Speech-to-text box's choices, for the Models section.
#[tauri::command]
pub async fn custom_models(app: AppHandle) -> Result<CustomModels, String> {
    blocking(move || {
        let held = app.state::<Core>().settings.lock().unwrap().clone();
        Ok(CustomModels { models: any_models::status(&held), stt: any_models::stt_choices(&held) })
    })
    .await
}

/// Saves the API key typed for custom model `id` in Windows Credential Manager. The key goes
/// nowhere else: not in an error, a log line or an event, and no command reads it back.
#[tauri::command]
pub async fn set_api_key(id: String, key: String) -> Result<(), String> {
    // The engine's error text never holds the key.
    blocking(move || any_models::set_key(&id, &key).map_err(|e| format!("{e:#}"))).await
}

/// Deletes custom model `id`'s saved key; false when there was none.
#[tauri::command]
pub async fn clear_api_key(id: String) -> Result<bool, String> {
    blocking(move || any_models::clear_key(&id).map_err(|e| format!("{e:#}"))).await
}

/// Tests the saved custom model `id` of the settings held: a voice says "This is a test." into
/// memory (nothing plays), speech-to-text transcribes a built-in clip; how long it took and, for
/// speech-to-text, what it heard. Takes seconds.
#[tauri::command]
pub async fn test_custom_model(app: AppHandle, id: String) -> Result<TestReport, String> {
    blocking(move || {
        let held = app.state::<Core>().settings.lock().unwrap().clone();
        any_models::test(&held, &id).map_err(|e| format!("{e:#}"))
    })
    .await
}

/// The voices and model ids an API offers, for the Add form's lists; each failure on its own.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomModelLists {
    voices: Vec<api_models::Voice>,
    models: Vec<String>,
    voices_error: Option<String>,
    models_error: Option<String>,
}

/// The voices and model ids the API of `model` (the Add form's, maybe not saved yet: checked as
/// a save checks where it sends before any request) offers; an empty list: type it in. `key`:
/// the key typed in the form, used for these two requests only; none: the key saved for the
/// model of the settings held with that id, only when it sends to the same place.
#[tauri::command]
pub async fn custom_model_lists(app: AppHandle, model: CustomModel, key: Option<String>) -> Result<CustomModelLists, String> {
    blocking(move || {
        model.validate_place().map_err(|e| format!("{e:#}"))?;
        let held = app.state::<Core>().settings.lock().unwrap().clone();
        let key = key.as_deref().map(str::trim).filter(|k| !k.is_empty());
        let (voices, voices_error) = match any_models::api_voices(&held, &model, key) {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(format!("{e:#}"))),
        };
        let (models, models_error) = match any_models::api_model_ids(&held, &model, key) {
            Ok(m) => (m, None),
            Err(e) => (Vec::new(), Some(format!("{e:#}"))),
        };
        Ok(CustomModelLists { voices, models, voices_error, models_error })
    })
    .await
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CustomDownloadProgress {
    /// The custom model's id.
    id: String,
    done: u64,
    total: u64,
    /// "downloading", "checking" (its checksum), "unpacking" or "done" (then its hidden check
    /// runs before the command returns).
    stage: models::Stage,
}

/// Downloads the saved local custom model `id` of the settings held from its URL into
/// `models\custom\<id>\` and checks it (`custom-model-download` events show progress), then
/// registers the custom models of the settings held again, so it is used once it passed. One
/// download per model at a time.
#[tauri::command]
pub async fn download_custom_model(app: AppHandle, id: String) -> Result<(), String> {
    let found = {
        let core = app.state::<Core>();
        let held = core.settings.lock().unwrap();
        held.models.custom.iter().find(|m| m.id == id).cloned()
    };
    let model = found.ok_or_else(|| format!("There is no custom model called {id}."))?;
    {
        let mut downloading = CUSTOM_DOWNLOADS.lock().unwrap_or_else(PoisonError::into_inner);
        if downloading.contains(&model.id) {
            return Err(format!("{} is already downloading.", shown_name(&model)));
        }
        downloading.push(model.id.clone());
    }
    let result = blocking(move || {
        let downloaded = any_models::download(&model, &|p| {
            let progress = CustomDownloadProgress { id: model.id.clone(), done: p.done, total: p.total, stage: p.stage };
            let _ = app.emit(CUSTOM_EVENT, progress);
        })
        .map_err(|e| format!("{e:#}"));
        let held = app.state::<Core>().settings.lock().unwrap().clone();
        any_models::apply(&held);
        crate::refresh_voices(&app);
        downloaded
    })
    .await;
    CUSTOM_DOWNLOADS.lock().unwrap_or_else(PoisonError::into_inner).retain(|d| *d != id);
    result
}

/// Removes custom model `id` from `base` (the settings the window's form started from; refused
/// when they changed since, as Save is, and while it downloads, before anything is saved): a
/// speech-to-text or voice choice that named it goes back to Parakeet or the Windows default
/// voice. Saved as Save does, then its key, downloaded files and check record are deleted. An
/// error that starts with "Saved." means it is gone from the settings.
#[tauri::command]
pub async fn remove_custom_model(app: AppHandle, id: String, base: Settings) -> Result<(), String> {
    blocking(move || {
        let downloading = CUSTOM_DOWNLOADS.lock().unwrap_or_else(PoisonError::into_inner).contains(&id) || any_models::is_downloading(&id);
        if downloading {
            return Err(format!("{id} is downloading: remove it once the download ends."));
        }
        let mut next = base.clone();
        let count = next.models.custom.len();
        next.models.custom.retain(|m| m.id != id);
        if next.models.custom.len() == count {
            return Err(format!("There is no custom model called {id}."));
        }
        if next.stt.model.eq_ignore_ascii_case(&id) {
            next.stt.model = settings::PARAKEET.into();
        }
        if next.tts.model.eq_ignore_ascii_case(&id) {
            next.tts.model = tts::WINDOWS.into();
            next.tts.voice = String::new();
        }
        let saved = crate::apply_settings(&app, next, Some(&base));
        if let Err(e) = &saved
            && !e.starts_with("Saved.")
        {
            return saved;
        }
        let forgot = any_models::forget(&id).map_err(|e| format!("Saved. Its key or files couldn't all be deleted: {e:#}"));
        crate::refresh_voices(&app);
        saved.and(forgot)
    })
    .await
}

/// Active capture devices.
#[tauri::command]
pub async fn list_microphones() -> Result<Vec<Microphone>, String> {
    blocking(|| {
        let all = capture::list_endpoints().map_err(|e| format!("{e:#}"))?;
        Ok(all
            .into_iter()
            .filter(|e| e.flow == Flow::Capture && e.state == "active")
            .map(|e| Microphone { id: e.id, name: e.name })
            .collect())
    })
    .await
}

/// The newest history entries, newest first.
#[tauri::command]
pub async fn recent_history(limit: usize) -> Result<Vec<Value>, String> {
    blocking(move || Ok(history::recent(limit.min(MAX_RECENT)))).await
}

/// The learned shortcuts, most used first.
#[tauri::command]
pub async fn learned_shortcuts() -> Result<Vec<LearnedShortcut>, String> {
    blocking(|| {
        let store = learned::shared();
        let store = store.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(store
            .learned()
            .into_iter()
            .map(|s| LearnedShortcut { id: s.id(), said: s.said.clone(), action: s.action.label(), uses: s.uses })
            .collect())
    })
    .await
}

/// Forgets the learned shortcut `id`, or all of them when `id` is null.
#[tauri::command]
pub async fn forget_shortcuts(id: Option<String>) -> Result<(), String> {
    blocking(move || {
        let store = learned::shared();
        let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
        store.forget(id.as_deref()).map_err(|e| format!("{e:#}"))
    })
    .await
}

/// Bridge install state per omp profile, and the live omp sessions.
#[tauri::command]
pub async fn omp_status() -> Result<OmpStatus, String> {
    blocking(|| {
        let profiles = install::detect_profiles()
            .iter()
            .map(|p| {
                let current = install::is_current(p);
                ProfileStatus {
                    name: p.name.clone(),
                    installed: current.is_some(),
                    current: current == Some(true),
                }
            })
            .collect();
        let sessions = omp::live_sessions()
            .into_iter()
            .map(|(s, st)| SessionStatus {
                folder: s.folder,
                title: s.title,
                state: st.state,
            })
            .collect();
        Ok(OmpStatus { profiles, sessions })
    })
    .await
}

/// Installs (or updates) the bridge in one omp profile.
#[tauri::command]
pub async fn install_bridge(profile: String) -> Result<(), String> {
    blocking(move || {
        let p = install::detect_profiles()
            .into_iter()
            .find(|p| p.name == profile)
            .ok_or_else(|| format!("omp profile {profile:?} not found"))?;
        install::install(&p).map(|_| ()).map_err(|e| format!("{e:#}"))
    })
    .await
}

/// The models missing from `models_dir()`, and whether a download is running.
#[tauri::command]
pub async fn models_status() -> Result<ModelsStatus, String> {
    blocking(|| {
        let missing = models::missing();
        Ok(ModelsStatus {
            missing: missing.iter().map(|m| m.what.to_string()).collect(),
            bytes: models::download_bytes(&missing),
            downloading: DOWNLOADING.load(Ordering::SeqCst),
        })
    })
    .await
}

/// Downloads the missing models (`models-download` events show progress), then restarts the
/// service so it loads them.
#[tauri::command]
pub async fn download_models(app: AppHandle) -> Result<(), String> {
    if DOWNLOADING.swap(true, Ordering::SeqCst) {
        return Err("The models are already downloading.".into());
    }
    let result = blocking(move || {
        let missing = models::missing();
        let total = models::download_bytes(&missing);
        let done = Mutex::new(HashMap::<String, u64>::new());
        models::download(&paths::models_dir(), &missing, &|p| {
            let sum = {
                let mut done = done.lock().unwrap_or_else(PoisonError::into_inner);
                done.insert(p.id.to_string(), p.done);
                done.values().sum()
            };
            let _ = app.emit(MODELS_EVENT, DownloadProgress { done: sum, total });
        })
        .map_err(|e| format!("{e:#}"))?;
        restart_service(&app)
    })
    .await;
    DOWNLOADING.store(false, Ordering::SeqCst);
    result
}

/// Restarts the service the way Save does, with the settings held (after a model download, so it
/// loads the new models, or after a settings edit by voice). Skipped while the settings file
/// couldn't be read: saving now would replace it with the defaults, and nothing listens until
/// the user saves anyway.
pub(crate) fn restart_service(app: &AppHandle) -> Result<(), String> {
    let core = app.state::<Core>();
    if core.load_error.lock().unwrap().is_some() {
        return Ok(());
    }
    match crate::apply_held_settings(app) {
        // Saved and restarted; the key or login entry problem shows in the tooltip.
        Err(e) if !e.starts_with("Saved.") => Err(e),
        _ => Ok(()),
    }
}

#[tauri::command]
pub fn get_state(app: AppHandle) -> AppState {
    let core = app.state::<Core>();
    if let Some(s) = core.service.lock().unwrap().as_ref() {
        return s.state();
    }
    core.state.lock().unwrap().clone()
}

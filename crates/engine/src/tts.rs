//! Speech models: the installed Windows voices (WinRT `SpeechSynthesizer`), the
//! sherpa-onnx neural models of [`MODELS`], and custom local model folders
//! ([`set_custom_models`], any family [`custom_models::inspect`] detects), all without espeak-ng
//! (the shipped sherpa-onnx DLL has none). One voice speaks at a time ([`current`]);
//! [`set_voice`] loads a neural model on a background thread while the previous voice keeps
//! speaking. [`windows_wav`] and [`Neural::speak`] render audio in memory for `speech` to play:
//! no window, no child process, nothing is played here.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use sherpa_onnx::{
    GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKittenModelConfig, OfflineTtsKokoroModelConfig,
    OfflineTtsModelConfig, OfflineTtsPocketModelConfig, OfflineTtsSupertonicModelConfig, OfflineTtsVitsModelConfig,
};
use windows::Media::SpeechSynthesis::{SpeechSynthesizer, VoiceGender, VoiceInformation};
use windows::Storage::Streams::DataReader;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::HSTRING;

use crate::custom_models::{self, Detected, DetectedVoice, Family, Slot};
use crate::api_models::Api;
use crate::{applog, model_check, models, ort, paths, wav};

/// The model id of the Windows voices.
pub const WINDOWS: &str = "windows";
/// ONNX Runtime threads of a neural model (busy only while it speaks).
const THREADS: i32 = 2;
/// Windows takes speaking rates 0.5..=6.
const WINDOWS_SPEEDS: (f32, f32) = (0.5, 6.0);
/// The speeds a custom model's speaking rate is clamped into.
const CUSTOM_SPEEDS: (f32, f32) = (0.5, 2.0);

/// One voice of [`voices`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Voice {
    /// [`WINDOWS`], a neural model's id or a custom model's id.
    pub model: String,
    /// What [`set_voice`] takes: a Windows voice's display name, a neural voice's id.
    pub id: String,
    /// For menus: "Microsoft Zira", "Female 1".
    pub name: String,
    /// Gender and language: "female, en-US".
    pub detail: String,
    /// Windows and custom voices always; a built-in neural model's once it is downloaded.
    pub installed: bool,
}

/// A model and one of its voices; `voice` "" is the model's default (the Windows default voice
/// for [`WINDOWS`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Selection {
    pub model: String,
    pub voice: String,
}

impl Selection {
    /// The Windows default voice: what speaks until [`set_voice`] picks another.
    pub fn windows_default() -> Selection {
        Selection { model: WINDOWS.into(), voice: String::new() }
    }
}

impl Default for Selection {
    fn default() -> Selection {
        Selection::windows_default()
    }
}

/// [`set_voice`] picked a neural model that isn't in the models folder; `download` gets it
/// ([`download`] with `download.id`).
#[derive(Debug)]
pub struct NotDownloaded {
    pub model: &'static NeuralModel,
    pub download: &'static models::Model<'static>,
}

impl fmt::Display for NotDownloaded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "The {} voice model isn't downloaded: download \"{}\" ({} MB) first",
            self.model.name,
            self.download.id,
            self.download.bytes.div_ceil(1_000_000)
        )
    }
}

impl std::error::Error for NotDownloaded {}

/// A built-in neural speech model; its download is the [`models::TTS_MODELS`] entry of the
/// same id.
#[derive(Debug)]
pub struct NeuralModel {
    pub id: &'static str,
    /// For messages and menus.
    pub name: &'static str,
    pub download: &'static models::Model<'static>,
    family: Family,
    /// The first one is the model's default.
    pub voices: &'static [NeuralVoice],
    /// The speeds (1 = its normal pace) it stays clear at; the speaking rate is clamped into
    /// them.
    speeds: (f32, f32),
}

#[derive(Debug)]
pub struct NeuralVoice {
    pub id: &'static str,
    pub name: &'static str,
    /// Gender and language.
    pub detail: &'static str,
    /// The model's speaker id.
    sid: i32,
}

/// Supertonic's ten voice styles: `voice.bin` holds them sorted, F1-F5 then M1-M5.
const SUPERTONIC_VOICES: [NeuralVoice; 10] = [
    NeuralVoice { id: "F1", name: "Female 1", detail: "female, en", sid: 0 },
    NeuralVoice { id: "F2", name: "Female 2", detail: "female, en", sid: 1 },
    NeuralVoice { id: "F3", name: "Female 3", detail: "female, en", sid: 2 },
    NeuralVoice { id: "F4", name: "Female 4", detail: "female, en", sid: 3 },
    NeuralVoice { id: "F5", name: "Female 5", detail: "female, en", sid: 4 },
    NeuralVoice { id: "M1", name: "Male 1", detail: "male, en", sid: 5 },
    NeuralVoice { id: "M2", name: "Male 2", detail: "male, en", sid: 6 },
    NeuralVoice { id: "M3", name: "Male 3", detail: "male, en", sid: 7 },
    NeuralVoice { id: "M4", name: "Male 4", detail: "male, en", sid: 8 },
    NeuralVoice { id: "M5", name: "Male 5", detail: "male, en", sid: 9 },
];

/// Every built-in neural model [`set_voice`] can pick.
pub static MODELS: [NeuralModel; 1] = [NeuralModel {
    id: "supertonic",
    name: "Supertonic",
    download: &models::TTS_MODELS[0],
    family: Family::Supertonic,
    voices: &SUPERTONIC_VOICES,
    speeds: (0.5, 2.0),
}];

/// Supertonic's flow-matching steps per sentence.
const SUPERTONIC_STEPS: i32 = 5;

/// The files Supertonic loads from its folder, in [`OfflineTtsSupertonicModelConfig`] order:
/// exactly what its download keeps.
const SUPERTONIC_FILES: [&str; 7] = [
    "duration_predictor.int8.onnx",
    "text_encoder.int8.onnx",
    "vector_estimator.int8.onnx",
    "vocoder.int8.onnx",
    "tts.json",
    "unicode_indexer.bin",
    "voice.bin",
];

/// [`SUPERTONIC_FILES`]' config fields.
const SUPERTONIC_FIELDS: [&str; 7] =
    ["duration_predictor", "text_encoder", "vector_estimator", "vocoder", "tts_json", "unicode_indexer", "voice_style"];

impl NeuralModel {
    /// Whether its download is complete in `dir`.
    pub fn installed_in(&self, dir: &Path) -> bool {
        models::is_installed(dir, self.download)
    }

    /// The files it loads from its folder; its download keeps exactly these.
    fn files(&self) -> &'static [&'static str] {
        match self.family {
            Family::Supertonic => &SUPERTONIC_FILES,
            _ => &[],
        }
    }

    /// What loads it from its folder in `dir`.
    fn spec(&'static self, dir: &Path) -> NeuralSpec {
        let fields: &[&str] = match self.family {
            Family::Supertonic => &SUPERTONIC_FIELDS,
            _ => &[],
        };
        let model = Detected {
            folder: dir.join(self.download.name),
            slot: Slot::Tts,
            family: self.family,
            files: fields.iter().zip(self.files()).map(|(k, f)| (k.to_string(), f.to_string())).collect::<BTreeMap<_, _>>(),
            voices: self
                .voices
                .iter()
                .map(|v| DetectedVoice {
                    id: v.id.into(),
                    name: v.name.into(),
                    detail: v.detail.into(),
                    sid: v.sid,
                    reference: None,
                })
                .collect(),
            hotwords: false,
            notes: Vec::new(),
        };
        NeuralSpec { id: self.id.into(), name: self.name.into(), model, speeds: self.speeds }
    }
}

/// The built-in neural model `id` (case-insensitive).
pub fn neural_model(id: &str) -> Option<&'static NeuralModel> {
    MODELS.iter().find(|m| m.id.eq_ignore_ascii_case(id.trim()))
}

/// A neural model ready to load: a built-in one in the models folder, or a custom folder.
#[derive(Debug)]
pub struct NeuralSpec {
    pub id: String,
    /// For messages and menus.
    pub name: String,
    /// Its folder, family, files and voices.
    pub model: Detected,
    /// The speeds (1 = its normal pace) it stays clear at.
    speeds: (f32, f32),
}

impl NeuralSpec {
    /// The same model in the same folder.
    fn same(&self, other: &NeuralSpec) -> bool {
        self.id == other.id && self.model.folder == other.model.folder
    }

    /// Its voice `voice` (id or name, case-insensitive; "" = the first).
    fn voice(&self, voice: &str) -> Option<(usize, &DetectedVoice)> {
        let voice = voice.trim();
        if voice.is_empty() {
            return self.model.voices.first().map(|v| (0, v));
        }
        self.model
            .voices
            .iter()
            .enumerate()
            .find(|(_, v)| v.id.eq_ignore_ascii_case(voice) || v.name.eq_ignore_ascii_case(voice))
    }

    fn speed(&self, rate: f32) -> f32 {
        if rate.is_finite() { rate.clamp(self.speeds.0, self.speeds.1) } else { 1.0 }
    }
}

/// A custom local speech model (Settings `models.custom`: slot "tts", source "local").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomVoiceModel {
    /// Its id in `tts.model` ([`custom_models::check_id`]).
    pub id: String,
    /// For menus.
    pub name: String,
    pub folder: PathBuf,
}

/// The custom models that can be used, inspected when registered.
static CUSTOM: Mutex<Vec<Arc<NeuralSpec>>> = Mutex::new(Vec::new());

fn custom_list() -> Vec<Arc<NeuralSpec>> {
    CUSTOM.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Replaces the custom local speech models (from the settings, at start and on each change):
/// each folder is inspected (file names and metadata, nothing loaded), and its voices join
/// [`voices`] and [`set_voice`]. Returns why each one that can't be used was left out (an id
/// taken by a built-in model or used twice, a bad id, a folder without a speech model).
pub fn set_custom_models(list: &[CustomVoiceModel]) -> Vec<String> {
    let mut usable: Vec<Arc<NeuralSpec>> = Vec::new();
    let mut problems = Vec::new();
    for m in list {
        let checked = (|| -> Result<NeuralSpec> {
            custom_models::check_id(&m.id)?;
            ensure!(
                !m.id.eq_ignore_ascii_case(WINDOWS) && neural_model(&m.id).is_none(),
                "the id {} is a built-in model's",
                m.id
            );
            ensure!(!usable.iter().any(|u| u.id.eq_ignore_ascii_case(&m.id)), "the id {} is used twice", m.id);
            let model = custom_models::inspect(&m.folder)?;
            ensure!(model.slot == Slot::Tts, "{} holds a speech-to-text model, not a voice", m.folder.display());
            ensure!(!model.voices.is_empty(), "the model in {} has no voices", m.folder.display());
            Ok(custom_spec(&m.id, &m.name, model))
        })();
        match checked {
            Ok(spec) => usable.push(Arc::new(spec)),
            Err(e) => problems.push(format!("The custom voice model {} can't be used: {e:#}", m.id)),
        }
    }
    *CUSTOM.lock().unwrap_or_else(|e| e.into_inner()) = usable;
    problems
}

fn custom_spec(id: &str, name: &str, model: Detected) -> NeuralSpec {
    let name = if name.trim().is_empty() { id.to_string() } else { name.trim().to_string() };
    NeuralSpec { id: id.into(), name, model, speeds: CUSTOM_SPEEDS }
}

/// The custom speech models [`set_custom_models`] accepted.
pub fn custom_models() -> Vec<Arc<NeuralSpec>> {
    custom_list()
}

/// A voice model behind an API (Settings `models.custom`: slot "tts", source "openai" or
/// "elevenlabs"): each sentence is one request ([`crate::api_models::speak`]); its key is read
/// from Credential Manager for each request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiVoiceModel {
    /// Its id in `tts.model` (also its key's name).
    pub id: String,
    /// For menus and what is said.
    pub name: String,
    pub api: Api,
    /// The API's model id ("" = its default, ElevenLabs only).
    pub model: String,
    /// The voice spoken in when `tts.voice` is empty.
    pub voice: String,
}

/// Speeds an API voice is asked for (the APIs clamp further).
const API_SPEEDS: (f32, f32) = (0.5, 2.0);

static API_MODELS: Mutex<Vec<Arc<ApiVoiceModel>>> = Mutex::new(Vec::new());

fn api_list() -> Vec<Arc<ApiVoiceModel>> {
    API_MODELS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Replaces the API voice models (from the settings, at start and on each change). Returns why
/// each one that can't be used was left out (an id taken by a built-in or local model, or used
/// twice). An API voice in use stays in use until [`set_voice`] picks again.
pub fn set_api_models(list: &[ApiVoiceModel]) -> Vec<String> {
    let local = custom_list();
    let mut usable: Vec<Arc<ApiVoiceModel>> = Vec::new();
    let mut problems = Vec::new();
    for m in list {
        let taken = m.id.eq_ignore_ascii_case(WINDOWS)
            || neural_model(&m.id).is_some()
            || local.iter().any(|l| l.id.eq_ignore_ascii_case(&m.id))
            || usable.iter().any(|u| u.id.eq_ignore_ascii_case(&m.id));
        if taken {
            problems.push(format!("The API voice model {} can't be used: its id is taken", m.id));
        } else {
            usable.push(Arc::new(m.clone()));
        }
    }
    *API_MODELS.lock().unwrap_or_else(|e| e.into_inner()) = usable;
    problems
}

/// The API voice models [`set_api_models`] accepted.
pub fn api_models() -> Vec<Arc<ApiVoiceModel>> {
    api_list()
}

/// One voice per API model: its configured one (any other voice id the API has can be given in
/// `tts.voice`).
fn api_voices(api: &[Arc<ApiVoiceModel>]) -> Vec<Voice> {
    api.iter()
        .map(|m| Voice {
            model: m.id.clone(),
            id: m.voice.clone(),
            name: m.name.clone(),
            detail: format!("{} voice {} through {}", if m.model.is_empty() { "default" } else { &m.model }, m.voice, m.api.provider()),
            installed: true,
        })
        .collect()
}

/// Every voice: the installed Windows voices, then each built-in neural model's, downloaded or
/// not, then each custom model's (local, then API).
pub fn voices() -> Vec<Voice> {
    let mut all = voices_in(&paths::models_dir(), windows_voices(), &custom_list());
    all.extend(api_voices(&api_list()));
    all
}

fn voices_in(dir: &Path, windows: Vec<Voice>, custom: &[Arc<NeuralSpec>]) -> Vec<Voice> {
    let mut out = windows;
    for m in &MODELS {
        let installed = m.installed_in(dir);
        out.extend(m.voices.iter().map(|v| Voice {
            model: m.id.into(),
            id: v.id.into(),
            name: v.name.into(),
            detail: v.detail.into(),
            installed,
        }));
    }
    for m in custom {
        out.extend(m.model.voices.iter().map(|v| Voice {
            model: m.id.clone(),
            id: v.id.clone(),
            name: v.name.clone(),
            detail: v.detail.clone(),
            installed: true,
        }));
    }
    out
}

/// The voices as said, for speech-to-text's live hotwords: the installed Windows
/// voices without "Microsoft " ("Zira"), and each neural and custom model's name and voices
/// with their numbers as words ("Supertonic", "male two"). The Windows voices are read once.
pub fn voice_words() -> Vec<String> {
    static WINDOWS_VOICES: LazyLock<Vec<Voice>> = LazyLock::new(windows_voices);
    let mut words = words_for(&WINDOWS_VOICES, &custom_list());
    words.extend(api_list().iter().map(|m| m.name.clone()));
    words
}

fn words_for(windows: &[Voice], custom: &[Arc<NeuralSpec>]) -> Vec<String> {
    const NUMBERS: [&str; 10] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];
    let said = |name: &str| {
        name.split_whitespace()
            .map(|w| w.parse::<usize>().ok().and_then(|n| NUMBERS.get(n)).map_or(w, |n| n))
            .collect::<Vec<_>>()
            .join(" ")
    };
    windows
        .iter()
        .map(|v| v.name.strip_prefix("Microsoft ").unwrap_or(&v.name).to_string())
        .chain(MODELS.iter().flat_map(|m| std::iter::once(m.name.to_string()).chain(m.voices.iter().map(|v| said(v.name)))))
        .chain(custom.iter().flat_map(|m| std::iter::once(m.name.clone()).chain(m.model.voices.iter().map(|v| said(&v.name)))))
        .collect()
}

/// What speaks now (until a model [`set_voice`] picked is ready, the previous one).
pub fn current() -> Selection {
    SELECTOR.state().current.clone()
}

/// The neural model being loaded for [`set_voice`], with the voice it will speak in.
pub fn loading() -> Option<Selection> {
    SELECTOR.state().loading.clone()
}

/// Why the last model [`set_voice`] picked couldn't be loaded (the previous voice kept
/// speaking); cleared by the next [`set_voice`].
pub fn load_error() -> Option<String> {
    SELECTOR.state().error.clone()
}

/// Picks the voice `voice` of `model` ([`WINDOWS`], a built-in neural model's id or a custom
/// model's; `voice` "" = the model's default, else a voice's id or name, case-insensitive; a
/// Windows voice also by its name without "Microsoft "; an API model takes any voice id). A
/// Windows voice, an API voice or another voice of the loaded neural model speaks from the next
/// sentence on; another neural model loads on a background thread and the previous voice speaks
/// until it is ready. Fails at once for an unknown model or voice, and with [`NotDownloaded`]
/// for a built-in neural model not in the models folder.
pub fn set_voice(model: &str, voice: &str) -> Result<()> {
    let choice = match choose_api(model, voice, &api_list()) {
        Some(choice) => choice?,
        None => choose(&paths::models_dir(), model, voice, &windows_voices(), &custom_list())?,
    };
    SELECTOR.select(choice);
    Ok(())
}

/// `model`/`voice` when `model` is one of the API models `api`; `None` when it isn't.
fn choose_api(model: &str, voice: &str, api: &[Arc<ApiVoiceModel>]) -> Option<Result<Choice>> {
    let m = api.iter().find(|m| m.id.eq_ignore_ascii_case(model.trim()))?;
    let voice = voice.trim();
    let voice = if voice.is_empty() { m.voice.as_str() } else { voice };
    Some(if voice.is_empty() || voice == "." || voice == ".." || voice.chars().any(char::is_control) {
        Err(anyhow!("\"{voice}\" isn't a voice of {}", m.name))
    } else {
        Ok(Choice::Api(m.clone(), voice.to_string()))
    })
}

/// The neural models downloading now ([`download`]).
static DOWNLOADING: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// Takes `model` off [`DOWNLOADING`] when its download ends, however it ends.
struct Downloading(&'static str);

impl Drop for Downloading {
    fn drop(&mut self) {
        DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner()).retain(|id| *id != self.0);
    }
}

/// Downloads built-in neural model `model` into the models folder (see [`models::download`]).
/// One download of a model at a time: another one meanwhile fails at once. Custom models
/// download with [`custom_models::download`].
pub fn download(model: &str, on_progress: &(dyn Fn(models::Progress<'_>) + Sync)) -> Result<()> {
    let m = neural_model(model).ok_or_else(|| anyhow!("There is no neural speech model called {model}"))?;
    let _downloading = {
        let mut downloading = DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(!downloading.contains(&m.id), "The {} voice model is already downloading", m.name);
        downloading.push(m.id);
        Downloading(m.id)
    };
    models::download(&paths::models_dir(), &[m.download], on_progress)
}

/// Whether neural model `model` is downloading now ([`download`]).
pub fn downloading(model: &str) -> bool {
    neural_model(model).is_some_and(|m| DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner()).contains(&m.id))
}

/// The voice of `voices` that `said` names, as a voice is said or written: its id or name in
/// any case, without "Microsoft ", a possessive "'s", the word "voice" or spaces ("Zira's
/// voice" is Microsoft Zira, "female 1" and "f 1" are F1). `model`: only that model's voices.
pub fn find_voice<'a>(voices: &'a [Voice], model: Option<&str>, said: &str) -> Option<&'a Voice> {
    let key = |s: &str| {
        let s = s.to_lowercase().replace(['\u{2019}', '\''], " ").replace("microsoft ", " ");
        s.split_whitespace().filter(|w| *w != "s" && *w != "voice" && *w != "the").collect::<String>()
    };
    let wanted = key(said);
    if wanted.is_empty() {
        return None;
    }
    voices
        .iter()
        .filter(|v| model.is_none_or(|m| v.model.eq_ignore_ascii_case(m)))
        .find(|v| key(&v.id) == wanted || key(&v.name) == wanted)
}

/// The speed `model` speaks at for the speaking rate `rate` (`feedback.speechRate`, 1 = its
/// normal pace): the rate clamped into the speeds the model stays clear at. Unknown models and
/// rates that aren't numbers get 1.
pub fn speed(model: &str, rate: f32) -> f32 {
    let (low, high) = if model == WINDOWS {
        WINDOWS_SPEEDS
    } else if let Some(m) = neural_model(model) {
        m.speeds
    } else if let Some(m) = custom_list().iter().find(|m| m.id.eq_ignore_ascii_case(model.trim())) {
        m.speeds
    } else if api_list().iter().any(|m| m.id.eq_ignore_ascii_case(model.trim())) {
        API_SPEEDS
    } else {
        return 1.0;
    };
    if rate.is_finite() { rate.clamp(low, high) } else { 1.0 }
}

/// What speaks the next sentence.
pub(crate) enum Speaker {
    /// A Windows voice (`None` = the Windows default): the whole text at once
    /// ([`windows_wav`]).
    Windows(Option<VoiceInformation>),
    /// A neural model, the voice id it speaks in and its speed for the speaking rate: sentence
    /// by sentence ([`Neural::speak_while`]).
    Neural(Arc<Neural>, String, f32),
    /// An API model, the voice id it speaks in and its speed: sentence by sentence, one request
    /// each.
    Api(Arc<ApiVoiceModel>, String, f32),
}

fn api_speed(rate: f32) -> f32 {
    if rate.is_finite() { rate.clamp(API_SPEEDS.0, API_SPEEDS.1) } else { 1.0 }
}

/// The current voice, at speaking rate `rate` (`feedback.speechRate`).
pub(crate) fn speaker(rate: f32) -> Speaker {
    let s = SELECTOR.state();
    match (&s.neural, &s.api) {
        (Some(n), _) => Speaker::Neural(n.clone(), s.current.voice.clone(), n.spec.speed(rate)),
        (None, Some(a)) => Speaker::Api(a.clone(), s.current.voice.clone(), api_speed(rate)),
        (None, None) => Speaker::Windows(s.windows.clone()),
    }
}

/// What would speak voice `voice` of `model` (as [`set_voice`] takes them) at speaking rate
/// `rate`, without picking it: the Settings window's Preview. A neural model that isn't the one
/// loaded is loaded here (about a second) and let go with the speaker.
pub(crate) fn preview_speaker(model: &str, voice: &str, rate: f32) -> Result<Speaker> {
    let choice = match choose_api(model, voice, &api_list()) {
        Some(choice) => choice?,
        None => choose(&paths::models_dir(), model, voice, &windows_voices(), &custom_list())?,
    };
    Ok(match choice {
        Choice::Windows(name) => Speaker::Windows(if name.is_empty() { None } else { find_windows_voice(&name) }),
        Choice::Neural(spec, v) => {
            let loaded = SELECTOR.state().neural.clone().filter(|n| n.spec.same(&spec));
            let neural = match loaded {
                Some(n) => n,
                None => Arc::new(Neural::load_spec(spec.clone())?),
            };
            Speaker::Neural(neural, v, spec.speed(rate))
        }
        Choice::Api(m, v) => Speaker::Api(m, v, api_speed(rate)),
    })
}

/// What [`set_voice`] picked.
#[derive(Debug)]
enum Choice {
    /// A Windows voice's display name; "" = the Windows default.
    Windows(String),
    /// A neural model and the id of one of its voices.
    Neural(Arc<NeuralSpec>, String),
    /// An API model and the voice id it speaks in.
    Api(Arc<ApiVoiceModel>, String),
}

/// `model`/`voice` checked against the Windows voices `windows`, the built-in neural models in
/// `dir` and the `custom` ones.
fn choose(dir: &Path, model: &str, voice: &str, windows: &[Voice], custom: &[Arc<NeuralSpec>]) -> Result<Choice> {
    let model = model.trim();
    let voice = voice.trim();
    if model.eq_ignore_ascii_case(WINDOWS) {
        if voice.is_empty() {
            return Ok(Choice::Windows(String::new()));
        }
        let short = |name: &str| name.strip_prefix("Microsoft ").unwrap_or(name).to_string();
        let found = windows
            .iter()
            .find(|v| v.id.eq_ignore_ascii_case(voice) || short(&v.id).eq_ignore_ascii_case(voice));
        return match found {
            Some(v) => Ok(Choice::Windows(v.id.clone())),
            None if windows.is_empty() => bail!("Windows has no voices installed"),
            None => {
                let names: Vec<&str> = windows.iter().map(|v| v.id.as_str()).collect();
                bail!("There is no Windows voice called {voice}. Installed: {}", names.join(", "))
            }
        };
    }
    let spec = if let Some(m) = neural_model(model) {
        if !m.installed_in(dir) {
            // An unknown voice is still named first.
            if m.voices.iter().any(|v| voice.is_empty() || v.id.eq_ignore_ascii_case(voice) || v.name.eq_ignore_ascii_case(voice)) {
                return Err(NotDownloaded { model: m, download: m.download }.into());
            }
            let ids: Vec<&str> = m.voices.iter().map(|v| v.id).collect();
            bail!("The {} model has no voice called {voice}. Voices: {}", m.name, ids.join(", "));
        }
        Arc::new(m.spec(dir))
    } else if let Some(c) = custom.iter().find(|c| c.id.eq_ignore_ascii_case(model)) {
        c.clone()
    } else {
        let ids: Vec<&str> = std::iter::once(WINDOWS)
            .chain(MODELS.iter().map(|m| m.id))
            .chain(custom.iter().map(|c| c.id.as_str()))
            .collect();
        bail!("There is no speech model called {model}. Models: {}", ids.join(", "));
    };
    let Some((_, v)) = spec.voice(voice) else {
        let ids: Vec<&str> = spec.model.voices.iter().map(|v| v.id.as_str()).collect();
        bail!("The {} model has no voice called {voice}. Voices: {}", spec.name, ids.join(", "));
    };
    let v = v.id.clone();
    Ok(Choice::Neural(spec, v))
}

/// The selection and what speaks it.
struct State {
    current: Selection,
    /// The current Windows voice; `None` = the Windows default (or a neural model speaks).
    windows: Option<VoiceInformation>,
    /// The current neural model.
    neural: Option<Arc<Neural>>,
    /// The current API voice model (none while a neural model or a Windows voice speaks).
    api: Option<Arc<ApiVoiceModel>>,
    /// The neural model being loaded and the voice it will speak in.
    loading: Option<Selection>,
    /// Counts loads; a finished load is used only if it is still the latest and wanted.
    load: u64,
    error: Option<String>,
}

/// The selection, shared by every thread.
struct Selector {
    state: Mutex<State>,
}

static SELECTOR: LazyLock<Arc<Selector>> = LazyLock::new(|| Arc::new(Selector::new()));

impl Selector {
    fn new() -> Selector {
        Selector {
            state: Mutex::new(State {
                current: Selection::windows_default(),
                windows: None,
                neural: None,
                api: None,
                loading: None,
                load: 0,
                error: None,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes `choice` current, at once or (another neural model) once loaded.
    fn select(self: &Arc<Self>, choice: Choice) {
        let mut s = self.state();
        s.error = None;
        match choice {
            Choice::Windows(name) => {
                s.windows = if name.is_empty() { None } else { find_windows_voice(&name) };
                s.current = Selection { model: WINDOWS.into(), voice: name };
                s.neural = None;
                s.api = None;
                s.loading = None;
            }
            Choice::Neural(spec, v) => {
                let wanted = Selection { model: spec.id.clone(), voice: v };
                if s.neural.as_ref().is_some_and(|n| n.spec.same(&spec)) {
                    s.current = wanted;
                    s.loading = None;
                    s.api = None;
                } else if s.loading.as_ref().is_some_and(|l| l.model == spec.id) {
                    s.loading = Some(wanted);
                } else {
                    s.load += 1;
                    let load = s.load;
                    s.loading = Some(wanted);
                    let selector = self.clone();
                    let name = spec.name.clone();
                    let spawned = std::thread::Builder::new()
                        .name("tts-load".into())
                        .spawn(move || {
                            let (id, name) = (spec.id.clone(), spec.name.clone());
                            selector.loaded(load, &id, &name, Neural::load_spec(spec))
                        });
                    if let Err(e) = spawned {
                        s.loading = None;
                        s.error = Some(format!("couldn't start loading the {name} voice model: {e}"));
                    }
                }
            }
            Choice::Api(m, v) => {
                s.current = Selection { model: m.id.clone(), voice: v };
                s.api = Some(m);
                s.neural = None;
                s.windows = None;
                s.loading = None;
            }
        }
    }

    /// A load of model `id` finished: it becomes current if it is still the one wanted.
    fn loaded(&self, load: u64, id: &str, name: &str, result: Result<Neural>) {
        let mut s = self.state();
        if s.load != load || !s.loading.as_ref().is_some_and(|l| l.model == id) {
            return;
        }
        let wanted = s.loading.take();
        match result {
            Ok(n) => {
                s.current = wanted.unwrap_or_else(Selection::windows_default);
                s.neural = Some(Arc::new(n));
                s.windows = None;
                s.api = None;
            }
            Err(e) => {
                let text = format!("couldn't load the {name} voice model: {e:#}");
                applog::write(&text);
                s.error = Some(text);
            }
        }
    }
}

/// A loaded neural model.
pub struct Neural {
    spec: Arc<NeuralSpec>,
    tts: OfflineTts,
    /// Pocket: each voice's recording (samples, sample rate), in voice order.
    references: Vec<Option<(Vec<f32>, i32)>>,
}

impl Neural {
    /// Loads built-in `model` from its folder in `dir` ([`Neural::load_spec`]).
    pub fn load(dir: &Path, model: &'static NeuralModel) -> Result<Neural> {
        Neural::load_spec(Arc::new(model.spec(dir)))
    }

    /// Loads a custom speech model folder [`custom_models::inspect`] found, as model `id`
    /// called `name` ([`Neural::load_spec`]).
    pub fn load_detected(id: &str, name: &str, model: &Detected) -> Result<Neural> {
        ensure!(model.slot == Slot::Tts, "the {} model is speech-to-text, not a voice", model.family.name());
        Neural::load_spec(Arc::new(custom_spec(id, name, model.clone())))
    }

    /// Loads `spec` (2 ONNX Runtime threads, no spinning) and speaks one word into nothing, so
    /// the first real sentence isn't slowed by ONNX Runtime's first run. sherpa-onnx exits the
    /// process on a missing file, so every file is checked first.
    pub fn load_spec(spec: Arc<NeuralSpec>) -> Result<Neural> {
        let m = &spec.model;
        // A custom folder may end the process in sherpa-onnx: only one that passed its check.
        let custom = neural_model(&spec.id).is_none();
        if custom {
            model_check::may_load(&m.folder)?;
        }
        let _loading = custom.then(|| model_check::loading(&m.folder));
        let path = |field: &str| m.path(field).map(Some);
        let mut c = OfflineTtsModelConfig { num_threads: THREADS, provider: Some(ort::provider()?), ..Default::default() };
        match m.family {
            Family::Supertonic => {
                c.supertonic = OfflineTtsSupertonicModelConfig {
                    duration_predictor: path("duration_predictor")?,
                    text_encoder: path("text_encoder")?,
                    vector_estimator: path("vector_estimator")?,
                    vocoder: path("vocoder")?,
                    tts_json: path("tts_json")?,
                    unicode_indexer: path("unicode_indexer")?,
                    voice_style: path("voice_style")?,
                };
            }
            Family::Pocket => {
                c.pocket = OfflineTtsPocketModelConfig {
                    lm_flow: path("lm_flow")?,
                    lm_main: path("lm_main")?,
                    encoder: path("encoder")?,
                    decoder: path("decoder")?,
                    text_conditioner: path("text_conditioner")?,
                    vocab_json: path("vocab_json")?,
                    token_scores_json: path("token_scores_json")?,
                    ..Default::default()
                };
            }
            Family::Kokoro => {
                c.kokoro = OfflineTtsKokoroModelConfig {
                    model: path("model")?,
                    voices: path("voices")?,
                    tokens: path("tokens")?,
                    lexicon: path("lexicon")?,
                    dict_dir: m.path_if("dict_dir")?,
                    ..Default::default()
                };
            }
            Family::Kitten => {
                c.kitten = OfflineTtsKittenModelConfig {
                    model: path("model")?,
                    voices: path("voices")?,
                    tokens: path("tokens")?,
                    lexicon: path("lexicon")?,
                    ..Default::default()
                };
            }
            Family::Vits => {
                c.vits = OfflineTtsVitsModelConfig {
                    model: path("model")?,
                    tokens: path("tokens")?,
                    lexicon: path("lexicon")?,
                    ..Default::default()
                };
            }
            other => bail!("the {} model is speech-to-text, not a voice", other.name()),
        }
        let references = m
            .voices
            .iter()
            .map(|v| v.reference.as_ref().map(|r| reference_audio(&m.folder.join(r))).transpose())
            .collect::<Result<Vec<_>>>()?;
        let config = OfflineTtsConfig { model: c, ..Default::default() };
        let tts = OfflineTts::create(&config)
            .ok_or_else(|| anyhow!("could not load the {} voice model in {}", spec.name, m.folder.display()))?;
        if m.family != Family::Pocket {
            let speakers = tts.num_speakers();
            let most = m.voices.iter().map(|v| v.sid).max().unwrap_or(0);
            ensure!(most < speakers.max(1), "the {} model has {speakers} voices, not {}", spec.name, most + 1);
        }
        let neural = Neural { spec, tts, references };
        neural.speak("Hello.", "", 1.0).context("trying the model")?;
        Ok(neural)
    }

    /// What it is: its id, name, folder, family and voices.
    pub fn model(&self) -> &NeuralSpec {
        &self.spec
    }

    /// `text` in `voice` (id or name; "" = the model's default) at `speed` (already mapped by
    /// [`speed`]): mono samples and their sample rate.
    pub fn speak(&self, text: &str, voice: &str, speed: f32) -> Result<(Vec<f32>, u32)> {
        self.speak_while(text, voice, speed, || true)
    }

    /// [`Neural::speak`] that may give up when `keep_going` turns false (sherpa-onnx asks it
    /// when it reports progress; Supertonic finishes a one-sentence text anyway, so callers
    /// still drop a result they no longer want).
    pub fn speak_while(
        &self,
        text: &str,
        voice: &str,
        speed: f32,
        keep_going: impl Fn() -> bool + 'static,
    ) -> Result<(Vec<f32>, u32)> {
        let (i, v) = self
            .spec
            .voice(voice)
            .with_context(|| format!("the {} model has no voice called {voice}", self.spec.name))?;
        let generation = match self.spec.model.family {
            Family::Supertonic => GenerationConfig {
                sid: v.sid,
                speed,
                num_steps: SUPERTONIC_STEPS,
                extra: Some(HashMap::from([("lang".to_string(), serde_json::json!("en"))])),
                ..Default::default()
            },
            Family::Pocket => {
                let (samples, rate) = self.references.get(i).cloned().flatten().context("the voice has no recording")?;
                GenerationConfig {
                    speed,
                    reference_audio: Some(samples),
                    reference_sample_rate: rate,
                    ..Default::default()
                }
            }
            _ => GenerationConfig { sid: v.sid, speed, ..Default::default() },
        };
        // A NUL would end the text sherpa-onnx gets early (and its CString would panic).
        let text = text.replace('\0', " ");
        let audio = self
            .tts
            .generate_with_config(&text, &generation, Some(move |_: &[f32], _: f32| keep_going()))
            .ok_or_else(|| anyhow!("the {} model made no audio", self.spec.name))?;
        let rate = u32::try_from(audio.sample_rate()).ok().filter(|r| *r > 0).context("no sample rate")?;
        Ok((audio.samples().to_vec(), rate))
    }
}

/// A voice recording for Pocket: mono samples and their sample rate.
fn reference_audio(path: &Path) -> Result<(Vec<f32>, i32)> {
    let pcm = wav::read_pcm16(path)?;
    let channels = usize::from(pcm.channels);
    let mono = pcm
        .samples
        .chunks(channels)
        .map(|frame| frame.iter().map(|&s| f32::from(s) / 32768.0).sum::<f32>() / channels as f32)
        .collect();
    Ok((mono, i32::try_from(pcm.sample_rate).context("sample rate")?))
}

/// The synthesizer, created once; `None` if Windows has no speech synthesis. Locked while it
/// renders, so the voice it was given is the one that speaks.
static SYNTH: LazyLock<Option<Mutex<SpeechSynthesizer>>> = LazyLock::new(|| {
    init_thread();
    SpeechSynthesizer::new().ok().map(Mutex::new)
});

thread_local! {
    static WINRT_READY: Cell<bool> = const { Cell::new(false) };
}

/// Initialises WinRT (multithreaded) on this thread once. Failures are ignored: "already
/// initialised" and "already single-threaded" both leave the thread usable.
fn init_thread() {
    WINRT_READY.with(|ready| {
        if !ready.get() {
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            ready.set(true);
        }
    });
}

/// The installed Windows voices (`id` and `name` the display name); empty when Windows has no
/// speech synthesis.
fn windows_voices() -> Vec<Voice> {
    init_thread();
    let Ok(all) = SpeechSynthesizer::AllVoices() else {
        return Vec::new();
    };
    let count = all.Size().unwrap_or(0);
    (0..count).filter_map(|i| all.GetAt(i).ok()).filter_map(|v| windows_voice(&v)).collect()
}

fn windows_voice(v: &VoiceInformation) -> Option<Voice> {
    let name = v.DisplayName().ok()?.to_string();
    let gender = match v.Gender().ok()? {
        VoiceGender::Female => "female",
        VoiceGender::Male => "male",
        _ => "voice",
    };
    let language = v.Language().map(|l| l.to_string()).unwrap_or_default();
    let detail = if language.is_empty() { gender.to_string() } else { format!("{gender}, {language}") };
    Some(Voice { model: WINDOWS.into(), id: name.clone(), name, detail, installed: true })
}

/// The installed Windows voice whose display name is `name`.
fn find_windows_voice(name: &str) -> Option<VoiceInformation> {
    init_thread();
    let all = SpeechSynthesizer::AllVoices().ok()?;
    let count = all.Size().ok()?;
    (0..count)
        .filter_map(|i| all.GetAt(i).ok())
        .find(|v| v.DisplayName().is_ok_and(|n| n == name))
}

/// The text's WAV rendered by `voice` (`None` = the Windows default) at speaking rate `rate`
/// (Windows takes 0.5..=6; a rate it refuses leaves the last one in place).
pub(crate) fn windows_wav(text: &str, voice: Option<&VoiceInformation>, rate: f32) -> Option<Vec<u8>> {
    init_thread();
    let synth = SYNTH.as_ref()?.lock().unwrap_or_else(|e| e.into_inner());
    let voice = match voice {
        Some(v) => v.clone(),
        None => SpeechSynthesizer::DefaultVoice().ok()?,
    };
    let _ = synth.SetVoice(&voice);
    if let Ok(options) = synth.Options() {
        let _ = options.SetSpeakingRate(f64::from(rate));
    }
    let stream = synth.SynthesizeTextToStreamAsync(&HSTRING::from(text)).ok()?.join().ok()?;
    drop(synth);
    let size = u32::try_from(stream.Size().ok()?).ok()?;
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    reader.LoadAsync(size).ok()?.join().ok()?;
    let mut bytes = vec![0u8; size as usize];
    reader.ReadBytes(&mut bytes).ok()?;
    Some(bytes)
}

/// Test helpers other modules' tests share.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    /// Finds the sherpa-onnx DLLs where the build put them (target\debug, next to the app), not
    /// System32's onnxruntime.dll stub: test binaries run from target\debug\deps and load the
    /// DLL on first use (see build.rs).
    pub(crate) fn use_app_dlls() {
        static DONE: std::sync::Once = std::sync::Once::new();
        DONE.call_once(|| {
            let exe = std::env::current_exe().unwrap();
            let app = exe.parent().and_then(Path::parent).unwrap();
            // SAFETY: a NUL-terminated wide path that outlives the call.
            unsafe {
                windows::Win32::System::LibraryLoader::SetDllDirectoryW(&HSTRING::from(app.as_os_str())).unwrap();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::use_app_dlls;
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    fn temp_dir(name: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "roger-tts-test-{}-{name}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Puts every kept file of `m` in `dir` (empty files: enough to count as downloaded).
    fn fake_download(dir: &Path, m: &NeuralModel) {
        let folder = dir.join(m.download.name);
        std::fs::create_dir_all(&folder).unwrap();
        for f in m.files() {
            std::fs::write(folder.join(f), b"").unwrap();
        }
    }

    /// A folder that looks like a Supertonic model with `voices` voices (files empty but
    /// `voice.bin`'s count).
    fn fake_supertonic(dir: &Path, voices: u64) -> PathBuf {
        let folder = dir.join("my-supertonic");
        std::fs::create_dir_all(&folder).unwrap();
        for f in SUPERTONIC_FILES {
            std::fs::write(folder.join(f), b"").unwrap();
        }
        std::fs::write(folder.join("voice.bin"), [voices.to_le_bytes(), [0; 8]].concat()).unwrap();
        folder
    }

    fn custom(id: &str, folder: &Path) -> Arc<NeuralSpec> {
        Arc::new(custom_spec(id, "My Voice", custom_models::inspect(folder).unwrap()))
    }

    fn windows_list() -> Vec<Voice> {
        ["Microsoft David", "Microsoft Zira", "Microsoft Mark"]
            .iter()
            .map(|n| Voice {
                model: WINDOWS.into(),
                id: n.to_string(),
                name: n.to_string(),
                detail: "male, en-US".into(),
                installed: true,
            })
            .collect()
    }

    #[test]
    fn voice_words_are_the_names_as_said() {
        let dir = temp_dir("words");
        let mine = custom("my-voice", &fake_supertonic(&dir, 2));
        let words = words_for(&windows_list(), &[mine]);
        for w in ["David", "Zira", "Mark", "Supertonic", "female one", "male two", "male five", "My Voice", "Voice two"] {
            assert!(words.iter().any(|x| x.eq_ignore_ascii_case(w)), "{w:?} in {words:?}");
        }
        assert!(!words.iter().any(|w| w.starts_with("Microsoft") || w.chars().any(|c| c.is_ascii_digit())), "{words:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn voice_list_has_the_windows_voices_then_every_model_voice() {
        let dir = temp_dir("voices");
        let list = voices_in(&dir, windows_list(), &[]);
        assert_eq!(list.len(), 3 + MODELS.iter().map(|m| m.voices.len()).sum::<usize>());
        assert_eq!(list[1].id, "Microsoft Zira");
        let supertonic: Vec<&Voice> = list.iter().filter(|v| v.model == "supertonic").collect();
        assert_eq!(supertonic.len(), 10);
        assert_eq!(
            (supertonic[0].id.as_str(), supertonic[0].name.as_str(), supertonic[0].detail.as_str()),
            ("F1", "Female 1", "female, en")
        );
        assert_eq!(supertonic[5].id, "M1");
        assert!(supertonic.iter().all(|v| !v.installed));
        fake_download(&dir, &MODELS[0]);
        assert!(voices_in(&dir, windows_list(), &[]).iter().all(|v| v.installed));
        // Custom models' voices come last, always installed.
        let mine = custom("my-voice", &fake_supertonic(&dir, 3));
        let with = voices_in(&dir, windows_list(), &[mine]);
        let ids: Vec<(&str, &str, bool)> =
            with.iter().filter(|v| v.model == "my-voice").map(|v| (v.id.as_str(), v.name.as_str(), v.installed)).collect();
        assert_eq!(ids, [("1", "Voice 1", true), ("2", "Voice 2", true), ("3", "Voice 3", true)]);
        assert_eq!(with.len(), list.len() + 3);
        // As JSON for the Settings page and the tray.
        let json = serde_json::to_value(&list[0]).unwrap();
        assert_eq!(json["model"], "windows");
        assert!(json.get("installed").is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_real_windows_voices_list_reads() {
        // Whatever is installed: every entry is a Windows voice with a name.
        for v in windows_voices() {
            assert_eq!(v.model, WINDOWS);
            assert!(!v.name.is_empty() && v.installed, "{v:?}");
        }
    }

    #[test]
    fn a_voice_is_found_as_it_is_said() {
        let dir = temp_dir("find");
        let list = voices_in(&dir, windows_list(), &[]);
        let found = |model: Option<&str>, said: &str| find_voice(&list, model, said).map(|v| (v.model.as_str(), v.id.as_str()));
        assert_eq!(found(None, "Zira"), Some(("windows", "Microsoft Zira")));
        assert_eq!(found(None, "Zira's voice"), Some(("windows", "Microsoft Zira")));
        assert_eq!(found(None, "zira\u{2019}s"), Some(("windows", "Microsoft Zira")));
        assert_eq!(found(Some("windows"), "microsoft mark"), Some(("windows", "Microsoft Mark")));
        assert_eq!(found(None, "female 1"), Some(("supertonic", "F1")));
        assert_eq!(found(None, "m 3"), Some(("supertonic", "M3")));
        assert_eq!(found(Some("windows"), "F1"), None);
        assert_eq!(found(None, "Hazel"), None);
        assert_eq!(found(None, " "), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_download_of_a_model_at_a_time() {
        assert!(!downloading("supertonic"));
        let held = {
            DOWNLOADING.lock().unwrap().push("supertonic");
            Downloading("supertonic")
        };
        assert!(downloading("Supertonic"));
        let e = download("supertonic", &|_| {}).unwrap_err().to_string();
        assert_eq!(e, "The Supertonic voice model is already downloading");
        drop(held);
        assert!(!downloading("supertonic"));
        assert_eq!(download("kokoro", &|_| {}).unwrap_err().to_string(), "There is no neural speech model called kokoro");
    }

    #[test]
    fn choosing_a_voice_checks_the_model_the_voice_and_the_download() {
        let dir = temp_dir("choose");
        let windows = windows_list();
        let pick = |model: &str, voice: &str| choose(&dir, model, voice, &windows, &[]);
        assert!(matches!(pick("windows", "").unwrap(), Choice::Windows(n) if n.is_empty()));
        assert!(matches!(pick("Windows", "zira").unwrap(), Choice::Windows(n) if n == "Microsoft Zira"));
        assert!(matches!(pick("windows", "microsoft mark").unwrap(), Choice::Windows(n) if n == "Microsoft Mark"));
        let e = pick("windows", "Hazel").unwrap_err().to_string();
        assert_eq!(e, "There is no Windows voice called Hazel. Installed: Microsoft David, Microsoft Zira, Microsoft Mark");
        assert_eq!(choose(&dir, "windows", "Zira", &[], &[]).unwrap_err().to_string(), "Windows has no voices installed");
        let e = pick("kokoro", "").unwrap_err().to_string();
        assert_eq!(e, "There is no speech model called kokoro. Models: windows, supertonic");
        let e = pick("supertonic", "F9").unwrap_err().to_string();
        assert!(e.starts_with("The Supertonic model has no voice called F9. Voices: F1, F2"), "{e}");
        // Not downloaded: the error names the download, and callers can tell it apart.
        let e = pick("supertonic", "m2").unwrap_err();
        let missing = e.downcast_ref::<NotDownloaded>().unwrap();
        assert_eq!(missing.download.id, "supertonic");
        assert_eq!(
            e.to_string(),
            "The Supertonic voice model isn't downloaded: download \"supertonic\" (85 MB) first"
        );
        fake_download(&dir, &MODELS[0]);
        assert!(matches!(pick("supertonic", "m2").unwrap(), Choice::Neural(m, v) if m.id == "supertonic" && v == "M2"));
        assert!(matches!(pick("SUPERTONIC", "Female 3").unwrap(), Choice::Neural(_, v) if v == "F3"));
        // "" = the model's default voice.
        assert!(matches!(pick("supertonic", "").unwrap(), Choice::Neural(_, v) if v == "F1"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_custom_model_is_chosen_like_the_built_in_ones() {
        let dir = temp_dir("choose-custom");
        let mine = custom("my-voice", &fake_supertonic(&dir, 10));
        let list = [mine];
        let pick = |model: &str, voice: &str| choose(&dir, model, voice, &[], &list);
        assert!(matches!(pick("My-Voice", "male 2").unwrap(), Choice::Neural(m, v) if m.id == "my-voice" && v == "M2"));
        assert!(matches!(pick("my-voice", "").unwrap(), Choice::Neural(_, v) if v == "F1"));
        let e = pick("my-voice", "Bob").unwrap_err().to_string();
        assert!(e.starts_with("The My Voice model has no voice called Bob. Voices: F1"), "{e}");
        let e = pick("other", "").unwrap_err().to_string();
        assert_eq!(e, "There is no speech model called other. Models: windows, supertonic, my-voice");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn custom_models_are_registered_with_their_problems() {
        let dir = temp_dir("register");
        let folder = fake_supertonic(&dir, 10);
        let model = |id: &str, folder: &Path| CustomVoiceModel { id: id.into(), name: format!("{id} name"), folder: folder.into() };
        let problems = set_custom_models(&[
            model("reg-voice", &folder),
            model("reg-voice", &folder),
            model("supertonic", &folder),
            model("Bad Id", &folder),
            model("reg-empty", &dir.join("nothing")),
        ]);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].contains("used twice") && problems[1].contains("built-in"), "{problems:?}");
        let ids: Vec<String> = custom_models().iter().map(|m| m.id.clone()).collect();
        assert_eq!(ids, ["reg-voice"]);
        assert_eq!(speed("reg-voice", 9.0), CUSTOM_SPEEDS.1);
        assert!(voices().iter().any(|v| v.model == "reg-voice" && v.id == "M5"));
        assert!(voice_words().iter().any(|w| w == "reg-voice name"));
        assert!(set_custom_models(&[]).is_empty());
        assert!(custom_models().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_speaking_rate_maps_into_each_models_speeds() {
        assert_eq!(speed(WINDOWS, 1.0), 1.0);
        assert_eq!(speed(WINDOWS, 3.0), 3.0);
        assert_eq!(speed(WINDOWS, 0.25), 0.5);
        assert_eq!(speed(WINDOWS, 9.0), 6.0);
        assert_eq!(speed("supertonic", 1.25), 1.25);
        assert_eq!(speed("supertonic", 3.0), 2.0);
        assert_eq!(speed("supertonic", 0.25), 0.5);
        assert_eq!(speed("supertonic", f32::NAN), 1.0);
        assert_eq!(speed("nothing", 2.0), 1.0);
    }

    #[test]
    fn catalog_entries_match_the_models() {
        let mut ids: Vec<&str> = models::MANIFEST.iter().chain(&models::TTS_MODELS).map(|m| m.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), models::MANIFEST.len() + models::TTS_MODELS.len(), "ids clash");
        assert_eq!(MODELS.len(), models::TTS_MODELS.len());
        for m in &MODELS {
            let d = m.download;
            assert_eq!(d.id, m.id);
            assert!(models::TTS_MODELS.iter().any(|t| std::ptr::eq(t, d) || t.id == d.id));
            assert_eq!(d.sha256.len(), 64, "{}", d.id);
            assert!(d.sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{}", d.id);
            assert_eq!(
                d.url,
                format!("https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/{}.tar.bz2", d.name)
            );
            match d.kind {
                models::Kind::TarBz2 { keep } => assert_eq!(keep, m.files(), "{}", d.id),
                models::Kind::File => panic!("{} should be an archive", d.id),
            }
            assert!(!m.voices.is_empty());
            assert!(m.speeds.0 <= 1.0 && 1.0 <= m.speeds.1);
            let mut voice_ids: Vec<&str> = m.voices.iter().map(|v| v.id).collect();
            voice_ids.sort_unstable();
            voice_ids.dedup();
            assert_eq!(voice_ids.len(), m.voices.len(), "{}", m.id);
            // Its folder is what detection finds, with the same voices.
            let dir = temp_dir("catalog");
            fake_download(&dir, m);
            std::fs::write(dir.join(d.name).join("voice.bin"), [10u64.to_le_bytes(), [0; 8]].concat()).unwrap();
            let found = custom_models::inspect(&dir.join(d.name)).unwrap();
            let spec = m.spec(&dir);
            assert_eq!(found.family, spec.model.family);
            assert_eq!(found.files, spec.model.files);
            let ids = |v: &[DetectedVoice]| v.iter().map(|v| (v.id.clone(), v.sid)).collect::<Vec<_>>();
            assert_eq!(ids(&found.voices), ids(&spec.model.voices));
            std::fs::remove_dir_all(&dir).unwrap();
        }
        assert_eq!(models::TTS_MODELS[0].bytes, 84_692_981);
    }

    /// A downloaded copy of `m`: in the models folder, else in the dev data's
    /// (`%LOCALAPPDATA%\rogerroger-dev\models`); `None` skips the test.
    fn downloaded(m: &NeuralModel) -> Option<PathBuf> {
        let dev = paths::data_dir().with_file_name("rogerroger-dev").join("models");
        let dir = [paths::models_dir(), dev].into_iter().find(|d| m.installed_in(d))?;
        use_app_dlls();
        Some(dir)
    }

    #[test]
    fn every_downloaded_model_speaks_each_voice_kind() {
        for m in &MODELS {
            let Some(dir) = downloaded(m) else {
                eprintln!("skipped: the {} model isn't downloaded", m.name);
                continue;
            };
            let n = Neural::load(&dir, m).unwrap();
            for voice in ["", "M1"] {
                let (samples, rate) = n.speak("The build finished with 2 warnings.", voice, speed(m.id, 1.0)).unwrap();
                let seconds = samples.len() as f32 / rate as f32;
                assert!((1.0..8.0).contains(&seconds), "{} {voice}: {seconds} s", m.id);
                assert!(samples.iter().any(|s| s.abs() > 0.05), "{} {voice}: silent", m.id);
            }
            // Faster speech is shorter.
            let (normal, _) = n.speak("Opened League of Legends.", "", 1.0).unwrap();
            let (fast, _) = n.speak("Opened League of Legends.", "", speed(m.id, 2.0)).unwrap();
            assert!(fast.len() < normal.len() * 3 / 4, "{}: {} vs {}", m.id, fast.len(), normal.len());
        }
    }

    #[test]
    fn a_downloaded_model_loads_in_the_background_and_then_speaks() {
        let m = &MODELS[0];
        let Some(dir) = downloaded(m) else {
            eprintln!("skipped: the {} model isn't downloaded", m.name);
            return;
        };
        let selector = Arc::new(Selector::new());
        selector.select(choose(&dir, m.id, "M2", &[], &[]).unwrap());
        // Until it's ready, the previous voice (the Windows default) speaks.
        {
            let s = selector.state();
            assert_eq!(s.current, Selection::windows_default());
            assert_eq!(s.loading, Some(Selection { model: m.id.into(), voice: "M2".into() }));
        }
        // Another voice of the model being loaded: it loads once, with that voice.
        selector.select(choose(&dir, m.id, "F2", &[], &[]).unwrap());
        wait_loaded(&selector);
        let s = selector.state();
        assert_eq!(s.error, None);
        assert_eq!(s.current, Selection { model: m.id.into(), voice: "F2".into() });
        assert!(s.neural.is_some() && s.windows.is_none());
        drop(s);
        // Another voice of the loaded model: at once.
        selector.select(choose(&dir, m.id, "M3", &[], &[]).unwrap());
        assert_eq!(selector.state().current.voice, "M3");
        assert!(selector.state().loading.is_none());
        // The same folder as a custom model: another model, loaded on its own.
        let mine = custom("my-supertonic", &dir.join(m.download.name));
        selector.select(choose(&dir, "my-supertonic", "Male 4", &[], &[mine]).unwrap());
        wait_loaded(&selector);
        let s = selector.state();
        assert_eq!(s.error, None);
        assert_eq!(s.current, Selection { model: "my-supertonic".into(), voice: "M4".into() });
        let (samples, rate) = s.neural.as_ref().unwrap().speak("Custom voice ready.", "M4", 1.0).unwrap();
        assert!(samples.len() as f32 / rate as f32 > 0.5);
        drop(s);
        // Back to Windows: the model is let go.
        selector.select(Choice::Windows(String::new()));
        let s = selector.state();
        assert_eq!(s.current, Selection::windows_default());
        assert!(s.neural.is_none());
    }

    fn wait_loaded(selector: &Selector) {
        let end = Instant::now() + Duration::from_secs(60);
        while selector.state().loading.is_some() {
            assert!(Instant::now() < end, "still loading");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_model_that_fails_to_load_keeps_the_previous_voice() {
        let dir = temp_dir("broken");
        // Downloaded when picked, then a file went missing before it loaded.
        fake_download(&dir, &MODELS[0]);
        let selector = Arc::new(Selector::new());
        let choice = choose(&dir, "supertonic", "", &[], &[]).unwrap();
        std::fs::remove_file(dir.join(MODELS[0].download.name).join("voice.bin")).unwrap();
        selector.select(choice);
        wait_loaded(&selector);
        let s = selector.state();
        assert_eq!(s.current, Selection::windows_default());
        let error = s.error.as_deref().unwrap_or_default();
        assert!(error.starts_with("couldn't load the Supertonic voice model: model file missing"), "{error}");
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn api_model(id: &str) -> ApiVoiceModel {
        ApiVoiceModel {
            id: id.into(),
            name: "Mock voice".into(),
            api: Api::new(crate::api_models::Kind::OpenAi, Some("http://127.0.0.1:8899/v1")).unwrap(),
            model: "tts-1".into(),
            voice: "alloy".into(),
        }
    }

    #[test]
    fn an_api_voice_is_one_voice_takes_any_voice_id_and_speaks_at_once() {
        let api = vec![Arc::new(api_model("mock-voice"))];
        let listed = api_voices(&api);
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].model.as_str(), listed[0].id.as_str(), listed[0].name.as_str()), ("mock-voice", "alloy", "Mock voice"));
        assert_eq!(listed[0].detail, "tts-1 voice alloy through 127.0.0.1:8899");
        assert!(matches!(choose_api("Mock-Voice", "", &api), Some(Ok(Choice::Api(_, v))) if v == "alloy"));
        assert!(matches!(choose_api("mock-voice", "nova", &api), Some(Ok(Choice::Api(_, v))) if v == "nova"));
        assert!(matches!(choose_api("mock-voice", "..", &api), Some(Err(_))));
        assert!(choose_api("windows", "", &api).is_none());
        // Picked at once (nothing to load), and a Windows voice replaces it.
        let selector = Arc::new(Selector::new());
        selector.select(choose_api("mock-voice", "nova", &api).unwrap().unwrap());
        {
            let s = selector.state();
            assert_eq!(s.current, Selection { model: "mock-voice".into(), voice: "nova".into() });
            assert!(s.api.is_some() && s.neural.is_none() && s.loading.is_none());
        }
        selector.select(Choice::Windows(String::new()));
        assert!(selector.state().api.is_none());
    }

    #[test]
    fn api_models_with_a_taken_id_are_left_out() {
        let problems = set_api_models(&[api_model("supertonic"), api_model("windows"), api_model("dup"), api_model("dup")]);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(api_models().len(), 1);
        set_api_models(&[]);
    }
}

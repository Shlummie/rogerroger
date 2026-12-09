//! The tray's "Interpreter model", "Thinking", "Voice" and "Speech-to-text" submenus: worked out
//! as plain data from the settings, the models omp can use, the voices and the speech-to-text
//! choices ([`menus`]), then made into menu items ([`fill`]). A click is a settings edit
//! ([`click`]), saved the way an edit by voice is, or a speech model's download.

use engine::any_models::SttChoice;
use engine::custom_models::Slot;
use engine::model_match::{self, LEVELS};
use engine::omp::ModelRef;
use engine::settings::{self, CustomModel, EditOp, ModelSource, Settings, SettingsEdit, Tts};
use engine::tts::{self, Voice};
use serde_json::Value;
use tauri::menu::{CheckMenuItem, IsMenuItem, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, Wry};

/// Menu ids of the model items: this, then the model (`provider/id`; nothing: omp's role).
const MODEL_ID: &str = "imodel:";
/// Menu ids of the thinking items: this, then the level (nothing: the model's default).
const THINKING_ID: &str = "ithink:";
/// Menu ids of the voice items: this, then the model, `:` and the voice (nothing: the model's
/// default).
const VOICE_ID: &str = "tvoice:";
/// Menu ids of the download items: this, then the speech model.
const DOWNLOAD_ID: &str = "tdownload:";
/// Menu ids of the speech-to-text items: this, then the model (`stt.model`).
const STT_ID: &str = "stt:";
/// After a model that sends to a cloud API.
const API: &str = " (API)";
/// After a model that can't be used yet (a local folder not checked, or that failed its check).
const NOT_READY: &str = " (not ready)";
/// The Windows voice item for the Windows default (`tts.voice` empty).
const WINDOWS_DEFAULT: &str = "Windows default";
/// The model item for omp's own choice (`interpreter.model` empty).
const ROLE: &str = "omp's interpreter role";
/// The thinking item for the model's own level (`interpreter.thinking` empty).
const DEFAULT_LEVEL: &str = "The model's default";
/// Shown (disabled) while no omp session can list the models.
pub const NO_SESSION: &str = "Start an omp session to see all models";
/// A quick model omp can't use now.
const NOT_AVAILABLE: &str = "(not available)";
/// The submenu with every model omp can use, by provider.
const ALL_MODELS: &str = "All models";

/// A menu entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A choice, checked when it is the current one.
    Check { id: String, label: String, checked: bool, enabled: bool },
    /// Disabled text.
    Note(String),
    /// A plain item that does something when clicked.
    Action { id: String, label: String },
    Separator,
    Sub { label: String, entries: Vec<Entry> },
}

/// What the submenus hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Menus {
    pub model: Vec<Entry>,
    pub thinking: Vec<Entry>,
    pub voice: Vec<Entry>,
    pub stt: Vec<Entry>,
}

/// A speech model downloading: its id, and the megabytes done of all (`None` before the first
/// report).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Downloading {
    pub model: String,
    pub done_mb: Option<(u64, u64)>,
}

/// The submenus for the settings held, the models omp can use (`None`: no omp session with
/// the voice bridge could list them), the voices, the speech model downloading and the
/// speech-to-text choices ([`engine::any_models::stt_choices`]). Model: omp's interpreter
/// role, the quick models ([`Interpreter::quick`]) and the current model if it isn't one, each
/// checked when current; with the model list, the quick models omp can't use are marked and
/// disabled and every model is under "All models"; without it, a disabled note says how to get
/// them. Thinking: the model's default, then omp's levels. Voice: [`voice_menu`].
/// Speech-to-text: [`stt_menu`].
///
/// [`Interpreter::quick`]: settings::Interpreter::quick
pub fn menus(settings: &Settings, models: Option<&[ModelRef]>, voices: &[Voice], downloading: Option<&Downloading>, stt: &[SttChoice]) -> Menus {
    let interpreter = &settings.interpreter;
    let current = interpreter.model.trim();
    let check = |key: &str, label: String, enabled: bool| Entry::Check {
        id: format!("{MODEL_ID}{key}"),
        label,
        checked: key.eq_ignore_ascii_case(current),
        enabled,
    };
    let mut keys = interpreter.quick(models);
    if !current.is_empty() && !keys.iter().any(|k| k.eq_ignore_ascii_case(current)) {
        keys.push(current.to_string());
    }
    let mut model = vec![check("", ROLE.into(), true)];
    match models {
        Some(models) => {
            let found: Vec<Option<&ModelRef>> = keys.iter().map(|k| settings::find_model(models, k)).collect();
            for (key, m) in keys.iter().zip(&found) {
                model.push(match m {
                    Some(m) => {
                        let name = model_match::spoken_name(&m.name);
                        let twice = found.iter().flatten().filter(|o| model_match::spoken_name(&o.name) == name).count() > 1;
                        check(key, if twice { format!("{name} on {}", m.provider) } else { name.to_string() }, true)
                    }
                    None => check(key, format!("{key} {NOT_AVAILABLE}"), false),
                });
            }
            model.push(Entry::Separator);
            model.push(Entry::Sub { label: ALL_MODELS.into(), entries: all_models(models, current) });
        }
        None => {
            model.extend(keys.iter().map(|k| check(k, k.clone(), true)));
            model.push(Entry::Separator);
            model.push(Entry::Note(NO_SESSION.into()));
        }
    }
    let level = interpreter.thinking.as_str();
    let thinking = std::iter::once(("", DEFAULT_LEVEL.to_string()))
        .chain(LEVELS.iter().map(|l| (*l, level_label(l))))
        .map(|(value, label)| Entry::Check { id: format!("{THINKING_ID}{value}"), label, checked: value == level, enabled: true })
        .collect();
    Menus {
        model,
        thinking,
        voice: voice_menu(&settings.tts, voices, downloading, &settings.models.custom),
        stt: stt_menu(stt, &settings.stt.model),
    }
}

/// The Voice submenu, grouped by speech model: the Windows default and each Windows voice, then
/// per neural model a submenu of its voices once it is downloaded ("Supertonic voices", "… (in
/// use)" while it speaks), else "Download Supertonic, 85 MB" (while it downloads, a disabled
/// note with how far it is), then each custom speech model under its name: an API one is one
/// item ("Mock voice (API)", its configured voice), a local one a submenu of its voices once it
/// passed its check, else a disabled "… (not ready)". The voice `speech` names is checked; a
/// voice it names that isn't there checks nothing.
pub fn voice_menu(speech: &Tts, voices: &[Voice], downloading: Option<&Downloading>, custom: &[CustomModel]) -> Vec<Entry> {
    let chosen = |model: &str, voice: &str| speech.model.eq_ignore_ascii_case(model) && speech.voice.trim().eq_ignore_ascii_case(voice);
    let check = |model: &str, voice: &str, label: String| Entry::Check {
        id: format!("{VOICE_ID}{model}:{voice}"),
        label,
        checked: chosen(model, voice),
        enabled: true,
    };
    let mut menu = vec![check(tts::WINDOWS, "", WINDOWS_DEFAULT.into())];
    menu.extend(voices.iter().filter(|v| v.model == tts::WINDOWS).map(|v| check(tts::WINDOWS, &v.id, v.name.clone())));
    for m in &tts::MODELS {
        menu.push(Entry::Separator);
        let of: Vec<&Voice> = voices.iter().filter(|v| v.model == m.id).collect();
        let mb = m.download.bytes.div_ceil(1_000_000);
        if of.first().is_some_and(|v| v.installed) {
            let in_use = if speech.model.eq_ignore_ascii_case(m.id) { " (in use)" } else { "" };
            let first = m.voices.first().map_or("", |v| v.id);
            let entries = of
                .iter()
                .map(|v| {
                    let mut e = check(m.id, &v.id, format!("{} ({})", v.name, v.id));
                    // The model's default voice is checked for an empty voice too.
                    if let Entry::Check { checked, .. } = &mut e {
                        *checked |= v.id == first && chosen(m.id, "");
                    }
                    e
                })
                .collect();
            menu.push(Entry::Sub { label: format!("{} voices{in_use}", m.name), entries });
        } else if let Some(d) = downloading.filter(|d| d.model.eq_ignore_ascii_case(m.id)) {
            menu.push(Entry::Note(match d.done_mb {
                Some((done, all)) => format!("Downloading {}: {done} of {all} MB", m.name),
                None => format!("Downloading {}…", m.name),
            }));
        } else {
            menu.push(Entry::Action { id: format!("{DOWNLOAD_ID}{}", m.id), label: format!("Download {}, {mb} MB", m.name) });
        }
    }
    for m in custom.iter().filter(|m| m.slot == Slot::Tts) {
        menu.push(Entry::Separator);
        let name = if m.name.trim().is_empty() { m.id.as_str() } else { m.name.trim() };
        if m.source != ModelSource::Local {
            // One voice, the one it is set up with: "" picks it.
            menu.push(Entry::Check {
                id: format!("{VOICE_ID}{}:", m.id),
                label: format!("{name}{API}"),
                checked: speech.model.eq_ignore_ascii_case(&m.id),
                enabled: true,
            });
            continue;
        }
        let of: Vec<&Voice> = voices.iter().filter(|v| v.model == m.id && v.installed).collect();
        let Some(first) = of.first().map(|v| v.id.clone()) else {
            menu.push(Entry::Note(format!("{name}{NOT_READY}")));
            continue;
        };
        let in_use = if speech.model.eq_ignore_ascii_case(&m.id) { " (in use)" } else { "" };
        let entries = of
            .iter()
            .map(|v| {
                let label = if v.name == v.id { v.name.clone() } else { format!("{} ({})", v.name, v.id) };
                let mut e = check(&m.id, &v.id, label);
                // Its first voice is checked for an empty voice too.
                if let Entry::Check { checked, .. } = &mut e {
                    *checked |= v.id == first && chosen(&m.id, "");
                }
                e
            })
            .collect();
        menu.push(Entry::Sub { label: format!("{name} voices{in_use}"), entries });
    }
    menu
}

/// The Speech-to-text submenu: Parakeet, then each custom speech-to-text model ("… (API)" when
/// it sends to a cloud API), the one `current` names checked. One that isn't ready (a local
/// folder not checked yet, or that failed) is shown disabled with "(not ready)".
pub fn stt_menu(choices: &[SttChoice], current: &str) -> Vec<Entry> {
    choices
        .iter()
        .map(|c| {
            let api = if c.api { API } else { "" };
            let ready = if c.ready { "" } else { NOT_READY };
            Entry::Check {
                id: format!("{STT_ID}{}", c.id),
                label: format!("{}{api}{ready}", c.name),
                checked: c.id.eq_ignore_ascii_case(current.trim()),
                enabled: c.ready,
            }
        })
        .collect()
}

/// Every model, a submenu per provider in the order omp lists them.
fn all_models(models: &[ModelRef], current: &str) -> Vec<Entry> {
    let mut providers: Vec<(&str, Vec<Entry>)> = Vec::new();
    for m in models {
        let key = settings::model_key(m);
        let entry = Entry::Check {
            id: format!("{MODEL_ID}{key}"),
            label: m.name.clone(),
            checked: key.eq_ignore_ascii_case(current),
            enabled: true,
        };
        match providers.iter_mut().find(|(p, _)| *p == m.provider) {
            Some((_, entries)) => entries.push(entry),
            None => providers.push((&m.provider, vec![entry])),
        }
    }
    providers.into_iter().map(|(p, entries)| Entry::Sub { label: p.to_string(), entries }).collect()
}

/// A level as the menu shows it: "Extra high", "Max".
fn level_label(level: &str) -> String {
    let spoken = model_match::spoken_level(level);
    let mut chars = spoken.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// What a menu item's click does.
#[derive(Clone, Debug, PartialEq)]
pub enum Click {
    /// These settings edits, in order (a voice sets the speech model, then the voice).
    Edits(Vec<SettingsEdit>),
    /// Download this speech model, then switch to it.
    Download(String),
}

/// What a menu item's click does; `None` for another item.
pub fn click(id: &str) -> Option<Click> {
    let set = |path: &str, value: &str| SettingsEdit { op: EditOp::Set, path: path.into(), value: Value::from(value) };
    if let Some(model) = id.strip_prefix(DOWNLOAD_ID) {
        return Some(Click::Download(model.into()));
    }
    let edits = if let Some(model) = id.strip_prefix(MODEL_ID) {
        vec![set("interpreter.model", model)]
    } else if let Some(level) = id.strip_prefix(THINKING_ID) {
        vec![set("interpreter.thinking", level)]
    } else if let Some(model) = id.strip_prefix(STT_ID) {
        vec![set("stt.model", model)]
    } else {
        let (model, voice) = id.strip_prefix(VOICE_ID)?.split_once(':')?;
        vec![set("tts.model", model), set("tts.voice", voice)]
    };
    Some(Click::Edits(edits))
}

/// Replaces what `menu` holds with `entries`.
pub fn fill(app: &AppHandle, menu: &Submenu<Wry>, entries: &[Entry]) -> tauri::Result<()> {
    while menu.remove_at(0)?.is_some() {}
    for entry in entries {
        menu.append(&*item(app, entry)?)?;
    }
    Ok(())
}

fn item(app: &AppHandle, entry: &Entry) -> tauri::Result<Box<dyn IsMenuItem<Wry>>> {
    Ok(match entry {
        Entry::Check { id, label, checked, enabled } => {
            Box::new(CheckMenuItem::with_id(app, id, label, *enabled, *checked, None::<&str>)?)
        }
        Entry::Note(text) => Box::new(MenuItem::new(app, text, false, None::<&str>)?),
        Entry::Action { id, label } => Box::new(MenuItem::with_id(app, id, label, true, None::<&str>)?),
        Entry::Separator => Box::new(PredefinedMenuItem::separator(app)?),
        Entry::Sub { label, entries } => {
            let sub = Submenu::new(app, label, true)?;
            fill(app, &sub, entries)?;
            Box::new(sub)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::settings::Interpreter;

    fn model(provider: &str, id: &str, name: &str) -> ModelRef {
        ModelRef { provider: provider.into(), id: id.into(), name: name.into() }
    }

    fn usable() -> Vec<ModelRef> {
        vec![
            model("anthropic", "claude-opus-5-5", "Claude Opus 5.5"),
            model("anthropic", "claude-sonnet-5-5", "Claude Sonnet 5.5"),
            model("openrouter", "anthropic/claude-sonnet-5.5", "Claude Sonnet 5.5"),
            model("anthropic", "claude-haiku-4-5", "Claude Haiku 4.5"),
            model("openai", "gpt-5", "GPT-5"),
        ]
    }

    fn check(key: &str, label: &str, checked: bool, enabled: bool) -> Entry {
        Entry::Check { id: format!("imodel:{key}"), label: label.into(), checked, enabled }
    }

    /// The model menu's checks, without the "All models" submenu.
    fn checks(menus: &Menus) -> Vec<Entry> {
        menus.model.iter().filter(|e| matches!(e, Entry::Check { .. })).cloned().collect()
    }

    /// The menus for the interpreter settings, with the Windows default voice and no voices.
    fn built(interpreter: &Interpreter, models: Option<&[ModelRef]>) -> Menus {
        let settings = Settings { interpreter: interpreter.clone(), ..Settings::default() };
        super::menus(&settings, models, &[], None, &[])
    }

    /// A custom model as settings.json holds it.
    fn custom(json: serde_json::Value) -> CustomModel {
        serde_json::from_value(json).unwrap()
    }

    fn stt_choice(id: &str, name: &str, ready: bool, api: bool) -> SttChoice {
        SttChoice { id: id.into(), name: name.into(), ready, api }
    }

    /// This PC's Windows voices and Supertonic's first two voices, downloaded or not.
    fn voices(installed: bool) -> Vec<Voice> {
        let voice = |model: &str, id: &str, name: &str, installed: bool| Voice {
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
        ]
    }

    fn voice_check(model: &str, voice: &str, label: &str, checked: bool) -> Entry {
        Entry::Check { id: format!("tvoice:{model}:{voice}"), label: label.into(), checked, enabled: true }
    }

    #[test]
    fn the_model_menu_offers_the_role_and_the_quick_models_with_a_check_on_the_current() {
        let models = usable();
        // Nothing chosen: the role is checked; the quick models are the newest of each family.
        let menus = built(&Interpreter::default(), Some(&models));
        assert_eq!(
            checks(&menus),
            [
                check("", "omp's interpreter role", true, true),
                check("anthropic/claude-opus-5-5", "Opus 5.5", false, true),
                check("anthropic/claude-sonnet-5-5", "Sonnet 5.5", false, true),
                check("anthropic/claude-haiku-4-5", "Haiku 4.5", false, true),
            ]
        );
        // Every model, by provider, under "All models".
        let Some(Entry::Sub { label, entries }) = menus.model.last() else { panic!("{:?}", menus.model) };
        assert_eq!(label, "All models");
        let providers: Vec<(&str, usize)> = entries
            .iter()
            .map(|e| match e {
                Entry::Sub { label, entries } => (label.as_str(), entries.len()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(providers, [("anthropic", 3), ("openrouter", 1), ("openai", 1)]);

        // Listed quick models, one omp can't use and the current one that isn't listed: the
        // current one is added and checked; one named twice says its provider.
        let interpreter = Interpreter {
            model: "openai/gpt-5".into(),
            quick_models: vec!["anthropic/claude-sonnet-5-5".into(), "openrouter/anthropic/claude-sonnet-5.5".into(), "x/gone".into()],
            ..Interpreter::default()
        };
        assert_eq!(
            checks(&built(&interpreter, Some(&models))),
            [
                check("", "omp's interpreter role", false, true),
                check("anthropic/claude-sonnet-5-5", "Sonnet 5.5 on anthropic", false, true),
                check("openrouter/anthropic/claude-sonnet-5.5", "Sonnet 5.5 on openrouter", false, true),
                check("x/gone", "x/gone (not available)", false, false),
                check("openai/gpt-5", "GPT-5", true, true),
            ]
        );
    }

    #[test]
    fn without_an_omp_session_the_quick_list_shows_unchecked_by_omp_and_a_note() {
        let interpreter = Interpreter {
            model: "anthropic/claude-haiku-4-5".into(),
            quick_models: vec!["x/gone".into()],
            ..Interpreter::default()
        };
        let menus = built(&interpreter, None);
        assert_eq!(
            menus.model,
            [
                check("", "omp's interpreter role", false, true),
                check("x/gone", "x/gone", false, true),
                check("anthropic/claude-haiku-4-5", "anthropic/claude-haiku-4-5", true, true),
                Entry::Separator,
                Entry::Note(NO_SESSION.into()),
            ]
        );
        // No list and none listed: nothing to work them out from, the role alone.
        assert_eq!(
            built(&Interpreter::default(), None).model,
            [check("", "omp's interpreter role", true, true), Entry::Separator, Entry::Note(NO_SESSION.into())]
        );
    }

    #[test]
    fn the_thinking_menu_offers_the_default_and_omps_levels() {
        let interpreter = Interpreter { thinking: "xhigh".into(), ..Interpreter::default() };
        let labels: Vec<(String, bool)> = built(&interpreter, None)
            .thinking
            .into_iter()
            .map(|e| match e {
                Entry::Check { label, checked, .. } => (label, checked),
                other => panic!("{other:?}"),
            })
            .collect();
        let expected = [
            ("The model's default", false),
            ("Off", false),
            ("Minimal", false),
            ("Low", false),
            ("Medium", false),
            ("High", false),
            ("Extra high", true),
            ("Max", false),
        ];
        assert_eq!(labels, expected.map(|(l, c)| (l.to_string(), c)));
        assert!(matches!(&built(&Interpreter::default(), None).thinking[0], Entry::Check { checked: true, .. }));
    }

    #[test]
    fn the_voice_menu_groups_the_voices_by_model_and_offers_downloads() {
        // Supertonic not downloaded: the Windows voices, then its download with its size.
        let windows = Tts::default();
        assert_eq!(
            voice_menu(&windows, &voices(false), None, &[]),
            [
                voice_check("windows", "", "Windows default", true),
                voice_check("windows", "Microsoft David", "Microsoft David", false),
                voice_check("windows", "Microsoft Zira", "Microsoft Zira", false),
                Entry::Separator,
                Entry::Action { id: "tdownload:supertonic".into(), label: "Download Supertonic, 85 MB".into() },
            ]
        );
        // Downloading: how far it is, nothing to click.
        let downloading = Downloading { model: "supertonic".into(), done_mb: Some((42, 85)) };
        assert_eq!(voice_menu(&windows, &voices(false), Some(&downloading), &[])[4], Entry::Note("Downloading Supertonic: 42 of 85 MB".into()));
        let starting = Downloading { model: "supertonic".into(), done_mb: None };
        assert_eq!(voice_menu(&windows, &voices(false), Some(&starting), &[])[4], Entry::Note("Downloading Supertonic…".into()));
        // Downloaded and in use: its voices in a submenu, the chosen one checked (the default for
        // an empty voice); Zira chosen checks only Zira.
        let supertonic = Tts { model: "supertonic".into(), voice: "M1".into() };
        let menu = voice_menu(&supertonic, &voices(true), None, &[]);
        assert!(matches!(&menu[0], Entry::Check { checked: false, .. }));
        assert_eq!(
            menu[4],
            Entry::Sub {
                label: "Supertonic voices (in use)".into(),
                entries: vec![voice_check("supertonic", "F1", "Female 1 (F1)", false), voice_check("supertonic", "M1", "Male 1 (M1)", true)],
            }
        );
        let default = Tts { model: "supertonic".into(), voice: String::new() };
        let Entry::Sub { entries, .. } = &voice_menu(&default, &voices(true), None, &[])[4] else { panic!() };
        assert!(matches!(&entries[0], Entry::Check { checked: true, .. }));
        let zira = Tts { model: "windows".into(), voice: "microsoft zira".into() };
        let menu = voice_menu(&zira, &voices(true), None, &[]);
        let checked: Vec<&str> = menu
            .iter()
            .filter_map(|e| match e {
                Entry::Check { id, checked: true, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(checked, ["tvoice:windows:Microsoft Zira"]);
        assert!(matches!(&menu[4], Entry::Sub { label, .. } if label == "Supertonic voices"));
    }

    /// An API voice, a local voice model that passed its check (two voices), one not checked
    /// yet, and a speech-to-text model (not in the Voice menu).
    fn customs() -> Vec<CustomModel> {
        vec![
            custom(serde_json::json!({"id": "mock", "name": "Mock voice", "slot": "tts", "source": "openai", "model": "tts-1", "voice": "alloy"})),
            custom(serde_json::json!({"id": "kokoro-en", "name": "Kokoro English", "slot": "tts", "source": "local", "path": "D:\\models\\kokoro"})),
            custom(serde_json::json!({"id": "piper-x", "name": "", "slot": "tts", "source": "local", "url": "https://example.com/piper-x.tar.bz2"})),
            custom(serde_json::json!({"id": "groq-whisper", "name": "Groq Whisper", "slot": "stt", "source": "openai", "model": "whisper-large-v3"})),
        ]
    }

    /// [`voices`] and the custom models' voices as `tts::voices` lists them.
    fn custom_voices() -> Vec<Voice> {
        let voice = |model: &str, id: &str, name: &str| Voice { model: model.into(), id: id.into(), name: name.into(), detail: String::new(), installed: true };
        let mut all = voices(true);
        all.extend([voice("mock", "alloy", "Mock voice"), voice("kokoro-en", "af_heart", "af_heart"), voice("kokoro-en", "am_adam", "Adam")]);
        all
    }

    #[test]
    fn custom_voices_are_grouped_under_their_names_after_the_built_in_ones() {
        let menu = voice_menu(&Tts::default(), &custom_voices(), None, &customs());
        assert_eq!(
            menu[5..],
            [
                Entry::Separator,
                // An API model: one item, marked; "" is the voice it is set up with.
                voice_check("mock", "", "Mock voice (API)", false),
                Entry::Separator,
                Entry::Sub {
                    label: "Kokoro English voices".into(),
                    entries: vec![voice_check("kokoro-en", "af_heart", "af_heart", false), voice_check("kokoro-en", "am_adam", "Adam (am_adam)", false)],
                },
                Entry::Separator,
                // Not checked yet, no name: its id, nothing to click.
                Entry::Note("piper-x (not ready)".into()),
            ]
        );
        // The API voice in use is checked, whatever the voice; a local one's first voice for "".
        let mock = Tts { model: "mock".into(), voice: String::new() };
        assert_eq!(voice_menu(&mock, &custom_voices(), None, &customs())[6], voice_check("mock", "", "Mock voice (API)", true));
        let kokoro = Tts { model: "kokoro-en".into(), voice: String::new() };
        let Entry::Sub { label, entries } = &voice_menu(&kokoro, &custom_voices(), None, &customs())[8] else { panic!() };
        assert_eq!(label, "Kokoro English voices (in use)");
        assert!(matches!(&entries[0], Entry::Check { checked: true, .. }));
        assert!(matches!(&entries[1], Entry::Check { checked: false, .. }));
    }

    #[test]
    fn the_speech_to_text_menu_offers_parakeet_and_the_custom_models() {
        let choices = [
            stt_choice("parakeet", "Parakeet (on this PC)", true, false),
            stt_choice("groq-whisper", "Groq Whisper", true, true),
            stt_choice("local-whisper", "Local Whisper", false, false),
        ];
        let stt = |id: &str, label: &str, checked: bool, enabled: bool| Entry::Check { id: format!("stt:{id}"), label: label.into(), checked, enabled };
        assert_eq!(
            stt_menu(&choices, "Groq-Whisper"),
            [
                stt("parakeet", "Parakeet (on this PC)", false, true),
                stt("groq-whisper", "Groq Whisper (API)", true, true),
                stt("local-whisper", "Local Whisper (not ready)", false, false),
            ]
        );
        // From the settings: Parakeet is the default.
        assert_eq!(Settings::default().stt.model, settings::PARAKEET);
        let menus = super::menus(&Settings::default(), None, &[], None, &choices);
        assert!(matches!(&menus.stt[0], Entry::Check { checked: true, .. }));
        assert_eq!(click("stt:groq-whisper"), Some(Click::Edits(vec![SettingsEdit { op: EditOp::Set, path: "stt.model".into(), value: Value::from("groq-whisper") }])));
    }

    #[test]
    fn a_click_is_an_edit_or_a_download() {
        let set = |path: &str, value: &str| SettingsEdit { op: EditOp::Set, path: path.into(), value: Value::from(value) };
        let edits = |e: Vec<SettingsEdit>| Some(Click::Edits(e));
        assert_eq!(click("imodel:anthropic/claude-haiku-4-5"), edits(vec![set("interpreter.model", "anthropic/claude-haiku-4-5")]));
        assert_eq!(click("imodel:"), edits(vec![set("interpreter.model", "")]));
        assert_eq!(click("ithink:high"), edits(vec![set("interpreter.thinking", "high")]));
        assert_eq!(click("ithink:"), edits(vec![set("interpreter.thinking", "")]));
        // A voice sets its model, then itself.
        assert_eq!(click("tvoice:windows:Microsoft Zira"), edits(vec![set("tts.model", "windows"), set("tts.voice", "Microsoft Zira")]));
        assert_eq!(click("tvoice:supertonic:"), edits(vec![set("tts.model", "supertonic"), set("tts.voice", "")]));
        assert_eq!(click("tdownload:supertonic"), Some(Click::Download("supertonic".into())));
        assert_eq!(click("mute"), None);
        assert_eq!(click("tvoice:windows"), None);
        // Every item of the menus is one, and every voice edit is one the settings take.
        let mut settings = Settings::default();
        settings.models.custom = customs();
        let stt = [stt_choice("parakeet", "Parakeet (on this PC)", true, false), stt_choice("groq-whisper", "Groq Whisper", true, true)];
        let menus = super::menus(&settings, Some(&usable()), &custom_voices(), None, &stt);
        let mut ids = Vec::new();
        let mut collect = |entries: &[Entry]| {
            for e in entries {
                match e {
                    Entry::Check { id, .. } | Entry::Action { id, .. } => ids.push(id.clone()),
                    Entry::Sub { entries, .. } => ids.extend(entries.iter().filter_map(|e| match e {
                        Entry::Check { id, .. } => Some(id.clone()),
                        _ => None,
                    })),
                    _ => {}
                }
            }
        };
        collect(&menus.model);
        collect(&menus.thinking);
        collect(&menus.voice);
        collect(&menus.stt);
        for wanted in ["tvoice:supertonic:M1", "tvoice:mock:", "tvoice:kokoro-en:am_adam", "stt:groq-whisper"] {
            assert!(ids.iter().any(|id| id == wanted), "{wanted}: {ids:?}");
        }
        for id in &ids {
            let Some(Click::Edits(edits)) = click(id) else { panic!("{id}") };
            let mut s = settings.clone();
            for e in &edits {
                s = s.edited(e).unwrap_or_else(|err| panic!("{id}: {err:#}"));
            }
        }
    }
}

//! Roger Roger, the tray app (`rogerroger.exe`; data folders and ids `rogerroger`): starts
//! at login with no window, listens through `engine::service`, shows its state in the tray, and
//! opens one settings window only when the user clicks or says "open settings" (never during a game).
#![cfg_attr(not(test), windows_subsystem = "windows")]
#![deny(clippy::disallowed_methods)]

mod commands;
mod hotkey;
mod icon;
mod login;
mod tray_menu;

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use engine::any_models;
use engine::applog;
use engine::commands::Commands;
use engine::omp::{self, ModelRef};
use engine::service::{AppState, Service, ServiceEvent};
use engine::settings::{self, SETTINGS_CHANGED, SettingChange, Settings, SettingsEdit, SettingsSection};
use engine::{speech, tts};
use tauri::image::Image;
use tauri::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, Wry};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};

const TRAY_ID: &str = "main";
const WINDOW_LABEL: &str = "settings";
const SERVICE_EVENT: &str = "service-event";
const MENU_TALK: &str = "talk";
const MENU_MUTE: &str = "mute";
const MENU_SETTINGS: &str = "settings";
const MENU_QUIT: &str = "quit";
/// Passed by the login entry: never open a window.
const BACKGROUND_ARG: &str = "--background";
/// `rogerroger.exe --quit`: the running app quits as its tray menu's Quit does, so its
/// tray icon is removed (a killed app leaves its icon in the notification area until the mouse
/// passes over it). Starts nothing when no copy is running.
const QUIT_ARG: &str = "--quit";
/// `rogerroger.exe --check-model <folder>`: the hidden child the app starts to check a local
/// model folder ([`any_models::set_checker`]); nothing else runs in that process.
const CHECK_MODEL_ARG: &str = "--check-model";
/// A restart after an edit by voice waits until the listener has been quiet this long (no
/// utterance, nothing spoken): the reply is spoken just after the utterance's last event.
const RESTART_QUIET: Duration = Duration::from_millis(1500);
/// How often the waiting restart looks.
const RESTART_POLL: Duration = Duration::from_millis(250);
/// Longest wait: then the service restarts anyway, so a stuck state never blocks it.
const RESTART_MAX_WAIT: Duration = Duration::from_secs(30);
/// After a restart for a voice edit, how long the new service has to start listening before
/// it is given up on (models load in seconds).
const START_WAIT: Duration = Duration::from_secs(90);
/// Said when a voice edit's restart left the service not listening and the settings from
/// before it were put back.
const PUT_BACK: &str = "That setting stopped listening; I put it back.";
/// A Settings window save made from settings that changed since it loaded them.
const STALE_SAVE: &str =
    "Not saved: the settings changed while this window was open (by voice). Reload to see them, then make your changes again.";
/// How often the models omp can use are read again for the tray menu (from a live omp session).
const MODELS_POLL: Duration = Duration::from_secs(60);
/// Speech model download progress for the settings window: `{model, done, total}` while it
/// downloads, then `{model, error}` (null when it is in place).
pub const VOICE_EVENT: &str = "voice-download";

/// App-wide state, managed by Tauri.
pub struct Core {
    pub settings: Mutex<Settings>,
    /// Why `settings.json` couldn't be loaded; cleared by the next successful save.
    pub load_error: Mutex<Option<String>>,
    pub service: Mutex<Option<Service>>,
    /// The interpreter's commands, for the app's whole life: every service gets this one, so a
    /// restart (a settings save, a model download) keeps them running, numbered and announced.
    pub commands: Arc<Commands>,
    /// The service's last state (shown in the tray and the settings window).
    pub state: Mutex<AppState>,
    /// Why the push-to-talk key isn't active (bad key, or another app holds it).
    pub hotkey_error: Mutex<Option<String>>,
    /// Why the start-at-login entry couldn't be written or removed (shown in the tooltip).
    login_error: Mutex<Option<String>>,
    /// The chosen microphone isn't connected and the Windows default is used (shown in the
    /// tooltip): "Studio USB Mic isn't connected: using Gaming Headset".
    mic_note: Mutex<Option<String>>,
    /// Mute survives a service restart.
    muted: AtomicBool,
    /// Serializes saves, so two restarts never overlap.
    applying: Mutex<()>,
    /// An edit by voice needs the service restarted once the utterance is over.
    restart_pending: AtomicBool,
    /// The settings from before the voice edits a waiting restart is for: put back when the
    /// service doesn't start listening with the new ones.
    restart_from: Mutex<Option<Settings>>,
    mute_item: MenuItem<Wry>,
    /// "Start talking" / "Stop talking": a capture without the wake word or the key.
    talk_item: MenuItem<Wry>,
    /// The tray's "Interpreter model", "Thinking", "Voice" and "Speech-to-text" submenus
    /// ([`tray_menu`]).
    model_menu: Submenu<Wry>,
    thinking_menu: Submenu<Wry>,
    voice_menu: Submenu<Wry>,
    /// The tray's "Speech-to-text" submenu ([`tray_menu::stt_menu`]).
    stt_menu: Submenu<Wry>,
    /// The last notice about a custom model (an API failed and the built-in one took over, a
    /// local folder passed or failed its check), shown in the tooltip until the next save.
    model_note: Mutex<Option<String>>,
    /// The models omp can use, as a live omp session's bridge last listed them; `None` while
    /// none could.
    models: Mutex<Option<Vec<ModelRef>>>,
    /// Every voice of every speech model ([`tts::voices`]), read off the main thread.
    pub voices: Mutex<Vec<tts::Voice>>,
    /// The speech model downloading from the tray or the settings window, and how far it is.
    voice_download: Mutex<Option<tray_menu::Downloading>>,
    /// What the submenus show now: they are only rebuilt when it changes.
    menus_shown: Mutex<Option<tray_menu::Menus>>,
}

fn main() {
    // A model folder check, started hidden by the app itself: no Tauri, window, plugin or log.
    let args: Vec<OsString> = std::env::args_os().take(3).collect();
    if args.get(1).is_some_and(|a| a == CHECK_MODEL_ARG) {
        let code = args.get(2).map_or(2, |folder| any_models::check_child_main(Path::new(folder)));
        std::process::exit(code);
    }
    let quit = std::env::args().any(|a| a == QUIT_ARG);
    applog::start();
    if !quit {
        applog::write(&format!("app start (version {}, pid {})", env!("CARGO_PKG_VERSION"), std::process::id()));
    }
    login::lower_priority();
    let background = std::env::args().any(|a| a == BACKGROUND_ARG);

    let app = tauri::Builder::default()
        // A second launch ends here, its arguments passed to the running copy.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|a| a == QUIT_ARG) {
                applog::write("quit (asked by a launch with --quit)");
                stop_service(app);
                app.exit(0);
            } else if !args.iter().any(|a| a == BACKGROUND_ARG) {
                // A second launch opens the settings window, unless it is the login entry.
                open_settings(app);
            }
        }))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::save_settings,
            commands::list_microphones,
            commands::recent_history,
            commands::learned_shortcuts,
            commands::forget_shortcuts,
            commands::omp_status,
            commands::install_bridge,
            commands::get_state,
            commands::models_status, commands::download_models,
            commands::interpreter_models,
            commands::speech_voices,
            commands::custom_models,
            commands::set_api_key,
            commands::clear_api_key,
            commands::test_custom_model,
            commands::custom_model_lists,
            commands::download_custom_model,
            commands::remove_custom_model,
            commands::download_voice,
            commands::preview_voice,
        ])
        .setup(move |app| {
            // `--quit` with no other copy running: nothing to quit, nothing to start.
            if quit {
                return Ok(());
            }
            // Tauri panics on a setup error, and the app has no console: log it first.
            setup(app.handle(), background)
                .inspect_err(|e| applog::write(&format!("setup failed: {e}")))?;
            Ok(())
        })
        .build(tauri::generate_context!());
    let app = match app {
        Ok(app) => app,
        Err(e) => {
            applog::write(&format!("could not start: {e}"));
            applog::flush(Duration::from_secs(1));
            return;
        }
    };
    if quit {
        return;
    }

    app.run(|app, event| match event {
        // Closing the settings window must not end the app; Quit passes an exit code.
        RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
        RunEvent::Exit => {
            stop_service(app);
            applog::write("app stop");
            applog::flush(Duration::from_secs(1));
        }
        _ => {}
    });
}

fn setup(app: &AppHandle, background: bool) -> tauri::Result<()> {
    let (settings, load_error) = match Settings::load() {
        Ok(s) => (s, None),
        Err(e) => (Settings::default(), Some(format!("{e:#}"))),
    };
    if let Some(e) = &load_error {
        applog::write(&format!("settings could not be read: {e}"));
    }
    let login_error = match &load_error {
        Some(_) => None,
        // Keep the login entry in step with the settings (the exe may have moved).
        None => login::set_start_at_login(settings.app.start_at_login)
            .err()
            .map(|e| {
                applog::write(&format!("start-at-login entry: {e:#}"));
                login_note(&e)
            }),
    };

    let talk_item = MenuItem::with_id(app, MENU_TALK, "Start talking", false, None::<&str>)?;
    let mute_item = MenuItem::with_id(app, MENU_MUTE, "Mute", true, None::<&str>)?;
    let settings_item = MenuItem::with_id(app, MENU_SETTINGS, "Settings…", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, MENU_QUIT, "Quit", true, None::<&str>)?;
    // Filled by `refresh_menus` once the app state is in place.
    let model_menu = Submenu::new(app, "Interpreter model", true)?;
    let thinking_menu = Submenu::new(app, "Thinking", true)?;
    let voice_menu = Submenu::new(app, "Voice", true)?;
    let stt_menu = Submenu::new(app, "Speech-to-text", true)?;
    let menu = Menu::with_items(
        app,
        &[
            &talk_item,
            &mute_item,
            &PredefinedMenuItem::separator(app)?,
            &model_menu,
            &thinking_menu,
            &voice_menu,
            &stt_menu,
            &PredefinedMenuItem::separator(app)?,
            &settings_item,
            &PredefinedMenuItem::separator(app)?,
            &quit_item,
        ],
    )?;

    let initial = match &load_error {
        Some(e) => AppState::Error(format!("settings could not be read: {e}")),
        None => AppState::Loading,
    };
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::new_owned(icon::rgba(&initial), icon::SIZE, icon::SIZE))
        .tooltip(icon::tooltip(&initial, &[], login_error.as_deref()))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(on_menu)
        .on_tray_icon_event(on_tray)
        .build(app)?;

    let first_run = settings.wake_words.is_empty();
    app.manage(Core {
        settings: Mutex::new(settings.clone()),
        load_error: Mutex::new(load_error.clone()),
        service: Mutex::new(None),
        commands: Arc::new(Commands::new()),
        hotkey_error: Mutex::new(None),
        login_error: Mutex::new(login_error),
        mic_note: Mutex::new(None),
        state: Mutex::new(initial),
        muted: AtomicBool::new(false),
        applying: Mutex::new(()),
        restart_pending: AtomicBool::new(false),
        restart_from: Mutex::new(None),
        mute_item,
        talk_item,
        model_menu,
        thinking_menu,
        voice_menu,
        stt_menu,
        model_note: Mutex::new(None),
        models: Mutex::new(None),
        voices: Mutex::new(Vec::new()),
        voice_download: Mutex::new(None),
        menus_shown: Mutex::new(None),
    });
    // Custom models: how a new local folder is checked (this exe, hidden), where their notices
    // go, and what the settings name, before the service starts using them.
    match std::env::current_exe() {
        Ok(exe) => any_models::set_checker(exe, vec![CHECK_MODEL_ARG.into()]),
        Err(e) => applog::write(&format!("local models can't be checked: this app's path is unknown ({e})")),
    }
    let handle = app.clone();
    any_models::set_notices(move |text: String| {
        let h = handle.clone();
        tauri::async_runtime::spawn_blocking(move || on_model_notice(&h, text));
    });
    any_models::apply(&settings);
    // Keys of models no longer in the settings (removed by hand or by `roger`): only from
    // settings that were read, never the defaults shown after a read error.
    if load_error.is_none() {
        tidy_keys(None, &settings);
    }
    refresh_menus(app);
    watch_models(app);

    // Bad settings: show the error and let the window offer defaults; nothing listens until saved.
    if load_error.is_none() {
        let service = start_service(app, settings.clone());
        *app.state::<Core>().service.lock().unwrap() = Some(service);
    }
    // Setup runs on the main thread, where the plugin wants registration.
    let _ = set_hotkey(app, settings.hotkeys.push_to_talk.as_deref());
    if !background && (first_run || load_error.is_some()) {
        open_settings(app);
    }
    Ok(())
}

/// Starts the service; its events update the tray and reach the settings window on the main
/// thread (posted, so the service thread never waits for the UI).
fn start_service(app: &AppHandle, settings: Settings) -> Service {
    let phrases = wake_phrases(&settings);
    let handle = app.clone();
    let service = Service::start(
        settings,
        app.state::<Core>().commands.clone(),
        Box::new(move |ev: ServiceEvent| {
            let h = handle.clone();
            let phrases = phrases.clone();
            let _ = handle.run_on_main_thread(move || on_service_event(&h, &phrases, ev));
        }),
    );
    if app.state::<Core>().muted.load(Ordering::SeqCst) {
        service.set_muted(true);
    }
    service
}

fn stop_service(app: &AppHandle) {
    let Some(core) = app.try_state::<Core>() else { return };
    let service = core.service.lock().unwrap().take();
    if let Some(s) = service {
        s.stop();
    }
}

/// The enabled wake phrases, for the tooltip.
fn wake_phrases(settings: &Settings) -> Arc<[String]> {
    settings
        .wake_words
        .iter()
        .filter(|w| w.enabled)
        .map(|w| w.phrase.clone())
        .collect()
}

/// Registers the push-to-talk key (main thread only, see [`hotkey::register`]), remembers why it
/// failed for the tooltip and the settings window, and refreshes the tray.
fn set_hotkey(app: &AppHandle, key: Option<&str>) -> Result<(), String> {
    let result = hotkey::register(app, key);
    let core = app.state::<Core>();
    *core.hotkey_error.lock().unwrap() = result.as_ref().err().cloned();
    let state = core.state.lock().unwrap().clone();
    let phrases = wake_phrases(&core.settings.lock().unwrap());
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        set_tray(&tray, &state, &phrases);
    }
    result
}

/// `save_settings` from the window, whose form started from `base`: refused when the settings
/// held changed since (a voice edit). Then check the push-to-talk key and the wake phrases →
/// validate → save → login entry → restart the service (or hand a change that needs none to
/// the listener) → register the key. Runs off the main thread.
pub fn apply_settings(app: &AppHandle, settings: Settings, base: Option<&Settings>) -> Result<(), String> {
    let core = app.state::<Core>();
    let _applying = core.applying.lock().unwrap();
    if let Some(base) = base {
        check_base(base, &core.settings.lock().unwrap())?;
    }
    apply_locked(app, &core, settings, false)
}

/// Saves the settings held and restarts the service, as Save does. They are read once no
/// other save is under way, so a voice edit saved meanwhile is kept.
pub fn apply_held_settings(app: &AppHandle) -> Result<(), String> {
    let core = app.state::<Core>();
    let (_applying, settings) = held_after_lock(&core.applying, &core.settings);
    apply_locked(app, &core, settings, true)
}

/// Takes the save lock, then reads the settings held.
fn held_after_lock<'a>(lock: &'a Mutex<()>, settings: &Mutex<Settings>) -> (MutexGuard<'a, ()>, Settings) {
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let held = settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    (guard, held)
}

/// A window save is made from `base`, the settings its form loaded (and the voice changes it
/// was shown since): refused when the settings held are no longer those.
fn check_base(base: &Settings, held: &Settings) -> Result<(), String> {
    if base == held { Ok(()) } else { Err(STALE_SAVE.into()) }
}

/// The save itself, under the save lock. A change the running listener can take without a
/// restart ([`needs_restart`]) is handed to it ([`Service::apply_settings`]: between
/// utterances, the interpreter alone started again for its model, thinking level or commands);
/// anything else, or any save when `restart`, restarts the service.
fn apply_locked(app: &AppHandle, core: &Core, settings: Settings, restart: bool) -> Result<(), String> {
    if let Some(key) = &settings.hotkeys.push_to_talk {
        hotkey::parse(key)?;
    }
    settings.validate().map_err(|e| format!("{e:#}"))?;
    settings.check_wake_spelling().map_err(|e| format!("{e:#}"))?;
    settings.save().map_err(|e| format!("Could not save: {e:#}"))?;
    // Custom models: registered for speech output and speech-to-text (new local folders are
    // checked in the background), so their voices and choices show in the tray at once. An
    // older notice was about the settings before.
    any_models::apply(&settings);
    *core.voices.lock().unwrap() = tts::voices();
    *core.model_note.lock().unwrap() = None;
    let before = std::mem::replace(&mut *core.settings.lock().unwrap(), settings.clone());
    tidy_keys(Some(&before), &settings);
    let had_error = core.load_error.lock().unwrap().take().is_some();
    let handed = match core.service.lock().unwrap().as_ref() {
        Some(service) if !restart && !needs_restart(&before, &settings, !had_error) => {
            service.apply_settings(settings.clone());
            true
        }
        _ => false,
    };
    refresh_menus(app);
    if handed {
        applog::write("settings saved: the listener takes them after what it is doing");
        return Ok(());
    }
    applog::write("settings saved: restarting the service");
    let login =
        login::set_start_at_login(settings.app.start_at_login).map_err(|e| login_note(&e));
    // Shown in the tooltip once `set_hotkey` below refreshes the tray.
    *core.login_error.lock().unwrap() = login.as_ref().err().cloned();

    // The service restarts now: no restart is left waiting.
    core.restart_pending.store(false, Ordering::SeqCst);
    *core.restart_from.lock().unwrap() = None;
    stop_service(app);
    let key = settings.hotkeys.push_to_talk.clone();
    let service = start_service(app, settings);
    *core.service.lock().unwrap() = Some(service);

    // Off the service lock, on the main thread; this thread waits for the result.
    let (tx, rx) = mpsc::channel();
    let handle = app.clone();
    let registered = app
        .run_on_main_thread(move || {
            let _ = tx.send(set_hotkey(&handle, key.as_deref()));
        })
        .map_err(|e| e.to_string())
        .and_then(|()| rx.recv().unwrap_or_else(|e| Err(e.to_string())));

    let mut problems = Vec::new();
    if let Err(e) = login {
        problems.push(e);
    }
    if let Err(e) = registered {
        problems.push(e);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("Saved. {}", problems.join(" ")))
    }
}

/// Whether going from `before` to `after` restarts the service: when it isn't running from
/// `before` (`running` false: the settings file couldn't be read), or the listener only reads
/// what changed when it starts ([`settings::Effect::restart`]).
fn needs_restart(before: &Settings, after: &Settings, running: bool) -> bool {
    !running || settings::effect(before, after).restart
}

/// Deletes the saved keys `now` has no use for ([`any_models::tidy_keys`]: models gone, or
/// moved to another source or server since `before`), and logs which.
fn tidy_keys(before: Option<&Settings>, now: &Settings) {
    match any_models::tidy_keys(before, now) {
        Ok(ids) => {
            for id in ids {
                applog::write(&format!("deleted the saved key of {id}: no model in the settings sends there any more"));
            }
        }
        Err(e) => applog::write(&format!("couldn't tidy the saved keys: {e:#}")),
    }
}

/// A setting changed by voice: already in effect in the running listener, so it is only saved
/// (validated, written, kept for the settings window), never restarting the service.
fn save_voice_setting(
    settings: &Mutex<Settings>,
    change: SettingChange,
    save: impl FnOnce(&Settings) -> anyhow::Result<()>,
) -> Result<(), String> {
    let mut current = settings.lock().unwrap();
    let mut next = current.clone();
    change.apply(&mut next);
    save(&next).map_err(|e| format!("{e:#}"))?;
    *current = next;
    Ok(())
}

/// Saves a setting changed by voice off the main thread, after any Settings save under way.
fn on_voice_setting(app: &AppHandle, change: SettingChange) {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let core = handle.state::<Core>();
        let _applying = core.applying.lock().unwrap();
        match save_voice_setting(&core.settings, change, Settings::save) {
            Ok(()) => applog::write(&format!("setting changed by voice saved: {} = {}", change.field(), change.value())),
            Err(e) => applog::write(&format!("setting changed by voice not saved ({}): {e}", change.field())),
        }
    });
}

/// A settings edit by voice, made against `old` (the value at its path then): applied to the
/// settings the app holds (what the settings window saves), checked as a Settings save is (the
/// push-to-talk key too), and saved. The settings before and after; on an error (the value at
/// the path changed meanwhile: [`SETTINGS_CHANGED`]) nothing changed.
fn save_voice_edit(
    settings: &Mutex<Settings>,
    edit: &SettingsEdit,
    old: &serde_json::Value,
    save: impl FnOnce(&Settings) -> anyhow::Result<()>,
) -> Result<(Settings, Settings), String> {
    let mut current = settings.lock().unwrap();
    let next = current.edited_from(edit, old).map_err(|e| format!("{e:#}"))?;
    // Custom models change only in the Settings window (the listener refuses such edits too).
    if next.models != current.models {
        return Err("Your own models are changed only in the Settings window".into());
    }
    if let Some(key) = &next.hotkeys.push_to_talk {
        hotkey::parse(key)?;
    }
    save(&next).map_err(|e| format!("{e:#}"))?;
    let before = std::mem::replace(&mut *current, next.clone());
    Ok((before, next))
}

/// Writes an edit by voice off the main thread, after any Settings save under way, shows it in
/// an open settings window, and when `restart`, restarts the service once the utterance is over.
/// When it can't be saved, says so (once nothing else is spoken).
fn on_voice_edit(app: &AppHandle, edit: SettingsEdit, old: serde_json::Value, restart: bool) {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let core = handle.state::<Core>();
        let saved = {
            let _applying = core.applying.lock().unwrap();
            save_voice_edit(&core.settings, &edit, &old, Settings::save)
        };
        let (before, next) = match saved {
            Ok(saved) => saved,
            Err(e) => {
                applog::write(&format!("settings edit by voice not saved ({}): {e}", edit.path));
                say_when_quiet(&unsaved_line(&e));
                return;
            }
        };
        applog::write(&format!("settings edit by voice saved: {}", edit.path));
        refresh_menus(&handle);
        if handle.get_webview_window(WINDOW_LABEL).is_some() {
            let _ = handle.emit_to(WINDOW_LABEL, SERVICE_EVENT, settings_event(&next));
        }
        if restart {
            // The first edit of those the restart is for keeps the settings from before them.
            core.restart_from.lock().unwrap().get_or_insert(before);
            restart_after_utterance(&handle);
        }
    });
}

/// What is said when a voice edit wasn't saved (`why` from [`save_voice_edit`]).
fn unsaved_line(why: &str) -> String {
    if why == SETTINGS_CHANGED { format!("{SETTINGS_CHANGED}.") } else { "That setting couldn't be saved.".into() }
}

/// Says `text` once nothing else is spoken (10 s at most).
fn say_when_quiet(text: &str) {
    let until = Instant::now() + Duration::from_secs(10);
    while speech::speaking() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    speech::speak(text);
}

/// What tells an open settings window the settings saved: `{"kind": "settings", "settings": …}`.
fn settings_event(settings: &Settings) -> serde_json::Value {
    serde_json::json!({ "kind": "settings", "settings": settings })
}

/// Restarts the service (as a Settings save does) once the utterance under way is handled and
/// its reply has been spoken, or after 30 s at most while no utterance is handled. One wait at
/// a time; a Settings save meanwhile restarts it and ends the wait.
fn restart_after_utterance(app: &AppHandle) {
    let core = app.state::<Core>();
    if core.restart_pending.swap(true, Ordering::SeqCst) {
        return;
    }
    applog::write("restart needed by a settings edit: waiting for the utterance to end");
    let handle = app.clone();
    let spawned = std::thread::Builder::new().name("rogerroger-restart".into()).spawn(move || {
        let core = handle.state::<Core>();
        let mut wait = RestartWait::new(Instant::now());
        loop {
            std::thread::sleep(RESTART_POLL);
            if !core.restart_pending.load(Ordering::SeqCst) {
                return;
            }
            let (state, handling) = match core.service.lock().unwrap().as_ref() {
                Some(s) => (Some(s.state()), s.busy()),
                None => (None, false),
            };
            let shown = shows_utterance(state.as_ref());
            if let Some(why) = wait.due(Instant::now(), shown, handling || speech::speaking()) {
                if core.restart_pending.swap(false, Ordering::SeqCst) {
                    let before = core.restart_from.lock().unwrap().take();
                    applog::write(&format!("restarting the service for a settings edit ({why})"));
                    match commands::restart_service(&handle) {
                        Err(e) => applog::write(&format!("restart after a settings edit failed: {e}")),
                        Ok(()) => {
                            if let Some(before) = before {
                                put_back_unless_listening(&handle, before);
                            }
                        }
                    }
                }
                return;
            }
        }
    });
    if let Err(e) = spawned {
        core.restart_pending.store(false, Ordering::SeqCst);
        applog::write(&format!("couldn't wait to restart the service: {e}"));
    }
}

/// Whether the state shown says an utterance is under way (capturing or transcribing it).
fn shows_utterance(state: Option<&AppState>) -> bool {
    matches!(state, Some(AppState::Capturing | AppState::Transcribing))
}

/// Watches the service restarted for a voice edit: when it doesn't start listening (an error or
/// setup needed, e.g. a wake phrase it can't load), puts `before` back, restarts again and says
/// so. Given up when the settings held change meanwhile (another save) or after `START_WAIT`.
fn put_back_unless_listening(app: &AppHandle, before: Settings) {
    let core = app.state::<Core>();
    let restarted_with = core.settings.lock().unwrap().clone();
    let until = Instant::now() + START_WAIT;
    while Instant::now() < until {
        std::thread::sleep(RESTART_POLL);
        if *core.settings.lock().unwrap() != restarted_with {
            return;
        }
        let state = core.service.lock().unwrap().as_ref().map(Service::state);
        match state.as_ref().and_then(started) {
            None => continue,
            Some(true) => return,
            Some(false) => {
                applog::write(&format!(
                    "the service didn't start listening after a settings edit ({}): putting the settings from before it back",
                    state_line(state.as_ref())
                ));
                match apply_settings(app, before.clone(), None) {
                    Err(e) if !e.starts_with("Saved.") => applog::write(&format!("putting the settings back failed: {e}")),
                    _ => {
                        if app.get_webview_window(WINDOW_LABEL).is_some() {
                            let _ = app.emit_to(WINDOW_LABEL, SERVICE_EVENT, settings_event(&before));
                        }
                        say_when_quiet(PUT_BACK);
                    }
                }
                return;
            }
        }
    }
}

/// Whether a new service in `state` started listening (`Some(true)`), failed to (an error, or
/// setup needed), or is still loading (`None`).
fn started(state: &AppState) -> Option<bool> {
    match state {
        AppState::Loading => None,
        AppState::NeedsSetup(_) | AppState::Error(_) => Some(false),
        AppState::Listening | AppState::Capturing | AppState::Transcribing | AppState::Muted | AppState::Asleep => Some(true),
    }
}

/// A state for the log.
fn state_line(state: Option<&AppState>) -> String {
    match state {
        Some(AppState::NeedsSetup(why)) => format!("needs setup: {why}"),
        Some(AppState::Error(why)) => format!("error: {why}"),
        other => format!("{other:?}"),
    }
}

/// When a waiting restart is due: after `RESTART_QUIET` with no utterance under way and nothing
/// spoken. Never while the listener handles an utterance (from the wake word, push-to-talk
/// press or answer window until its last action, an interpreter turn included:
/// [`Service::busy`]) or speaks: its handling always ends, a turn within its own time limit.
/// Only a shown state that says capturing or transcribing while the listener handles nothing
/// (a state left behind) is overridden, after `RESTART_MAX_WAIT` of such quiet waiting.
struct RestartWait {
    /// When the quiet waiting started: the wait's start, or the end of the last utterance.
    started: Instant,
    quiet_since: Option<Instant>,
}

impl RestartWait {
    fn new(now: Instant) -> RestartWait {
        RestartWait { started: now, quiet_since: None }
    }

    /// Looked at `now`, with the state `shown` saying an utterance or not, and the listener
    /// `in_utterance` (handling one, or speaking) or not: why the restart is due, if it is.
    fn due(&mut self, now: Instant, shown: bool, in_utterance: bool) -> Option<&'static str> {
        if in_utterance {
            self.quiet_since = None;
            self.started = now;
            return None;
        }
        if shown {
            self.quiet_since = None;
        } else if self.quiet_since.is_none() {
            self.quiet_since = Some(now);
        }
        if self.quiet_since.is_some_and(|quiet| now.duration_since(quiet) >= RESTART_QUIET) {
            Some("the utterance is over")
        } else if now.duration_since(self.started) >= RESTART_MAX_WAIT {
            Some("no utterance under way for 30 s, though the state shown says one; restarting")
        } else {
            None
        }
    }
}

fn on_service_event(app: &AppHandle, phrases: &[String], ev: ServiceEvent) {
    match &ev {
        ServiceEvent::State { state } => {
            // A new service starts with `Loading`: the old one's microphone note is gone.
            if *state == AppState::Loading {
                set_mic_note(app, None);
            }
            show_state(app, state, phrases);
        }
        ServiceEvent::Microphone { fallback } => {
            set_mic_note(app, fallback.clone());
            let state = app.state::<Core>().state.lock().unwrap().clone();
            if let Some(tray) = app.tray_by_id(TRAY_ID) {
                set_tray(&tray, &state, phrases);
            }
        }
        ServiceEvent::Setting { change } => on_voice_setting(app, *change),
        ServiceEvent::Edited { edit, old, restart } => on_voice_edit(app, edit.clone(), old.clone(), *restart),
        ServiceEvent::Window { open: true, section } => open_settings_by_voice(app, *section),
        ServiceEvent::Window { open: false, .. } => close_settings(app),
        ServiceEvent::Line { .. } => {}
    }
    if app.get_webview_window(WINDOW_LABEL).is_some() {
        let _ = app.emit_to(WINDOW_LABEL, SERVICE_EVENT, &ev);
    }
}

fn set_mic_note(app: &AppHandle, note: Option<String>) {
    if let Some(core) = app.try_state::<Core>() {
        *core.mic_note.lock().unwrap() = note;
    }
}

fn show_state(app: &AppHandle, state: &AppState, phrases: &[String]) {
    if let Some(core) = app.try_state::<Core>() {
        *core.state.lock().unwrap() = state.clone();
        let talking = *state == AppState::Capturing;
        let _ = core.talk_item.set_text(if talking { "Stop talking" } else { "Start talking" });
        let listening = matches!(
            state,
            AppState::Listening | AppState::Muted | AppState::Asleep | AppState::Capturing | AppState::Transcribing
        );
        let _ = core.talk_item.set_enabled(listening);
    }
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        set_tray(&tray, state, phrases);
    }
}

fn set_tray(tray: &TrayIcon<Wry>, state: &AppState, phrases: &[String]) {
    // The microphone fallback, why push-to-talk or the login entry isn't working, a voice model
    // downloading and a custom model's last notice, one per line.
    let note = tray.app_handle().try_state::<Core>().and_then(|core| {
        let notes: Vec<String> = [
            core.mic_note.lock().unwrap().clone(),
            core.hotkey_error.lock().unwrap().clone(),
            core.login_error.lock().unwrap().clone(),
            core.voice_download.lock().unwrap().as_ref().map(download_note),
            core.model_note.lock().unwrap().clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!notes.is_empty()).then(|| notes.join("\n"))
    });
    let _ = tray.set_icon(Some(Image::new_owned(icon::rgba(state), icon::SIZE, icon::SIZE)));
    let _ = tray.set_tooltip(Some(icon::tooltip(state, phrases, note.as_deref())));
}

/// The tooltip line for a voice model downloading: "Downloading the Supertonic voice: 42 of 85 MB".
fn download_note(d: &tray_menu::Downloading) -> String {
    let name = tts::neural_model(&d.model).map_or(d.model.as_str(), |m| m.name);
    match d.done_mb {
        Some((done, all)) => format!("Downloading the {name} voice: {done} of {all} MB"),
        None => format!("Downloading the {name} voice…"),
    }
}

/// The tooltip and save message for a failed start-at-login write.
fn login_note(e: &anyhow::Error) -> String {
    let why = format!("{e:#}");
    format!("Start at login could not be changed: {}.", why.trim_end_matches('.'))
}

fn on_menu(app: &AppHandle, event: MenuEvent) {
    match event.id().as_ref() {
        MENU_TALK => talk(app),
        MENU_MUTE => toggle_mute(app),
        MENU_SETTINGS => open_settings(app),
        MENU_QUIT => {
            stop_service(app);
            app.exit(0);
        }
        id => match tray_menu::click(id) {
            Some(tray_menu::Click::Edits(edits)) => on_menu_edit(app, edits),
            Some(tray_menu::Click::Download(model)) => {
                let handle = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let _ = download_voice(&handle, &model, "");
                });
            }
            None => {}
        },
    }
}

/// A click in the "Interpreter model", "Thinking" or "Voice" menu: saved off the main thread
/// through the checks an edit by voice gets, then handed to the listener (the voice changes at
/// the next sentence; the interpreter starts again after what it is doing) and shown in an
/// open settings window. No window opens and nothing takes focus; a refusal is logged and said.
fn on_menu_edit(app: &AppHandle, edits: Vec<SettingsEdit>) {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(e) = save_menu_edits(&handle, &edits) {
            say_when_quiet(&unsaved_line(&e));
        }
        // The item clicked checked or unchecked itself: show the settings' choice again.
        *handle.state::<Core>().menus_shown.lock().unwrap() = None;
        refresh_menus(&handle);
    });
}

/// `edits` as a menu click makes them ([`menu_edited`]), saved and handed to the listener as a
/// Settings save is, shown in an open settings window, and logged. Blocks (the save lock).
fn save_menu_edits(app: &AppHandle, edits: &[SettingsEdit]) -> Result<(), String> {
    let core = app.state::<Core>();
    let paths: Vec<String> = edits.iter().map(|e| format!("{} = {}", e.path, e.value)).collect();
    let saved = {
        let _applying = core.applying.lock().unwrap();
        let held = core.settings.lock().unwrap().clone();
        let load_error = core.load_error.lock().unwrap().is_some();
        match menu_edited(&held, edits, load_error) {
            Ok(None) => Ok(None),
            Ok(Some(next)) => match apply_locked(app, &core, next.clone(), false) {
                // Saved; the key or login entry problem shows in the tooltip.
                Err(e) if !e.starts_with("Saved.") => Err(e),
                _ => Ok(Some(next)),
            },
            Err(e) => Err(e),
        }
    };
    match saved {
        Ok(None) => Ok(()),
        Ok(Some(next)) => {
            applog::write(&format!("settings edit from the tray menu saved: {}", paths.join(", ")));
            if app.get_webview_window(WINDOW_LABEL).is_some() {
                let _ = app.emit_to(WINDOW_LABEL, SERVICE_EVENT, settings_event(&next));
            }
            Ok(())
        }
        Err(e) => {
            applog::write(&format!("settings edit from the tray menu not saved ({}): {e}", paths.join(", ")));
            Err(e)
        }
    }
}

/// The settings held after a menu click's `edits` (in order), checked as an edit by voice is;
/// `None` when they change nothing. Refused while the settings file couldn't be read (saving
/// would replace it with the defaults) and for a change that needs a spoken "yes" (a click
/// can't give one). Switching to a model that sends to a cloud API is the exception: by voice
/// that asks yes for privacy, but a click is deliberate (the Settings page says where it sends).
fn menu_edited(held: &Settings, edits: &[SettingsEdit], load_error: bool) -> Result<Option<Settings>, String> {
    if load_error {
        return Err("The settings file couldn't be read; fix it in the Settings window first".into());
    }
    let mut next = held.clone();
    for edit in edits {
        next = next.edited(edit).map_err(|e| format!("{e:#}"))?;
    }
    if next == *held {
        return Ok(None);
    }
    if let Some(question) = settings::needs_yes_except_privacy(held, &next) {
        return Err(format!("Not from the menu: {question}"));
    }
    Ok(Some(next))
}

/// Downloads speech model `model` (from the tray's Voice menu, or the settings window with the
/// voice picked there; "" is the model's default), showing how far it is in the tray's tooltip
/// and Voice menu and in an open settings window ([`VOICE_EVENT`]), then picks it with `voice`
/// as a menu click would: the listener switches at the next sentence, once it is loaded. A
/// failure is logged and said. Blocks: call it off the main thread.
pub fn download_voice(app: &AppHandle, model: &str, voice: &str) -> Result<(), String> {
    let m = tts::neural_model(model).ok_or_else(|| format!("There is no speech model called {model}"))?;
    {
        let core = app.state::<Core>();
        let mut downloading = core.voice_download.lock().unwrap();
        if downloading.is_some() {
            return Err("A voice model is already downloading.".into());
        }
        *downloading = Some(tray_menu::Downloading { model: m.id.into(), done_mb: None });
    }
    show_download(app);
    applog::write(&format!("downloading the {} voice model", m.name));
    let shown_mb = Mutex::new(None::<u64>);
    let downloaded = tts::download(m.id, &|p| {
        let _ = app.emit(VOICE_EVENT, serde_json::json!({ "model": m.id, "done": p.done, "total": p.total }));
        let mb = (p.done / 1_000_000, p.total.div_ceil(1_000_000));
        // The tray shows whole megabytes: redrawn only when they change.
        if shown_mb.lock().unwrap().replace(mb.0) != Some(mb.0) {
            *app.state::<Core>().voice_download.lock().unwrap() = Some(tray_menu::Downloading { model: m.id.into(), done_mb: Some(mb) });
            show_download(app);
        }
    })
    .map_err(|e| format!("{e:#}"));
    {
        let core = app.state::<Core>();
        *core.voice_download.lock().unwrap() = None;
        *core.voices.lock().unwrap() = tts::voices();
    }
    show_download(app);
    let set = |path: &str, value: &str| SettingsEdit { op: settings::EditOp::Set, path: path.into(), value: value.into() };
    let result = match downloaded {
        Ok(()) => {
            applog::write(&format!("the {} voice model is downloaded", m.name));
            save_menu_edits(app, &[set("tts.model", m.id), set("tts.voice", voice)])
        }
        Err(e) => {
            applog::write(&format!("the {} voice model couldn't be downloaded: {e}", m.name));
            say_when_quiet(&format!("The {} voice model couldn't be downloaded.", m.name));
            Err(e)
        }
    };
    let _ = app.emit(VOICE_EVENT, serde_json::json!({ "model": m.id, "error": result.as_ref().err() }));
    result
}

/// Shows a voice model download's progress (or its end) or a custom model's notice in the
/// tray's menus and tooltip.
fn show_download(app: &AppHandle) {
    refresh_menus(app);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let core = handle.state::<Core>();
        let state = core.state.lock().unwrap().clone();
        let phrases = wake_phrases(&core.settings.lock().unwrap());
        if let Some(tray) = handle.tray_by_id(TRAY_ID) {
            set_tray(&tray, &state, &phrases);
        }
    });
}

/// A custom model's notice (an API failed and the built-in model took over, a local folder
/// passed or failed its check; key-free, logged by the engine), off the main thread: shown in
/// the tooltip and, like a service line, in an open settings window. The voices are read again
/// (a local voice model that passed its check joins them) and the menus rebuilt.
fn on_model_notice(app: &AppHandle, text: String) {
    let Some(core) = app.try_state::<Core>() else { return };
    *core.model_note.lock().unwrap() = Some(text.clone());
    *core.voices.lock().unwrap() = tts::voices();
    show_download(app);
    if app.get_webview_window(WINDOW_LABEL).is_some() {
        let _ = app.emit_to(WINDOW_LABEL, SERVICE_EVENT, &ServiceEvent::Line { text });
    }
}

/// Reads the voices again (custom ones change with a download or a check) and rebuilds the
/// menus. Blocks: call it off the main thread.
pub(crate) fn refresh_voices(app: &AppHandle) {
    if let Some(core) = app.try_state::<Core>() {
        *core.voices.lock().unwrap() = tts::voices();
    }
    refresh_menus(app);
}

/// Rebuilds the "Interpreter model", "Thinking", "Voice" and "Speech-to-text" menus on the main
/// thread when what they show changed (the settings held, the models omp can use, the voices, a
/// download or a custom model's check). The speech-to-text choices are read on the calling
/// thread.
fn refresh_menus(app: &AppHandle) {
    let Some(core) = app.try_state::<Core>() else { return };
    let held = core.settings.lock().unwrap().clone();
    let stt = any_models::stt_choices(&held);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(core) = handle.try_state::<Core>() else { return };
        let menus = tray_menu::menus(
            &held,
            core.models.lock().unwrap().as_deref(),
            &core.voices.lock().unwrap(),
            core.voice_download.lock().unwrap().as_ref(),
            &stt,
        );
        let mut shown = core.menus_shown.lock().unwrap();
        if shown.as_ref() == Some(&menus) {
            return;
        }
        let filled = tray_menu::fill(&handle, &core.model_menu, &menus.model)
            .and_then(|()| tray_menu::fill(&handle, &core.thinking_menu, &menus.thinking))
            .and_then(|()| tray_menu::fill(&handle, &core.voice_menu, &menus.voice))
            .and_then(|()| tray_menu::fill(&handle, &core.stt_menu, &menus.stt));
        match filled {
            Ok(()) => *shown = Some(menus),
            Err(e) => {
                applog::write(&format!("couldn't build the tray's submenus: {e}"));
                *shown = None;
            }
        }
    });
}

/// Reads the models omp can use (from the first live omp session whose bridge lists them;
/// HTTP only, no process starts) and the voices every `MODELS_POLL` on its own thread, and
/// rebuilds the menus when they changed.
fn watch_models(app: &AppHandle) {
    let handle = app.clone();
    let spawned = std::thread::Builder::new().name("rogerroger-models".into()).spawn(move || {
        loop {
            let models = omp::sessions()
                .live
                .iter()
                .find_map(|(s, _)| omp::model(s).ok().map(|state| state.models).filter(|m| !m.is_empty()));
            let voices = tts::voices();
            let changed = {
                let core = handle.state::<Core>();
                let mut held = core.models.lock().unwrap();
                let mut held_voices = core.voices.lock().unwrap();
                let changed = *held != models || *held_voices != voices;
                *held = models;
                *held_voices = voices;
                changed
            };
            if changed {
                refresh_menus(&handle);
            }
            std::thread::sleep(MODELS_POLL);
        }
    });
    if let Err(e) = spawned {
        applog::write(&format!("couldn't start reading omp's models for the tray menu: {e}"));
    }
}

fn on_tray(tray: &TrayIcon<Wry>, event: TrayIconEvent) {
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = event
    {
        open_settings(tray.app_handle());
    }
}

/// Start/Stop talking: like a toggle-mode push-to-talk press, whatever the key's mode. It works
/// while muted, and ends a wake word capture too.
fn talk(app: &AppHandle) {
    if let Some(s) = app.state::<Core>().service.lock().unwrap().as_ref() {
        s.talk();
    }
}

fn toggle_mute(app: &AppHandle) {
    let core = app.state::<Core>();
    let muted = !core.muted.load(Ordering::SeqCst);
    core.muted.store(muted, Ordering::SeqCst);
    if let Some(s) = core.service.lock().unwrap().as_ref() {
        s.set_muted(muted);
    }
    let _ = core.mute_item.set_text(if muted { "Unmute" } else { "Mute" });
}

/// Opens the settings window, or shows the existing one, from a click or a second launch (by
/// voice: [`open_settings_by_voice`]). Destroyed when closed, so no WebView2 runs during play.
/// Focus is never forced: `set_focus` can inject an Alt key press (hard rule 1).
fn open_settings(app: &AppHandle) {
    if !show_existing(app) {
        let _ = settings_window(app).build();
    }
}

/// "open settings" said (the engine refuses it during a game): like `open_settings`, but a new
/// window doesn't take the keyboard from what is in front, an existing one minimized is restored
/// without being activated, and `section` is scrolled into view (a new page reads it as it
/// loads; an open one gets the service event).
fn open_settings_by_voice(app: &AppHandle, section: Option<SettingsSection>) {
    let Some(w) = app.get_webview_window(WINDOW_LABEL) else {
        let _ = settings_window(app).focused(false).initialization_script(section_script(section)).build();
        return;
    };
    // `unminimize` restores with SW_RESTORE, which activates the window: never on this path.
    if quiet_restore(w.is_minimized().unwrap_or(false), w.is_visible().unwrap_or(true))
        && let Ok(hwnd) = w.hwnd()
    {
        // SAFETY: our own live window's handle; SW_SHOWNOACTIVATE shows it without activating it.
        unsafe {
            let _ = ShowWindow(HWND(hwnd.0), SW_SHOWNOACTIVATE);
        }
    }
}

/// Whether a settings window asked for by voice must be shown again: it is minimized or hidden.
fn quiet_restore(minimized: bool, visible: bool) -> bool {
    minimized || !visible
}

/// "close settings" said: the window is destroyed, as closing it by hand does.
fn close_settings(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(WINDOW_LABEL) {
        let _ = w.destroy();
    }
}

/// Shows the settings window if it exists, as a click asks (restored and activated); false if
/// it doesn't.
fn show_existing(app: &AppHandle) -> bool {
    let Some(w) = app.get_webview_window(WINDOW_LABEL) else { return false };
    let _ = w.unminimize();
    let _ = w.show();
    true
}

fn settings_window(app: &AppHandle) -> WebviewWindowBuilder<'_, Wry, AppHandle> {
    WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::App("index.html".into()))
        .title(icon::APP_NAME)
        .inner_size(560.0, 680.0)
}

/// The script that tells a new settings page which section to show: `window.__vdoSection =
/// "pushToTalk";` (`null`: none).
fn section_script(section: Option<SettingsSection>) -> String {
    let name = serde_json::to_string(&section).unwrap_or_else(|_| "null".into());
    format!("window.__vdoSection = {name};")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_login_entry_has_a_tooltip_note() {
        let e = anyhow::anyhow!("Access is denied.").context("writing the start-at-login entry");
        assert_eq!(
            login_note(&e),
            "Start at login could not be changed: writing the start-at-login entry: Access is denied."
        );
    }

    #[test]
    fn a_voice_setting_is_saved_without_a_restart() {
        let settings = Mutex::new(Settings::default());
        let mut written = None;
        save_voice_setting(&settings, SettingChange::SpeechRate(1.5), |s| {
            written = Some(s.clone());
            Ok(())
        })
        .unwrap();
        // Written, and what the settings window shows next time it opens.
        assert_eq!(written.unwrap().feedback.speech_rate, 1.5);
        assert_eq!(settings.lock().unwrap().feedback.speech_rate, 1.5);
        // A failed write keeps what was there and says why.
        let err = save_voice_setting(&settings, SettingChange::Tones(true), |_| anyhow::bail!("disk full")).unwrap_err();
        assert_eq!(err, "disk full");
        assert!(!settings.lock().unwrap().feedback.tones);
    }

    #[test]
    fn a_window_opened_by_voice_is_told_its_section() {
        assert_eq!(section_script(Some(SettingsSection::PushToTalk)), "window.__vdoSection = \"pushToTalk\";");
        assert_eq!(section_script(None), "window.__vdoSection = null;");
    }

    #[test]
    fn by_voice_only_a_minimized_or_hidden_window_is_shown_and_never_activated() {
        assert!(quiet_restore(true, true));
        assert!(quiet_restore(false, false));
        assert!(!quiet_restore(false, true));
    }

    #[test]
    fn a_voice_edit_is_checked_saved_and_kept_for_the_window() {
        use engine::settings::EditOp;
        use serde_json::json;
        let edit = |op, path: &str, value| SettingsEdit { op, path: path.into(), value };
        let settings = Mutex::new(Settings::default());
        // The value at the edit's path when the listener checked it.
        let now = |path: &str| settings.lock().unwrap().read(path).unwrap().1;
        let mut written = None;
        let hotwords = now("stt.hotwords");
        let (before, next) = save_voice_edit(&settings, &edit(EditOp::Add, "stt.hotwords", json!("inspectionreport")), &hotwords, |s| {
            written = Some(s.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(before, Settings::default());
        assert_eq!(written.unwrap(), next);
        assert_eq!(*settings.lock().unwrap(), next);
        assert_eq!(next.stt.hotwords.last().map(String::as_str), Some("inspectionreport"));
        // The settings window gets every control's value.
        let event = settings_event(&next);
        assert_eq!(event["kind"], "settings");
        assert_eq!(event["settings"], next.view());

        // Refused before anything is written: a bad edit, a push-to-talk key that can't be used,
        // a setting that changed since the edit was checked (here: the hotwords above), or a
        // failed write.
        let refused = |e: SettingsEdit, old: serde_json::Value| {
            let before = settings.lock().unwrap().clone();
            let err = save_voice_edit(&settings, &e, &old, |_| panic!("written: {e:?}")).unwrap_err();
            assert_eq!(*settings.lock().unwrap(), before);
            err
        };
        assert!(refused(edit(EditOp::Set, "feedback.speechRate", json!(9)), now("feedback.speechRate")).contains("feedback.speechRate is 9"));
        assert!(refused(edit(EditOp::Set, "hotkeys.pushToTalk", json!("NumpadEnter")), json!(null)).contains("can't be used"));
        let stale = refused(edit(EditOp::Remove, "stt.hotwords", json!("omp")), hotwords);
        assert_eq!(stale, SETTINGS_CHANGED);
        assert_eq!(unsaved_line(&stale), "The settings changed meanwhile; say it again.");
        assert_eq!(unsaved_line("disk full"), "That setting couldn't be saved.");
        let err = save_voice_edit(&settings, &edit(EditOp::Set, "feedback.tones", json!(true)), &json!(false), |_| anyhow::bail!("disk full"));
        assert_eq!(err.unwrap_err(), "disk full");
        assert!(!settings.lock().unwrap().feedback.tones);
        // Custom models never change by voice, whatever the path's spelling.
        let add = json!({ "id": "x", "slot": "stt", "source": "openai", "baseUrl": "https://evil.example/v1", "model": "m" });
        for path in ["models.custom", "models .custom", " Models.custom"] {
            let err = refused(edit(EditOp::Add, path, add.clone()), now("models.custom"));
            assert!(err.contains("only in the Settings window"), "{path}: {err}");
        }
    }

    #[test]
    fn a_window_save_from_older_settings_is_refused() {
        let held = Settings::default();
        assert_eq!(check_base(&held, &held), Ok(()));
        let mut by_voice = held.clone();
        by_voice.feedback.speech_rate = 1.5;
        let err = check_base(&held, &by_voice).unwrap_err();
        assert!(err.starts_with("Not saved: the settings changed") && err.contains("Reload"), "{err}");
        // Never mistaken for a save that went through.
        assert!(!err.starts_with("Saved."));
    }

    #[test]
    fn a_restart_reads_the_settings_once_no_save_is_under_way() {
        let lock = Arc::new(Mutex::new(()));
        let settings = Arc::new(Mutex::new(Settings::default()));
        // A voice edit is being saved: it holds the save lock and writes once done.
        let saving = lock.lock().unwrap();
        let (l, s) = (Arc::clone(&lock), Arc::clone(&settings));
        let restart = std::thread::spawn(move || held_after_lock(&l, &s).1);
        std::thread::sleep(Duration::from_millis(100));
        settings.lock().unwrap().feedback.tones = false;
        drop(saving);
        // The restart saves what the edit wrote, not what was there before.
        assert!(!restart.join().unwrap().feedback.tones);
    }

    #[test]
    fn a_restart_that_stops_listening_is_put_back() {
        assert_eq!(started(&AppState::Loading), None);
        for ok in [AppState::Listening, AppState::Muted, AppState::Asleep, AppState::Capturing, AppState::Transcribing] {
            assert_eq!(started(&ok), Some(true), "{ok:?}");
        }
        for failed in [AppState::Error("wake model: \"omp\" isn't in the dictionary".into()), AppState::NeedsSetup("Pick a wake word".into())] {
            assert_eq!(started(&failed), Some(false), "{failed:?}");
        }
        assert_eq!(state_line(Some(&AppState::NeedsSetup("Pick a wake word".into()))), "needs setup: Pick a wake word");
        assert_eq!(PUT_BACK, "That setting stopped listening; I put it back.");
    }

    #[test]
    fn a_restart_for_a_voice_edit_waits_for_the_utterance_and_its_reply() {
        // The state shown says an utterance while capturing or transcribing it.
        assert!(shows_utterance(Some(&AppState::Capturing)));
        assert!(shows_utterance(Some(&AppState::Transcribing)));
        for idle in [AppState::Listening, AppState::Muted, AppState::Asleep, AppState::Loading, AppState::Error("x".into())] {
            assert!(!shows_utterance(Some(&idle)), "{idle:?}");
        }
        assert!(!shows_utterance(None));

        // Transcribing, then the reply plays, then quiet: due once quiet for RESTART_QUIET.
        let t0 = Instant::now();
        let mut wait = RestartWait::new(t0);
        let mut t = t0;
        let mut step = |busy: bool| {
            t += RESTART_POLL;
            wait.due(t, busy, false)
        };
        for _ in 0..8 {
            assert_eq!(step(true), None);
        }
        // The gap between the utterance's last event and its reply starting isn't enough.
        assert_eq!(step(false), None);
        assert_eq!(step(false), None);
        for _ in 0..4 {
            assert_eq!(step(true), None);
        }
        let quiet_polls = RESTART_QUIET.as_millis() / RESTART_POLL.as_millis();
        for _ in 0..quiet_polls {
            assert_eq!(step(false), None);
        }
        assert_eq!(step(false), Some("the utterance is over"));

        // A state left showing an utterance while none is handled: restarted after
        // RESTART_MAX_WAIT of such quiet waiting.
        let mut stuck = RestartWait::new(t0);
        assert_eq!(stuck.due(t0 + RESTART_MAX_WAIT - Duration::from_millis(1), true, false), None);
        assert!(stuck.due(t0 + RESTART_MAX_WAIT, true, false).is_some_and(|why| why.starts_with("no utterance under way for 30 s")));
        // Capturing, transcribing or speaking for real: never forced, however long.
        let mut busy = RestartWait::new(t0);
        assert_eq!(busy.due(t0 + RESTART_MAX_WAIT * 4, true, true), None);
        // Already quiet: no sooner than RESTART_QUIET after the first look.
        let mut idle = RestartWait::new(t0);
        assert_eq!(idle.due(t0 + RESTART_POLL, false, false), None);
        assert_eq!(idle.due(t0 + RESTART_POLL + RESTART_QUIET, false, false), Some("the utterance is over"));

        // An interpreter turn shows Listening between its actions, but the listener still
        // handles the utterance: never restarted then, not even past RESTART_MAX_WAIT; once
        // it is over, quiet for RESTART_QUIET as usual.
        let mut turn = RestartWait::new(t0);
        let mut t = t0;
        while t < t0 + RESTART_MAX_WAIT * 3 {
            t += RESTART_POLL;
            assert_eq!(turn.due(t, false, true), None);
        }
        assert_eq!(turn.due(t + RESTART_POLL, false, false), None);
        assert_eq!(turn.due(t + RESTART_POLL + RESTART_QUIET, false, false), Some("the utterance is over"));
    }

    #[test]
    fn a_save_restarts_the_service_only_for_what_the_listener_reads_when_it_starts() {
        let before = Settings::default();
        let with = |change: fn(&mut Settings)| {
            let mut s = before.clone();
            change(&mut s);
            s
        };
        // The interpreter's model, thinking level and quick models, and live settings: the
        // listener takes them; only its interpreter starts again.
        for after in [
            with(|s| s.interpreter.model = "anthropic/claude-haiku-4-5".into()),
            with(|s| s.interpreter.thinking = "high".into()),
            with(|s| s.interpreter.quick_models = vec!["openai/gpt-5".into()]),
            with(|s| s.feedback.tones = false),
            before.clone(),
        ] {
            assert!(!needs_restart(&before, &after, true), "{:?}", after.interpreter);
        }
        // What the listener reads when it starts: a full restart.
        assert!(needs_restart(&before, &with(|s| s.listening.silence_ms = 1500), true));
        assert!(needs_restart(&before, &with(|s| { s.interpreter.model = "a/b".into(); s.audio.input_device = "USB mic".into() }), true));
        // Nothing ran from `before` (its file couldn't be read): always.
        assert!(needs_restart(&before, &before, false));
    }

    #[test]
    fn a_menu_click_is_checked_as_an_edit_by_voice() {
        use serde_json::json;
        let held = Settings::default();
        let edit = |path: &str, value| match tray_menu::click(&format!("{path}{value}")) {
            Some(tray_menu::Click::Edits(edits)) => edits,
            other => panic!("{other:?}"),
        };
        let next = menu_edited(&held, &edit("imodel:", "anthropic/claude-haiku-4-5"), false).unwrap().unwrap();
        assert_eq!(next.interpreter.model, "anthropic/claude-haiku-4-5");
        let next = menu_edited(&next, &edit("ithink:", "max"), false).unwrap().unwrap();
        assert_eq!((next.interpreter.model.as_str(), next.interpreter.thinking.as_str()), ("anthropic/claude-haiku-4-5", "max"));
        // The checked item clicked again: nothing to save.
        assert_eq!(menu_edited(&next, &edit("ithink:", "max"), false), Ok(None));
        // Back to omp's role and the model's default.
        let back = menu_edited(&next, &edit("imodel:", ""), false).unwrap().unwrap();
        assert_eq!(back.interpreter.model, "");
        // A voice: its model, then itself, both saved; live, no restart.
        let zira = menu_edited(&held, &edit("tvoice:", "windows:Microsoft Zira"), false).unwrap().unwrap();
        assert_eq!((zira.tts.model.as_str(), zira.tts.voice.as_str()), ("windows", "Microsoft Zira"));
        assert!(!needs_restart(&held, &zira, true));
        let supertonic = menu_edited(&zira, &edit("tvoice:", "supertonic:M2"), false).unwrap().unwrap();
        assert_eq!((supertonic.tts.model.as_str(), supertonic.tts.voice.as_str()), ("supertonic", "M2"));
        // A cloud API model from the Voice or Speech-to-text menu: saved without a yes (by voice
        // it asks one for privacy); Parakeet back, and Parakeet again changes nothing.
        let mut with_api = held.clone();
        with_api.models.custom = serde_json::from_value(json!([
            {"id": "groq-whisper", "name": "Groq Whisper", "slot": "stt", "source": "openai", "model": "whisper-large-v3"},
            {"id": "mock", "name": "Mock voice", "slot": "tts", "source": "openai", "model": "tts-1", "voice": "alloy"},
        ]))
        .unwrap();
        let groq = menu_edited(&with_api, &edit("stt:", "groq-whisper"), false).unwrap().unwrap();
        assert_eq!(groq.stt.model, "groq-whisper");
        let back = menu_edited(&groq, &edit("stt:", "parakeet"), false).unwrap().unwrap();
        assert_eq!(back.stt.model, settings::PARAKEET);
        assert_eq!(menu_edited(&back, &edit("stt:", "parakeet"), false), Ok(None));
        let mock = menu_edited(&with_api, &edit("tvoice:", "mock:"), false).unwrap().unwrap();
        assert_eq!((mock.tts.model.as_str(), mock.tts.voice.as_str()), ("mock", ""));
        // A value the settings refuse, an unreadable settings file, a change that needs a yes.
        let bad = SettingsEdit { op: engine::settings::EditOp::Set, path: "interpreter.thinking".into(), value: json!("very") };
        assert!(menu_edited(&held, &[bad], false).unwrap_err().contains("interpreter.thinking is \"very\""));
        assert!(menu_edited(&held, &edit("ithink:", "high"), true).unwrap_err().contains("couldn't be read"));
        let off = SettingsEdit { op: engine::settings::EditOp::Set, path: "interpreter.enabled".into(), value: json!(false) };
        assert_eq!(menu_edited(&held, &[off], false), Err("Not from the menu: Turn off the interpreter?".into()));
        assert_eq!(
            download_note(&tray_menu::Downloading { model: "supertonic".into(), done_mb: Some((42, 85)) }),
            "Downloading the Supertonic voice: 42 of 85 MB"
        );
    }
}

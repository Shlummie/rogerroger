//! The push-to-talk key: one global hotkey (`RegisterHotKey` through the global-shortcut plugin,
//! no keyboard hooks) whose presses and releases go to the running service.

use tauri::{AppHandle, Manager};
use tauri_plugin_global_shortcut::{
    Code, GlobalShortcutExt, Shortcut, ShortcutEvent, ShortcutState,
};

use crate::Core;

/// Parses a key as the settings store it: modifiers first, then one key ("F13",
/// "Ctrl+Alt+Space").
pub fn parse(key: &str) -> Result<Shortcut, String> {
    let shortcut: Shortcut = key.trim().parse().map_err(|_| {
        format!(
            "Push-to-talk key \"{key}\" isn't valid. Use modifiers first and one key, \
             like F13 or Ctrl+Alt+Space."
        )
    })?;
    // global-hotkey registers these as VK_RETURN and VK_E, so they would take over the main
    // Enter key and the letter E in every app.
    let same_as = match shortcut.key {
        Code::NumpadEnter => Some("Enter"),
        Code::NumpadEqual => Some("E"),
        _ => None,
    };
    if let Some(other) = same_as {
        return Err(format!(
            "Push-to-talk key \"{}\" can't be used: Windows would register it as {other}, \
             which would stop {other} working in every app. Pick another key.",
            key.trim()
        ));
    }
    Ok(shortcut)
}

/// Unregisters every shortcut, then registers `key` (if any). Err says why the key isn't
/// active. Must run on the main thread: the plugin holds its shortcut table while it waits for
/// the main thread, and the main thread takes that table to dispatch a key press.
pub fn register(app: &AppHandle, key: Option<&str>) -> Result<(), String> {
    let shortcuts = app.global_shortcut();
    // Only fails when the OS has already dropped the key; nothing is left to undo.
    let _ = shortcuts.unregister_all();
    let Some(key) = key else { return Ok(()) };
    let shortcut = parse(key)?;
    shortcuts
        .on_shortcut(shortcut, on_key)
        .map_err(|e| register_error(key, &e.to_string()))
}

fn on_key(app: &AppHandle, _: &Shortcut, event: ShortcutEvent) {
    let Some(core) = app.try_state::<Core>() else { return };
    if let Some(service) = core.service.lock().unwrap().as_ref() {
        service.hotkey(event.state == ShortcutState::Pressed);
    }
}

/// The message for a key the OS refused. `ERROR_HOTKEY_ALREADY_REGISTERED` (another app holds
/// the key) reaches us only as text: "HotKey already registered: …".
fn register_error(key: &str, error: &str) -> String {
    let why = if error.to_ascii_lowercase().contains("already registered") {
        "another app already uses it"
    } else {
        error
    };
    format!("Push-to-talk key {} couldn't be registered: {why}.", key.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri_plugin_global_shortcut::Modifiers;

    #[test]
    fn parses_the_formats_the_settings_page_writes() {
        assert_eq!(parse("F13").unwrap(), Shortcut::new(None, Code::F13));
        assert_eq!(
            parse("Ctrl+Alt+Space").unwrap(),
            Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Space)
        );
        assert_eq!(
            parse("Super+Shift+KeyA").unwrap(),
            Shortcut::new(Some(Modifiers::SUPER | Modifiers::SHIFT), Code::KeyA)
        );
        assert_eq!(parse(" Numpad5 ").unwrap(), Shortcut::new(None, Code::Numpad5));
    }

    #[test]
    fn rejects_what_global_hotkey_cannot_parse() {
        for bad in ["", "Ctrl", "Ctrl+", "F13+Ctrl", "Ctrl+A+B", "Meta+A", "Hyper"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rejects_numpad_keys_that_windows_registers_as_other_keys() {
        for (bad, other) in [
            ("NumpadEnter", "as Enter"),
            ("Ctrl+NumpadEnter", "as Enter"),
            ("NumEnter", "as Enter"),
            ("NumpadEqual", "as E,"),
            ("Alt+NumpadEqual", "as E,"),
        ] {
            let msg = parse(bad).unwrap_err();
            assert!(msg.contains("can't be used") && msg.contains(other), "{bad}: {msg}");
        }
        assert!(parse("Numpad0").is_ok());
        assert!(parse("NumpadAdd").is_ok());
    }

    #[test]
    fn a_key_taken_by_another_app_says_so() {
        let msg = register_error("F13", "HotKey already registered: HotKey { .. }");
        assert!(msg.contains("another app already uses it"), "{msg}");
        let msg = register_error("F13", "Unable to register hotkey: Unknown VKCode for F13");
        assert!(msg.contains("Unknown VKCode"), "{msg}");
    }
}

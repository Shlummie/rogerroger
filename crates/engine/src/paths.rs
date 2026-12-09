//! App folders: settings in `%APPDATA%\rogerroger`, everything else in
//! `%LOCALAPPDATA%\rogerroger`.

use std::ffi::OsString;
use std::path::PathBuf;

const APP: &str = "rogerroger";

fn env_dir(var: &str, fallback: &[&str]) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => match std::env::var_os("USERPROFILE") {
            Some(p) if !p.is_empty() => fallback.iter().fold(PathBuf::from(p), |d, s| d.join(s)),
            _ => std::env::temp_dir(),
        },
    }
}

/// `%LOCALAPPDATA%\rogerroger`: models, history, logs, omp session files, caches.
pub fn data_dir() -> PathBuf {
    env_dir("LOCALAPPDATA", &["AppData", "Local"]).join(APP)
}

/// `%APPDATA%\rogerroger`: `settings.json`.
pub fn config_dir() -> PathBuf {
    env_dir("APPDATA", &["AppData", "Roaming"]).join(APP)
}

/// `models\`: `sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20\`,
/// `sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8\`, `silero_vad.onnx`.
pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

/// `history\YYYY-MM-DD.jsonl`.
pub fn history_dir() -> PathBuf {
    data_dir().join("history")
}

/// `history\audio\<entry id>.wav`: saved wake attempts (`privacy.saveWakeAudio`).
pub fn history_audio_dir() -> PathBuf {
    history_dir().join("audio")
}

/// `logs\app-YYYY-MM-DD.log`: the app's log ([`crate::applog`]).
pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

/// `learned.json`: the learned shortcuts ([`crate::learned`]).
pub fn learned_file() -> PathBuf {
    data_dir().join("learned.json")
}

/// Env var that replaces `omp_sessions_dir()` when set and non-empty; the omp bridge reads it too.
/// `bridge/omp/e2e.ts` points it at a throwaway folder so a test never meets real sessions.
pub const SESSIONS_DIR_ENV: &str = "ROGERROGER_SESSIONS_DIR";

/// `omp-sessions\<pid>-<port>.json`, written by the omp bridge, or
/// `$ROGERROGER_SESSIONS_DIR` when that is set.
pub fn omp_sessions_dir() -> PathBuf {
    sessions_dir_from(std::env::var_os(SESSIONS_DIR_ENV))
}

fn sessions_dir_from(over: Option<OsString>) -> PathBuf {
    match over {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => data_dir().join("omp-sessions"),
    }
}

/// `cache\`: generated files such as the ONNX Runtime config and `bpe.vocab`. Engine tests use
/// `%TEMP%\rogerroger-test-cache` instead, so they never write into the app's folders.
pub fn cache_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("rogerroger-test-cache");
    }
    data_dir().join("cache")
}

/// The wake model folder inside `models_dir()`.
pub const KWS_MODEL: &str = "sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20";
/// The optional second wake model folder inside `models_dir()` (English GigaSpeech); without it
/// the zh-en model listens alone, so it's never reported missing.
pub const KWS_MODEL_GIGASPEECH: &str = "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01";
/// The speech-to-text model folder inside `models_dir()`.
pub const ASR_MODEL: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8";
/// The VAD model file inside `models_dir()`.
pub const VAD_MODEL: &str = "silero_vad.onnx";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_dir_override_replaces_the_default_when_set() {
        let custom = PathBuf::from(r"C:\work\e2e\omp-sessions");
        assert_eq!(sessions_dir_from(Some(custom.clone().into_os_string())), custom);
        let default = data_dir().join("omp-sessions");
        assert_eq!(sessions_dir_from(Some(OsString::new())), default);
        assert_eq!(sessions_dir_from(None), default);
    }
}

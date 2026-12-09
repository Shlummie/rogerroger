//! Roger Roger engine: everything between the microphone and an omp session.
//! Wake word (sherpa-onnx keyword spotting) → wake check (speech-to-text on the wake window)
//! → endpointing (Silero VAD) → speech-to-text (Parakeet) → router → omp bridge (HTTP 127.0.0.1),
//! Tern, or the interpreter (a hidden omp session that turns free speech into those actions).
#![deny(clippy::disallowed_methods)]

pub mod any_models;
pub mod api_models;
pub mod applog;
pub mod apps;
pub mod asr;
pub mod capture;
pub mod child;
pub mod commands;
pub mod custom_models;
pub mod dialog;
pub mod game;
pub mod history;
pub mod interpreter;
pub mod install;
pub mod kws;
pub mod learned;
pub mod model_check;
pub mod model_match;
pub mod models;
pub mod omp;
pub mod ort;
pub mod paths;
pub mod pipeline;
pub mod project;
pub mod router;
pub mod secrets;
pub mod service;
pub mod settings;
pub mod source;
pub mod speech;
pub mod stt;
pub mod tern;
pub mod tokenize;
pub mod tones;
pub mod tts;
pub mod util;
pub mod vad;
pub mod wav;

//! `roger`: the Roger Roger console tool. Never opens a window.
#![deny(clippy::disallowed_methods)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use engine::capture::{Endpoint, Flow, list_endpoints};
use engine::commands::Commands;
use engine::install::{self, Profile};
use engine::interpreter::Interpreter;
use engine::pipeline::{self, Event, Feed, Listener};
use engine::service;
use engine::settings::{CustomModel, Settings, SettingsEdit, WakeWordSetting};
use engine::source::{Read, Source};
use engine::models::{self, Stage};
use engine::{any_models, learned, omp, paths, speech, tones, util};

#[derive(Parser)]
#[command(
    name = "roger",
    version,
    about = "Roger Roger console tool (headless)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List capture and render endpoints (enumeration only: no stream is opened)
    Devices {
        /// Print JSON instead of a table (always every endpoint)
        #[arg(long)]
        json: bool,
        /// Also list endpoints whose hardware is gone (state `notpresent`)
        #[arg(long)]
        all: bool,
    },
    /// Listen for the wake word, then send what follows to omp
    Listen(ListenArgs),
    /// The omp bridge extension
    Omp {
        #[command(subcommand)]
        cmd: OmpCmd,
    },
    /// The speech models in %LOCALAPPDATA%\rogerroger\models
    Models {
        #[command(subcommand)]
        cmd: ModelsCmd,
    },
}

#[derive(Subcommand)]
enum ModelsCmd {
    /// Which models are in place, and what a download would fetch
    Status,
    /// Download the missing models (an interrupted download resumes)
    Download {
        /// Only these: asr, kws, kws-gigaspeech, vad (default: every missing one)
        ids: Vec<String>,
    },
    /// Check a custom model folder in this process and print one JSON line (what the hidden
    /// check runs; exit code 0 when it passed)
    Check {
        folder: PathBuf,
    },
    /// Your own models (settings models.custom) with their state, as JSON
    List,
    /// Add your own model, as the Settings window does: MODEL is its JSON (id, name, slot,
    /// source, baseUrl, model, voice, path, url); a key is read from stdin with --key-stdin
    Add {
        model: String,
        /// Read the API key from the first line of stdin (never from the command line)
        #[arg(long)]
        key_stdin: bool,
    },
    /// Remove your own model, its key and its downloaded files
    Remove {
        id: String,
    },
}

#[derive(Subcommand)]
enum OmpCmd {
    /// Install the bridge into every omp profile
    Install,
    /// Remove the bridge from every omp profile
    Uninstall,
    /// Bridge per profile, and live sessions
    Status,
}

#[derive(Args)]
struct ListenArgs {
    /// Set the wake word (any word or phrase) and save it for next time
    #[arg(long, value_name = "PHRASE")]
    wake: Option<String>,
    /// Wake word sensitivity, 0..1 (default 0.5); saved
    #[arg(long, value_name = "S")]
    sensitivity: Option<f32>,
    /// Read a 16 kHz mono WAV instead of the microphone
    #[arg(long, value_name = "WAV")]
    input: Option<PathBuf>,
    /// With --input: play the file at real-time pace
    #[arg(long, requires = "input")]
    realtime: bool,
    /// Microphone (`default`, an id, or part of a name; see `roger devices`)
    #[arg(long, value_name = "NAME", conflicts_with = "input")]
    device: Option<String>,
    /// No feedback tones
    #[arg(long)]
    no_tones: bool,
    /// Pick the omp session but don't send
    #[arg(long)]
    dry_run: bool,
    /// Stop after the first command
    #[arg(long)]
    once: bool,
}

fn main() -> ExitCode {
    let result = match Cli::parse().cmd {
        Cmd::Devices { json, all } => devices(json, all),
        Cmd::Listen(args) => listen(args),
        Cmd::Omp { cmd } => match cmd {
            OmpCmd::Install => omp_install(),
            OmpCmd::Uninstall => omp_uninstall(),
            OmpCmd::Status => omp_status(),
        },
        Cmd::Models { cmd } => match cmd {
            ModelsCmd::Status => models_status(),
            ModelsCmd::Download { ids } => models_download(&ids),
            ModelsCmd::Check { folder } => return ExitCode::from(u8::try_from(any_models::check_child_main(&folder)).unwrap_or(1)),
            ModelsCmd::List => models_list(),
            ModelsCmd::Add { model, key_stdin } => models_add(&model, key_stdin),
            ModelsCmd::Remove { id } => models_remove(&id),
        },
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn listen(args: ListenArgs) -> Result<()> {
    let mut settings = Settings::load()?;
    let mut changed = false;
    if let Some(phrase) = &args.wake {
        settings.wake_words = vec![WakeWordSetting {
            phrase: phrase.trim().to_string(),
            sensitivity: args.sensitivity.unwrap_or(0.5),
            enabled: true,
        }];
        changed = true;
    } else if let Some(s) = args.sensitivity {
        for w in &mut settings.wake_words {
            w.sensitivity = s;
        }
        changed = !settings.wake_words.is_empty();
    }
    settings.validate()?;
    let words = service::wake_words(&settings);
    if words.is_empty() {
        bail!("No wake word yet. Run: roger listen --wake \"<your word>\"");
    }
    let missing = service::missing_models();
    if !missing.is_empty() {
        bail!(
            "missing models in {}:\n  {}\nRun: roger models download",
            paths::models_dir().display(),
            missing.join("\n  ")
        );
    }

    service::below_normal_priority()?;
    setup_custom_models();
    print!("Loading models… ");
    std::io::stdout().flush()?;
    let started = Instant::now();
    let models = service::load_models(&settings, &words)?;
    println!("{:.1} s", started.elapsed().as_secs_f64());
    if changed {
        settings.save()?;
        println!("Saved to {}", Settings::path().display());
    }

    let mut source = match &args.input {
        Some(path) => Source::file(path, args.realtime)?,
        None => Source::microphone(args.device.as_deref().unwrap_or(&settings.audio.input_device))?,
    };
    tones::set_enabled(!args.no_tones && settings.feedback.tones);
    speech::set_enabled(settings.feedback.speech);
    speech::set_rate(settings.feedback.speech_rate);
    let mut config = pipeline::Config::from_settings(&settings);
    config.dry_run = args.dry_run;
    config.once = args.once;
    config.learned = learned::shared();
    // A file read faster than real time has no echo to guard against.
    config.echo_guard = args.input.is_none() || args.realtime;
    let stop = config.stop.clone();
    let watch = config.watches();
    let mut listener = Listener::new(
        config,
        Box::new(models.spotter),
        Box::new(models.endpointer),
        Box::new(models.transcriber),
        // One set of commands for the whole run.
        Box::new(pipeline::System::new(watch, Arc::new(Commands::new()))),
    );
    // Started now when it is on; "turn on the interpreter" and a new model by voice start one
    // the same way.
    listener = listener.with_interpreter_factory(Box::new(|options| {
        Box::new(Interpreter::spawn(options.clone(), |started| match started {
            Ok(model) => println!("Interpreter: {model}"),
            Err(e) => println!("warning: no interpreter ({e}); free speech goes to the voice target as a prompt"),
        }))
    }));
    let phrases: Vec<String> = words.iter().map(|w| format!("\"{}\"", w.phrase)).collect();
    println!(
        "Listening for {} on {}. Ctrl+C stops.",
        phrases.join(" or "),
        source.describe()
    );
    listener.run(&mut CtrlC { source: &mut source, stop }, &mut |e: Event| {
        if let Some(line) = e.line() {
            println!("{line}");
        }
        match &e {
            // A setting changed by voice is already in effect; it is saved as the tray app saves it.
            Event::SettingChanged { change } => match Settings::save_change(*change) {
                Ok(_) => println!("saved {} to {}", change.field(), Settings::path().display()),
                Err(e) => println!("warning: couldn't save {}: {e:#}", change.field()),
            },
            Event::SettingsEdited { edit, old, restart } => println!("{}", save_edit(&Settings::path(), edit, old, *restart)),
            _ => {}
        }
    })
}

/// Saves a settings edit by voice, made against `old` (the value at its path then), into the
/// settings file at `path`, the one `roger listen` loaded (the edit's live part is already in
/// effect); refused when that value changed in the file meanwhile. The line to print.
fn save_edit(path: &Path, edit: &SettingsEdit, old: &serde_json::Value, restart: bool) -> String {
    match Settings::save_edit(path, edit, old) {
        Ok(_) if restart => format!(
            "saved {} to {}; it applies the next time roger listen starts",
            edit.path,
            path.display()
        ),
        Ok(_) => format!("saved {} to {}", edit.path, path.display()),
        Err(e) => format!("warning: couldn't save {}: {e:#}", edit.path),
    }
}

/// The source, setting the listener's stop flag once Ctrl+C was pressed.
struct CtrlC<'a> {
    source: &'a mut Source,
    stop: Arc<AtomicBool>,
}

impl Feed for CtrlC<'_> {
    fn read(&mut self, timeout: Duration) -> Result<Read> {
        if util::ctrl_c_pressed() {
            self.stop.store(true, Ordering::Relaxed);
        }
        self.source.read(timeout)
    }
}

fn profiles() -> Result<Vec<Profile>> {
    let profiles = install::detect_profiles();
    if profiles.is_empty() {
        bail!("no omp profiles found (no %USERPROFILE%\\.omp folder): run omp once first");
    }
    Ok(profiles)
}

fn bridge_path(p: &Profile) -> PathBuf {
    p.agent_dir.join("extensions").join(install::BRIDGE_FILE)
}

fn omp_install() -> Result<()> {
    for p in profiles()? {
        let path = install::install(&p)?;
        println!("{}: {}", p.name, path.display());
    }
    println!("Restart your omp sessions to load it.");
    Ok(())
}

fn omp_uninstall() -> Result<()> {
    for p in profiles()? {
        if install::uninstall(&p)? {
            println!("{}: removed {}", p.name, bridge_path(&p).display());
        } else {
            println!("{}: not installed", p.name);
        }
    }
    Ok(())
}

fn omp_status() -> Result<()> {
    println!("Bridge:");
    for p in profiles()? {
        let state = match install::is_current(&p) {
            Some(true) => "installed",
            Some(false) => "outdated",
            None => "missing",
        };
        println!("  {:<10} {:<10} {}", p.name, state, bridge_path(&p).display());
    }
    println!("Live sessions:");
    let live = omp::live_sessions();
    if live.is_empty() {
        println!("  (none)");
    }
    for (s, st) in live {
        println!("  {:<24} {:<8} pid {}", s.folder, st.state, s.pid);
    }
    Ok(())
}

fn devices(json: bool, show_all: bool) -> Result<()> {
    let all = list_endpoints()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    for (flow, title) in [
        (Flow::Capture, "Capture (microphones)"),
        (Flow::Render, "Render (outputs)"),
    ] {
        println!("{title}:");
        let list: Vec<&Endpoint> = all
            .iter()
            .filter(|e| e.flow == flow && (show_all || e.state != "notpresent"))
            .collect();
        if list.is_empty() {
            println!("  (none)");
        }
        for e in list {
            let mut flags = Vec::new();
            if e.default_console {
                flags.push("default");
            }
            if e.default_communications {
                flags.push("default-communications");
            }
            println!(
                "  {:<10} {}{}",
                e.state,
                e.name,
                if flags.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", flags.join(", "))
                }
            );
            println!("             {}", e.id);
        }
    }
    let hidden = all.iter().filter(|e| e.state == "notpresent").count();
    if !show_all && hidden > 0 {
        println!("({hidden} not-present endpoints hidden; --all lists them)");
    }
    Ok(())
}

/// Megabytes (10^6 bytes), rounded.
fn mb(bytes: u64) -> u64 {
    (bytes + 500_000) / 1_000_000
}

fn models_status() -> Result<()> {
    let dir = paths::models_dir();
    println!("Models in {}:", dir.display());
    for s in models::status_in(&dir) {
        let m = s.model;
        let state = if s.installed {
            "installed".to_string()
        } else if s.partial > 0 {
            format!("missing ({} of {} MB downloaded)", mb(s.partial), mb(m.bytes))
        } else {
            "missing".to_string()
        };
        println!("  {:<15} {:<34} {:>4} MB  {}", m.id, state, mb(m.bytes), m.what);
        println!("  {:<15} {}", "", m.name);
        println!("  {:<15} license: {}", "", m.license);
    }
    let missing = models::missing_in(&dir);
    if missing.is_empty() {
        println!("All models are in place.");
    } else {
        println!("To download: about {} MB. Run: roger models download", mb(models::download_bytes(&missing)));
    }
    Ok(())
}

fn models_download(ids: &[String]) -> Result<()> {
    let dir = paths::models_dir();
    let chosen: Vec<&models::Model> = if ids.is_empty() {
        models::missing_in(&dir)
    } else {
        ids.iter()
            .map(|id| {
                models::MANIFEST.iter().find(|m| m.id == id).ok_or_else(|| {
                    let known: Vec<&str> = models::MANIFEST.iter().map(|m| m.id).collect();
                    anyhow::anyhow!("unknown model {id:?} (known: {})", known.join(", "))
                })
            })
            .collect::<Result<_>>()?
    };
    if chosen.is_empty() {
        println!("All models are in place in {}.", dir.display());
        return Ok(());
    }
    let total = models::download_bytes(&chosen);
    println!(
        "Downloading {} into {} (about {} MB):",
        chosen.iter().map(|m| m.id).collect::<Vec<_>>().join(", "),
        dir.display(),
        mb(total)
    );
    // Bytes done per model, and the last whole percent printed.
    let done: Mutex<(HashMap<String, u64>, u64)> = Mutex::new((HashMap::new(), u64::MAX));
    let started = Instant::now();
    let result = models::download(&dir, &chosen, &|p| {
        let mut d = done.lock().unwrap();
        d.0.insert(p.id.to_string(), p.done);
        match p.stage {
            Stage::Downloading => {
                let pct = d.0.values().sum::<u64>() * 100 / total.max(1);
                if pct != d.1 {
                    d.1 = pct;
                    print!("\r  {pct:>3}%");
                    let _ = std::io::stdout().flush();
                }
            }
            Stage::Checking => {}
            Stage::Unpacking => println!("\r  {}: unpacking", p.id),
            Stage::Done => println!("\r  {}: done", p.id),
        }
    });
    result?;
    println!("Done in {:.1} s.", started.elapsed().as_secs_f64());
    Ok(())
}

/// The hidden check runs `roger models check <folder>`; notices are printed.
fn setup_custom_models() {
    if let Ok(exe) = std::env::current_exe() {
        any_models::set_checker(exe, vec!["models".into(), "check".into()]);
    }
    any_models::set_notices(|text| println!("notice: {text}"));
}

fn models_list() -> Result<()> {
    let settings = Settings::load()?;
    println!("{}", serde_json::to_string_pretty(&any_models::status(&settings))?);
    Ok(())
}

/// What the Settings window's Add does: the model joins `models.custom` (checked and saved like
/// a Save), then its key goes to Credential Manager. A model replaced with another source or
/// server loses the key saved for the old one (a new one comes with `--key-stdin`), as do the
/// keys of models no longer in the settings.
fn models_add(json: &str, key_stdin: bool) -> Result<()> {
    let model: CustomModel = serde_json::from_str(json).map_err(|e| anyhow::anyhow!("that isn't a model: {e}"))?;
    let key = if key_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Some(line)
    } else {
        None
    };
    let before = Settings::load()?;
    let mut settings = before.clone();
    settings.models.custom.retain(|m| m.id != model.id);
    settings.models.custom.push(model.clone());
    settings.save()?;
    println!("saved {} to {}", model.id, Settings::path().display());
    for id in any_models::tidy_keys(Some(&before), &settings)? {
        println!("deleted the saved key of {id}: it was saved for another place");
    }
    if let Some(key) = key {
        any_models::set_key(&model.id, &key)?;
        println!("key saved for {}", model.id);
    }
    Ok(())
}

/// What the Settings window's Remove does: out of the settings (a model in use goes back to
/// Parakeet / the Windows voice), then its key, downloaded files and check record.
fn models_remove(id: &str) -> Result<()> {
    let mut settings = Settings::load()?;
    settings.models.custom.retain(|m| m.id != id);
    if settings.stt.model.eq_ignore_ascii_case(id) {
        settings.stt.model = engine::settings::PARAKEET.into();
    }
    if settings.tts.model.eq_ignore_ascii_case(id) {
        settings.tts.model = engine::tts::WINDOWS.into();
        settings.tts.voice.clear();
    }
    settings.save()?;
    any_models::forget(id)?;
    println!("removed {id}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::settings::EditOp;
    use serde_json::json;

    #[test]
    fn a_settings_edit_by_voice_is_saved_to_the_file_loaded() {
        let dir = std::env::temp_dir().join(format!("roger-test-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");
        let mut start = Settings::default();
        start.listening.silence_ms = 1200;
        start.feedback.tones = true;
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&start).unwrap()).unwrap();
        let edit = |op, p: &str, value| SettingsEdit { op, path: p.into(), value };

        let line = save_edit(&path, &edit(EditOp::Add, "stt.hotwords", json!("inspectionreport")), &json!(["omp", "Tern", "cargo", "clippy"]), true);
        assert_eq!(line, format!("saved stt.hotwords to {}; it applies the next time roger listen starts", path.display()));
        let line = save_edit(&path, &edit(EditOp::Set, "feedback.tones", json!(false)), &json!(true), false);
        assert_eq!(line, format!("saved feedback.tones to {}", path.display()));
        let saved: Settings = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.stt.hotwords.last().map(String::as_str), Some("inspectionreport"));
        assert!(!saved.feedback.tones);
        // The rest of the file is kept.
        assert_eq!(saved.listening.silence_ms, 1200);

        // A bad edit says why and writes nothing.
        let line = save_edit(&path, &edit(EditOp::Set, "feedback.speechRate", json!(9)), &json!(1.0), false);
        assert!(line.starts_with("warning: couldn't save feedback.speechRate: feedback.speechRate is 9"), "{line}");
        // So does one made against a value the file no longer has (changed meanwhile).
        let line = save_edit(&path, &edit(EditOp::Set, "feedback.tones", json!(true)), &json!(true), false);
        assert_eq!(line, "warning: couldn't save feedback.tones: The settings changed meanwhile; say it again");
        let after: Settings = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after, saved);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

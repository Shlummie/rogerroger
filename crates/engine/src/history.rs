//! Utterance history: one JSON line per utterance in
//! `%LOCALAPPDATA%\rogerroger\history\YYYY-MM-DD.jsonl` (UTC date), and with
//! `privacy.saveWakeAudio` the wake attempts' audio in `history\audio\<entry id>.wav`. [`prune`]
//! deletes old day files and audio.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::capture::SAMPLE_RATE;
use crate::{paths, util, wav};

/// The most saved wake audio files kept; the oldest go first.
const MAX_AUDIO_FILES: usize = 200;

/// One utterance, or what one of its actions did. `kind` is one of "prompt", "wakeRejected",
/// "cancelled", "empty", "noSpeech", "noTarget", "interpreted", "learned" (a learned shortcut used
/// or forgotten), "app" (also a program or game opened: `text` its name), "command" (a command
/// the interpreter ran, when it ended or was stopped: `text` the exact command, `actions` its
/// summary), "error" (and the fixed phrases' kinds). `None` fields are left out of the JSON line.
#[derive(Serialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    pub time: String,
    pub kind: String,
    pub wake_word: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_transcript: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    /// What speech-to-text heard, when a replacement rule (`stt.replacements`) changed it into
    /// `transcript`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heard: Option<String>,
    /// The speech-to-text model whose transcript this is (`stt.model`'s id, or "parakeet"),
    /// with its time in `latencyMs.asr`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_model: Option<String>,
    /// The custom speech-to-text model that failed or took too long for this command (Parakeet's
    /// transcript was used instead). Never the error's text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_fallback: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// What the interpreter did, one line per action ("interpreted" entries), or the action of
    /// the learned shortcut used ("learned" entries).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<String>>,
    /// The interpreter's reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<Latency>,
    /// The saved audio of a wake attempt (`privacy.saveWakeAudio`): the WAV's full path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
}

/// Milliseconds per stage.
#[derive(Serialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Latency {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_check: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asr: Option<u64>,
    /// The interpreter's turn, from its prompt to its last word.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interpret: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliver: Option<u64>,
}

/// A time-based id, unique within this process: `<ms since 1970, hex>-<pid, hex>-<counter>`.
pub fn new_id() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{millis:x}-{:x}-{n}", std::process::id())
}

/// The current time in UTC, ISO-8601 with milliseconds: `2026-11-09T20:15:30.123Z`.
pub fn now_utc() -> String {
    util::utc_iso()
}

/// Appends `e` as one line to today's (UTC) file in the history folder.
pub fn append(e: &Entry) -> Result<()> {
    append_to(&paths::history_dir(), e).map(|_| ())
}

/// Appends `e` to `dir/<date>.jsonl`, the date taken from `e.time` (or now, if `e.time` doesn't
/// start with one), in a single write. Returns the file.
fn append_to(dir: &Path, e: &Entry) -> Result<PathBuf> {
    let date = match date_part(&e.time) {
        Some(d) => d.to_string(),
        None => now_utc()[..10].to_string(),
    };
    let file = dir.join(format!("{date}.jsonl"));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut line = serde_json::to_string(e).context("serializing a history entry")?;
    line.push('\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .and_then(|mut f| f.write_all(line.as_bytes()))
        .with_context(|| format!("appending to {}", file.display()))?;
    Ok(file)
}

/// Up to `limit` history entries, newest first.
pub fn recent(limit: usize) -> Vec<serde_json::Value> {
    recent_in(&paths::history_dir(), limit)
}

/// Up to `limit` entries from the `*.jsonl` files in `dir`, newest first (files by name, which
/// is the date; lines from the end). Lines that aren't JSON are skipped.
fn recent_in(dir: &Path, limit: usize) -> Vec<serde_json::Value> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("jsonl")))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for file in files.iter().rev() {
        let Ok(text) = std::fs::read_to_string(file) else { continue };
        for line in text.lines().rev() {
            if out.len() >= limit {
                return out;
            }
            if let Ok(v) = serde_json::from_str(line.trim()) {
                out.push(v);
            }
        }
    }
    out
}

/// Milliseconds since 1970 of an entry's `time` (`2026-11-09T20:15:30.123Z`); `None` for
/// anything else.
pub fn time_ms(time: &str) -> Option<u64> {
    let day = day_number(date_part(time)?)?;
    let clock = time.get(11..23)?;
    let (h, m, s, ms) = (clock.get(..2)?, clock.get(3..5)?, clock.get(6..8)?, clock.get(9..12)?);
    let secs = [h, m, s].iter().try_fold(0u64, |acc, part| Some(acc * 60 + part.parse::<u64>().ok()?))?;
    u64::try_from(day).ok().map(|d| (d * 86_400 + secs) * 1000 + ms.parse::<u64>().unwrap_or(0))
}

/// Saves `samples` (16 kHz mono) as `history\audio\<id>.wav`, then deletes the oldest files past
/// the 200 kept. Returns the file.
pub fn save_audio(id: &str, samples: &[f32]) -> Result<PathBuf> {
    save_audio_in(&paths::history_audio_dir(), id, samples, MAX_AUDIO_FILES)
}

fn save_audio_in(dir: &Path, id: &str, samples: &[f32], max_files: usize) -> Result<PathBuf> {
    let file = dir.join(format!("{id}.wav"));
    wav::write_pcm16(&file, SAMPLE_RATE, samples)?;
    cap_audio_in(dir, max_files)?;
    Ok(file)
}

/// The saved audio files (`*.wav`) in `dir` with their modification times, oldest first; an
/// empty list for a missing folder.
fn audio_files(dir: &Path) -> Result<Vec<(SystemTime, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("wav")))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort();
    Ok(files)
}

/// Deletes the oldest audio files in `dir` beyond `max_files`. Returns how many were deleted.
fn cap_audio_in(dir: &Path, max_files: usize) -> Result<usize> {
    let files = audio_files(dir)?;
    let over = files.len().saturating_sub(max_files);
    for (_, path) in &files[..over] {
        std::fs::remove_file(path).with_context(|| format!("deleting {}", path.display()))?;
    }
    Ok(over)
}

/// Deletes the audio files in `dir` last written more than `keep_days` days before `today`
/// (days since 1970-01-01, UTC). Returns how many were deleted.
fn prune_audio_in(dir: &Path, keep_days: u32, today: i64) -> Result<usize> {
    let mut deleted = 0;
    for (modified, path) in audio_files(dir)? {
        let day = modified.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400;
        if today - day as i64 > i64::from(keep_days) {
            std::fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Deletes the day files (`YYYY-MM-DD.jsonl`) in the history folder whose date is more than
/// `keep_days` days before today (UTC), and the saved audio written before then or past the
/// 200 newest. Returns how many files were deleted.
pub fn prune(keep_days: u32) -> Result<usize> {
    let today = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400) as i64;
    let audio = paths::history_audio_dir();
    let days = prune_in(&paths::history_dir(), keep_days, today)?;
    let old = prune_audio_in(&audio, keep_days, today)?;
    Ok(days + old + cap_audio_in(&audio, MAX_AUDIO_FILES)?)
}

/// `prune` in `dir`, with `today` as days since 1970-01-01. Other files are left alone; a missing
/// folder deletes nothing.
fn prune_in(dir: &Path, keep_days: u32, today: i64) -> Result<usize> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(day) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")).and_then(day_number) else {
            continue;
        };
        if today - day > i64::from(keep_days) {
            let path = entry.path();
            std::fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Days since 1970-01-01 of an exact `YYYY-MM-DD`; `None` for anything else.
fn day_number(date: &str) -> Option<i64> {
    if date.len() != 10 || date_part(date) != Some(date) {
        return None;
    }
    let year: i64 = date[..4].parse().ok()?;
    let month: i64 = date[5..7].parse().ok()?;
    let day: i64 = date[8..].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm), proleptic Gregorian calendar.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// `YYYY-MM-DD` from the start of an ISO-8601 time, if it has one.
fn date_part(time: &str) -> Option<&str> {
    let date = time.get(..10)?;
    let ok = date.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        _ => b.is_ascii_digit(),
    });
    ok.then_some(date)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn time_format() {
        let t = now_utc();
        assert_eq!(t.len(), 24, "{t}");
        assert_eq!(&t[10..11], "T");
        assert_eq!(&t[19..20], ".");
        assert!(t.ends_with('Z'));
        assert!(date_part(&t).is_some());
    }

    #[test]
    fn dates() {
        assert_eq!(date_part("2026-11-09T20:15:30.123Z"), Some("2026-11-09"));
        assert_eq!(date_part("2026-11-09"), Some("2026-11-09"));
        assert_eq!(date_part(""), None);
        assert_eq!(date_part("2026-11-9T20"), None);
        assert_eq!(date_part("20261109T201530"), None);
        assert_eq!(date_part("2026/11/09T20"), None);
        assert_eq!(date_part("ü026-11-09"), None);
    }

    #[test]
    fn ids_are_unique() {
        let ids: HashSet<String> = (0..1000).map(|_| new_id()).collect();
        assert_eq!(ids.len(), 1000);
    }

    #[test]
    fn day_numbers() {
        assert_eq!(day_number("1970-01-01"), Some(0));
        assert_eq!(day_number("1970-01-31"), Some(30));
        assert_eq!(day_number("2000-03-01"), Some(11_017));
        assert_eq!(day_number("2024-03-01").unwrap() - day_number("2024-02-28").unwrap(), 2);
        assert_eq!(day_number("2026-01-01").unwrap() - day_number("2025-12-31").unwrap(), 1);
        assert_eq!(day_number("2026-13-01"), None);
        assert_eq!(day_number("2026-11-09x"), None);
        assert_eq!(day_number("notes"), None);
    }

    #[test]
    fn prune_deletes_day_files_older_than_the_limit() {
        let dir = std::env::temp_dir().join(format!("roger-test-history-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let names = [
            "2026-10-09.jsonl",
            "2026-10-10.jsonl",
            "2026-11-09.jsonl",
            "2025-01-01.jsonl",
            "notes.txt",
            "2025-01-01.jsonl.tmp",
            "2025-1-01.jsonl",
        ];
        for name in names {
            std::fs::write(dir.join(name), "{}\n").unwrap();
        }
        let today = day_number("2026-11-09").unwrap();
        assert_eq!(prune_in(&dir, 30, today).unwrap(), 2);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["2025-01-01.jsonl.tmp", "2025-1-01.jsonl", "2026-10-10.jsonl", "2026-11-09.jsonl", "notes.txt"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
        // No history folder yet: nothing to do.
        assert_eq!(prune_in(&dir, 30, today).unwrap(), 0);
    }

    #[test]
    fn json_skips_missing_fields() {
        let e = Entry {
            id: "a".into(),
            time: "2026-11-09T20:15:30.123Z".into(),
            kind: "prompt".into(),
            wake_word: "hey jarvis".into(),
            text: Some("run the tests".into()),
            latency_ms: Some(Latency {
                asr: Some(120),
                ..Latency::default()
            }),
            ..Entry::default()
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"id":"a","time":"2026-11-09T20:15:30.123Z","kind":"prompt","wakeWord":"hey jarvis","text":"run the tests","latencyMs":{"asr":120}}"#
        );
        let full = Entry {
            wake_transcript: Some("Hey Jarvis".into()),
            transcript: Some("Hey Jarvis, run the tests.".into()),
            target: Some("rogerroger".into()),
            result: Some("now".into()),
            latency_ms: Some(Latency {
                wake_check: Some(1),
                endpoint: Some(2),
                asr: Some(3),
                interpret: Some(5),
                deliver: Some(4),
            }),
            ..e
        };
        let v: serde_json::Value = serde_json::to_value(&full).unwrap();
        assert_eq!(v["wakeTranscript"], "Hey Jarvis");
        assert_eq!(v["transcript"], "Hey Jarvis, run the tests.");
        assert_eq!(v["target"], "rogerroger");
        assert_eq!(v["result"], "now");
        assert_eq!(v["latencyMs"]["wakeCheck"], 1);
        assert_eq!(v["latencyMs"]["deliver"], 4);
    }

    #[test]
    fn appends_lines() {
        let dir = std::env::temp_dir().join(format!("roger-test-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut e = Entry {
            id: new_id(),
            time: "2026-11-09T20:15:30.123Z".into(),
            kind: "empty".into(),
            wake_word: "hey jarvis".into(),
            ..Entry::default()
        };
        let file = append_to(&dir, &e).unwrap();
        assert_eq!(file, dir.join("2026-11-09.jsonl"));
        e.id = new_id();
        e.kind = "prompt".into();
        e.text = Some("line\nbreak".into());
        assert_eq!(append_to(&dir, &e).unwrap(), file);

        let body = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2);
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["kind"], "prompt");
        assert_eq!(second["text"], "line\nbreak");

        // No usable time: today's file.
        e.time = String::new();
        let today = append_to(&dir, &e).unwrap();
        assert_eq!(
            today,
            dir.join(format!("{}.jsonl", &now_utc()[..10]))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_audio_is_capped_and_pruned_by_age() {
        let dir = std::env::temp_dir().join(format!("roger-test-history-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // No audio folder yet: nothing to do.
        assert_eq!(cap_audio_in(&dir, 2).unwrap(), 0);
        assert_eq!(prune_audio_in(&dir, 30, 0).unwrap(), 0);

        let day = |d: &str| UNIX_EPOCH + std::time::Duration::from_secs(day_number(d).unwrap() as u64 * 86_400 + 3600);
        let file = save_audio_in(&dir, "a", &[0.5; 1600], 3).unwrap();
        assert_eq!(file, dir.join("a.wav"));
        let pcm = wav::read_pcm16(&file).unwrap();
        assert_eq!((pcm.sample_rate, pcm.channels, pcm.samples.len()), (16_000, 1, 1600));
        // "a" oldest, then "b", "c"; other files are left alone.
        for (name, date) in [("a.wav", "2026-10-01"), ("b.wav", "2026-10-09"), ("c.wav", "2026-10-10")] {
            let path = dir.join(name);
            std::fs::write(&path, b"x").unwrap();
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(day(date)).unwrap();
        }
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        // A fourth file: the oldest goes.
        save_audio_in(&dir, "d", &[0.0; 160], 3).unwrap();
        let left = |dir: &Path| {
            let mut names: Vec<String> =
                std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        assert_eq!(left(&dir), ["b.wav", "c.wav", "d.wav", "notes.txt"]);
        // 30 days on 2026-11-09: "b" (31 days old) goes, "c" (30) stays.
        assert_eq!(prune_audio_in(&dir, 30, day_number("2026-11-09").unwrap()).unwrap(), 1);
        assert_eq!(left(&dir), ["c.wav", "d.wav", "notes.txt"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recent_is_newest_first_across_days() {
        let dir = std::env::temp_dir().join(format!("roger-test-history-recent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // No folder yet: nothing.
        assert!(recent_in(&dir, 5).is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("2026-11-07.jsonl"), "{\"id\":1}\n{\"id\":2}\n").unwrap();
        std::fs::write(dir.join("2026-11-08.jsonl"), "{\"id\":3}\nnot json\n\n{\"id\":4}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "{\"id\":99}\n").unwrap();
        let ids = |v: Vec<serde_json::Value>| v.iter().map(|e| e["id"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(ids(recent_in(&dir, 10)), [4, 3, 2, 1]);
        assert_eq!(ids(recent_in(&dir, 3)), [4, 3, 2]);
        assert!(recent_in(&dir, 0).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn entry_times_in_milliseconds() {
        assert_eq!(time_ms("1970-01-02T00:00:01.250Z"), Some(86_401_250));
        assert_eq!(time_ms("2026-11-09T20:15:30.123Z"), Some((day_number("2026-11-09").unwrap() as u64 * 86_400 + 72_930) * 1000 + 123));
        assert_eq!(time_ms("yesterday"), None);
        assert_eq!(time_ms("2026-11-09"), None);
    }
}

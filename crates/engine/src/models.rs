//! Model download: the built-in manifest of the four models the engine loads, and
//! a downloader that leaves `models_dir()` exactly as the engine expects it. Each file downloads
//! on its own background-priority thread into `models\.download\<file>.part` (resumed with
//! `Range`; a 200 reply starts the file again), is checked against its sha256, and is then moved
//! into place: a `.tar.bz2` is unpacked to a temp folder, keeping only the files the engine
//! loads, and that folder is renamed into `models_dir()`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{paths, util};

/// Inside `models_dir()`: the `.part` files and the unpack folders.
pub const WORK_DIR: &str = ".download";

/// How a model arrives.
#[derive(Debug)]
pub enum Kind<'a> {
    /// One file, saved as the model's `name`.
    File,
    /// A `.tar.bz2` whose top folder is the model's `name`; only `keep` (paths inside that
    /// folder) are kept.
    TarBz2 { keep: &'a [&'a str] },
}

#[derive(Debug)]
pub struct Model<'a> {
    /// Short name for `roger models download <id>`.
    pub id: &'a str,
    /// The folder or file inside `models_dir()` (the `paths` constant).
    pub name: &'a str,
    /// What it is, for messages.
    pub what: &'a str,
    pub url: &'a str,
    /// Download size.
    pub bytes: u64,
    /// Of the download.
    pub sha256: &'a str,
    pub license: &'a str,
    pub kind: Kind<'a>,
}

/// Every model the engine loads. GigaSpeech is optional to the engine (zh-en listens alone
/// without it) but downloaded by default.
pub const MANIFEST: [Model<'static>; 4] = [
    Model {
        id: "asr",
        name: paths::ASR_MODEL,
        what: "speech-to-text model",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8.tar.bz2",
        bytes: 482_440_461,
        sha256: "6fc4426b54aa549a0019b8a75b8dea59164e71790a37ac56a045ad57f915f714",
        license: "CC-BY-4.0 (NVIDIA weights), Apache-2.0 (sherpa-onnx export)",
        kind: Kind::TarBz2 {
            keep: &["encoder.int8.onnx", "decoder.int8.onnx", "joiner.int8.onnx", "tokens.txt"],
        },
    },
    Model {
        id: "kws",
        name: paths::KWS_MODEL,
        what: "wake word model",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20.tar.bz2",
        bytes: 32_885_699,
        sha256: "68447f4fbc67e70eee3a93961f36e81e98f47aef73ce7e7ca00885c6cd3616a6",
        license: "unverified (the archive has no license file)",
        kind: Kind::TarBz2 {
            keep: &[
                "encoder-epoch-13-avg-2-chunk-16-left-64.int8.onnx",
                "decoder-epoch-13-avg-2-chunk-16-left-64.onnx",
                "joiner-epoch-13-avg-2-chunk-16-left-64.int8.onnx",
                "tokens.txt",
                "en.phone",
            ],
        },
    },
    Model {
        id: "kws-gigaspeech",
        name: paths::KWS_MODEL_GIGASPEECH,
        what: "second wake word model",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
        bytes: 17_626_723,
        sha256: "f170013b4716e41b62b9bfd809687c207cef798ef9bc6534d524e17af9b6561a",
        license: "Apache-2.0",
        kind: Kind::TarBz2 {
            keep: &[
                "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
                "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
                "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
                "tokens.txt",
                "bpe.model",
            ],
        },
    },
    Model {
        id: "vad",
        name: paths::VAD_MODEL,
        what: "speech detector",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
        bytes: 643_854,
        sha256: "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
        license: "MIT",
        kind: Kind::File,
    },
];

/// The neural speech models (`engine::tts`), downloaded only when picked, never by default.
/// Supertonic here is Supertone's multilingual Supertonic 2 (int8, sherpa-onnx export of
/// 2026-03-06; sha256 from the real download, matching GitHub's asset digest).
pub const TTS_MODELS: [Model<'static>; 1] = [Model {
    id: "supertonic",
    name: "sherpa-onnx-supertonic-tts-int8-2026-03-06",
    what: "Supertonic voice model",
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/sherpa-onnx-supertonic-tts-int8-2026-03-06.tar.bz2",
    bytes: 84_692_981,
    sha256: "8c74359f63edd5045d47747f65331f0f6dbcbc91d7e898dd756d631295fe3259",
    license: "OpenRAIL-M (Supertone weights), MIT (the archive's LICENSE, Supertone code)",
    kind: Kind::TarBz2 {
        keep: &[
            "duration_predictor.int8.onnx",
            "text_encoder.int8.onnx",
            "vector_estimator.int8.onnx",
            "vocoder.int8.onnx",
            "tts.json",
            "unicode_indexer.bin",
            "voice.bin",
        ],
    },
}];

/// One model's state in a models folder.
#[derive(Debug)]
pub struct Status {
    pub model: &'static Model<'static>,
    pub installed: bool,
    /// Bytes already in its `.part` file (resumed by the next download).
    pub partial: u64,
}

/// Every manifest model's state in `dir`.
pub fn status_in(dir: &Path) -> Vec<Status> {
    MANIFEST
        .iter()
        .map(|m| Status {
            model: m,
            installed: is_installed(dir, m),
            partial: fs::metadata(part_path(dir, m)).map(|md| md.len()).unwrap_or(0),
        })
        .collect()
}

/// The manifest models not (completely) in `dir`.
pub fn missing_in(dir: &Path) -> Vec<&'static Model<'static>> {
    MANIFEST.iter().filter(|m| !is_installed(dir, m)).collect()
}

/// The manifest models not (completely) in [`paths::models_dir`].
pub fn missing() -> Vec<&'static Model<'static>> {
    missing_in(&paths::models_dir())
}

/// Total download size of `models`.
pub fn download_bytes(models: &[&Model]) -> u64 {
    models.iter().map(|m| m.bytes).sum()
}

/// A file is in place at its download size; a folder has every kept file.
pub fn is_installed(dir: &Path, m: &Model) -> bool {
    let dest = dir.join(m.name);
    match m.kind {
        Kind::File => fs::metadata(&dest).is_ok_and(|md| md.is_file() && md.len() == m.bytes),
        Kind::TarBz2 { keep } => keep.iter().all(|k| dest.join(k).is_file()),
    }
}

/// The download's file name (the URL's last segment).
fn file_name<'a>(m: &Model<'a>) -> &'a str {
    m.url.rsplit('/').next().unwrap_or(m.name)
}

fn part_path(dir: &Path, m: &Model) -> PathBuf {
    dir.join(WORK_DIR).join(format!("{}.part", file_name(m)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Stage {
    Downloading,
    /// sha256 of the finished download.
    Checking,
    Unpacking,
    /// In place.
    Done,
}

/// One model's progress: `done` of `total` downloaded bytes.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress<'a> {
    pub id: &'a str,
    pub stage: Stage,
    pub done: u64,
    pub total: u64,
}

/// Downloading reports at most this often per file.
const REPORT_EVERY: Duration = Duration::from_millis(200);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// A stalled transfer fails after this; the next try resumes it.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const BUFFER: usize = 256 * 1024;

/// Downloads `models` into `dir`, one background-priority thread each, and returns once all
/// have finished. `on_progress` is called from those threads. A model that fails leaves its
/// `.part` for the next try to resume; the others still finish.
pub fn download(dir: &Path, models: &[&Model], on_progress: &(dyn Fn(Progress<'_>) + Sync)) -> Result<()> {
    let agent = agent(models.iter().all(|m| m.url.starts_with("https://")));
    // Empty once everything is in place; kept while a `.part` waits to be resumed.
    let _work = Work::enter(dir)?;
    let errors: Vec<String> = std::thread::scope(|s| {
        let threads: Vec<_> = models
            .iter()
            .map(|m| {
                let agent = &agent;
                s.spawn(move || {
                    background_priority();
                    fetch(agent, dir, m, on_progress)
                        .map_err(|e| format!("Couldn't get the {}: {e:#}", m.what))
                })
            })
            .collect();
        threads
            .into_iter()
            .filter_map(|t| t.join().unwrap_or_else(|_| Err("a download thread panicked".into())).err())
            .collect()
    });
    if errors.is_empty() { Ok(()) } else { Err(anyhow!(errors.join("\n"))) }
}

/// The models folders whose [`WORK_DIR`] downloads use now, each with its count of users.
static WORK_USERS: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());

/// A download's use of a models folder's [`WORK_DIR`]: made when missing; removed when empty
/// by the last user to finish, so one download never deletes the folder under another.
pub(crate) struct Work(PathBuf);

impl Work {
    pub(crate) fn enter(models_dir: &Path) -> Result<Work> {
        let dir = models_dir.join(WORK_DIR);
        let mut users = WORK_USERS.lock().unwrap_or_else(|e| e.into_inner());
        fs::create_dir_all(&dir).with_context(|| format!("creating the {WORK_DIR} folder"))?;
        match users.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, n)) => *n += 1,
            None => users.push((dir.clone(), 1)),
        }
        Ok(Work(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let mut users = WORK_USERS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = users.iter().position(|(d, _)| *d == self.0) {
            users[i].1 -= 1;
            if users[i].1 == 0 {
                users.swap_remove(i);
                let _ = fs::remove_dir(&self.0);
            }
        }
    }
}

/// The HTTP client of every model download. `https_only`: every request, redirects included,
/// must be https (a redirect to http:// fails).
pub(crate) fn agent(https_only: bool) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .https_only(https_only)
        .user_agent(concat!("rogerroger/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Lowest CPU, disk and memory priority for this thread (`THREAD_MODE_BACKGROUND_BEGIN`; it
/// ends with the thread).
pub(crate) fn background_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: GetCurrentThread returns a pseudo-handle for this thread that needs no closing.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

/// Download → sha256 → into place. A resumed download that fails the check is fetched again
/// from the start once (the kept part may be what's damaged).
fn fetch(agent: &ureq::Agent, dir: &Path, m: &Model, on_progress: &(dyn Fn(Progress<'_>) + Sync)) -> Result<()> {
    let part = part_path(dir, m);
    let report = |stage, done, _total| on_progress(Progress { id: m.id, stage, done, total: m.bytes });
    loop {
        let (resumed, _) = download_part(agent, m.url, Some(m.bytes), m.bytes, &part, &report)?;
        report(Stage::Checking, m.bytes, m.bytes);
        let sum = sha256_file(&part)?;
        if sum.eq_ignore_ascii_case(m.sha256) {
            break;
        }
        remove_part(&part)?;
        ensure!(resumed, "the download is damaged (sha256 {sum}, expected {})", m.sha256);
    }
    install(dir, m, &part, &|stage, done| report(stage, done, m.bytes))?;
    remove_file(&validator_path(&part))?;
    report(Stage::Done, m.bytes, m.bytes);
    Ok(())
}

/// Completes `part` from `url`: to `bytes` bytes when the size is known (the catalog), else to
/// the size the server gives, or until it ends the reply; never more than `cap` bytes. `report`
/// gets the bytes done and the total (0 while unknown). Returns whether bytes from before were
/// kept, and the size.
///
/// The server's validator (a strong `ETag`, else `Last-Modified`) is kept beside the part
/// ([`validator_path`]) and sent as `If-Range` when resuming, so a changed file starts again
/// (the server then replies 200). A part of unknown size without a validator isn't resumed;
/// one of known size is (the catalog checks it against a fixed sha256).
pub(crate) fn download_part(
    agent: &ureq::Agent,
    url: &str,
    bytes: Option<u64>,
    cap: u64,
    part: &Path,
    report: &dyn Fn(Stage, u64, u64),
) -> Result<(bool, u64)> {
    let part_name = part.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut have = fs::metadata(part).map(|md| md.len()).unwrap_or(0);
    if have > bytes.unwrap_or(cap) {
        remove_part(part)?;
        have = 0;
    }
    if bytes == Some(have) {
        return Ok((true, have));
    }
    let validator = if have > 0 { stored_validator(part) } else { None };
    if have > 0 && validator.is_none() && bytes.is_none() {
        remove_part(part)?;
        have = 0;
    }
    let mut request = agent.get(url);
    if have > 0 {
        request = request.set("Range", &format!("bytes={have}-"));
        if let Some(v) = &validator {
            request = request.set("If-Range", v);
        }
    }
    let response = match request.call() {
        Ok(r) => r,
        // Of unknown size, the part may already be all of it (`bytes */<size>`).
        Err(ureq::Error::Status(416, r))
            if have > 0 && bytes.is_none() && range_total(r.header("Content-Range")) == Some(have) =>
        {
            return Ok((true, have));
        }
        // The part doesn't fit the file on the server: start again.
        Err(ureq::Error::Status(416, _)) if have > 0 => {
            remove_part(part)?;
            return download_part(agent, url, bytes, cap, part, report);
        }
        Err(ureq::Error::Status(code, r)) => bail!("the server replied {code} {}", r.status_text()),
        // Kind only: a transport error's text holds the link (and a redirect's), query included.
        Err(e) if e.kind() == ureq::ErrorKind::InsecureRequestHttpsOnly => {
            bail!("the https link redirected to an http:// one; refused")
        }
        Err(e) => bail!("couldn't connect ({})", e.kind()),
    };
    let (mut file, start, total) = match response.status() {
        206 => {
            let range = response.header("Content-Range").unwrap_or("");
            ensure!(
                range.starts_with(&format!("bytes {have}-")),
                "the server resumed at the wrong place ({range:?}, asked for byte {have})"
            );
            let total = bytes.or(range_total(Some(range)));
            ensure!(
                total.is_none_or(|t| t >= have),
                "the server resumed a file of {} bytes after byte {have}",
                total.unwrap_or(0)
            );
            (OpenOptions::new().append(true).open(part)?, have, total)
        }
        // A plain reply, also to a Range request: the whole file again.
        200 => {
            let total = bytes.or_else(|| response.header("Content-Length").and_then(|l| l.trim().parse().ok()));
            store_validator(part, &response)?;
            (File::create(part).with_context(|| format!("creating {part_name}"))?, 0, total)
        }
        code => bail!("the server replied {code} {}", response.status_text()),
    };
    if let Some(t) = total {
        ensure!(t <= cap, "the download is {t} bytes, more than the {cap} allowed");
    }
    let limit = total.unwrap_or(cap);
    let shown = total.unwrap_or(0);
    let mut body = response.into_reader().take(limit.saturating_sub(start).saturating_add(1));
    let mut buf = vec![0u8; BUFFER];
    let mut done = start;
    let mut last = Instant::now();
    report(Stage::Downloading, done, shown);
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => bail!("the download stopped ({})", e.kind()),
        };
        file.write_all(&buf[..n]).with_context(|| format!("writing {part_name}"))?;
        done = done.saturating_add(n as u64);
        if last.elapsed() >= REPORT_EVERY {
            report(Stage::Downloading, done.min(limit), shown);
            last = Instant::now();
        }
    }
    file.sync_all()?;
    drop(file);
    if done > limit {
        remove_part(part)?;
        bail!("the server sent more than {limit} bytes");
    }
    if let Some(t) = total {
        ensure!(done == t, "the download stopped at {done} of {t} bytes");
    }
    report(Stage::Downloading, done, total.unwrap_or(done));
    Ok((start > 0, done))
}

/// Beside `part`: the server's validator of the file it holds (`If-Range`).
pub(crate) fn validator_path(part: &Path) -> PathBuf {
    let mut name = part.as_os_str().to_owned();
    name.push(".validator");
    PathBuf::from(name)
}

/// Deletes `part` and its validator.
pub(crate) fn remove_part(part: &Path) -> Result<()> {
    remove_file(part)?;
    remove_file(&validator_path(part))
}

/// A validator fit for a header: printable ASCII, at most 256 bytes.
fn header_safe(v: &str) -> bool {
    !v.is_empty() && v.len() <= 256 && v.bytes().all(|b| (0x20..0x7f).contains(&b))
}

fn stored_validator(part: &Path) -> Option<String> {
    let v = fs::read_to_string(validator_path(part)).ok()?;
    header_safe(&v).then_some(v)
}

/// Keeps the reply's strong `ETag`, else its `Last-Modified`, beside `part`; none: drops the
/// old one.
fn store_validator(part: &Path, response: &ureq::Response) -> Result<()> {
    let v = response
        .header("ETag")
        .map(str::trim)
        .filter(|e| !e.starts_with("W/"))
        .or_else(|| response.header("Last-Modified").map(str::trim))
        .filter(|v| header_safe(v));
    let path = validator_path(part);
    match v {
        Some(v) => fs::write(&path, v).context("writing the download's validator"),
        None => remove_file(&path),
    }
}

/// The size in a `Content-Range` header (`bytes 0-9/10`, `bytes */10`).
fn range_total(range: Option<&str>) -> Option<u64> {
    range?.rsplit_once('/')?.1.trim().parse().ok()
}

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; BUFFER];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Moves a checked download into `dir`, replacing an incomplete copy.
fn install(dir: &Path, m: &Model, part: &Path, report: &dyn Fn(Stage, u64)) -> Result<()> {
    let dest = dir.join(m.name);
    match m.kind {
        Kind::File => {
            util::rename_retrying(part, &dest).with_context(|| format!("moving it to {}", dest.display()))
        }
        Kind::TarBz2 { keep } => {
            report(Stage::Unpacking, m.bytes);
            let tmp = dir.join(WORK_DIR).join(format!("{}.unpack", m.name));
            if tmp.exists() {
                fs::remove_dir_all(&tmp).with_context(|| format!("clearing {}", tmp.display()))?;
            }
            let folder = tmp.join(m.name);
            fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
            let unpacked = unpack(part, m.name, keep, &folder);
            if let Err(e) = unpacked {
                let _ = fs::remove_dir_all(&tmp);
                return Err(e);
            }
            if dest.exists() {
                fs::remove_dir_all(&dest).with_context(|| format!("removing the incomplete {}", dest.display()))?;
            }
            util::rename_retrying(&folder, &dest).with_context(|| format!("moving it to {}", dest.display()))?;
            let _ = fs::remove_dir_all(&tmp);
            remove_part(part)
        }
    }
}

/// Writes the `keep` files under the archive's `root` folder into `out`; fails if one is missing.
fn unpack(archive: &Path, root: &str, keep: &[&str], out: &Path) -> Result<()> {
    let file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let mut tar = tar::Archive::new(bzip2::read::MultiBzDecoder::new(BufReader::new(file)));
    let mut found = vec![false; keep.len()];
    for entry in tar.entries().context("reading the archive")? {
        let mut entry = entry.context("reading the archive")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().context("reading the archive")?.into_owned();
        let Ok(inner) = path.strip_prefix(root) else { continue };
        // Compared as paths, so the destination is always one of `keep`, never the archive's.
        let Some(i) = keep.iter().position(|k| inner == Path::new(k)) else { continue };
        let target = out.join(keep[i]);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = File::create(&target).with_context(|| format!("creating {}", target.display()))?;
        io::copy(&mut entry, &mut f).with_context(|| format!("unpacking {}", keep[i]))?;
        found[i] = true;
        if found.iter().all(|&f| f) {
            return Ok(());
        }
    }
    let lacking: Vec<&str> = keep.iter().zip(&found).filter(|(_, f)| !**f).map(|(k, _)| *k).collect();
    bail!("the archive has no {root}/{}", lacking.join(", "))
}

pub(crate) fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    fn temp_dir(name: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "roger-models-test-{}-{name}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A one-file HTTP server on 127.0.0.1 that records each request's `Range` header and
    /// counts the body bytes it sent. `ranges` false: every reply is a plain 200.
    struct Server {
        url: String,
        ranges_seen: Arc<Mutex<Vec<Option<String>>>>,
        sent: Arc<AtomicU64>,
    }

    fn serve(body: Vec<u8>, ranges: bool, file: &str) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/{file}", listener.local_addr().unwrap());
        let ranges_seen = Arc::new(Mutex::new(Vec::new()));
        let sent = Arc::new(AtomicU64::new(0));
        let (seen, count) = (ranges_seen.clone(), sent.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("range")
                    {
                        range = Some(v.trim().to_string());
                    }
                }
                seen.lock().unwrap().push(range.clone());
                let start = range
                    .filter(|_| ranges)
                    .and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse::<usize>().ok());
                let len = body.len();
                let (head, slice) = match start {
                    Some(s) if s >= len => (
                        format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n"),
                        &body[..0],
                    ),
                    Some(s) => (
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{}/{len}\r\nContent-Length: {}\r\n",
                            len - 1,
                            len - s
                        ),
                        &body[s..],
                    ),
                    None => (format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n"), &body[..]),
                };
                let _ = stream.write_all(format!("{head}Connection: close\r\n\r\n").as_bytes());
                let _ = stream.write_all(slice);
                count.fetch_add(slice.len() as u64, Ordering::SeqCst);
            }
        });
        Server { url, ranges_seen, sent }
    }

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    /// Bytes that don't repeat in a way a test could get right by accident.
    fn content(len: usize) -> Vec<u8> {
        let mut x: u32 = 0x1234_5678;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    fn file_model<'a>(server: &'a Server, bytes: usize, sha256: &'a str) -> Model<'a> {
        Model {
            id: "test",
            name: "model.onnx",
            what: "test model",
            url: &server.url,
            bytes: bytes as u64,
            sha256,
            license: "test",
            kind: Kind::File,
        }
    }

    fn quiet(_: Progress) {}

    #[test]
    fn a_partial_download_resumes_with_range() {
        let dir = temp_dir("resume");
        let body = content(300_000);
        let server = serve(body.clone(), true, "model.onnx");
        let sum = sha(&body);
        let m = &file_model(&server, body.len(), &sum);
        fs::create_dir_all(dir.join(WORK_DIR)).unwrap();
        fs::write(part_path(&dir, m), &body[..100_000]).unwrap();
        let last = Mutex::new(None);
        download(&dir, &[m], &|p| *last.lock().unwrap() = Some((p.stage, p.done, p.total))).unwrap();
        assert_eq!(fs::read(dir.join("model.onnx")).unwrap(), body);
        assert_eq!(*server.ranges_seen.lock().unwrap(), [Some("bytes=100000-".to_string())]);
        assert_eq!(server.sent.load(Ordering::SeqCst), 200_000);
        assert_eq!(*last.lock().unwrap(), Some((Stage::Done, 300_000, 300_000)));
        assert!(!dir.join(WORK_DIR).exists());
        assert!(missing_in(&dir).iter().all(|m| m.name != "model.onnx"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_200_reply_to_a_range_request_starts_the_file_again() {
        let dir = temp_dir("restart");
        let body = content(300_000);
        let server = serve(body.clone(), false, "model.onnx");
        let sum = sha(&body);
        let m = &file_model(&server, body.len(), &sum);
        fs::create_dir_all(dir.join(WORK_DIR)).unwrap();
        // Bytes that would corrupt the file if the 200 body were appended to them.
        fs::write(part_path(&dir, m), vec![0xAA; 100_000]).unwrap();
        download(&dir, &[m], &quiet).unwrap();
        assert_eq!(fs::read(dir.join("model.onnx")).unwrap(), body);
        assert_eq!(*server.ranges_seen.lock().unwrap(), [Some("bytes=100000-".to_string())]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bad_checksum_installs_nothing_and_drops_the_part() {
        let dir = temp_dir("badsum");
        let body = content(50_000);
        let server = serve(body.clone(), true, "model.onnx");
        let sum = sha(b"something else");
        let m = &file_model(&server, body.len(), &sum);
        let err = download(&dir, &[m], &quiet).unwrap_err().to_string();
        assert!(err.contains("damaged"), "{err}");
        assert!(!dir.join("model.onnx").exists());
        assert!(!part_path(&dir, m).exists());
        // Fetched once: a fresh download that fails the check isn't retried.
        assert_eq!(server.ranges_seen.lock().unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_resumed_download_is_fetched_again_from_the_start() {
        let dir = temp_dir("refetch");
        let body = content(200_000);
        let server = serve(body.clone(), true, "model.onnx");
        let sum = sha(&body);
        let m = &file_model(&server, body.len(), &sum);
        fs::create_dir_all(dir.join(WORK_DIR)).unwrap();
        fs::write(part_path(&dir, m), vec![0x55; 80_000]).unwrap();
        download(&dir, &[m], &quiet).unwrap();
        assert_eq!(fs::read(dir.join("model.onnx")).unwrap(), body);
        assert_eq!(*server.ranges_seen.lock().unwrap(), [Some("bytes=80000-".to_string()), None]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_complete_part_is_checked_without_downloading() {
        let dir = temp_dir("complete");
        let body = content(10_000);
        let server = serve(body.clone(), true, "model.onnx");
        let sum = sha(&body);
        let m = &file_model(&server, body.len(), &sum);
        fs::create_dir_all(dir.join(WORK_DIR)).unwrap();
        fs::write(part_path(&dir, m), &body).unwrap();
        download(&dir, &[m], &quiet).unwrap();
        assert_eq!(fs::read(dir.join("model.onnx")).unwrap(), body);
        assert!(server.ranges_seen.lock().unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A `.tar.bz2` with `files` under `root/`.
    fn tar_bz2(root: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast()));
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, format!("{root}/{path}"), *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn archive_model<'a>(server: &'a Server, bytes: usize, sha256: &'a str, keep: &'a [&'a str]) -> Model<'a> {
        Model {
            id: "test",
            name: "test-model",
            what: "test model",
            url: &server.url,
            bytes: bytes as u64,
            sha256,
            license: "test",
            kind: Kind::TarBz2 { keep },
        }
    }

    #[test]
    fn an_archive_is_unpacked_to_only_the_kept_files() {
        let dir = temp_dir("unpack");
        let encoder = content(40_000);
        let body = tar_bz2(
            "test-model",
            &[
                ("encoder.int8.onnx", &encoder),
                ("encoder.onnx", b"fp32 encoder"),
                ("README.md", b"readme"),
                ("test_wavs/0.wav", b"wav"),
                ("tokens.txt", b"a 0\nb 1\n"),
            ],
        );
        let server = serve(body.clone(), true, "test-model.tar.bz2");
        let sum = sha(&body);
        let m = &archive_model(&server, body.len(), &sum, &["encoder.int8.onnx", "tokens.txt"]);
        // An incomplete earlier copy is replaced.
        fs::create_dir_all(dir.join("test-model")).unwrap();
        fs::write(dir.join("test-model/tokens.txt"), "old").unwrap();
        assert!(!is_installed(&dir, m));
        let stages = Mutex::new(Vec::new());
        download(&dir, &[m], &|p| stages.lock().unwrap().push(p.stage)).unwrap();
        let mut names: Vec<_> = fs::read_dir(dir.join("test-model"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["encoder.int8.onnx", "tokens.txt"]);
        assert_eq!(fs::read(dir.join("test-model/encoder.int8.onnx")).unwrap(), encoder);
        assert_eq!(fs::read(dir.join("test-model/tokens.txt")).unwrap(), b"a 0\nb 1\n");
        assert!(is_installed(&dir, m));
        // The `.part` and the unpack folder are gone.
        assert!(!dir.join(WORK_DIR).exists());
        let stages = stages.into_inner().unwrap();
        for s in [Stage::Downloading, Stage::Checking, Stage::Unpacking, Stage::Done] {
            assert!(stages.contains(&s), "{s:?} not reported: {stages:?}");
        }
        assert_eq!(stages.last(), Some(&Stage::Done));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_archive_without_a_kept_file_installs_nothing() {
        let dir = temp_dir("lacking");
        let body = tar_bz2("test-model", &[("tokens.txt", b"a 0\n"), ("other/encoder.int8.onnx", b"x")]);
        let server = serve(body.clone(), true, "test-model.tar.bz2");
        let sum = sha(&body);
        let m = &archive_model(&server, body.len(), &sum, &["encoder.int8.onnx", "tokens.txt"]);
        let err = format!("{:#}", download(&dir, &[m], &quiet).unwrap_err());
        assert!(err.contains("test-model/encoder.int8.onnx"), "{err}");
        assert!(!dir.join("test-model").exists());
        // The checked download stays, so a retry doesn't fetch it again.
        assert!(part_path(&dir, m).exists());
        assert!(!dir.join(WORK_DIR).join("test-model.unpack").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_failing_model_does_not_stop_the_others() {
        let dir = temp_dir("partial");
        let good = content(20_000);
        let good_server = serve(good.clone(), true, "good.onnx");
        let bad_server = serve(content(20_000), true, "bad.onnx");
        let (good_sum, bad_sum) = (sha(&good), sha(b"x"));
        let ok = &file_model(&good_server, good.len(), &good_sum);
        let bad = &Model { name: "bad.onnx", what: "bad model", ..file_model(&bad_server, good.len(), &bad_sum) };
        let err = download(&dir, &[ok, bad], &quiet).unwrap_err().to_string();
        assert!(err.starts_with("Couldn't get the bad model"), "{err}");
        assert_eq!(fs::read(dir.join("model.onnx")).unwrap(), good);
        assert!(!dir.join("bad.onnx").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifest_matches_the_engine_folders() {
        let names: Vec<_> = MANIFEST.iter().map(|m| m.name).collect();
        assert_eq!(names, [paths::ASR_MODEL, paths::KWS_MODEL, paths::KWS_MODEL_GIGASPEECH, paths::VAD_MODEL]);
        for m in &MANIFEST {
            assert_eq!(m.sha256.len(), 64, "{}", m.id);
            assert!(m.sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{}", m.id);
            assert!(m.url.starts_with("https://github.com/k2-fsa/sherpa-onnx/releases/download/"), "{}", m.id);
            match m.kind {
                Kind::File => assert_eq!(file_name(m), m.name),
                Kind::TarBz2 { .. } => assert_eq!(file_name(m), format!("{}.tar.bz2", m.name)),
            }
        }
        let mut ids: Vec<_> = MANIFEST.iter().map(|m| m.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), MANIFEST.len());
    }

    #[test]
    fn status_reports_installed_missing_and_partial() {
        let dir = temp_dir("status");
        let vad = &MANIFEST[3];
        // Wrong size: not installed.
        fs::write(dir.join(vad.name), b"short").unwrap();
        fs::create_dir_all(dir.join(WORK_DIR)).unwrap();
        fs::write(part_path(&dir, &MANIFEST[0]), vec![0; 1234]).unwrap();
        let st = status_in(&dir);
        assert!(st.iter().all(|s| !s.installed));
        assert_eq!(st[0].partial, 1234);
        assert_eq!(missing_in(&dir).len(), 4);
        assert_eq!(download_bytes(&missing_in(&dir)), MANIFEST.iter().map(|m| m.bytes).sum::<u64>());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A server on 127.0.0.1 that answers every request with `head` (status line and headers)
    /// and then `body_len` zero bytes; counts the requests.
    fn serve_raw(head: &'static str, body_len: usize) -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/m.tar?token=secret", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicU64::new(0));
        let count = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                count.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(format!("{head}\r\nConnection: close\r\n\r\n").as_bytes());
                let _ = stream.write_all(&vec![0u8; body_len]);
            }
        });
        (url, requests)
    }

    #[test]
    fn a_resume_whose_total_is_below_the_part_is_refused() {
        let dir = temp_dir("underflow");
        let (url, _) = serve_raw("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1000-1999/500", 100_000);
        let part = dir.join("m.part");
        fs::write(&part, vec![1u8; 1000]).unwrap();
        fs::write(validator_path(&part), "\"v1\"").unwrap();
        let e = format!("{:#}", download_part(&agent(false), &url, None, 10_000, &part, &|_, _, _| {}).unwrap_err());
        assert!(e.contains("after byte 1000"), "{e}");
        assert_eq!(fs::metadata(&part).unwrap().len(), 1000);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_https_only_agent_refuses_http_and_errors_hold_no_link() {
        let dir = temp_dir("https-only");
        let (url, requests) = serve_raw("HTTP/1.1 200 OK\r\nContent-Length: 10", 10);
        let part = dir.join("m.part");
        // ureq checks every hop (redirects too) against https_only before connecting.
        let e = format!("{:#}", download_part(&agent(true), &url, None, 10_000, &part, &|_, _, _| {}).unwrap_err());
        assert!(e.contains("http://") && !e.contains("secret"), "{e}");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert!(!part.exists());
        // A transport error names its kind, not the link.
        let e = format!(
            "{:#}",
            download_part(&agent(false), "http://127.0.0.1:1/m.tar?token=secret", None, 10, &part, &|_, _, _| {})
                .unwrap_err()
        );
        assert!(e.starts_with("couldn't connect") && !e.contains("secret") && !e.contains("127.0.0.1"), "{e}");
        fs::remove_dir_all(&dir).unwrap();
    }
}

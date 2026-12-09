//! Speech models behind an HTTP API: any OpenAI-compatible server (OpenAI, Groq, LocalAI,
//! Kokoro-FastAPI, speaches, faster-whisper-server, vLLM …) and ElevenLabs, for speech output
//! (text → audio), speech-to-text (audio → text) and their model and voice lists.
//!
//! The key (from [`crate::secrets`]) goes into one request header and nowhere else: an error
//! names the provider, the HTTP status and the server's own message (with the key blanked out
//! should a server echo it), never the key or the request body. A key only travels over https,
//! or plain http to this PC. No retries, no redirects (a redirect could carry the key to
//! another host).
//!
//! Every call runs on a worker thread and the caller waits at most its timeout plus the connect
//! timeout, so a hung DNS lookup or a stuck upload can't hold up the caller (the Parakeet and
//! Windows-voice fallbacks depend on that).

use std::fmt;
use std::io::{self, Read};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::{Host, Url};

use crate::secrets::Secret;
use crate::wav;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const TIMEOUTS: Timeouts = Timeouts {
    connect: CONNECT_TIMEOUT,
    tts: Duration::from_secs(15),
    stt: Duration::from_secs(10),
    list: Duration::from_secs(10),
};
/// Rate of raw PCM replies (`response_format: "pcm"`, `output_format=pcm_24000`).
const PCM_RATE: u32 = 24_000;
/// Rate of the audio [`transcribe`] sends.
const STT_RATE: u32 = 16_000;
/// Sample rates a WAV reply may have.
const WAV_RATES: RangeInclusive<u32> = 8_000..=192_000;
/// Biggest audio reply read: one sentence (about 5.8 minutes of 24 kHz 16-bit mono).
const MAX_AUDIO_BYTES: u64 = 16 << 20;
/// Biggest JSON reply read (transcripts, model and voice lists).
const MAX_JSON_BYTES: u64 = 2 << 20;
/// Biggest error body read.
const MAX_ERROR_BYTES: u64 = 64 << 10;
/// Longest model or voice list kept (the first ones).
const MAX_LIST_ITEMS: usize = 2000;
/// Longest server error message kept.
const MAX_MESSAGE_CHARS: usize = 300;
/// Requests of one kind (speech, speech-to-text, lists) waiting at once, counting ones whose
/// caller already gave up. A worker ends within its deadline plus the DNS lookup (speech-to-text
/// never reuses a connection, see [`FRESH_AGENT`]), so this only bites when a lookup hangs.
const MAX_WORKERS: usize = 4;

static TTS_WORKERS: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);
static STT_WORKERS: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);
static LIST_WORKERS: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);

/// OpenAI's documented built-in voices (Create speech, 2026-11), offered when the base URL is
/// api.openai.com. Other OpenAI-compatible servers name their voices freely: no list.
const OPENAI_VOICES: [&str; 13] = [
    "alloy", "ash", "ballad", "coral", "echo", "fable", "nova", "onyx", "sage", "shimmer", "verse",
    "marin", "cedar",
];

/// Which API a model speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// Any OpenAI-compatible server: `/audio/speech`, `/audio/transcriptions`, `/models`.
    #[serde(rename = "openai")]
    OpenAi,
    /// ElevenLabs: `/v1/text-to-speech/{voice}`, `/v1/speech-to-text`, `/v1/models`, `/v1/voices`.
    #[serde(rename = "elevenlabs")]
    ElevenLabs,
}

impl Kind {
    pub fn default_base_url(self) -> &'static str {
        match self {
            Kind::OpenAi => "https://api.openai.com/v1",
            Kind::ElevenLabs => "https://api.elevenlabs.io",
        }
    }

    /// The provider name before a base URL is known.
    fn name(self) -> &'static str {
        match self {
            Kind::OpenAi => "OpenAI-compatible server",
            Kind::ElevenLabs => "ElevenLabs",
        }
    }
}

/// One API endpoint: its kind and checked base URL (OpenAI-compatible bases end in the version,
/// e.g. `/v1`; the ElevenLabs base doesn't: its paths carry `/v1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Api {
    kind: Kind,
    base: Url,
}

impl Api {
    /// `base_url` `None` or blank: the kind's default. Only http(s) URLs with a host and without
    /// a user name, password, query, fragment or backslash; trailing slashes are dropped.
    pub fn new(kind: Kind, base_url: Option<&str>) -> Result<Self> {
        let invalid = |message: String| ApiError::Invalid {
            provider: kind.name().to_string(),
            message,
        };
        let raw = base_url
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(kind.default_base_url());
        if raw.contains('\\') {
            return Err(invalid("the base URL has a backslash".to_string()));
        }
        // url's messages describe the problem, not the text.
        let base = Url::parse(raw.trim_end_matches('/'))
            .map_err(|e| invalid(format!("the base URL isn't a URL ({e})")))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(invalid(
                "the base URL must start with http:// or https://".to_string(),
            ));
        }
        if base.host_str().is_none_or(str::is_empty) {
            return Err(invalid("the base URL has no host".to_string()));
        }
        if !base.username().is_empty() || base.password().is_some() {
            return Err(invalid(
                "the base URL can't hold a user name or password".to_string(),
            ));
        }
        if base.query().is_some() || base.fragment().is_some() {
            return Err(invalid("the base URL can't have a ? or # part".to_string()));
        }
        Ok(Self { kind, base })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The base URL, without a trailing slash.
    pub fn base_url(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    /// Where requests go, as errors and the privacy question name it: "OpenAI" only for
    /// api.openai.com, "ElevenLabs" only for api.elevenlabs.io, else the host (and the port
    /// when it isn't the scheme's default), whatever the kind (e.g. "api.groq.com",
    /// "127.0.0.1:8880").
    pub fn provider(&self) -> String {
        let host = self.base.host_str().unwrap_or_default();
        match (host, self.base.port()) {
            ("api.openai.com", None) => "OpenAI".to_string(),
            ("api.elevenlabs.io", None) => "ElevenLabs".to_string(),
            (host, Some(port)) => format!("{host}:{port}"),
            (host, None) => host.to_string(),
        }
    }

    fn is_openai(&self) -> bool {
        self.base.host_str() == Some("api.openai.com")
    }

    /// Whether the server is this PC: localhost, 127.x.x.x or ::1.
    fn is_loopback(&self) -> bool {
        match self.base.host() {
            Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => {
                ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
            None => false,
        }
    }
}

/// Mono audio from a TTS request.
#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub samples: Vec<f32>,
    pub rate: u32,
}

/// A voice an API offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Voice {
    pub id: String,
    pub name: String,
}

/// Why a request failed. The text never holds the key or the request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Refused before sending: bad base URL, empty text, a key with characters keys don't
    /// have, a key over plain http to another computer.
    Invalid { provider: String, message: String },
    /// Couldn't connect, the connection broke, or too many earlier requests are still stuck.
    Network { provider: String, message: String },
    /// No complete answer within the timeout.
    Timeout { provider: String, secs: u64 },
    /// The server answered with an error (or a redirect, which isn't followed).
    Status {
        provider: String,
        status: u16,
        message: String,
    },
    /// The server answered 2xx with something unusable (bad JSON, MP3 instead of PCM …).
    BadReply { provider: String, message: String },
}

impl ApiError {
    /// The HTTP status of a [`ApiError::Status`] (401: the key is wrong; 429: rate limit or quota).
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Status { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Invalid { provider, message } => write!(f, "{provider}: {message}"),
            ApiError::Network { provider, message } => {
                write!(f, "{provider}: couldn't connect: {message}")
            }
            ApiError::Timeout { provider, secs } => {
                write!(f, "{provider}: no answer within {secs} s")
            }
            ApiError::Status {
                provider,
                status,
                message,
            } => write!(f, "{provider}: HTTP {status}: {message}"),
            ApiError::BadReply { provider, message } => {
                write!(f, "{provider}: unusable reply: {message}")
            }
        }
    }
}

impl std::error::Error for ApiError {}

pub type Result<T, E = ApiError> = std::result::Result<T, E>;

/// Connect timeout and per-request deadlines (connect + send + the whole reply). Tests shorten
/// them.
#[derive(Debug, Clone, Copy)]
struct Timeouts {
    connect: Duration,
    tts: Duration,
    stt: Duration,
    list: Duration,
}

/// Speech and lists: one pooled agent, so the next sentence reuses the TLS connection. Their
/// bodies are small (they fit in the socket buffer), so a reused connection, which ureq writes
/// without a timeout, can't block on sending; reading is held to the deadline.
static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| agent(true));

/// Speech-to-text: a new connection per request. A recording is hundreds of KB, and only a new
/// connection gets a write timeout in ureq 2, so a stuck server can't keep the worker forever.
static FRESH_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| agent(false));

fn agent(pooled: bool) -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .redirects(0)
        .user_agent(concat!("rogerroger/", env!("CARGO_PKG_VERSION")));
    if !pooled {
        b = b.max_idle_connections(0).max_idle_connections_per_host(0);
    }
    b.build()
}

/// Speaks `text` with `model` and `voice`; `speed` 1.0 is normal (OpenAI takes 0.25–4,
/// ElevenLabs 0.7–1.2; clamped). OpenAI-compatible: POST `{base}/audio/speech`, raw 24 kHz
/// 16-bit PCM (a WAV reply from a server that ignores `pcm` works too). ElevenLabs: POST
/// `{base}/v1/text-to-speech/{voice}?output_format=pcm_24000` (`model` may be empty: its default).
pub fn speak(
    api: &Api,
    key: Option<&Secret>,
    model: &str,
    voice: &str,
    text: &str,
    speed: f32,
) -> Result<Audio> {
    speak_with(&TIMEOUTS, &TTS_WORKERS, api, key, model, voice, text, speed)
}

/// Transcribes 16 kHz mono audio. `prompt` biases the words (hotwords, names); OpenAI-compatible
/// servers only (ElevenLabs has no prompt). OpenAI-compatible: multipart POST
/// `{base}/audio/transcriptions`; ElevenLabs: multipart POST `{base}/v1/speech-to-text`.
pub fn transcribe(
    api: &Api,
    key: Option<&Secret>,
    model: &str,
    wav_16k_mono: &[f32],
    prompt: &str,
) -> Result<String> {
    transcribe_with(
        &TIMEOUTS,
        &STT_WORKERS,
        api,
        key,
        model,
        wav_16k_mono,
        prompt,
    )
}

/// The model ids the API lists (the first 2000). OpenAI-compatible: GET `{base}/models`;
/// ElevenLabs: GET `{base}/v1/models` (its TTS models; its STT models, e.g. `scribe_v1`, aren't
/// listed there).
pub fn models(api: &Api, key: Option<&Secret>) -> Result<Vec<String>> {
    models_with(&TIMEOUTS, &LIST_WORKERS, api, key)
}

/// The voices to choose from (the first 2000). ElevenLabs: GET `{base}/v1/voices`. OpenAI: its
/// documented built-in voices (no request) when the base is api.openai.com; any other
/// OpenAI-compatible server: empty (type the voice name).
pub fn voices(api: &Api, key: Option<&Secret>) -> Result<Vec<Voice>> {
    voices_with(&TIMEOUTS, &LIST_WORKERS, api, key)
}

#[allow(clippy::too_many_arguments)]
fn speak_with(
    t: &Timeouts,
    workers: &Arc<AtomicUsize>,
    api: &Api,
    key: Option<&Secret>,
    model: &str,
    voice: &str,
    text: &str,
    speed: f32,
) -> Result<Audio> {
    let c = Call::new(api, key, t, t.tts, &AGENT)?;
    if text.trim().is_empty() {
        return Err(c.invalid("no text to speak"));
    }
    let voice_trimmed = voice.trim();
    if voice_trimmed.is_empty() {
        return Err(c.invalid("no voice set"));
    }
    // Two decimals as f64, so 1.1 goes out as 1.1 (not f32's 1.100000023841858).
    let speed = if speed.is_finite() {
        (f64::from(speed) * 100.0).round() / 100.0
    } else {
        1.0
    };
    let (path, body) = match api.kind {
        Kind::OpenAi => {
            if model.trim().is_empty() {
                return Err(c.invalid("no model set"));
            }
            let body = json!({
                "model": model,
                "voice": voice,
                "input": text,
                "speed": speed.clamp(0.25, 4.0),
                "response_format": "pcm",
            });
            ("/audio/speech".to_string(), body)
        }
        Kind::ElevenLabs => {
            // "." and ".." would be read as path steps even percent-encoded.
            if matches!(voice_trimmed, "." | "..") {
                return Err(c.invalid("that isn't a voice id"));
            }
            let mut body = json!({ "text": text });
            if !model.trim().is_empty() {
                body["model_id"] = model.into();
            }
            if speed != 1.0 {
                body["voice_settings"] = json!({ "speed": speed.clamp(0.7, 1.2) });
            }
            let path = format!(
                "/v1/text-to-speech/{}?output_format=pcm_{PCM_RATE}",
                path_segment(voice)
            );
            (path, body)
        }
    };
    let body = body.to_string().into_bytes();
    c.run(workers, move |c| {
        let resp = c.send("POST", &path, Some(("application/json", &body)))?;
        let json_reply = resp.content_type().contains("json");
        let bytes = c.read_body(resp, MAX_AUDIO_BYTES, "audio")?;
        if json_reply {
            let msg = server_message(&bytes, c.key.as_ref()).unwrap_or_default();
            return Err(c.bad_reply(format!("JSON instead of audio: {msg}")));
        }
        decode_audio(&bytes).map_err(|m| c.bad_reply(m))
    })
}

/// Raw 24 kHz s16le, or a 16-bit PCM WAV (8–192 kHz; channels mixed down).
fn decode_audio(bytes: &[u8]) -> Result<Audio, String> {
    if bytes.starts_with(b"RIFF") {
        let pcm = wav::parse_pcm16(bytes).map_err(|e| format!("bad WAV: {e:#}"))?;
        if !WAV_RATES.contains(&pcm.sample_rate) {
            return Err(format!(
                "WAV at {} Hz (8000–192000 Hz work)",
                pcm.sample_rate
            ));
        }
        let ch = usize::from(pcm.channels);
        let samples = pcm
            .samples
            .chunks_exact(ch)
            .map(|frame| frame.iter().map(|&s| f32::from(s) / 32768.0).sum::<f32>() / ch as f32)
            .collect();
        return Ok(Audio {
            samples,
            rate: pcm.sample_rate,
        });
    }
    if bytes.starts_with(b"ID3")
        || bytes.starts_with(&[0xff, 0xfb])
        || bytes.starts_with(&[0xff, 0xf3])
    {
        return Err("MP3 instead of PCM or WAV".to_string());
    }
    if bytes.starts_with(b"OggS") || bytes.starts_with(b"fLaC") {
        return Err("Ogg/FLAC instead of PCM or WAV".to_string());
    }
    if bytes.len() < 2 {
        return Err("no audio".to_string());
    }
    let samples = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
        .collect();
    Ok(Audio {
        samples,
        rate: PCM_RATE,
    })
}

fn transcribe_with(
    t: &Timeouts,
    workers: &Arc<AtomicUsize>,
    api: &Api,
    key: Option<&Secret>,
    model: &str,
    wav_16k_mono: &[f32],
    prompt: &str,
) -> Result<String> {
    let c = Call::new(api, key, t, t.stt, &FRESH_AGENT)?;
    if wav_16k_mono.is_empty() {
        return Err(c.invalid("no audio to transcribe"));
    }
    if model.trim().is_empty() {
        return Err(c.invalid("no model set"));
    }
    let wav = wav_bytes(wav_16k_mono).ok_or_else(|| c.invalid("the audio is too long"))?;
    let (path, fields): (&str, Vec<(&str, &str)>) = match api.kind {
        Kind::OpenAi => {
            let mut fields = vec![("model", model)];
            if !prompt.trim().is_empty() {
                fields.push(("prompt", prompt));
            }
            fields.push(("response_format", "json"));
            ("/audio/transcriptions", fields)
        }
        Kind::ElevenLabs => ("/v1/speech-to-text", vec![("model_id", model)]),
    };
    let (boundary, body) = multipart(&fields, &wav);
    let content_type = format!("multipart/form-data; boundary={boundary}");
    c.run(workers, move |c| {
        let resp = c.send("POST", path, Some((&content_type, &body)))?;
        #[derive(Deserialize)]
        struct Reply {
            text: String,
        }
        let reply: Reply = c.read_json(resp)?;
        Ok(reply.text.trim().to_string())
    })
}

/// A whole 16 kHz mono 16-bit WAV file in memory.
fn wav_bytes(samples: &[f32]) -> Option<Vec<u8>> {
    let data_bytes = u32::try_from(samples.len().checked_mul(2)?).ok()?;
    data_bytes.checked_add(36)?;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(&wav::header(STT_RATE, data_bytes));
    for &s in samples {
        out.extend_from_slice(&wav::f32_to_i16(s).to_le_bytes());
    }
    Some(out)
}

/// multipart/form-data: the text `fields` in order, then `file` = audio.wav. Returns the
/// boundary (one that appears nowhere in the parts) and the body.
fn multipart(fields: &[(&str, &str)], wav: &[u8]) -> (String, Vec<u8>) {
    let boundary = (0u32..)
        .map(boundary_candidate)
        .find(|b| {
            let b = b.as_bytes();
            !fields.iter().any(|(_, v)| contains(v.as_bytes(), b)) && !contains(wav, b)
        })
        .expect("a boundary that isn't in the body");
    let mut body = Vec::with_capacity(wav.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

fn boundary_candidate(attempt: u32) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let digest = Sha256::new()
        .chain_update(nanos.to_le_bytes())
        .chain_update(std::process::id().to_le_bytes())
        .chain_update(attempt.to_le_bytes())
        .finalize();
    let hex: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
    format!("rogerroger-{hex}")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn models_with(
    t: &Timeouts,
    workers: &Arc<AtomicUsize>,
    api: &Api,
    key: Option<&Secret>,
) -> Result<Vec<String>> {
    let c = Call::new(api, key, t, t.list, &AGENT)?;
    match api.kind {
        Kind::OpenAi => c.run(workers, |c| {
            #[derive(Deserialize)]
            struct Model {
                id: String,
            }
            #[derive(Deserialize)]
            struct Reply {
                data: Vec<Model>,
            }
            let reply: Reply = c.read_json(c.send("GET", "/models", None)?)?;
            Ok(reply
                .data
                .into_iter()
                .take(MAX_LIST_ITEMS)
                .map(|m| m.id)
                .collect())
        }),
        Kind::ElevenLabs => c.run(workers, |c| {
            #[derive(Deserialize)]
            struct Model {
                model_id: String,
            }
            let reply: Vec<Model> = c.read_json(c.send("GET", "/v1/models", None)?)?;
            Ok(reply
                .into_iter()
                .take(MAX_LIST_ITEMS)
                .map(|m| m.model_id)
                .collect())
        }),
    }
}

fn voices_with(
    t: &Timeouts,
    workers: &Arc<AtomicUsize>,
    api: &Api,
    key: Option<&Secret>,
) -> Result<Vec<Voice>> {
    match api.kind {
        Kind::OpenAi if api.is_openai() => Ok(OPENAI_VOICES
            .iter()
            .map(|id| Voice {
                id: id.to_string(),
                name: capitalized(id),
            })
            .collect()),
        Kind::OpenAi => Ok(Vec::new()),
        Kind::ElevenLabs => {
            let c = Call::new(api, key, t, t.list, &AGENT)?;
            c.run(workers, |c| {
                #[derive(Deserialize)]
                struct V {
                    voice_id: String,
                    name: String,
                }
                #[derive(Deserialize)]
                struct Reply {
                    voices: Vec<V>,
                }
                let reply: Reply = c.read_json(c.send("GET", "/v1/voices", None)?)?;
                Ok(reply
                    .voices
                    .into_iter()
                    .take(MAX_LIST_ITEMS)
                    .map(|v| Voice {
                        id: v.voice_id,
                        name: v.name,
                    })
                    .collect())
            })
        }
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Percent-encodes a URL path segment (everything but RFC 3986 unreserved characters).
fn path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One request to one API, owned so a worker thread can run it: the endpoint, provider name
/// for errors, the checked key (its own [`Secret`] copy, zeroed when the worker ends), the
/// deadline and the agent.
struct Call {
    api: Api,
    provider: String,
    key: Option<Secret>,
    timeout: Duration,
    connect: Duration,
    agent: &'static ureq::Agent,
}

/// Gives a worker slot back when the worker ends (also on a panic).
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Call {
    fn new(
        api: &Api,
        key: Option<&Secret>,
        t: &Timeouts,
        timeout: Duration,
        agent: &'static LazyLock<ureq::Agent>,
    ) -> Result<Self> {
        let mut c = Self {
            api: api.clone(),
            provider: api.provider(),
            key: None,
            timeout,
            connect: t.connect,
            agent,
        };
        if let Some(k) = key {
            let k = k.expose().trim();
            if k.is_empty() {
                return Err(c.invalid("the key is empty"));
            }
            // A header with other characters would be refused by the HTTP library with the
            // whole header line (the key) in its error text: refuse it here, without it.
            if !k.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(c.invalid(
                    "the key has characters an API key can't have (spaces, line breaks, non-ASCII)",
                ));
            }
            if api.base.scheme() == "http" && !api.is_loopback() {
                return Err(c.invalid(
                    "a key is never sent over plain http to another computer: use https, or a server on this PC (localhost, 127.x, ::1)",
                ));
            }
            c.key = Some(Secret::new(k));
        }
        Ok(c)
    }

    /// Runs `work` on a worker thread and waits at most the deadline plus the connect timeout.
    /// A worker whose caller gave up finishes on its own; at most [`MAX_WORKERS`] per kind at
    /// once.
    fn run<T: Send + 'static>(
        self,
        workers: &Arc<AtomicUsize>,
        work: impl FnOnce(&Call) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if workers.fetch_add(1, Ordering::SeqCst) >= MAX_WORKERS {
            workers.fetch_sub(1, Ordering::SeqCst);
            return Err(self.network(format!(
                "{MAX_WORKERS} earlier requests are still waiting for an answer"
            )));
        }
        // From here the slot goes back when the worker ends, or when spawning fails (the
        // closure holding it is dropped).
        let slot = Slot(workers.clone());
        let wait = self.timeout + self.connect;
        let timed_out = self.timeout_error();
        let provider = self.provider.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("api-request".to_string())
            .spawn(move || {
                let _slot = slot;
                let _ = tx.send(work(&self));
            });
        if spawned.is_err() {
            return Err(ApiError::Network {
                provider,
                message: "couldn't start a request thread".to_string(),
            });
        }
        match rx.recv_timeout(wait) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(timed_out),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ApiError::Network {
                provider,
                message: "the request stopped unexpectedly".to_string(),
            }),
        }
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<(&str, &[u8])>,
    ) -> Result<ureq::Response> {
        let mut req = self
            .agent
            .request(method, &format!("{}{path}", self.api.base_url()))
            .timeout(self.timeout);
        if let Some(k) = &self.key {
            req = match self.api.kind {
                Kind::OpenAi => req.set("Authorization", &format!("Bearer {}", k.expose())),
                Kind::ElevenLabs => req.set("xi-api-key", k.expose()),
            };
        }
        let sent = match body {
            Some((content_type, bytes)) => req.set("Content-Type", content_type).send_bytes(bytes),
            None => req.call(),
        };
        let resp = match sent {
            Ok(r) => r,
            Err(ureq::Error::Status(status, r)) => return Err(self.status_error(status, r)),
            Err(ureq::Error::Transport(t)) => return Err(self.transport_error(&t)),
        };
        if resp.status() >= 300 {
            // Only redirects get here (redirects are off); ureq hands 4xx/5xx over as errors.
            let status = resp.status();
            return Err(ApiError::Status {
                provider: self.provider.clone(),
                status,
                message: "redirected to another address (not followed)".to_string(),
            });
        }
        Ok(resp)
    }

    /// The reply body, at most `cap` bytes (more is a [`ApiError::BadReply`]).
    fn read_body(&self, resp: ureq::Response, cap: u64, what: &str) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        resp.into_reader()
            .take(cap + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| self.io_error(&e))?;
        if bytes.len() as u64 > cap {
            return Err(self.bad_reply(format!("more than {} MB of {what}", cap >> 20)));
        }
        Ok(bytes)
    }

    fn read_json<T: serde::de::DeserializeOwned>(&self, resp: ureq::Response) -> Result<T> {
        let bytes = self.read_body(resp, MAX_JSON_BYTES, "JSON")?;
        // serde_json's message gives the position, not the text.
        serde_json::from_slice(&bytes)
            .map_err(|e| self.bad_reply(format!("not the expected JSON ({e})")))
    }

    fn status_error(&self, status: u16, resp: ureq::Response) -> ApiError {
        let status_text = resp.status_text().to_string();
        let mut bytes = Vec::new();
        let _ = resp
            .into_reader()
            .take(MAX_ERROR_BYTES)
            .read_to_end(&mut bytes);
        let message = server_message(&bytes, self.key.as_ref())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| redact(&status_text, self.key.as_ref()));
        ApiError::Status {
            provider: self.provider.clone(),
            status,
            message,
        }
    }

    /// Kind, message and cause of a connection failure; never the URL.
    fn transport_error(&self, t: &ureq::Transport) -> ApiError {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(t);
        let mut causes = Vec::new();
        while let Some(e) = cause {
            if let Some(io) = e.downcast_ref::<io::Error>()
                && is_timeout(io)
            {
                return self.timeout_error();
            }
            causes.push(e.to_string());
            cause = e.source();
        }
        let mut message = t.kind().to_string();
        if let Some(m) = t.message() {
            message = format!("{message}: {m}");
        }
        if let Some(first) = causes.first() {
            message = format!("{message}: {first}");
        }
        self.network(redact(&message, self.key.as_ref()))
    }

    fn io_error(&self, e: &io::Error) -> ApiError {
        if is_timeout(e) {
            return self.timeout_error();
        }
        self.network(format!(
            "the reply broke off: {}",
            redact(&e.to_string(), self.key.as_ref())
        ))
    }

    fn timeout_error(&self) -> ApiError {
        ApiError::Timeout {
            provider: self.provider.clone(),
            secs: self.timeout.as_secs_f64().ceil() as u64,
        }
    }

    fn network(&self, message: String) -> ApiError {
        ApiError::Network {
            provider: self.provider.clone(),
            message,
        }
    }

    fn invalid(&self, message: &str) -> ApiError {
        ApiError::Invalid {
            provider: self.provider.clone(),
            message: message.to_string(),
        }
    }

    fn bad_reply(&self, message: String) -> ApiError {
        ApiError::BadReply {
            provider: self.provider.clone(),
            message: redact(&message, self.key.as_ref()),
        }
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

/// The server's error message from an error body: OpenAI `{"error": {"message"}}`,
/// ElevenLabs `{"detail": {"message"}}` / `{"detail": "…"}` / `{"detail": [{"msg"}]}`, a bare
/// `{"message"}`, or the first line of a plain-text body (not HTML). Shortened; the key blanked.
fn server_message(body: &[u8], key: Option<&Secret>) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    let message = match serde_json::from_str::<Value>(text) {
        Ok(v) => {
            let s = |v: &Value| v.as_str().map(str::to_string);
            let found = s(&v["error"]["message"])
                .or_else(|| s(&v["error"]))
                .or_else(|| s(&v["detail"]["message"]))
                .or_else(|| s(&v["detail"]))
                .or_else(|| s(&v["detail"][0]["msg"]))
                .or_else(|| s(&v["message"]));
            found?
        }
        Err(_) if text.starts_with('<') => return None,
        Err(_) => text.lines().next().unwrap_or("").to_string(),
    };
    let message = redact(message.trim(), key);
    Some(match message.char_indices().nth(MAX_MESSAGE_CHARS) {
        Some((cut, _)) => format!("{}…", &message[..cut]),
        None => message,
    })
}

fn redact(text: &str, key: Option<&Secret>) -> String {
    match key.map(|k| k.expose().trim()).filter(|k| !k.is_empty()) {
        Some(k) => text.replace(k, "[hidden]"),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{Ipv4Addr, TcpListener};
    use std::time::Instant;

    const KEY: &str = "sk-test-SECRETKEY-1234567890";

    fn quick() -> Timeouts {
        Timeouts {
            connect: Duration::from_millis(200),
            tts: Duration::from_millis(400),
            stt: Duration::from_millis(400),
            list: Duration::from_millis(400),
        }
    }

    /// Worker counters of their own, so tests running at once don't share the cap.
    fn workers() -> Arc<AtomicUsize> {
        Arc::default()
    }

    fn key() -> Secret {
        Secret::new(KEY)
    }

    fn speak_t(
        api: &Api,
        key: Option<&Secret>,
        model: &str,
        voice: &str,
        text: &str,
        speed: f32,
    ) -> Result<Audio> {
        speak_with(&quick(), &workers(), api, key, model, voice, text, speed)
    }

    fn transcribe_t(
        api: &Api,
        key: Option<&Secret>,
        model: &str,
        audio: &[f32],
        prompt: &str,
    ) -> Result<String> {
        transcribe_with(&quick(), &workers(), api, key, model, audio, prompt)
    }

    fn models_t(api: &Api, key: Option<&Secret>) -> Result<Vec<String>> {
        models_with(&quick(), &workers(), api, key)
    }

    fn voices_t(api: &Api, key: Option<&Secret>) -> Result<Vec<Voice>> {
        voices_with(&quick(), &workers(), api, key)
    }

    /// What the mock server got: the head (request line + headers) and the body.
    struct Got {
        head: String,
        body: Vec<u8>,
    }

    impl Got {
        fn request_line(&self) -> &str {
            self.head.lines().next().unwrap()
        }

        /// The value of header `name` (case-insensitive), if sent.
        fn header(&self, name: &str) -> Option<String> {
            self.head.lines().skip(1).find_map(|l| {
                let (n, v) = l.split_once(':')?;
                n.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
            })
        }
    }

    enum Reply {
        Send(Vec<u8>),
        /// Read the request, then say nothing for this long.
        Hang(Duration),
        /// Accept the connection but read nothing for this long.
        Stall(Duration),
    }

    fn http(status: &str, content_type: &str, body: &[u8]) -> Reply {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        Reply::Send(out)
    }

    /// A one-request mock server on 127.0.0.1. Returns its base URL (`http://127.0.0.1:port`
    /// + `prefix`) and the request it got.
    fn mock(prefix: &str, reply: Reply) -> (String, thread::JoinHandle<Got>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let base = format!("http://{}{prefix}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            if let Reply::Stall(d) = reply {
                thread::sleep(d);
                return Got {
                    head: String::new(),
                    body: Vec::new(),
                };
            }
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head, body) = loop {
                let n = conn.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8(buf[..end].to_vec()).unwrap();
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_string())
                        })
                        .map_or(0, |v| v.parse::<usize>().unwrap());
                    if buf.len() >= end + 4 + len {
                        break (head, buf[end + 4..end + 4 + len].to_vec());
                    }
                }
                assert!(n > 0, "the client closed early");
            };
            match reply {
                Reply::Send(bytes) => {
                    // The client may stop reading early (a reply over the cap).
                    let _ = conn.write_all(&bytes);
                }
                Reply::Hang(d) => thread::sleep(d),
                Reply::Stall(_) => unreachable!(),
            }
            Got { head, body }
        });
        (base, handle)
    }

    fn openai(base: &str) -> Api {
        Api::new(Kind::OpenAi, Some(base)).unwrap()
    }

    fn eleven(base: &str) -> Api {
        Api::new(Kind::ElevenLabs, Some(base)).unwrap()
    }

    /// The error text and Debug never hold the key.
    fn assert_keyless(e: &ApiError) {
        assert!(!e.to_string().contains("SECRETKEY"), "{e}");
        assert!(!format!("{e:?}").contains("SECRETKEY"), "{e:?}");
    }

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn wav_reply(rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
        // Data size unknown (0xFFFFFFFF), as streaming servers send it.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF\xff\xff\xff\xffWAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2 * u32::from(channels)).to_le_bytes());
        wav.extend_from_slice(&(2 * channels).to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data\xff\xff\xff\xff");
        wav.extend_from_slice(&pcm(samples));
        wav
    }

    #[test]
    fn api_defaults_and_provider_names() {
        let a = Api::new(Kind::OpenAi, None).unwrap();
        assert_eq!(a.base_url(), "https://api.openai.com/v1");
        assert_eq!(a.kind(), Kind::OpenAi);
        assert_eq!(a.provider(), "OpenAI");
        let a = openai(" https://api.groq.com/openai/v1/ ");
        assert_eq!(a.base_url(), "https://api.groq.com/openai/v1");
        assert_eq!(a.provider(), "api.groq.com");
        assert_eq!(
            openai("http://127.0.0.1:8880/v1").provider(),
            "127.0.0.1:8880"
        );
        assert_eq!(openai("http://[::1]:8880").provider(), "[::1]:8880");
        assert_eq!(openai("https://API.OpenAI.com:443/v1").provider(), "OpenAI");
        let a = Api::new(Kind::ElevenLabs, Some("")).unwrap();
        assert_eq!(a.base_url(), "https://api.elevenlabs.io");
        assert_eq!(a.provider(), "ElevenLabs");
        // Named by the host it really goes to, whatever the kind.
        let e = |base: &str| Api::new(Kind::ElevenLabs, Some(base)).unwrap().provider();
        assert_eq!(e("https://API.elevenlabs.io:443"), "ElevenLabs");
        assert_eq!(e("https://evil.example"), "evil.example");
        assert_eq!(e("https://api.elevenlabs.io.evil.example"), "api.elevenlabs.io.evil.example");
        assert_eq!(e("https://api.elevenlabs.io:8443"), "api.elevenlabs.io:8443");
        assert_eq!(e("http://127.0.0.1:8899"), "127.0.0.1:8899");
        assert_eq!(openai("https://api.openai.com:8443/v1").provider(), "api.openai.com:8443");
        assert_eq!(serde_json::to_string(&Kind::OpenAi).unwrap(), "\"openai\"");
        assert_eq!(
            serde_json::from_str::<Kind>("\"elevenlabs\"").unwrap(),
            Kind::ElevenLabs
        );
    }

    #[test]
    fn base_urls_are_checked_once() {
        for bad in [
            "ftp://x/v1",
            "api.openai.com/v1",
            "http://u:p@127.0.0.1:8880/v1",
            "https://user@api.openai.com/v1",
            "https://api.openai.com/v1?x=1",
            "https://api.openai.com/v1#x",
            "https://evil.example\\@api.openai.com/v1",
            "file:///C:/x",
            "http://",
        ] {
            let e = Api::new(Kind::OpenAi, Some(bad)).unwrap_err();
            assert!(matches!(e, ApiError::Invalid { .. }), "{bad}: {e:?}");
            assert!(
                e.to_string().starts_with("OpenAI-compatible server: "),
                "{e}"
            );
            assert!(!e.to_string().contains("evil"), "{e}");
        }
        // The host is what the URL parser says, not what the text starts with.
        let a = openai("https://api.openai.com.evil.example/v1");
        assert_eq!(a.provider(), "api.openai.com.evil.example");
        assert!(voices_t(&a, None).unwrap().is_empty());
    }

    #[test]
    fn a_key_goes_over_plain_http_only_to_this_pc() {
        let k = key();
        for local in [
            "http://127.0.0.1:8000/v1",
            "http://127.1.2.3/v1",
            "http://localhost:8880",
            "http://LOCALHOST/v1",
            "http://[::1]:9000",
            "http://[::ffff:127.0.0.1]/v1",
            "https://192.168.1.5/v1",
        ] {
            assert!(
                Call::new(&openai(local), Some(&k), &quick(), Duration::ZERO, &AGENT).is_ok(),
                "{local}"
            );
        }
        for remote in [
            "http://192.168.1.5/v1",
            "http://api.openai.com/v1",
            "http://localhost.evil.example/v1",
            "http://10.0.0.1:8000",
            "http://[::2]/v1",
        ] {
            let e = Call::new(&openai(remote), Some(&k), &quick(), Duration::ZERO, &AGENT)
                .err()
                .unwrap();
            assert!(
                e.to_string().contains("use https, or a server on this PC"),
                "{remote}: {e}"
            );
            assert_keyless(&e);
            // Without a key the request may go (nothing secret in it but the text/audio).
            assert!(Call::new(&openai(remote), None, &quick(), Duration::ZERO, &AGENT).is_ok());
        }
        // Refused before connecting: nothing listens there, yet the error is the refusal.
        let e = models_t(&eleven("http://192.0.2.1"), Some(&k)).unwrap_err();
        assert!(matches!(e, ApiError::Invalid { .. }), "{e:?}");
    }

    #[test]
    fn openai_speak_posts_json_and_decodes_pcm() {
        let (base, server) = mock(
            "/v1",
            http("200 OK", "audio/pcm", &pcm(&[16384, -16384, 0, 32767])),
        );
        let k = key();
        let audio = speak_t(
            &openai(&base),
            Some(&k),
            "tts-1",
            "alloy",
            "Hello \"you\".",
            1.25,
        )
        .unwrap();
        assert_eq!(audio.rate, 24_000);
        assert_eq!(audio.samples, vec![0.5, -0.5, 0.0, 32767.0 / 32768.0]);
        let got = server.join().unwrap();
        assert_eq!(got.request_line(), "POST /v1/audio/speech HTTP/1.1");
        assert_eq!(
            got.header("authorization").unwrap(),
            format!("Bearer {KEY}")
        );
        assert_eq!(got.header("content-type").unwrap(), "application/json");
        assert_eq!(got.header("xi-api-key"), None);
        assert_eq!(
            String::from_utf8(got.body).unwrap(),
            r#"{"input":"Hello \"you\".","model":"tts-1","response_format":"pcm","speed":1.25,"voice":"alloy"}"#
        );
    }

    #[test]
    fn openai_speak_without_key_sends_no_auth_and_clamps_speed() {
        let (base, server) = mock(
            "",
            http("200 OK", "application/octet-stream", &pcm(&[1, 2])),
        );
        speak_t(&openai(&base), None, "kokoro", "af_heart", "Hi", 9.0).unwrap();
        let got = server.join().unwrap();
        assert_eq!(got.request_line(), "POST /audio/speech HTTP/1.1");
        assert_eq!(got.header("authorization"), None);
        let body: Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(body["speed"], 4.0);
    }

    #[test]
    fn speak_accepts_a_wav_reply_and_mixes_channels() {
        let wav = wav_reply(22_050, 2, &[16384, 0, -16384, -16384]);
        let (base, server) = mock("", http("200 OK", "audio/wav", &wav));
        let audio = speak_t(&openai(&base), None, "m", "v", "Hi", 1.0).unwrap();
        server.join().unwrap();
        assert_eq!(
            audio,
            Audio {
                samples: vec![0.25, -0.5],
                rate: 22_050
            }
        );
    }

    #[test]
    fn wav_rates_outside_8_to_192_khz_are_refused() {
        for rate in [1, 7_999, 192_001, u32::MAX / 4] {
            let wav = wav_reply(rate, 1, &[0, 0]);
            let e = decode_audio(&wav).unwrap_err();
            assert!(e.contains(&format!("WAV at {rate} Hz")), "{e}");
        }
        for rate in [8_000, 192_000] {
            assert_eq!(decode_audio(&wav_reply(rate, 1, &[0])).unwrap().rate, rate);
        }
        let (base, server) = mock("", http("200 OK", "audio/wav", &wav_reply(4_000, 1, &[0])));
        let e = speak_t(&openai(&base), None, "m", "v", "Hi", 1.0).unwrap_err();
        server.join().unwrap();
        assert!(matches!(e, ApiError::BadReply { .. }), "{e:?}");
    }

    #[test]
    fn elevenlabs_speak_posts_to_the_voice_with_pcm_format() {
        let k = key();
        let (base, server) = mock("", http("200 OK", "audio/pcm", &pcm(&[0, 0])));
        let audio = speak_t(
            &eleven(&base),
            Some(&k),
            "eleven_flash_v2_5",
            "voice id/1",
            "Hi",
            1.1,
        )
        .unwrap();
        assert_eq!(audio.rate, 24_000);
        let got = server.join().unwrap();
        assert_eq!(
            got.request_line(),
            "POST /v1/text-to-speech/voice%20id%2F1?output_format=pcm_24000 HTTP/1.1"
        );
        assert_eq!(got.header("xi-api-key").unwrap(), KEY);
        assert_eq!(got.header("authorization"), None);
        assert_eq!(got.header("content-type").unwrap(), "application/json");
        let body = String::from_utf8(got.body).unwrap();
        assert_eq!(
            body,
            r#"{"model_id":"eleven_flash_v2_5","text":"Hi","voice_settings":{"speed":1.1}}"#
        );

        // Normal speed: no voice_settings (the voice's own stay); no model: ElevenLabs' default.
        let (base, server) = mock("", http("200 OK", "audio/pcm", &pcm(&[0])));
        speak_t(&eleven(&base), Some(&k), "", "abc", "Hi", 1.0).unwrap();
        assert_eq!(
            String::from_utf8(server.join().unwrap().body).unwrap(),
            r#"{"text":"Hi"}"#
        );
    }

    #[test]
    fn elevenlabs_voice_dots_are_refused() {
        let k = key();
        for voice in [".", "..", " .. "] {
            let e = speak_t(
                &eleven("http://127.0.0.1:9"),
                Some(&k),
                "",
                voice,
                "Hi",
                1.0,
            )
            .unwrap_err();
            assert_eq!(e.to_string(), "127.0.0.1:9: that isn't a voice id");
        }
        assert_eq!(path_segment("a.b"), "a.b");
    }

    fn expected_multipart(boundary: &str, fields: &[(&str, &str)], wav: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        for (n, v) in fields {
            write!(
                b,
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{n}\"\r\n\r\n{v}\r\n"
            )
            .unwrap();
        }
        write!(
            b,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .unwrap();
        b.extend_from_slice(wav);
        write!(b, "\r\n--{boundary}--\r\n").unwrap();
        b
    }

    fn boundary_of(got: &Got) -> String {
        let ct = got.header("content-type").unwrap();
        ct.strip_prefix("multipart/form-data; boundary=")
            .unwrap()
            .to_string()
    }

    #[test]
    fn openai_transcribe_sends_multipart_and_reads_text() {
        let samples = [0.5f32, -0.5, 0.0, 1.0];
        let k = key();
        let (base, server) = mock(
            "/v1",
            http(
                "200 OK",
                "application/json",
                br#"{"text":" Open the readme. "}"#,
            ),
        );
        let text = transcribe_t(
            &openai(&base),
            Some(&k),
            "whisper-1",
            &samples,
            "Tern, omp, \"Zira\"",
        )
        .unwrap();
        assert_eq!(text, "Open the readme.");
        let got = server.join().unwrap();
        assert_eq!(got.request_line(), "POST /v1/audio/transcriptions HTTP/1.1");
        assert_eq!(
            got.header("authorization").unwrap(),
            format!("Bearer {KEY}")
        );
        let boundary = boundary_of(&got);
        assert!(
            boundary.starts_with("rogerroger-") && boundary.len() == 11 + 24,
            "{boundary}"
        );
        let wav = wav_bytes(&samples).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(wav::parse_pcm16(&wav).unwrap().sample_rate, 16_000);
        assert_eq!(
            wav::parse_pcm16(&wav).unwrap().samples,
            vec![16384, -16384, 0, 32767]
        );
        let fields = [
            ("model", "whisper-1"),
            ("prompt", "Tern, omp, \"Zira\""),
            ("response_format", "json"),
        ];
        assert_eq!(got.body, expected_multipart(&boundary, &fields, &wav));
        assert_eq!(
            got.header("content-length").unwrap(),
            got.body.len().to_string()
        );

        // No prompt: no prompt field.
        let (base, server) = mock("", http("200 OK", "application/json", br#"{"text":"x"}"#));
        transcribe_t(&openai(&base), None, "m", &samples, " ").unwrap();
        let got = server.join().unwrap();
        let fields = [("model", "m"), ("response_format", "json")];
        assert_eq!(
            got.body,
            expected_multipart(&boundary_of(&got), &fields, &wav)
        );
        assert_eq!(got.header("authorization"), None);
    }

    #[test]
    fn elevenlabs_transcribe_sends_model_id_and_file() {
        let samples = [0.25f32; 8];
        let k = key();
        let reply = br#"{"language_code":"en","language_probability":0.99,"text":"Hello there","words":[]}"#;
        let (base, server) = mock("", http("200 OK", "application/json", reply));
        let text =
            transcribe_t(&eleven(&base), Some(&k), "scribe_v1", &samples, "ignored").unwrap();
        assert_eq!(text, "Hello there");
        let got = server.join().unwrap();
        assert_eq!(got.request_line(), "POST /v1/speech-to-text HTTP/1.1");
        assert_eq!(got.header("xi-api-key").unwrap(), KEY);
        let wav = wav_bytes(&samples).unwrap();
        assert_eq!(
            got.body,
            expected_multipart(&boundary_of(&got), &[("model_id", "scribe_v1")], &wav)
        );
    }

    #[test]
    fn multipart_boundary_avoids_the_content() {
        let first = boundary_candidate(0);
        let (boundary, _) = multipart(&[("prompt", &first)], b"");
        assert_ne!(boundary, first);
    }

    #[test]
    fn lists_models_and_voices() {
        let k = key();
        let (base, server) = mock(
            "/v1",
            http(
                "200 OK",
                "application/json",
                br#"{"object":"list","data":[{"id":"tts-1","object":"model"},{"id":"whisper-1"}]}"#,
            ),
        );
        assert_eq!(
            models_t(&openai(&base), Some(&k)).unwrap(),
            ["tts-1", "whisper-1"]
        );
        let got = server.join().unwrap();
        assert_eq!(got.request_line(), "GET /v1/models HTTP/1.1");
        assert_eq!(
            got.header("authorization").unwrap(),
            format!("Bearer {KEY}")
        );
        assert!(got.body.is_empty());

        let (base, server) = mock(
            "",
            http(
                "200 OK",
                "application/json",
                br#"[{"model_id":"eleven_v3","name":"Eleven v3"},{"model_id":"eleven_flash_v2_5"}]"#,
            ),
        );
        assert_eq!(
            models_t(&eleven(&base), Some(&k)).unwrap(),
            ["eleven_v3", "eleven_flash_v2_5"]
        );
        let got = server.join().unwrap();
        assert_eq!(got.request_line(), "GET /v1/models HTTP/1.1");
        assert_eq!(got.header("xi-api-key").unwrap(), KEY);

        let (base, server) = mock(
            "",
            http(
                "200 OK",
                "application/json",
                br#"{"voices":[{"voice_id":"21m00","name":"Rachel","category":"premade"}]}"#,
            ),
        );
        assert_eq!(
            voices_t(&eleven(&base), Some(&k)).unwrap(),
            [Voice {
                id: "21m00".into(),
                name: "Rachel".into()
            }]
        );
        assert_eq!(
            server.join().unwrap().request_line(),
            "GET /v1/voices HTTP/1.1"
        );

        // OpenAI: the built-in list without a request; other servers: none (free text).
        let v = voices_t(&Api::new(Kind::OpenAi, None).unwrap(), None).unwrap();
        assert_eq!(v.len(), 13);
        assert_eq!(
            v[0],
            Voice {
                id: "alloy".into(),
                name: "Alloy".into()
            }
        );
        assert!(
            voices_t(&openai("http://127.0.0.1:9/v1"), None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn replies_over_the_caps_are_refused_and_lists_are_cut() {
        // Audio: 16 MB per sentence.
        let big = vec![0u8; (MAX_AUDIO_BYTES + 2) as usize];
        let (base, server) = mock("", http("200 OK", "audio/pcm", &big));
        let t = Timeouts {
            tts: Duration::from_secs(5),
            ..quick()
        };
        let e = speak_with(&t, &workers(), &openai(&base), None, "m", "v", "Hi", 1.0).unwrap_err();
        server.join().unwrap();
        assert!(
            e.to_string()
                .ends_with("unusable reply: more than 16 MB of audio"),
            "{e}"
        );

        // JSON: 2 MB.
        let mut json = br#"{"data":[{"id":""#.to_vec();
        json.extend(std::iter::repeat_n(b'x', (MAX_JSON_BYTES) as usize));
        json.extend_from_slice(br#""}]}"#);
        let (base, server) = mock("", http("200 OK", "application/json", &json));
        let e = models_t(&openai(&base), None).unwrap_err();
        server.join().unwrap();
        assert!(
            e.to_string()
                .ends_with("unusable reply: more than 2 MB of JSON"),
            "{e}"
        );

        // Lists: the first 2000.
        let items: Vec<String> = (0..2500).map(|i| format!(r#"{{"id":"m{i}"}}"#)).collect();
        let json = format!(r#"{{"data":[{}]}}"#, items.join(","));
        let (base, server) = mock("", http("200 OK", "application/json", json.as_bytes()));
        let ids = models_t(&openai(&base), None).unwrap();
        server.join().unwrap();
        assert_eq!(ids.len(), MAX_LIST_ITEMS);
        assert_eq!(ids.last().unwrap(), "m1999");
    }

    #[test]
    fn http_errors_carry_status_and_server_message_without_the_key() {
        let k = key();
        // OpenAI 401 whose message echoes the key.
        let body = format!(
            r#"{{"error":{{"message":"Incorrect API key provided: {KEY}.","type":"invalid_request_error"}}}}"#
        );
        let (base, server) = mock(
            "/v1",
            http("401 Unauthorized", "application/json", body.as_bytes()),
        );
        let e = speak_t(&openai(&base), Some(&k), "tts-1", "alloy", "Hi", 1.0).unwrap_err();
        server.join().unwrap();
        assert_eq!(e.status(), Some(401));
        assert!(e.to_string().starts_with("127.0.0.1:"), "{e}");
        assert!(
            e.to_string()
                .ends_with(": HTTP 401: Incorrect API key provided: [hidden]."),
            "{e}"
        );
        assert_keyless(&e);

        // ElevenLabs 429 {"detail": {"status", "message"}}.
        let (base, server) = mock(
            "",
            http(
                "429 Too Many Requests",
                "application/json",
                br#"{"detail":{"status":"quota_exceeded","message":"Quota exceeded."}}"#,
            ),
        );
        let e = transcribe_t(&eleven(&base), Some(&k), "scribe_v1", &[0.0; 4], "").unwrap_err();
        server.join().unwrap();
        let host = base.trim_start_matches("http://").trim_end_matches('/').to_string();
        assert_eq!(e.to_string(), format!("{host}: HTTP 429: Quota exceeded."));
        assert_keyless(&e);

        // ElevenLabs 422 validation list.
        let (base, server) = mock(
            "",
            http(
                "422 Unprocessable Entity",
                "application/json",
                br#"{"detail":[{"loc":["body","text"],"msg":"field required"}]}"#,
            ),
        );
        let e = speak_t(&eleven(&base), Some(&k), "", "v", "Hi", 1.0).unwrap_err();
        server.join().unwrap();
        let host = base.trim_start_matches("http://").trim_end_matches('/').to_string();
        assert_eq!(e.to_string(), format!("{host}: HTTP 422: field required"));

        // 500 plain text: its first line.
        let (base, server) = mock(
            "",
            http(
                "500 Internal Server Error",
                "text/plain",
                b"model not loaded\nTraceback ...",
            ),
        );
        let e = models_t(&openai(&base), Some(&k)).unwrap_err();
        server.join().unwrap();
        assert_eq!(e.status(), Some(500));
        assert!(
            e.to_string().ends_with(": HTTP 500: model not loaded"),
            "{e}"
        );

        // 502 HTML page: the status text instead.
        let (base, server) = mock(
            "",
            http(
                "502 Bad Gateway",
                "text/html",
                b"<html><body>bad gateway</body></html>",
            ),
        );
        let e = models_t(&openai(&base), None).unwrap_err();
        server.join().unwrap();
        assert!(e.to_string().ends_with(": HTTP 502: Bad Gateway"), "{e}");

        // A redirect isn't followed (it could carry the key elsewhere).
        let (base, server) = mock("", Reply::Send(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://example.invalid/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()));
        let e = models_t(&openai(&base), Some(&k)).unwrap_err();
        server.join().unwrap();
        assert_eq!(e.status(), Some(307));
        assert_keyless(&e);
    }

    #[test]
    fn timeouts_and_connection_failures() {
        let k = key();
        let (base, server) = mock("", Reply::Hang(Duration::from_millis(1500)));
        let started = Instant::now();
        let e = speak_t(&openai(&base), Some(&k), "m", "v", "Hi", 1.0).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_millis(1400),
            "{:?}",
            started.elapsed()
        );
        assert!(matches!(e, ApiError::Timeout { secs: 1, .. }), "{e:?}");
        assert_keyless(&e);
        server.join().unwrap();

        // Nobody listening.
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let t = Timeouts {
            list: Duration::from_secs(5),
            ..quick()
        };
        let e = models_with(
            &t,
            &workers(),
            &openai(&format!("http://127.0.0.1:{port}")),
            Some(&k),
        )
        .unwrap_err();
        assert!(matches!(e, ApiError::Network { .. }), "{e:?}");
        assert!(
            e.to_string()
                .starts_with(&format!("127.0.0.1:{port}: couldn't connect: ")),
            "{e}"
        );
        assert_keyless(&e);
    }

    #[test]
    fn a_stuck_upload_is_cut_off_at_the_deadline() {
        // The server never reads: a 4 MB recording can't be sent. The caller still gets its
        // answer at the deadline + connect timeout.
        let (base, server) = mock("", Reply::Stall(Duration::from_millis(2500)));
        let audio = vec![0.1f32; 2_000_000];
        let started = Instant::now();
        let e = transcribe_t(&openai(&base), None, "m", &audio, "").unwrap_err();
        let took = started.elapsed();
        assert!(matches!(e, ApiError::Timeout { .. }), "{e:?}");
        assert!(took < Duration::from_millis(1500), "{took:?}");
        server.join().unwrap();
    }

    #[test]
    fn the_caller_waits_at_most_the_deadline_and_workers_are_capped() {
        let api = openai("http://127.0.0.1:9");
        let slots = workers();
        let call = || Call::new(&api, None, &quick(), Duration::from_millis(100), &AGENT).unwrap();

        // A worker that hangs (as a DNS lookup can): the caller gets Timeout at 100 + 200 ms.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
        let started = Instant::now();
        let mut hung = Vec::new();
        for _ in 0..MAX_WORKERS {
            let rx = release_rx.clone();
            let e = call()
                .run(&slots, move |_| {
                    let _ = rx.lock().unwrap().recv();
                    Ok(())
                })
                .unwrap_err();
            assert!(matches!(e, ApiError::Timeout { secs: 1, .. }), "{e:?}");
            hung.push(());
        }
        assert!(started.elapsed() < Duration::from_millis(400 * MAX_WORKERS as u64));
        assert_eq!(slots.load(Ordering::SeqCst), MAX_WORKERS);

        // The cap: no new thread while 4 are stuck; refused at once.
        let started = Instant::now();
        let e = call().run(&slots, |_| Ok(())).unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(50));
        assert_eq!(
            e.to_string(),
            "127.0.0.1:9: couldn't connect: 4 earlier requests are still waiting for an answer"
        );

        // Once they finish, the slots come back.
        for _ in hung {
            release_tx.send(()).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while slots.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(slots.load(Ordering::SeqCst), 0);
        assert_eq!(call().run(&slots, |_| Ok(7)).unwrap(), 7);

        // A worker that panics gives its slot back and reports an error.
        let e = call()
            .run(&slots, |_| -> Result<()> { panic!("boom") })
            .unwrap_err();
        assert!(matches!(e, ApiError::Network { .. }), "{e:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while slots.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(slots.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unusable_replies() {
        let k = key();
        let (base, server) = mock("", http("200 OK", "application/json", b"{not json"));
        let e = transcribe_t(&openai(&base), Some(&k), "m", &[0.0], "").unwrap_err();
        server.join().unwrap();
        assert!(matches!(e, ApiError::BadReply { .. }), "{e:?}");
        assert!(e.to_string().contains("not the expected JSON"), "{e}");

        let (base, server) = mock(
            "",
            http("200 OK", "application/json", br#"{"data":"nope"}"#),
        );
        let e = models_t(&openai(&base), Some(&k)).unwrap_err();
        server.join().unwrap();
        assert!(matches!(e, ApiError::BadReply { .. }), "{e:?}");

        // A server that ignored response_format and sent MP3.
        let (base, server) = mock("", http("200 OK", "audio/mpeg", b"ID3\x04\x00\x00\x00"));
        let e = speak_t(&openai(&base), Some(&k), "m", "v", "Hi", 1.0).unwrap_err();
        server.join().unwrap();
        assert_eq!(
            e.to_string().split_once(": ").unwrap().1,
            "unusable reply: MP3 instead of PCM or WAV"
        );

        // JSON on a 200 instead of audio.
        let (base, server) = mock(
            "",
            http(
                "200 OK",
                "application/json",
                br#"{"error":{"message":"voice not found"}}"#,
            ),
        );
        let e = speak_t(&openai(&base), Some(&k), "m", "v", "Hi", 1.0).unwrap_err();
        server.join().unwrap();
        assert!(
            e.to_string()
                .ends_with("unusable reply: JSON instead of audio: voice not found"),
            "{e}"
        );

        let (base, server) = mock("", http("200 OK", "audio/pcm", b""));
        let e = speak_t(&openai(&base), None, "m", "v", "Hi", 1.0).unwrap_err();
        server.join().unwrap();
        assert!(e.to_string().ends_with("unusable reply: no audio"), "{e}");
    }

    #[test]
    fn refuses_bad_input_before_sending() {
        // Nothing listens on port 9 here; these must fail before connecting.
        let api = openai("http://127.0.0.1:9");
        let bad = Secret::new(format!("{KEY}\r\nX-Evil: 1"));
        let e = models_t(&api, Some(&bad)).unwrap_err();
        assert!(matches!(e, ApiError::Invalid { .. }), "{e:?}");
        assert_keyless(&e);
        let e = speak_t(&api, None, "m", "v", "  ", 1.0).unwrap_err();
        assert_eq!(e.to_string(), "127.0.0.1:9: no text to speak");
        assert!(matches!(
            speak_t(&api, None, "", "v", "Hi", 1.0),
            Err(ApiError::Invalid { .. })
        ));
        assert!(matches!(
            speak_t(&eleven("http://127.0.0.1:9"), None, "m", "", "Hi", 1.0),
            Err(ApiError::Invalid { .. })
        ));
        assert!(matches!(
            transcribe_t(&api, None, "m", &[], ""),
            Err(ApiError::Invalid { .. })
        ));
        assert!(matches!(
            models_t(&api, Some(&Secret::new("  "))),
            Err(ApiError::Invalid { .. })
        ));
    }

    #[test]
    fn server_messages_are_shortened() {
        let long = format!(r#"{{"message":"{}"}}"#, "x".repeat(400));
        let m = server_message(long.as_bytes(), None).unwrap();
        assert_eq!(m.chars().count(), MAX_MESSAGE_CHARS + 1);
        assert!(m.ends_with('…'));
        assert_eq!(
            server_message(br#"{"error":"plain"}"#, None).unwrap(),
            "plain"
        );
        assert_eq!(server_message(b"<!doctype html>", None), None);
    }
}

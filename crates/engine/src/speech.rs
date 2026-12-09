//! Spoken replies in the voice [`crate::tts`] has selected. A Windows voice renders the whole
//! text to a WAV in memory, which `PlaySoundW` plays asynchronously. A neural model speaks
//! sentence by sentence: the first is rendered on the caller's thread and starts playing, the
//! rest are rendered on the speech thread and queued behind it on a `waveOut` device, so they
//! play back to back without a gap. Both on the default output device, in process: no window,
//! no child process. `readable` turns omp's markdown into text worth reading aloud.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use windows::Win32::Media::Audio::{
    CALLBACK_NULL, HWAVEOUT, PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, WAVE_FORMAT_PCM, WAVE_MAPPER,
    WAVEFORMATEX, WAVEHDR, WHDR_DONE, waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset,
    waveOutUnprepareHeader, waveOutWrite,
};
use windows::core::{PCWSTR, PSTR};

use crate::{applog, tts, wav};

/// What the Settings window's Preview says.
const PREVIEW: &str = "This is how I sound when I read you a reply.";

/// Longest text `speak` says, in characters; longer text is cut at a word boundary.
pub const MAX_CHARS: usize = 300;

static ENABLED: AtomicBool = AtomicBool::new(true);

/// The speaking rate (`feedback.speechRate`), as `f32` bits; 1.0 by default.
static RATE: AtomicU32 = AtomicU32::new(0x3f80_0000);

/// The WAV playing (or last played). `SND_MEMORY | SND_ASYNC` reads from it while it plays, so
/// it is replaced only after the previous sound is stopped.
static PLAYING: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// When the speech playing now ends; `None` once stopped. Tones don't count.
static SPEAKING_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// Turns spoken replies on or off (on by default).
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// The voice's speaking rate (`feedback.speechRate`, 1 = its normal pace; [`tts::speed`] maps
/// it to the current model's speed); applies from the next sentence on.
pub fn set_rate(rate: f32) {
    RATE.store(rate.to_bits(), Ordering::Relaxed);
}

/// Starts speaking `text` (at most 300 characters) and returns once playback has started, with
/// how long the speech lasts; `Duration::ZERO` when speech is off, the text is empty or anything
/// fails. A new `speak` (or `stop`) cuts off speech still playing, and so does a tone (it plays
/// with `PlaySoundW`, which cuts off a Windows voice; [`stop_neural`] ends a neural model's).
///
/// The length is exact for a Windows voice. A neural model returns once its first sentence
/// plays, and the length is an estimate (that sentence's length per character times the
/// characters of the whole text); callers that need the real end use [`speaking`].
pub fn speak(text: &str) -> Duration {
    speak_up_to(text, MAX_CHARS)
}

/// `speak` with another length cap: at most `max_chars` characters, cut at a word boundary.
pub fn speak_up_to(text: &str, max_chars: usize) -> Duration {
    if !ENABLED.load(Ordering::Relaxed) {
        return Duration::ZERO;
    }
    let rate = f32::from_bits(RATE.load(Ordering::Relaxed));
    speak_with(tts::speaker(rate), text, max_chars)
}

/// Says one sentence in voice `voice` of `model` (as [`tts::set_voice`] takes them) without
/// picking it, spoken replies on or off: the Settings window's Preview, which the user presses to
/// hear it. An error when that voice can't be used or nothing could be played.
pub fn preview(model: &str, voice: &str) -> Result<()> {
    let rate = f32::from_bits(RATE.load(Ordering::Relaxed));
    let speaker = tts::preview_speaker(model, voice, rate)?;
    ensure!(!speak_with(speaker, PREVIEW, MAX_CHARS).is_zero(), "nothing could be played");
    Ok(())
}

/// [`speak_up_to`] in the voice `speaker` gives.
fn speak_with(speaker: tts::Speaker, text: &str, max_chars: usize) -> Duration {
    let text = cap(text, max_chars);
    if text.is_empty() {
        return Duration::ZERO;
    }
    let rate = f32::from_bits(RATE.load(Ordering::Relaxed));
    let windows = match speaker {
        tts::Speaker::Windows(voice) => voice,
        tts::Speaker::Neural(neural, voice, speed) => {
            // A Windows voice's speech still playing ends here; the stream ends its own.
            stop_play_sound();
            let render = Arc::new(NeuralRender { neural, voice, speed });
            if let Some(length) = speak_streamed(stream(), render, text) {
                return length;
            }
            // Logged by `NeuralRender`; the Windows default voice says it instead.
            None
        }
        tts::Speaker::Api(model, voice, speed) => {
            stop_play_sound();
            let render = Arc::new(ApiRender::new(model, voice, speed, rate, API_HEALTH.clone()));
            if let Some(length) = speak_streamed(stream(), render, text) {
                return length;
            }
            None
        }
    };
    let Some(wav) = tts::windows_wav(text, windows.as_ref(), tts::speed(tts::WINDOWS, rate)) else {
        return Duration::ZERO;
    };
    let Some(length) = wav_duration(&wav) else {
        return Duration::ZERO;
    };
    let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    // Stop whatever plays (it may be reading the old buffer) before the buffer is replaced.
    stop();
    *playing = wav;
    let played = unsafe {
        PlaySoundW(
            PCWSTR(playing.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        )
    };
    if played.as_bool() {
        set_speaking_until(Some(Instant::now() + length));
        length
    } else {
        Duration::ZERO
    }
}

/// Whether speech started by `speak` is still playing: a Windows voice's by its length (one cut
/// off by a tone counts until its end); a neural model's exactly, from its first sentence until
/// its last one has played (or `stop`), sentences still being rendered included. The tray app
/// restarts the listener only once this is false.
pub fn speaking() -> bool {
    speaking_at(Instant::now()) || STREAM.get().is_some_and(|s| s.speaking())
}

fn speaking_at(now: Instant) -> bool {
    SPEAKING_UNTIL.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|until| now < until)
}

fn set_speaking_until(until: Option<Instant>) {
    *SPEAKING_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) = until;
}

/// Stops whatever sound or speech is playing (tones too: they use `PlaySoundW`), and the
/// sentences of a neural model still to be rendered.
pub fn stop() {
    stop_play_sound();
    if let Some(s) = STREAM.get() {
        s.stop();
    }
}

/// Stops a neural model's speech (playing and still to render). A tone calls it as it starts:
/// `PlaySoundW` cuts off a Windows voice's speech by itself, but not the `waveOut` stream.
pub(crate) fn stop_neural() {
    if let Some(s) = STREAM.get() {
        s.stop();
    }
}

fn stop_play_sound() {
    unsafe {
        let _ = PlaySoundW(PCWSTR::null(), None, SND_NODEFAULT);
    }
    set_speaking_until(None);
}

/// One sentence of neural speech: mono 16-bit samples at `rate` Hz.
struct Chunk {
    samples: Vec<i16>,
    rate: u32,
}

impl Chunk {
    fn length(&self) -> Duration {
        Duration::from_secs_f64(self.samples.len() as f64 / f64::from(self.rate.max(1)))
    }
}

/// Renders sentences into chunks; `keep_going` turns false once the speech is stopped or
/// replaced.
trait Render: Send + Sync {
    fn render(&self, text: &str, keep_going: Arc<dyn Fn() -> bool + Send + Sync>) -> Option<Chunk>;
}

struct NeuralRender {
    neural: Arc<tts::Neural>,
    voice: String,
    speed: f32,
}

impl Render for NeuralRender {
    fn render(&self, text: &str, keep_going: Arc<dyn Fn() -> bool + Send + Sync>) -> Option<Chunk> {
        let going = keep_going.clone();
        match self.neural.speak_while(text, &self.voice, self.speed, move || going()) {
            Ok((samples, rate)) => Some(Chunk { samples: samples.iter().map(|s| wav::f32_to_i16(*s)).collect(), rate }),
            Err(e) => {
                if keep_going() {
                    applog::write(&format!("the {} voice failed: {e:#}", self.neural.model().name));
                }
                None
            }
        }
    }
}

/// How long after an API voice failed the next speeches go straight to the Windows voice
/// (a server that is down would otherwise hold every reply for its timeout).
const API_PAUSE: Duration = Duration::from_secs(30);

/// How the API voices are doing: when one last failed, and whether that was said.
#[derive(Default)]
struct ApiHealth {
    /// The model that failed and when.
    failed: Mutex<Option<(String, Instant)>>,
    /// A failure streak is on: its notice was given once.
    streak: AtomicBool,
}

static API_HEALTH: std::sync::LazyLock<Arc<ApiHealth>> = std::sync::LazyLock::new(Arc::default);

/// One sentence per request to the API voice; a sentence it can't say (an error, a timeout, a
/// server that is down) is said by the Windows default voice instead, and so is the rest of
/// that speech and every speech in the next 30 s. The first failure of a streak gives a notice
/// ([`crate::any_models::notice`]); a sentence the API says again ends the streak. Its key is
/// read for each request and dropped right after.
struct ApiRender {
    model: Arc<tts::ApiVoiceModel>,
    voice: String,
    speed: f32,
    /// The speaking rate, for the Windows voice.
    rate: f32,
    health: Arc<ApiHealth>,
    /// This speech fell back already.
    fell_back: AtomicBool,
}

impl ApiRender {
    fn new(model: Arc<tts::ApiVoiceModel>, voice: String, speed: f32, rate: f32, health: Arc<ApiHealth>) -> ApiRender {
        ApiRender { model, voice, speed, rate, health, fell_back: AtomicBool::new(false) }
    }

    /// Whether the API is skipped now: this speech fell back, or it failed less than 30 s ago.
    fn paused(&self) -> bool {
        if self.fell_back.load(Ordering::Relaxed) {
            return true;
        }
        let failed = self.health.failed.lock().unwrap_or_else(|e| e.into_inner());
        failed.as_ref().is_some_and(|(id, at)| *id == self.model.id && at.elapsed() < API_PAUSE)
    }

    fn speak_api(&self, text: &str) -> Result<Chunk, String> {
        let key = crate::secrets::get(&self.model.id).map_err(|e| format!("{e:#}"))?;
        let m = &self.model;
        let audio = crate::api_models::speak(&m.api, key.as_ref(), &m.model, &self.voice, text, self.speed).map_err(|e| e.to_string())?;
        drop(key);
        Ok(Chunk { samples: audio.samples.iter().map(|s| wav::f32_to_i16(*s)).collect(), rate: audio.rate })
    }

    fn failed(&self, why: &str) {
        self.fell_back.store(true, Ordering::Relaxed);
        *self.health.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some((self.model.id.clone(), Instant::now()));
        if !self.health.streak.swap(true, Ordering::SeqCst) {
            crate::any_models::notice(&format!("The {} voice failed ({why}); the Windows voice speaks instead", self.model.name));
        }
    }

    /// `text` in the Windows default voice, as a chunk for the stream.
    fn windows(&self, text: &str) -> Option<Chunk> {
        let wav = tts::windows_wav(text, None, tts::speed(tts::WINDOWS, self.rate))?;
        let pcm = wav::parse_pcm16(&wav).ok()?;
        let channels = usize::from(pcm.channels).max(1);
        let samples = pcm.samples.chunks(channels).map(|f| (f.iter().map(|&s| i32::from(s)).sum::<i32>() / channels as i32) as i16).collect();
        Some(Chunk { samples, rate: pcm.sample_rate })
    }
}

impl Render for ApiRender {
    fn render(&self, text: &str, keep_going: Arc<dyn Fn() -> bool + Send + Sync>) -> Option<Chunk> {
        if !self.paused() {
            match self.speak_api(text) {
                Ok(chunk) => {
                    self.health.streak.store(false, Ordering::SeqCst);
                    return Some(chunk);
                }
                // Stopped meanwhile: nothing to say, and no failure.
                Err(_) if !keep_going() => return None,
                Err(why) => self.failed(&why),
            }
        }
        if !keep_going() {
            return None;
        }
        self.windows(text)
    }
}

/// Plays chunks back to back.
trait Device: Send {
    /// Queues `chunk` behind those still playing (it starts at once when none are). False when
    /// the device refused it.
    fn queue(&mut self, chunk: Chunk) -> bool;
    /// Whether a queued chunk is still playing.
    fn busy(&mut self) -> bool;
    /// Stops at once, drops every queued chunk and lets go of the device.
    fn reset(&mut self);
}

/// The neural speech being played and rendered.
struct Stream {
    inner: Mutex<Inner>,
    /// Wakes the speech thread: sentences to render.
    work: Condvar,
    /// Counts speeches; bumped (under `inner`) by every new speech and every stop. Read without
    /// the lock by `keep_going`.
    generation: Arc<AtomicU64>,
}

struct Inner {
    device: Box<dyn Device>,
    /// The sentences of the current speech still to render, and what renders them.
    rest: VecDeque<String>,
    render: Option<Arc<dyn Render>>,
    /// The generation of the sentence the speech thread is rendering.
    rendering: Option<u64>,
}

/// How often the speech thread checks whether the last chunk has ended, to let go of the
/// device.
const DEVICE_CHECK: Duration = Duration::from_millis(100);

/// A `OnceLock`, not a `LazyLock`: `stop` and `speaking` look at it without starting the
/// speech thread when no neural model has spoken.
static STREAM: OnceLock<Arc<Stream>> = OnceLock::new();

/// The stream on the default output device, with its speech thread (started on first use).
fn stream() -> &'static Arc<Stream> {
    STREAM.get_or_init(|| Stream::new(Box::new(WaveOut::default())))
}

impl Stream {
    fn new(device: Box<dyn Device>) -> Arc<Stream> {
        let s = Arc::new(Stream {
            inner: Mutex::new(Inner { device, rest: VecDeque::new(), render: None, rendering: None }),
            work: Condvar::new(),
            generation: Arc::new(AtomicU64::new(0)),
        });
        let worker = s.clone();
        if let Err(e) = std::thread::Builder::new().name("speech".into()).spawn(move || worker.run()) {
            applog::write(&format!("couldn't start the speech thread: {e}"));
        }
        s
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends the current speech (playing and still to render) and returns the next one's
    /// generation.
    fn stop(&self) -> u64 {
        let mut inner = self.lock();
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        inner.rest.clear();
        inner.render = None;
        inner.device.reset();
        generation
    }

    fn keep_going(&self, generation: u64) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let current = self.generation.clone();
        Arc::new(move || current.load(Ordering::SeqCst) == generation)
    }

    /// Plays `first` and hands `rest` to the speech thread, unless speech `generation` was
    /// stopped or replaced meanwhile.
    fn start(&self, generation: u64, first: Chunk, rest: Vec<String>, render: Arc<dyn Render>) -> bool {
        let mut inner = self.lock();
        if self.generation.load(Ordering::SeqCst) != generation || !inner.device.queue(first) {
            return false;
        }
        inner.rest = rest.into();
        inner.render = Some(render);
        self.work.notify_all();
        true
    }

    fn speaking(&self) -> bool {
        let mut inner = self.lock();
        let generation = self.generation.load(Ordering::SeqCst);
        !inner.rest.is_empty() || inner.rendering == Some(generation) || inner.device.busy()
    }

    /// The speech thread: renders the sentences after the first, in order, and queues each
    /// unless its speech was stopped or replaced meanwhile; lets go of the device once the last
    /// chunk has played, and of the model once nothing is left to render (so a model `tts` let
    /// go of is freed).
    fn run(self: Arc<Self>) {
        let mut inner = self.lock();
        loop {
            let next = match (inner.rest.pop_front(), inner.render.clone()) {
                (Some(text), Some(render)) => Some((text, render)),
                _ => None,
            };
            if inner.rest.is_empty() {
                inner.render = None;
            }
            let Some((text, render)) = next else {
                if inner.device.busy() {
                    inner = self.work.wait_timeout(inner, DEVICE_CHECK).unwrap_or_else(|e| e.into_inner()).0;
                } else {
                    inner.device.reset();
                    inner = self.work.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                continue;
            };
            let generation = self.generation.load(Ordering::SeqCst);
            inner.rendering = Some(generation);
            drop(inner);
            let chunk = render.render(&text, self.keep_going(generation));
            inner = self.lock();
            inner.rendering = None;
            if self.generation.load(Ordering::SeqCst) == generation
                && let Some(chunk) = chunk
            {
                inner.device.queue(chunk);
            }
        }
    }
}

/// Speaks `text` on `stream` sentence by sentence, replacing what the stream played: renders the
/// first sentence here, starts it and leaves the rest to the speech thread. Returns the
/// estimated length ([`speak`]); `None` when the first sentence couldn't be rendered or played.
fn speak_streamed(stream: &Stream, render: Arc<dyn Render>, text: &str) -> Option<Duration> {
    let generation = stream.stop();
    let all: Vec<&str> = sentences(text).into_iter().filter(|s| !s.is_empty()).collect();
    let (first, rest) = all.split_first()?;
    let chunk = render.render(first, stream.keep_going(generation))?;
    let chars = |s: &str| s.chars().count().max(1) as f64;
    let whole: f64 = all.iter().map(|s| chars(s)).sum();
    let length = chunk.length().mul_f64(whole / chars(first));
    let rest = rest.iter().map(|s| s.to_string()).collect();
    stream.start(generation, chunk, rest, render).then_some(length)
}

/// The default output device through `waveOut`: chunks queued there play back to back. Opened
/// for the first chunk (again when the sample rate changes), closed by `reset`.
#[derive(Default)]
struct WaveOut {
    open: Option<(HWAVEOUT, u32)>,
    /// Queued chunks; each header points into its own samples and the device holds the
    /// header's address, so each stays boxed in place (a `Vec<Buffer>` would move them when it
    /// grows) until the device is done with it.
    #[allow(clippy::vec_box, reason = "the device keeps each WAVEHDR's address")]
    buffers: Vec<Box<Buffer>>,
}

struct Buffer {
    header: WAVEHDR,
    samples: Vec<i16>,
}

// SAFETY: the handle and the buffers' pointers are only used by the `WaveOut` that owns them,
// behind the stream's lock.
unsafe impl Send for WaveOut {}

const HEADER_SIZE: u32 = std::mem::size_of::<WAVEHDR>() as u32;

impl WaveOut {
    /// The open device for `rate` Hz mono 16-bit, opening it (closing one at another rate).
    fn device(&mut self, rate: u32) -> Option<HWAVEOUT> {
        if self.open.is_some_and(|(_, r)| r != rate) {
            self.reset();
        }
        if self.open.is_none() {
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut handle = HWAVEOUT::default();
            // SAFETY: `format` and `handle` outlive the call; no callback.
            let result = unsafe { waveOutOpen(Some(&mut handle), WAVE_MAPPER, &format, None, None, CALLBACK_NULL) };
            if result != 0 {
                applog::write(&format!("couldn't open the speech output (waveOutOpen {result})"));
                return None;
            }
            self.open = Some((handle, rate));
        }
        self.open.map(|(h, _)| h)
    }
}

impl Device for WaveOut {
    fn queue(&mut self, chunk: Chunk) -> bool {
        if chunk.samples.is_empty() {
            return true;
        }
        let Some(handle) = self.device(chunk.rate) else { return false };
        let Ok(bytes) = u32::try_from(chunk.samples.len() * 2) else { return false };
        let mut buffer = Box::new(Buffer { header: WAVEHDR::default(), samples: chunk.samples });
        buffer.header.lpData = PSTR(buffer.samples.as_mut_ptr().cast());
        buffer.header.dwBufferLength = bytes;
        // SAFETY: the header and its samples are boxed and kept in `buffers` until the device
        // is done with them (`busy`) or reset (`reset`); both unprepare before freeing.
        unsafe {
            if waveOutPrepareHeader(handle, &mut buffer.header, HEADER_SIZE) != 0 {
                return false;
            }
            if waveOutWrite(handle, &mut buffer.header, HEADER_SIZE) != 0 {
                let _ = waveOutUnprepareHeader(handle, &mut buffer.header, HEADER_SIZE);
                return false;
            }
        }
        self.buffers.push(buffer);
        true
    }

    fn busy(&mut self) -> bool {
        let Some((handle, _)) = self.open else { return false };
        self.buffers.retain_mut(|b| {
            // SAFETY: the device sets WHDR_DONE from its own thread; read it fresh (WAVEHDR is
            // packed, so unaligned).
            let flags = unsafe { std::ptr::addr_of!(b.header.dwFlags).read_unaligned() };
            if flags & WHDR_DONE == 0 {
                return true;
            }
            // SAFETY: done, so the device no longer uses it.
            unsafe {
                let _ = waveOutUnprepareHeader(handle, &mut b.header, HEADER_SIZE);
            }
            false
        });
        !self.buffers.is_empty()
    }

    fn reset(&mut self) {
        let Some((handle, _)) = self.open.take() else { return };
        // SAFETY: waveOutReset marks every queued header done; then each is unprepared before
        // its buffer is freed, and the handle is closed last.
        unsafe {
            let _ = waveOutReset(handle);
            for b in &mut self.buffers {
                let _ = waveOutUnprepareHeader(handle, &mut b.header, HEADER_SIZE);
            }
            self.buffers.clear();
            let _ = waveOutClose(handle);
        }
    }
}

impl Drop for WaveOut {
    fn drop(&mut self) {
        self.reset();
    }
}

/// `markdown` as text fit to read aloud: fenced code blocks become "(code)", inline code keeps
/// its content without backticks, `[text](url)` becomes its text, bare URLs become "(link)",
/// heading, bullet and quote markers, emphasis markers, table pipes and rule lines go, and
/// whitespace collapses to single spaces. Text longer than `max_chars` characters is cut after
/// the last sentence end (. ! ? followed by a space) within `max_chars`, else at the last word
/// boundary.
pub fn readable(markdown: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut open_fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let t = line.trim();
        if let Some((c, n)) = open_fence {
            let closes = fence(t).is_some_and(|(fc, fnum)| fc == c && fnum >= n)
                && t.trim_start_matches(c).trim().is_empty();
            if closes {
                open_fence = None;
            }
            continue;
        }
        if let Some(f) = fence(t) {
            open_fence = Some(f);
            out.push_str(" (code) ");
            continue;
        }
        if is_rule(t) {
            continue;
        }
        inline(strip_markers(t), t.starts_with('|'), &mut out);
        out.push(' ');
    }
    let text = out.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&text, max_chars).to_string()
}

/// The code fence a line starts with: its character and length (3 or more ` or ~).
fn fence(t: &str) -> Option<(char, usize)> {
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.len() - t.trim_start_matches(c).len();
    (n >= 3).then_some((c, n))
}

/// A horizontal rule, setext underline or table separator line (`---`, `===`, `|---|:--:|`).
fn is_rule(t: &str) -> bool {
    t.chars().all(|c| "-*_=|: ".contains(c))
        && t.chars().filter(|c| "-*_=".contains(*c)).count() >= 3
}

/// The line without its leading quote, heading and bullet markers.
fn strip_markers(mut t: &str) -> &str {
    loop {
        let hashes = t.len() - t.trim_start_matches('#').len();
        let after_hashes = &t[hashes..];
        let next = if let Some(r) = t.strip_prefix('>') {
            r
        } else if (1..=6).contains(&hashes)
            && (after_hashes.is_empty() || after_hashes.starts_with(' '))
        {
            after_hashes
        } else if let Some(r) = ["- ", "* ", "+ "].iter().find_map(|b| t.strip_prefix(b)) {
            r
        } else {
            return t;
        };
        t = next.trim_start();
    }
}

/// Appends `s` to `out` with inline markdown resolved: code spans keep their content, links
/// their text, bare URLs become "(link)", emphasis markers go, and in table rows pipes become
/// spaces.
fn inline(s: &str, table: bool, out: &mut String) {
    let mut i = 0;
    while let Some(c) = s[i..].chars().next() {
        let rest = &s[i..];
        if c == '`' {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            let body = &rest[ticks..];
            match body.find(&rest[..ticks]) {
                Some(end) => {
                    out.push_str(body[..end].trim());
                    i += ticks + end + ticks;
                }
                // Stray backticks are dropped.
                None => i += ticks,
            }
            continue;
        }
        let bang = usize::from(c == '!' && rest[1..].starts_with('['));
        if (c == '[' || bang == 1)
            && let Some((text, len)) = link(&rest[bang..])
        {
            inline(text, false, out);
            i += bang + len;
            continue;
        }
        if c == '<'
            && let Some(len) = url_len(&rest[1..])
        {
            out.push_str("(link)");
            i += 1 + len;
            if s[i..].starts_with('>') {
                i += 1;
            }
            continue;
        }
        if let Some(len) = url_len(rest) {
            out.push_str("(link)");
            i += len;
            continue;
        }
        if c == '~' && rest.starts_with("~~") {
            i += 2;
            continue;
        }
        match c {
            '*' => {}
            // Underscores inside words (snake_case) stay; the others mark emphasis.
            '_' if !(s[..i].chars().next_back().is_some_and(char::is_alphanumeric)
                && rest[1..].chars().next().is_some_and(char::is_alphanumeric)) => {}
            '|' if table => out.push(' '),
            _ => out.push(c),
        }
        i += c.len_utf8();
    }
}

/// `[text](url)` at the start of `s`: the text and the byte length of the whole link.
fn link(s: &str) -> Option<(&str, usize)> {
    let close = matching(s, '[', ']')?;
    let target = &s[close + 1..];
    if !target.starts_with('(') {
        return None;
    }
    let end = matching(target, '(', ')')?;
    Some((&s[1..close], close + 1 + end + 1))
}

/// Byte index of the bracket closing the one `s` starts with, counting nested pairs.
fn matching(s: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in s.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Byte length of the http(s) URL `s` starts with, without trailing punctuation or an
/// unbalanced closing parenthesis.
fn url_len(s: &str) -> Option<usize> {
    if !(s.starts_with("http://") || s.starts_with("https://")) {
        return None;
    }
    let end = s
        .find(|c: char| c.is_whitespace() || c == '<' || c == '>')
        .unwrap_or(s.len());
    let mut url = &s[..end];
    loop {
        let trimmed = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '"', '\'']);
        let trimmed = match trimmed.strip_suffix(')') {
            Some(t) if trimmed.matches('(').count() < trimmed.matches(')').count() => t,
            _ => trimmed,
        };
        if trimmed.len() == url.len() {
            return Some(url.len());
        }
        url = trimmed;
    }
}

/// `text` (already trimmed, single spaces) cut to at most `max_chars` characters: after the
/// last sentence end that fits, else at the last word boundary.
fn cut(text: &str, max_chars: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(max_chars) else {
        return text;
    };
    let sentence_end = text[..end].char_indices().rfind(|&(i, c)| {
        matches!(c, '.' | '!' | '?') && text[i + 1..].starts_with(char::is_whitespace)
    });
    match sentence_end {
        Some((i, _)) => &text[..=i],
        None => cap(text, max_chars),
    }
}

/// At most two sentences of `text` (readable text, single spaces), for a reply said in short:
/// the first two, or the first and the last when there are more and the last asks a question
/// (so a question at the end is still heard); then at most `max_chars` characters
/// ([`readable`]'s cut). A sentence ends at `.`, `!` or `?` followed by a space or the end.
pub fn two_sentences(text: &str, max_chars: usize) -> String {
    let all = sentences(text.trim());
    let picked = match all.as_slice() {
        [first, .., last] if all.len() > 2 && last.ends_with('?') => format!("{first} {last}"),
        _ => all.iter().take(2).copied().collect::<Vec<_>>().join(" "),
    };
    cut(&picked, max_chars).to_string()
}

/// The sentences of `text` (trimmed, single spaces), the end without a sentence end included.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if matches!(c, '.' | '!' | '?') && text[i + 1..].chars().next().is_none_or(char::is_whitespace) {
            out.push(text[start..=i].trim());
            start = i + 1;
        }
    }
    let rest = text[start..].trim();
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// `text` trimmed and cut to at most `max_chars` characters; a cut inside a word backs off to
/// the last whitespace (when there is one).
fn cap(text: &str, max_chars: usize) -> &str {
    let text = text.trim();
    let Some((end, _)) = text.char_indices().nth(max_chars) else {
        return text;
    };
    let head = &text[..end];
    if text[end..].starts_with(char::is_whitespace) {
        return head.trim_end();
    }
    match head.rfind(char::is_whitespace) {
        Some(space) => head[..space].trim_end(),
        None => head,
    }
}

/// How long a RIFF/WAVE file plays: the data chunk's size over the format's byte rate. `None`
/// when the header is missing or malformed. A data size past the end of the buffer counts only
/// the bytes present.
fn wav_duration(wav: &[u8]) -> Option<Duration> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let u32_at = |i: usize| Some(u32::from_le_bytes(wav.get(i..i + 4)?.try_into().ok()?));
    let mut byte_rate = None;
    let mut pos = 12;
    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let len = u32_at(pos + 4)? as usize;
        let body = pos + 8;
        match id {
            b"fmt " => {
                if len < 16 {
                    return None;
                }
                byte_rate = Some(u32_at(body + 8)?);
            }
            b"data" => {
                let rate = u64::from(byte_rate.filter(|r| *r > 0)?);
                let bytes = len.min(wav.len() - body) as u64;
                return Some(Duration::from_micros(bytes * 1_000_000 / rate));
            }
            _ => {}
        }
        pos = body.checked_add(len)?.checked_add(len & 1)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WAV with the given format, optional extra chunk before `data`, and `data_len` bytes of
    /// silence.
    fn wav(rate: u32, channels: u16, bits: u16, extra: Option<&[u8]>, data_len: usize) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF\0\0\0\0WAVE");
        b.extend_from_slice(b"fmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&channels.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        let block = channels * bits / 8;
        b.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
        b.extend_from_slice(&block.to_le_bytes());
        b.extend_from_slice(&bits.to_le_bytes());
        if let Some(body) = extra {
            b.extend_from_slice(b"LIST");
            b.extend_from_slice(&(body.len() as u32).to_le_bytes());
            b.extend_from_slice(body);
            if body.len() % 2 == 1 {
                b.push(0);
            }
        }
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(data_len as u32).to_le_bytes());
        b.resize(b.len() + data_len, 0);
        let riff = (b.len() - 8) as u32;
        b[4..8].copy_from_slice(&riff.to_le_bytes());
        b
    }

    #[test]
    fn speaking_lasts_the_sentence_and_ends_when_stopped() {
        let now = Instant::now();
        set_speaking_until(Some(now + Duration::from_secs(2)));
        assert!(speaking_at(now));
        assert!(speaking_at(now + Duration::from_millis(1999)));
        assert!(!speaking_at(now + Duration::from_secs(2)));
        // `stop` ends it at once (nothing is playing in a test, so it plays nothing).
        stop();
        assert!(!speaking_at(now));
        assert!(!speaking());
    }

    /// What the test device was given: each chunk's text (the fake render writes the
    /// sentence's bytes as samples), how many queued chunks are still "playing", and resets.
    #[derive(Default)]
    struct Played {
        chunks: Vec<String>,
        playing: usize,
        resets: usize,
    }

    /// Discards the audio: a chunk "plays" until the test calls `finish`.
    struct TestDevice(Arc<Mutex<Played>>);

    impl Device for TestDevice {
        fn queue(&mut self, chunk: Chunk) -> bool {
            let mut p = self.0.lock().unwrap();
            p.chunks.push(chunk.samples.iter().map(|s| *s as u8 as char).collect());
            p.playing += 1;
            true
        }
        fn busy(&mut self) -> bool {
            self.0.lock().unwrap().playing > 0
        }
        fn reset(&mut self) {
            let mut p = self.0.lock().unwrap();
            if p.playing > 0 {
                p.resets += 1;
            }
            p.playing = 0;
        }
    }

    /// Renders a sentence as its bytes at 1 kHz (1 ms per character). Sentences starting with
    /// "Slow" wait until the gate opens (rendering the speech thread is busy with).
    #[derive(Default)]
    struct TestRender {
        gate: Mutex<bool>,
        opened: Condvar,
    }

    impl TestRender {
        fn open(&self) {
            *self.gate.lock().unwrap() = true;
            self.opened.notify_all();
        }
    }

    impl Render for TestRender {
        fn render(&self, text: &str, _keep_going: Arc<dyn Fn() -> bool + Send + Sync>) -> Option<Chunk> {
            if text.starts_with("Slow") {
                let mut open = self.gate.lock().unwrap();
                while !*open {
                    open = self.opened.wait(open).unwrap();
                }
            }
            Some(Chunk { samples: text.bytes().map(i16::from).collect(), rate: 1000 })
        }
    }

    fn test_stream() -> (Arc<Stream>, Arc<Mutex<Played>>, Arc<TestRender>) {
        let played = Arc::new(Mutex::new(Played::default()));
        (Stream::new(Box::new(TestDevice(played.clone()))), played, Arc::new(TestRender::default()))
    }

    /// Waits up to 5 s for `done`.
    fn until(done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < end, "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn chunks(played: &Mutex<Played>) -> Vec<String> {
        played.lock().unwrap().chunks.clone()
    }

    fn finish(played: &Mutex<Played>) {
        played.lock().unwrap().playing = 0;
    }

    #[test]
    fn streamed_sentences_play_in_order_with_an_estimated_length() {
        let (stream, played, render) = test_stream();
        // "One." is 4 ms for 4 of 13 characters: about 13 ms in all.
        let length = speak_streamed(&stream, render, "One. Two!  Three").unwrap();
        assert!((length.as_secs_f64() - 0.013).abs() < 1e-6, "{length:?}");
        // The first sentence plays before `speak_streamed` returns.
        assert_eq!(chunks(&played)[0], "One.");
        until(|| chunks(&played).len() == 3);
        assert_eq!(chunks(&played), ["One.", "Two!", "Three"]);
        assert!(stream.speaking());
        finish(&played);
        assert!(!stream.speaking());
        // Nothing to say: nothing played.
        assert_eq!(speak_streamed(&stream, Arc::new(TestRender::default()), " "), None);
        assert_eq!(chunks(&played).len(), 3);
    }

    #[test]
    fn speaking_lasts_until_the_last_sentence_has_played() {
        let (stream, played, render) = test_stream();
        speak_streamed(&stream, render.clone(), "One. Slow two.").unwrap();
        assert!(stream.speaking());
        // The first sentence ended while the second is still being rendered: still speaking.
        until(|| stream.lock().rendering.is_some());
        finish(&played);
        assert!(stream.speaking());
        render.open();
        until(|| chunks(&played).len() == 2);
        assert!(stream.speaking());
        finish(&played);
        assert!(!stream.speaking());
    }

    #[test]
    fn stop_ends_the_speech_and_drops_what_is_left_to_render() {
        let (stream, played, render) = test_stream();
        speak_streamed(&stream, render.clone(), "One. Slow two. Three.").unwrap();
        until(|| stream.lock().rendering.is_some());
        stream.stop();
        // At once: the playing chunk is cut and nothing is left to say.
        assert!(!stream.speaking());
        assert_eq!(played.lock().unwrap().resets, 1);
        assert!(stream.lock().rest.is_empty());
        // The sentence being rendered when it stopped is never played.
        render.open();
        until(|| stream.lock().rendering.is_none());
        assert_eq!(chunks(&played), ["One."]);
        assert!(!stream.speaking());
    }

    #[test]
    fn a_new_speech_replaces_the_one_playing() {
        let (stream, played, render) = test_stream();
        speak_streamed(&stream, render.clone(), "One. Slow two. Three.").unwrap();
        until(|| stream.lock().rendering.is_some());
        speak_streamed(&stream, render.clone(), "Alpha. Beta.").unwrap();
        assert_eq!(played.lock().unwrap().resets, 1);
        render.open();
        until(|| chunks(&played).len() == 3);
        until(|| stream.lock().rendering.is_none());
        assert_eq!(chunks(&played), ["One.", "Alpha.", "Beta."]);
        finish(&played);
        assert!(!stream.speaking());
    }

    #[test]
    fn a_tone_cuts_off_neural_speech_as_it_does_a_windows_voice() {
        use crate::tones::{self, Tone};
        let (stream, played, render) = test_stream();
        speak_streamed(&stream, render.clone(), "One. Slow two. Three.").unwrap();
        until(|| stream.lock().rendering.is_some());
        // A tone Windows refused cuts off nothing.
        let refused = tones::play_with(Tone::Wake, |_| false, || {
            stream.stop();
        });
        assert!(refused.is_zero());
        assert!(stream.speaking());
        // A tone that plays ends the speech at once, the sentences still to render included.
        let length = tones::play_with(Tone::Question, |_| true, || {
            stream.stop();
        });
        assert_eq!(length, Duration::from_millis(250));
        assert!(!stream.speaking());
        assert_eq!(played.lock().unwrap().resets, 1);
        render.open();
        until(|| stream.lock().rendering.is_none());
        assert_eq!(chunks(&played), ["One."]);
    }

    #[test]
    fn the_model_is_let_go_of_once_nothing_is_left_to_render() {
        let (stream, played, render) = test_stream();
        let held = || Arc::strong_count(&render);
        speak_streamed(&stream, render.clone(), "One. Slow two.").unwrap();
        until(|| stream.lock().rendering.is_some());
        // Rendering the last sentence: the speech thread's copy is the only one besides ours.
        assert_eq!(held(), 2);
        render.open();
        until(|| chunks(&played).len() == 2);
        until(|| held() == 1);
        // A one-sentence speech hands nothing to render: let go of at once.
        speak_streamed(&stream, render.clone(), "Alpha.").unwrap();
        until(|| held() == 1);
        assert!(stream.speaking());
        finish(&played);
        assert!(!stream.speaking());
    }

    #[test]
    fn duration_of_mono_and_stereo_wavs() {
        // 22.05 kHz mono 16-bit, 1.5 s.
        let d = wav_duration(&wav(22_050, 1, 16, None, 22_050 * 2 * 3 / 2)).unwrap();
        assert_eq!(d.as_millis(), 1500);
        // 16 kHz stereo 16-bit, 250 ms.
        let d = wav_duration(&wav(16_000, 2, 16, None, 16_000 * 4 / 4)).unwrap();
        assert_eq!(d.as_millis(), 250);
        // Matches the tone WAVs the engine builds itself.
        let tone = {
            let mut b = crate::wav::header(16_000, 3200).to_vec();
            b.resize(b.len() + 3200, 0);
            b
        };
        assert_eq!(wav_duration(&tone).unwrap().as_millis(), 100);
    }

    #[test]
    fn duration_skips_other_chunks_including_odd_sized_ones() {
        let d = wav_duration(&wav(16_000, 1, 16, Some(b"INFOabc"), 32_000)).unwrap();
        assert_eq!(d.as_millis(), 1000);
    }

    #[test]
    fn duration_counts_only_data_present() {
        let mut b = wav(16_000, 1, 16, None, 3200);
        let data_len_at = b.len() - 3200 - 4;
        b[data_len_at..data_len_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(wav_duration(&b).unwrap().as_millis(), 100);
    }

    #[test]
    fn duration_rejects_malformed_files() {
        assert_eq!(wav_duration(b""), None);
        assert_eq!(wav_duration(b"RIFF\0\0\0\0AVI "), None);
        // No fmt chunk before data.
        let mut b = b"RIFF\0\0\0\0WAVEdata".to_vec();
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        assert_eq!(wav_duration(&b), None);
        // No data chunk.
        let full = wav(16_000, 1, 16, None, 0);
        assert_eq!(wav_duration(&full[..36]), None);
        // Byte rate 0.
        let mut zero = wav(16_000, 1, 16, None, 100);
        zero[28..32].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(wav_duration(&zero), None);
    }

    #[test]
    fn short_text_is_only_trimmed() {
        assert_eq!(cap("  ops bot is idle.  ", MAX_CHARS), "ops bot is idle.");
        assert_eq!(cap("   ", MAX_CHARS), "");
        let exact = "a".repeat(MAX_CHARS);
        assert_eq!(cap(&exact, MAX_CHARS), exact);
    }

    #[test]
    fn long_text_is_cut_at_a_word_boundary() {
        let words = "word ".repeat(100);
        let capped = cap(&words, MAX_CHARS);
        assert!(capped.chars().count() <= MAX_CHARS);
        assert!(capped.ends_with("word"));
        assert_eq!(capped, "word ".repeat(60).trim_end());

        // A cut exactly before a space keeps the whole last word.
        let text = format!("{} tail", "x".repeat(MAX_CHARS));
        assert_eq!(cap(&text, MAX_CHARS), "x".repeat(MAX_CHARS));
    }

    #[test]
    fn long_text_without_spaces_is_cut_at_a_char_boundary() {
        let text = "é".repeat(MAX_CHARS + 50);
        let capped = cap(&text, MAX_CHARS);
        assert_eq!(capped.chars().count(), MAX_CHARS);
    }

    #[test]
    fn other_caps() {
        assert_eq!(cap("one two three", 7), "one two");
        assert_eq!(cap("one two three", 9), "one two");
        assert_eq!(cap("one two three", 13), "one two three");
        assert_eq!(cap("one two", 0), "");
        let long = "word ".repeat(400);
        assert_eq!(cap(&long, 1500), "word ".repeat(300).trim_end());
    }

    #[test]
    fn readable_replaces_code_blocks() {
        assert_eq!(
            readable("Run this:\n```rust\nfn main() {}\n```\nThen check.", 1500),
            "Run this: (code) Then check."
        );
        // A longer fence holds shorter ones; tildes work too.
        assert_eq!(
            readable("````md\n```\ninner\n```\n````\n  ~~~\nx\n~~~\nAfter.", 1500),
            "(code) (code) After."
        );
        // An unclosed fence runs to the end.
        assert_eq!(readable("Look:\n```\nlet x = 1;\nmore", 1500), "Look: (code)");
    }

    #[test]
    fn readable_keeps_inline_code_content() {
        assert_eq!(
            readable(
                "Run `cargo test --release` then ``a`b`` and `read_max_chars` with `2*3`.",
                1500
            ),
            "Run cargo test --release then a`b and read_max_chars with 2*3."
        );
        assert_eq!(readable("Stray ` tick", 1500), "Stray tick");
    }

    #[test]
    fn readable_reads_link_text() {
        assert_eq!(
            readable("See [the docs](https://x.y/a_(b)) and ![logo](img.png).", 1500),
            "See the docs and logo."
        );
        assert_eq!(readable("[**bold** link](u)", 1500), "bold link");
        assert_eq!(readable("[café ☕](https://x.y)", 1500), "café ☕");
        // Brackets that aren't links stay.
        assert_eq!(readable("[x] done and [y]", 1500), "[x] done and [y]");
    }

    #[test]
    fn readable_replaces_bare_urls() {
        assert_eq!(
            readable("Open https://example.com/a?b=1. Then http://x.y/z, ok", 1500),
            "Open (link). Then (link), ok"
        );
        assert_eq!(readable("(see https://x.y/p)", 1500), "(see (link))");
        assert_eq!(
            readable("Wiki https://en.wikipedia.org/wiki/Rust_(language) here", 1500),
            "Wiki (link) here"
        );
        assert_eq!(readable("<https://x.y/z>", 1500), "(link)");
    }

    #[test]
    fn readable_drops_line_markers() {
        assert_eq!(
            readable("# Title\n## Sub title\n###### Six\nIssue #5 and\n#hashtag", 1500),
            "Title Sub title Six Issue #5 and #hashtag"
        );
        assert_eq!(
            readable("- one\n* two\n+ three\n  - nested\n1. first\n-5 degrees", 1500),
            "one two three nested 1. first -5 degrees"
        );
        assert_eq!(
            readable("> quoted\n> > deeper\n> - item\n>no space", 1500),
            "quoted deeper item no space"
        );
        assert_eq!(
            readable("Above\n\n---\n\nBelow\n***\nEnd\n===", 1500),
            "Above Below End"
        );
    }

    #[test]
    fn readable_flattens_tables() {
        assert_eq!(
            readable("| Name | Value |\n|---|:---:|\n| `x` | 1 |\nSo a | b stays.", 1500),
            "Name Value x 1 So a | b stays."
        );
    }

    #[test]
    fn readable_drops_emphasis() {
        assert_eq!(
            readable(
                "**bold** and *it* and __b__ and _i_ and ~~gone~~ but snake_case and ~5 ms stay",
                1500
            ),
            "bold and it and b and i and gone but snake_case and ~5 ms stay"
        );
    }

    #[test]
    fn readable_collapses_whitespace() {
        assert_eq!(readable("a  \t b\n\n\nc  ", 1500), "a b c");
        assert_eq!(readable("", 1500), "");
        assert_eq!(readable("\n\n", 1500), "");
    }

    #[test]
    fn readable_reads_a_typical_reply() {
        let reply = "## Summary\n\nI fixed the bug in `router.rs`. See \
                     [PR #12](https://github.com/x/y/pull/12).\n\n- **Tests:** all pass\n\
                     - Run `cargo test` again\n\n```rust\nfn main() {}\n```\n\n\
                     Details at https://example.com.\n";
        assert_eq!(
            readable(reply, 1500),
            "Summary I fixed the bug in router.rs. See PR #12. Tests: all pass Run cargo \
             test again (code) Details at (link)."
        );
    }

    #[test]
    fn readable_cuts_after_a_sentence_end() {
        assert_eq!(
            readable("One. Two two. Three three three.", 19),
            "One. Two two."
        );
        assert_eq!(readable("Done! Really? Yes indeed", 20), "Done! Really?");
        assert_eq!(readable("Wait... what now", 9), "Wait...");
        // A sentence end exactly at the limit counts.
        assert_eq!(readable("Hi there. More text", 9), "Hi there.");
        // Text that fits is not cut.
        assert_eq!(readable("Short. Text.", 12), "Short. Text.");
    }

    #[test]
    fn readable_cuts_at_a_word_boundary_without_a_sentence_end() {
        // "3.5" is no sentence end.
        assert_eq!(readable("Version 3.5 is out now", 15), "Version 3.5 is");
        // A period just past the limit doesn't fit.
        assert_eq!(readable("Hello world. Next", 11), "Hello");
        assert_eq!(readable("abcdefghij", 4), "abcd");
    }

    #[test]
    fn readable_cuts_multibyte_text_on_char_boundaries() {
        assert_eq!(
            readable("Ça marche très bien. Ünïcode wörds everywhere", 25),
            "Ça marche très bien."
        );
        assert_eq!(readable("日本語 テキスト です", 6), "日本語");
        assert_eq!(readable("日本語日本語日本語", 4), "日本語日");
        assert_eq!(readable("🎉🎉🎉", 2), "🎉🎉");
        let long = "Ünïcode wörd. ".repeat(200);
        let cut = readable(&long, 1500);
        assert!(cut.chars().count() <= 1500);
        assert!(cut.ends_with("wörd."));
    }

    #[test]
    fn two_sentences_keep_a_question_at_the_end_and_the_cap() {
        let text = "Version 3.5 is out. It fixes the tests! The docs changed. Should I ship it?";
        // A question at the end is kept, with the first sentence.
        assert_eq!(two_sentences(text, 300), "Version 3.5 is out. Should I ship it?");
        let text = "Version 3.5 is out. It fixes the tests! Should I ship it? Then docs.";
        assert_eq!(two_sentences(text, 300), "Version 3.5 is out. It fixes the tests!");
        // Two or fewer, or no sentence end at all: the whole text.
        assert_eq!(two_sentences("Done. Ship it?", 300), "Done. Ship it?");
        assert_eq!(two_sentences(" no end here ", 300), "no end here");
        assert_eq!(two_sentences("One. Two. trailing words", 300), "One. Two.");
        // The cap still applies: after the last sentence end that fits, else at a word.
        assert_eq!(two_sentences(text, 25), "Version 3.5 is out.");
        assert_eq!(two_sentences("one two three four", 9), "one two");
    }

    /// An OpenAI-compatible speech server on 127.0.0.1: each request gets the next reply
    /// (status, body); the request lines come back on the channel.
    fn speech_server(replies: Vec<(u16, Vec<u8>)>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in replies {
                let Ok((mut s, _)) = listener.accept() else { return };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut head, mut len) = (String::new(), 0usize);
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut b = vec![0; len];
                let _ = r.read_exact(&mut b);
                let _ = tx.send(format!("{head}\n{}", String::from_utf8_lossy(&b)));
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(&body);
            }
        });
        (base, rx)
    }

    fn api_render(base: &str, health: Arc<ApiHealth>) -> Arc<ApiRender> {
        let model = Arc::new(tts::ApiVoiceModel {
            id: "mock-voice".into(),
            name: "Mock voice".into(),
            api: crate::api_models::Api::new(crate::api_models::Kind::OpenAi, Some(base)).unwrap(),
            model: "tts-1".into(),
            voice: "alloy".into(),
        });
        Arc::new(ApiRender::new(model, "alloy".into(), 1.0, 1.0, health))
    }

    #[test]
    fn an_api_voice_says_each_sentence_with_one_request() {
        // 24 kHz 16-bit PCM: 100 samples per sentence.
        let pcm = vec![0x10u8; 200];
        let (base, requests) = speech_server(vec![(200, pcm.clone()), (200, pcm)]);
        let (stream, played, _) = test_stream();
        let health = Arc::new(ApiHealth::default());
        speak_streamed(&stream, api_render(&base, health.clone()), "Hello there. Second one.").unwrap();
        until(|| chunks(&played).len() == 2);
        let first = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(first.starts_with("POST /v1/audio/speech"), "{first}");
        assert!(first.contains("\"input\":\"Hello there.\"") && first.contains("\"voice\":\"alloy\""), "{first}");
        let second = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(second.contains("\"input\":\"Second one.\""), "{second}");
        assert!(!first.to_lowercase().contains("authorization"));
        assert_eq!(played.lock().unwrap().chunks[0].chars().count(), 100);
        assert!(!health.streak.load(Ordering::SeqCst));
    }

    #[test]
    fn a_failing_api_voice_falls_back_to_the_windows_voice_and_pauses() {
        let down = br#"{"error":{"message":"down"}}"#.to_vec();
        let (base, requests) = speech_server(vec![(500, down.clone()), (500, down)]);
        let (stream, played, _) = test_stream();
        let health = Arc::new(ApiHealth::default());
        // The Windows voice says it instead (rendered to memory, played on the test device).
        speak_streamed(&stream, api_render(&base, health.clone()), "Hello there. Second one.").unwrap();
        until(|| chunks(&played).len() == 2);
        assert!(played.lock().unwrap().chunks[0].chars().count() > 1000, "a Windows voice sentence");
        assert!(health.streak.load(Ordering::SeqCst));
        assert!(health.failed.lock().unwrap().as_ref().is_some_and(|(id, _)| id == "mock-voice"));
        // Only the first sentence asked the server; the rest of the speech, and the next one
        // within 30 s, go straight to the Windows voice.
        requests.recv_timeout(Duration::from_secs(5)).unwrap();
        speak_streamed(&stream, api_render(&base, health.clone()), "Third.").unwrap();
        until(|| chunks(&played).len() == 3);
        assert!(requests.recv_timeout(Duration::from_millis(300)).is_err());
    }
}

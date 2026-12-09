//! All WASAPI code: endpoint enumeration and shared-mode capture (microphone or loopback) as
//! 16 kHz mono f32.
//!
//! Capture asks Windows to convert (`AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`) to 16 kHz mono float.
//! If a device refuses that, it falls back to the device mix format and converts in software
//! (channel average, windowed-sinc low-pass, linear interpolation).
//!
//! A microphone opened as `default` follows Windows: when the default capture device changes,
//! the stream ends with [`Reopen::DefaultChanged`] so the caller reopens it.
//!
//! A chosen microphone that isn't active (unplugged, disabled, gone) is replaced by the Windows
//! default ([`CaptureInfo::fallback`]); that stream follows the default too, checks the chosen
//! one every 5 s and ends with [`Reopen::ChosenBack`] once it is active again.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG, ERROR_NOT_FOUND, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_UNSUPPORTED_FORMAT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDCLNT_STREAMOPTIONS_NONE, AUDIO_STREAM_CATEGORY, AudioCategory_Communications,
    AudioCategory_Other, AudioClientProperties, DEVICE_STATE, DEVICE_STATE_ACTIVE,
    DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED, DEVICE_STATEMASK_ALL,
    EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IAudioClient2, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture,
    eCommunications, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::core::{HRESULT, HSTRING, Interface, PWSTR};

/// Output rate of every stream.
pub const SAMPLE_RATE: u32 = 16_000;
/// Shared-mode buffer: 200 ms (in 100 ns units).
const BUFFER_HNS: i64 = 2_000_000;
const POLL: Duration = Duration::from_millis(10);
/// How often a stream opened as `default` checks whether Windows changed the default device.
const DEFAULT_CHECK: Duration = Duration::from_secs(2);
/// How often a fallback stream checks whether the chosen microphone is active again.
const CHOSEN_CHECK: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------------------------
// COM

struct Com {
    uninit: bool,
}

impl Com {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            // This thread already runs COM as STA; WASAPI works there too.
            return Ok(Self { uninit: false });
        }
        hr.ok().context("CoInitializeEx")?;
        Ok(Self { uninit: true })
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn take_pwstr(p: PWSTR) -> String {
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .context("creating IMMDeviceEnumerator")
}

fn device_id(device: &IMMDevice) -> Result<String> {
    Ok(take_pwstr(
        unsafe { device.GetId() }.context("IMMDevice::GetId")?,
    ))
}

fn friendly_name(device: &IMMDevice) -> String {
    let read = || -> Result<String> {
        unsafe {
            let store = device.OpenPropertyStore(STGM_READ)?;
            let mut value = store.GetValue(&PKEY_Device_FriendlyName)?;
            let s = PropVariantToStringAlloc(&value).map(take_pwstr);
            let _ = PropVariantClear(&mut value);
            Ok(s?)
        }
    };
    read().unwrap_or_else(|_| UNKNOWN_NAME.to_string())
}

// ---------------------------------------------------------------------------------------------
// Enumeration

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Flow {
    Capture,
    Render,
}

impl Flow {
    fn edataflow(self) -> EDataFlow {
        match self {
            Flow::Capture => eCapture,
            Flow::Render => eRender,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub flow: Flow,
    pub id: String,
    pub name: String,
    pub state: &'static str,
    pub default_console: bool,
    pub default_communications: bool,
}

fn state_name(s: DEVICE_STATE) -> &'static str {
    match s {
        DEVICE_STATE_ACTIVE => "active",
        DEVICE_STATE_DISABLED => "disabled",
        DEVICE_STATE_NOTPRESENT => "notpresent",
        DEVICE_STATE_UNPLUGGED => "unplugged",
        _ => "unknown",
    }
}

fn default_id(e: &IMMDeviceEnumerator, flow: Flow, role: ERole) -> Option<String> {
    let d = unsafe { e.GetDefaultAudioEndpoint(flow.edataflow(), role) }.ok()?;
    device_id(&d).ok()
}

/// Lists capture and render endpoints in every state. Enumeration only: no stream is opened.
pub fn list_endpoints() -> Result<Vec<Endpoint>> {
    let _com = Com::init()?;
    let e = enumerator()?;
    let mut out = Vec::new();
    for flow in [Flow::Capture, Flow::Render] {
        let console = default_id(&e, flow, eConsole);
        let comms = default_id(&e, flow, eCommunications);
        let all =
            unsafe { e.EnumAudioEndpoints(flow.edataflow(), DEVICE_STATE(DEVICE_STATEMASK_ALL)) }
                .context("EnumAudioEndpoints")?;
        for i in 0..unsafe { all.GetCount() }? {
            let d = unsafe { all.Item(i) }?;
            let id = device_id(&d)?;
            let state = unsafe { d.GetState() }.map(state_name).unwrap_or("unknown");
            out.push(Endpoint {
                flow,
                name: friendly_name(&d),
                state,
                default_console: console.as_deref() == Some(id.as_str()),
                default_communications: comms.as_deref() == Some(id.as_str()),
                id,
            });
        }
    }
    Ok(out)
}

/// `default`, an exact endpoint id, or one active endpoint's name: an exact (case-insensitive)
/// name first, else a case-insensitive substring of one name.
fn resolve_device(
    e: &IMMDeviceEnumerator,
    flow: Flow,
    selector: &str,
    role: ERole,
) -> Result<IMMDevice> {
    if selector.eq_ignore_ascii_case("default") {
        return unsafe { e.GetDefaultAudioEndpoint(flow.edataflow(), role) }
            .with_context(|| format!("no default {flow:?} endpoint"));
    }
    let active = unsafe { e.EnumAudioEndpoints(flow.edataflow(), DEVICE_STATE_ACTIVE) }?;
    let mut devices = Vec::new();
    let mut names = Vec::new();
    for i in 0..unsafe { active.GetCount() }? {
        let d = unsafe { active.Item(i) }?;
        if device_id(&d)? == selector {
            return Ok(d);
        }
        names.push(friendly_name(&d));
        devices.push(d);
    }
    let i = pick_by_name(&names, selector, flow)?;
    Ok(devices.swap_remove(i))
}

/// The indices in `names` that `selector` names: those equal to it (ignoring case), else those
/// that contain it (ignoring case).
fn name_matches<S: AsRef<str>>(names: &[S], selector: &str) -> Vec<usize> {
    let want = selector.to_lowercase();
    let lower: Vec<String> = names.iter().map(|n| n.as_ref().to_lowercase()).collect();
    let exact: Vec<usize> = (0..names.len()).filter(|&i| lower[i] == want).collect();
    if exact.is_empty() {
        (0..names.len()).filter(|&i| lower[i].contains(&want)).collect()
    } else {
        exact
    }
}

fn ambiguous<S: AsRef<str>>(names: &[S], found: &[usize], selector: &str, flow: Flow) -> anyhow::Error {
    let list: Vec<&str> = found.iter().map(|&i| names[i].as_ref()).collect();
    anyhow!(
        "{selector:?} matches several {flow:?} endpoints: {}; use more of the name or the id",
        list.join(", ")
    )
}

/// The index in `names` that `selector` picks: the name equal to it (ignoring case), else the
/// one name that contains it (ignoring case).
fn pick_by_name(names: &[String], selector: &str, flow: Flow) -> Result<usize> {
    match name_matches(names, selector)[..] {
        [i] => Ok(i),
        [] => bail!(
            "no active {flow:?} endpoint has the id or a name containing {selector:?} (see `roger devices`)"
        ),
        ref found => Err(ambiguous(names, found, selector, flow)),
    }
}

/// A capture endpoint as [`choose_microphone`] sees it.
#[derive(Debug, Clone)]
struct Candidate {
    id: String,
    name: String,
    active: bool,
}

/// Which microphone to open for a selector.
#[derive(Debug, PartialEq, Eq)]
enum Choice {
    /// `default` was asked for: the Windows default.
    Default,
    /// This active endpoint (an index into the candidates).
    Device(usize),
    /// The chosen microphone isn't active: the Windows default instead. `chosen` names the
    /// missing one for people (see [`CaptureInfo::fallback`]).
    Fallback { chosen: String },
}

/// How a missing microphone is named when Windows doesn't know its name.
const CHOSEN_MIC: &str = "the chosen microphone";
/// What [`friendly_name`] returns when the name can't be read.
const UNKNOWN_NAME: &str = "(unknown)";

/// The microphone `selector` (`default`, an endpoint id, or part of a name) stands for among
/// `endpoints`. An id or name that matches no active endpoint is a fallback to the Windows
/// default; a name that matches several active endpoints is an error.
fn choose_microphone(selector: &str, endpoints: &[Candidate]) -> Result<Choice> {
    if selector.eq_ignore_ascii_case("default") {
        return Ok(Choice::Default);
    }
    let missing = |name: &str| Choice::Fallback { chosen: missing_name(name) };
    if let Some(i) = endpoints.iter().position(|c| c.id == selector) {
        return Ok(if endpoints[i].active { Choice::Device(i) } else { missing(&endpoints[i].name) });
    }
    let (active, inactive): (Vec<usize>, Vec<usize>) = (0..endpoints.len()).partition(|&i| endpoints[i].active);
    let names = |of: &[usize]| -> Vec<&str> { of.iter().map(|&i| endpoints[i].name.as_str()).collect() };
    let active_names = names(&active);
    match name_matches(&active_names, selector)[..] {
        [k] => return Ok(Choice::Device(active[k])),
        [] => {}
        ref found => return Err(ambiguous(&active_names, found, selector, Flow::Capture)),
    }
    // Named after the one inactive endpoint it matches, else as typed (an id stays unnamed).
    Ok(match name_matches(&names(&inactive), selector)[..] {
        [k] => missing(&endpoints[inactive[k]].name),
        _ if selector.starts_with('{') => missing(UNKNOWN_NAME),
        _ => missing(selector),
    })
}

/// How a missing microphone called `name` (its endpoint name, or what the settings say) is named
/// to people.
fn missing_name(name: &str) -> String {
    if name == UNKNOWN_NAME { CHOSEN_MIC.to_string() } else { short_name(name).to_string() }
}

/// `s` with its first letter in upper case, to start a sentence with a microphone's name.
pub fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// The part of an endpoint name people say: `Mic/Inst (Studio USB Mic)` → `Studio USB
/// Mic`, `Rear Green In (Realtek(R) Audio)` → `Realtek(R) Audio`; a name not ending in a
/// bracketed part is kept whole.
pub fn short_name(name: &str) -> &str {
    let Some(inner_end) = name.strip_suffix(')') else { return name };
    let mut depth = 0;
    for (i, c) in inner_end.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' if depth == 0 => {
                let inner = inner_end[i + 1..].trim();
                return if i == 0 || inner.is_empty() { name } else { inner };
            }
            '(' => depth -= 1,
            _ => {}
        }
    }
    name
}

/// Every capture endpoint (any state) with its device, for [`choose_microphone`].
fn capture_candidates(e: &IMMDeviceEnumerator) -> Result<(Vec<Candidate>, Vec<IMMDevice>)> {
    let all = unsafe { e.EnumAudioEndpoints(eCapture, DEVICE_STATE(DEVICE_STATEMASK_ALL)) }
        .context("EnumAudioEndpoints")?;
    let mut candidates = Vec::new();
    let mut devices = Vec::new();
    for i in 0..unsafe { all.GetCount() }? {
        let d = unsafe { all.Item(i) }?;
        candidates.push(Candidate {
            id: device_id(&d)?,
            name: friendly_name(&d),
            active: unsafe { d.GetState() }.is_ok_and(|s| s == DEVICE_STATE_ACTIVE),
        });
        devices.push(d);
    }
    Ok((candidates, devices))
}

/// Whether `selector` now picks an active microphone, without opening anything: an id is one
/// `GetDevice` and its state; a name looks only at the active endpoints.
fn chosen_active(e: &IMMDeviceEnumerator, selector: &str) -> bool {
    let candidates = match unsafe { e.GetDevice(&HSTRING::from(selector)) } {
        Ok(d) => vec![Candidate {
            id: selector.to_string(),
            name: String::new(),
            active: unsafe { d.GetState() }.is_ok_and(|s| s == DEVICE_STATE_ACTIVE),
        }],
        Err(_) => active_candidates(e).unwrap_or_default(),
    };
    matches!(choose_microphone(selector, &candidates), Ok(Choice::Device(_)))
}

fn active_candidates(e: &IMMDeviceEnumerator) -> Result<Vec<Candidate>> {
    let active = unsafe { e.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) }?;
    let mut out = Vec::new();
    for i in 0..unsafe { active.GetCount() }? {
        let d = unsafe { active.Item(i) }?;
        out.push(Candidate { id: device_id(&d)?, name: friendly_name(&d), active: true });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Capture

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// `eConsole`: what the app always uses.
    Console,
    /// `eCommunications`: only for the S7 ducking probe.
    Communications,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// `AudioCategory_Other`: what the app always uses.
    Other,
    /// `AudioCategory_Communications`: only for the S7 ducking probe.
    Communications,
}

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// `default`, an endpoint id, or a name substring (see [`choose_microphone`]).
    pub device: String,
    pub role: Role,
    pub category: Category,
    /// Capture what a render endpoint plays (`device` then names a render endpoint).
    pub loopback: bool,
}

impl CaptureConfig {
    pub fn microphone(device: &str) -> Self {
        Self {
            device: device.to_string(),
            role: Role::Console,
            category: Category::Other,
            loopback: false,
        }
    }

    pub fn loopback(device: &str) -> Self {
        Self {
            loopback: true,
            ..Self::microphone(device)
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureInfo {
    pub device_id: String,
    pub device_name: String,
    /// How the device's format became 16 kHz mono f32.
    pub conversion: String,
    /// Non-fatal problems (e.g. the stream category could not be set).
    pub notes: Vec<String>,
    /// The chosen microphone (its [`short_name`]) when it isn't active and this stream is the
    /// Windows default instead.
    pub fallback: Option<String>,
}

impl CaptureInfo {
    /// `Studio USB Mic isn't connected: using Gaming Headset` for a fallback.
    pub fn fallback_note(&self) -> Option<String> {
        let chosen = self.fallback.as_deref()?;
        Some(format!("{} isn't connected: using {}", capitalized(chosen), short_name(&self.device_name)))
    }
}

/// Why a microphone stream ended on its own: open it again at once (no error state, no wait).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reopen {
    /// The stream follows the Windows default (`default`, or a fallback) and Windows changed
    /// the default microphone (`eCapture`, `eConsole`).
    DefaultChanged,
    /// The stream is a fallback and the chosen microphone is active again.
    ChosenBack,
    /// The device went away while in use (unplugged, disabled).
    DeviceLost,
}

impl std::fmt::Display for Reopen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Reopen::DefaultChanged => "the Windows default microphone changed",
            Reopen::ChosenBack => "the chosen microphone is connected again",
            Reopen::DeviceLost => "the microphone was disconnected",
        })
    }
}

impl std::error::Error for Reopen {}

enum Msg {
    Samples(Vec<f32>),
    Failed(String),
    Reopen(Reopen),
}

/// The error a message that ends the stream turns into.
fn ended(msg: Msg) -> anyhow::Error {
    match msg {
        Msg::Failed(e) => anyhow!("capture failed: {e}"),
        Msg::Reopen(why) => anyhow::Error::new(why),
        Msg::Samples(_) => anyhow!("capture stopped"),
    }
}

/// A running capture on its own thread (`THREAD_PRIORITY_HIGHEST`). Samples arrive as chunks of
/// 16 kHz mono f32, roughly every 10 ms. Dropping it stops the stream.
pub struct CaptureStream {
    rx: Receiver<Msg>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    info: CaptureInfo,
}

impl CaptureStream {
    pub fn start(cfg: CaptureConfig) -> Result<Self> {
        let (init_tx, init_rx) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || capture_thread(cfg, init_tx, tx, thread_stop))
            .context("spawning the capture thread")?;
        let info = match init_rx.recv() {
            Ok(Ok(info)) => info,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                bail!("capture thread ended during setup");
            }
        };
        Ok(Self {
            rx,
            stop,
            thread: Some(thread),
            info,
        })
    }

    pub fn info(&self) -> &CaptureInfo {
        &self.info
    }

    /// Next chunk; `Ok(None)` on timeout; an error if the device failed, or a [`Reopen`] when
    /// the stream should be opened again (default changed, chosen microphone back, device lost).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<Vec<f32>>> {
        match self.rx.recv_timeout(timeout) {
            Ok(Msg::Samples(s)) => Ok(Some(s)),
            Ok(msg) => Err(ended(msg)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(anyhow!("capture stopped")),
        }
    }

    /// Everything captured so far that hasn't been read, in one buffer.
    pub fn drain(&self) -> Result<Vec<f32>> {
        let mut all = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(Msg::Samples(s)) => all.extend_from_slice(&s),
                Ok(msg) => return Err(ended(msg)),
                Err(mpsc::TryRecvError::Empty) => return Ok(all),
                Err(mpsc::TryRecvError::Disconnected) => return Err(anyhow!("capture stopped")),
            }
        }
    }

    /// Reads until `n` samples have arrived.
    pub fn read_exact(&self, n: usize) -> Result<Vec<f32>> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            if let Some(chunk) = self.recv_timeout(Duration::from_secs(2))? {
                out.extend_from_slice(&chunk);
            } else {
                bail!("no audio from the device for 2 s");
            }
        }
        out.truncate(n);
        Ok(out)
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Opened {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    converter: Option<Converter>,
    info: CaptureInfo,
    /// Set when the microphone was opened as `default` or as a fallback.
    follow: Option<FollowDefault>,
}

/// What a stream on the Windows default needs to notice that Windows changed the default, and,
/// for a fallback, that the chosen microphone is back.
struct FollowDefault {
    enumerator: IMMDeviceEnumerator,
    role: ERole,
    opened_id: String,
    /// The selector of the chosen microphone this stream stands in for.
    chosen: Option<String>,
}

impl FollowDefault {
    /// Asks Windows for the current default capture device (one cheap COM call).
    fn moved(&self) -> bool {
        let current = default_id(&self.enumerator, Flow::Capture, self.role);
        default_moved(&self.opened_id, current.as_deref())
    }

    /// For a fallback: whether the chosen microphone is active again (no stream is opened).
    fn chosen_back(&self) -> bool {
        self.chosen.as_deref().is_some_and(|s| chosen_active(&self.enumerator, s))
    }
}

/// True when Windows now names another default device than the one the stream opened. No
/// default at all is not a change: the open stream then fails on its own (device invalidated).
fn default_moved(opened_id: &str, current_id: Option<&str>) -> bool {
    current_id.is_some_and(|c| c != opened_id)
}

/// Why [`pump`] returned without an error.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Stopped,
    Reopen(Reopen),
}

fn capture_thread(
    cfg: CaptureConfig,
    init_tx: SyncSender<Result<CaptureInfo>>,
    tx: Sender<Msg>,
    stop: Arc<AtomicBool>,
) {
    let com = match Com::init() {
        Ok(c) => c,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    unsafe {
        // The capture thread never drops frames.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut opened = match open(&cfg) {
        Ok(o) => o,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    let _ = init_tx.send(Ok(opened.info.clone()));
    match pump(&mut opened, &tx, &stop, cfg.loopback) {
        Ok(Ended::Stopped) => {}
        Ok(Ended::Reopen(why)) => {
            let _ = tx.send(Msg::Reopen(why));
        }
        Err(e) if device_gone(&e) => {
            let _ = tx.send(Msg::Reopen(Reopen::DeviceLost));
        }
        Err(e) => {
            let _ = tx.send(Msg::Failed(format!("{e:#}")));
        }
    }
    unsafe {
        let _ = opened.client.Stop();
    }
    drop(opened);
    drop(com);
}

fn float_mono_16k() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 1,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

fn activate(
    device: &IMMDevice,
    cfg: &CaptureConfig,
    notes: &mut Vec<String>,
) -> Result<IAudioClient> {
    let client2: IAudioClient2 = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| wasapi_error(e, "activating IAudioClient2"))?;
    if !cfg.loopback {
        let category: AUDIO_STREAM_CATEGORY = match cfg.category {
            Category::Other => AudioCategory_Other,
            Category::Communications => AudioCategory_Communications,
        };
        let props = AudioClientProperties {
            cbSize: size_of::<AudioClientProperties>() as u32,
            bIsOffload: false.into(),
            eCategory: category,
            Options: AUDCLNT_STREAMOPTIONS_NONE,
        };
        if let Err(e) = unsafe { client2.SetClientProperties(&props) } {
            notes.push(format!("could not set the stream category: {e}"));
        }
    }
    Ok(client2.cast()?)
}

const PRIVACY_BLOCKED: &str = "Windows privacy settings block the microphone \
     (Settings > Privacy > Microphone > Allow desktop apps)";
const DEVICE_IN_USE: &str = "another app is using the microphone exclusively";

/// Plain words for the failures the user can fix themselves; `None` for everything else.
fn plain_reason(hr: HRESULT) -> Option<&'static str> {
    if hr == E_ACCESSDENIED {
        Some(PRIVACY_BLOCKED)
    } else if hr == AUDCLNT_E_DEVICE_IN_USE {
        Some(DEVICE_IN_USE)
    } else {
        None
    }
}

/// True when `Initialize` refused the 16 kHz float format itself, so the device's mix format is
/// worth a try. Any other failure (privacy block, device in use, unplugged) would fail again.
fn format_refused(hr: HRESULT) -> bool {
    hr == AUDCLNT_E_UNSUPPORTED_FORMAT || hr == E_INVALIDARG
}

/// A WASAPI error as the user should read it: the plain reason if there is one, else the
/// Windows error under `what`.
fn wasapi_error(
    e: windows::core::Error,
    what: impl std::fmt::Display + Send + Sync + 'static,
) -> anyhow::Error {
    match plain_reason(e.code()) {
        Some(reason) => anyhow!(reason),
        None => anyhow::Error::new(e).context(what),
    }
}

/// True for a device that is gone: invalidated (unplugged or disabled while open) or not found.
fn gone(hr: HRESULT) -> bool {
    hr == AUDCLNT_E_DEVICE_INVALIDATED || hr == ERROR_NOT_FOUND.to_hresult()
}

/// Whether `e` comes from a device that is gone ([`gone`]).
fn device_gone(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<windows::core::Error>().is_some_and(|w| gone(w.code())))
}

/// Opens the stream `cfg` asks for. A microphone: the chosen one ([`choose_microphone`]), or the
/// Windows default when it isn't active or vanishes while being opened (a fallback); a stream
/// on the default follows it.
fn open(cfg: &CaptureConfig) -> Result<Opened> {
    let e = enumerator()?;
    let role = match cfg.role {
        Role::Console => eConsole,
        Role::Communications => eCommunications,
    };
    if cfg.loopback {
        return open_device(&resolve_device(&e, Flow::Render, &cfg.device, role)?, cfg);
    }
    let (candidates, devices) = capture_candidates(&e)?;
    let fallback = match choose_microphone(&cfg.device, &candidates)? {
        Choice::Default => None,
        Choice::Fallback { chosen } => Some(chosen),
        Choice::Device(i) => match open_device(&devices[i], cfg) {
            Err(err) if device_gone(&err) => Some(missing_name(&candidates[i].name)),
            result => return result,
        },
    };
    let what = match &fallback {
        Some(chosen) => format!("{} isn't connected, and the Windows default microphone", capitalized(chosen)),
        None => "the Windows default microphone".to_string(),
    };
    let default = unsafe { e.GetDefaultAudioEndpoint(eCapture, role) }
        .with_context(|| format!("{what} is missing"))?;
    let mut opened = open_device(&default, cfg).with_context(|| format!("{what} failed"))?;
    opened.follow = Some(FollowDefault {
        role,
        opened_id: opened.info.device_id.clone(),
        chosen: fallback.is_some().then(|| cfg.device.clone()),
        enumerator: e,
    });
    opened.info.fallback = fallback;
    Ok(opened)
}

/// Opens `device` (shared mode, 16 kHz mono f32), following nothing.
fn open_device(device: &IMMDevice, cfg: &CaptureConfig) -> Result<Opened> {
    let mut notes = Vec::new();
    let mut info = CaptureInfo {
        device_id: device_id(device)?,
        device_name: friendly_name(device),
        conversion: String::new(),
        notes: Vec::new(),
        fallback: None,
    };
    let loop_flag = if cfg.loopback {
        AUDCLNT_STREAMFLAGS_LOOPBACK
    } else {
        0
    };

    let client = activate(device, cfg, &mut notes)?;
    let fmt = float_mono_16k();
    let auto = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            loop_flag
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_HNS,
            0,
            &fmt,
            None,
        )
    };
    let (client, converter) = match auto {
        Ok(()) => {
            info.conversion =
                "Windows (AUTOCONVERTPCM | SRC_DEFAULT_QUALITY) to 16 kHz mono float".into();
            (client, None)
        }
        Err(auto_err) if !format_refused(auto_err.code()) => {
            return Err(wasapi_error(
                auto_err,
                "IAudioClient::Initialize (16 kHz mono float)",
            ));
        }
        Err(auto_err) => {
            // A failed Initialize leaves the client unusable: activate a fresh one.
            drop(client);
            let client = activate(device, cfg, &mut Vec::new())?;
            let mix = unsafe { client.GetMixFormat() }.context("GetMixFormat")?;
            let parsed = unsafe { parse_wave_format(mix) };
            let init = parsed.as_ref().ok().map(|_| unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    loop_flag,
                    BUFFER_HNS,
                    0,
                    mix,
                    None,
                )
            });
            unsafe { CoTaskMemFree(Some(mix as *const _)) };
            let input = parsed.with_context(|| {
                format!("16 kHz conversion refused ({auto_err}) and the mix format is unusable")
            })?;
            if let Some(Err(mix_err)) = init {
                return Err(wasapi_error(
                    mix_err,
                    format!("16 kHz conversion refused ({auto_err}); mix format also failed"),
                ));
            }
            info.conversion = format!(
                "software from the mix format ({} Hz, {} ch, {:?}); Windows refused 16 kHz: {auto_err}",
                input.sample_rate, input.channels, input.sample
            );
            (client, Some(Converter::new(input)))
        }
    };
    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.context("GetService(IAudioCaptureClient)")?;
    unsafe { client.Start() }.context("IAudioClient::Start")?;
    info.notes = notes;
    Ok(Opened {
        client,
        capture,
        converter,
        info,
        follow: None,
    })
}

/// A loopback stream with no packets for this long is treated as "nothing plays".
const LOOPBACK_GAP: Duration = Duration::from_millis(200);

/// Silence (in samples) that keeps a loopback stream on wall-clock time. Loopback delivers no
/// packets while nothing plays, so after [`LOOPBACK_GAP`] without packets the stream is topped up
/// to `elapsed`. Never while packets flow: device-clock drift must not insert gaps into audio.
fn loopback_fill(elapsed: Duration, sent: u64, since_packet: Duration) -> u64 {
    if since_packet < LOOPBACK_GAP {
        return 0;
    }
    let expected = (elapsed.as_secs_f64() * f64::from(SAMPLE_RATE)) as u64;
    expected.saturating_sub(sent)
}

fn pump(o: &mut Opened, tx: &Sender<Msg>, stop: &AtomicBool, loopback: bool) -> Result<Ended> {
    let started = Instant::now();
    let mut last_packet = started;
    let mut sent: u64 = 0;
    let mut next_default_check = started + DEFAULT_CHECK;
    let mut next_chosen_check = started + CHOSEN_CHECK;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(POLL);
        let mut out = Vec::new();
        loop {
            let packet = unsafe { o.capture.GetNextPacketSize() }.context("GetNextPacketSize")?;
            if packet == 0 {
                break;
            }
            last_packet = Instant::now();
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            unsafe {
                o.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
            }
            .context("GetBuffer")?;
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
            let frames_us = frames as usize;
            match o.converter.as_mut() {
                None if silent => out.resize(out.len() + frames_us, 0.0),
                None => out.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(data as *const f32, frames_us)
                }),
                Some(c) if silent => c.process_silence(frames_us, &mut out),
                Some(c) => {
                    let bytes = unsafe {
                        std::slice::from_raw_parts(data, frames_us * c.input.block_align)
                    };
                    c.process(bytes, &mut out);
                }
            }
            unsafe { o.capture.ReleaseBuffer(frames) }.context("ReleaseBuffer")?;
        }
        if loopback && out.is_empty() {
            let fill = loopback_fill(started.elapsed(), sent, last_packet.elapsed());
            out.resize(fill as usize, 0.0);
        }
        if !out.is_empty() {
            sent += out.len() as u64;
            if tx.send(Msg::Samples(out)).is_err() {
                break;
            }
        }
        let now = Instant::now();
        if now >= next_default_check {
            next_default_check = now + DEFAULT_CHECK;
            if o.follow.as_ref().is_some_and(FollowDefault::moved) {
                return Ok(Ended::Reopen(Reopen::DefaultChanged));
            }
        }
        if now >= next_chosen_check {
            next_chosen_check = now + CHOSEN_CHECK;
            if o.follow.as_ref().is_some_and(FollowDefault::chosen_back) {
                return Ok(Ended::Reopen(Reopen::ChosenBack));
            }
        }
    }
    Ok(Ended::Stopped)
}

// ---------------------------------------------------------------------------------------------
// Software conversion (fallback only)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleKind {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputFormat {
    pub sample: SampleKind,
    pub channels: usize,
    pub sample_rate: u32,
    pub block_align: usize,
}

/// Reads a `WAVEFORMATEX` (or `WAVEFORMATEXTENSIBLE`) into an [`InputFormat`].
///
/// # Safety
/// `f` must point to a valid format block (as returned by `GetMixFormat`).
unsafe fn parse_wave_format(f: *const WAVEFORMATEX) -> Result<InputFormat> {
    let base = unsafe { std::ptr::read_unaligned(f) };
    let tag = u32::from(base.wFormatTag);
    let (is_float, is_pcm) = if tag == WAVE_FORMAT_EXTENSIBLE && base.cbSize >= 22 {
        let ext = unsafe { std::ptr::read_unaligned(f as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        (
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            sub == KSDATAFORMAT_SUBTYPE_PCM,
        )
    } else {
        (tag == WAVE_FORMAT_IEEE_FLOAT, tag == 1)
    };
    let channels = usize::from(base.nChannels);
    let block_align = usize::from(base.nBlockAlign);
    if channels == 0 || block_align == 0 || block_align % channels != 0 {
        bail!("bad format: {channels} channels, block align {block_align}");
    }
    let sample = match (block_align / channels, is_float, is_pcm) {
        (4, true, _) => SampleKind::F32,
        (2, _, true) => SampleKind::I16,
        (3, _, true) => SampleKind::I24,
        (4, _, true) => SampleKind::I32,
        (bytes, _, _) => bail!("unsupported sample format (tag {tag}, {bytes} bytes per sample)"),
    };
    Ok(InputFormat {
        sample,
        channels,
        sample_rate: base.nSamplesPerSec,
        block_align,
    })
}

/// Interleaved device samples to 16 kHz mono f32.
pub struct Converter {
    pub input: InputFormat,
    resampler: Resampler,
    mono: Vec<f32>,
}

impl Converter {
    pub fn new(input: InputFormat) -> Self {
        Self {
            input,
            resampler: Resampler::new(input.sample_rate, SAMPLE_RATE),
            mono: Vec::new(),
        }
    }

    pub fn process(&mut self, bytes: &[u8], out: &mut Vec<f32>) {
        let size = self.input.block_align / self.input.channels;
        self.mono.clear();
        for frame in bytes.chunks_exact(self.input.block_align) {
            let sum: f32 = frame
                .chunks_exact(size)
                .map(|s| decode(self.input.sample, s))
                .sum();
            self.mono.push(sum / self.input.channels as f32);
        }
        self.resampler.process(&self.mono, out);
    }

    pub fn process_silence(&mut self, frames: usize, out: &mut Vec<f32>) {
        self.mono.clear();
        self.mono.resize(frames, 0.0);
        self.resampler.process(&self.mono, out);
    }
}

fn decode(kind: SampleKind, b: &[u8]) -> f32 {
    match kind {
        SampleKind::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        SampleKind::I16 => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0,
        SampleKind::I24 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
        SampleKind::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
    }
}

/// Streaming resampler: windowed-sinc low-pass (when downsampling) and linear interpolation.
pub struct Resampler {
    step: f64,
    taps: Vec<f32>,
    history: Vec<f32>,
    filtered: Vec<f32>,
    pos: f64,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        let taps = if from > to {
            // Cutoff at 45% of the output rate, Blackman window, 95 taps.
            let n = 95usize;
            let fc = 0.45 * f64::from(to) / f64::from(from);
            let mid = (n - 1) as f64 / 2.0;
            let mut t: Vec<f64> = (0..n)
                .map(|i| {
                    let x = i as f64 - mid;
                    let sinc = if x == 0.0 {
                        2.0 * fc
                    } else {
                        (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x)
                    };
                    let w = 0.42
                        - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos()
                        + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos();
                    sinc * w
                })
                .collect();
            let sum: f64 = t.iter().sum();
            t.iter_mut().for_each(|v| *v /= sum);
            t.into_iter().map(|v| v as f32).collect()
        } else {
            vec![1.0]
        };
        Self {
            step: f64::from(from) / f64::from(to),
            history: vec![0.0; taps.len() - 1],
            taps,
            filtered: Vec::new(),
            pos: 0.0,
        }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let keep = self.taps.len() - 1;
        self.history.extend_from_slice(input);
        for w in self.history.windows(self.taps.len()) {
            let y: f32 = w
                .iter()
                .zip(self.taps.iter().rev())
                .map(|(a, b)| a * b)
                .sum();
            self.filtered.push(y);
        }
        let drop = self.history.len() - keep;
        self.history.drain(..drop);
        while self.pos + 1.0 < self.filtered.len() as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            out.push(self.filtered[i] * (1.0 - frac) + self.filtered[i + 1] * frac);
            self.pos += self.step;
        }
        let used = (self.pos.floor() as usize).min(self.filtered.len());
        self.filtered.drain(..used);
        self.pos -= used as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f32, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * hz / rate as f32).sin())
            .collect()
    }

    fn rms(s: &[f32]) -> f32 {
        (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt()
    }

    #[test]
    fn resampler_48k_keeps_speech_band_and_length() {
        let input = sine(48_000, 1000.0, 1.0);
        let mut r = Resampler::new(48_000, 16_000);
        let mut out = Vec::new();
        for chunk in input.chunks(480) {
            r.process(chunk, &mut out);
        }
        assert!((out.len() as i64 - 16_000).abs() <= 2, "{}", out.len());
        let a = rms(&out[1000..15_000]);
        assert!((a - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02, "{a}");
    }

    #[test]
    fn resampler_removes_what_would_alias() {
        // 10 kHz at 48 kHz would fold to 6 kHz at 16 kHz without the low-pass.
        let input = sine(48_000, 10_000.0, 0.5);
        let mut r = Resampler::new(48_000, 16_000);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        assert!(rms(&out[500..7500]) < 0.01, "{}", rms(&out[500..7500]));
    }

    #[test]
    fn resampler_44k1_length() {
        let input = vec![0.0f32; 44_100 * 2];
        let mut r = Resampler::new(44_100, 16_000);
        let mut out = Vec::new();
        for chunk in input.chunks(441) {
            r.process(chunk, &mut out);
        }
        assert!((out.len() as i64 - 32_000).abs() <= 2, "{}", out.len());
    }

    #[test]
    fn same_rate_is_passthrough() {
        let mut r = Resampler::new(16_000, 16_000);
        let mut out = Vec::new();
        r.process(&[0.1, 0.2, 0.3], &mut out);
        r.process(&[0.4], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn loopback_fill_only_in_gaps() {
        let ms = Duration::from_millis;
        // Packets still flowing but 300 ms behind the wall clock (device-clock drift): no
        // silence may be inserted into the audio.
        assert_eq!(loopback_fill(ms(60_000), 60 * 16_000 - 4_800, ms(10)), 0);
        // Nothing played for 250 ms: top up to the wall clock.
        assert_eq!(loopback_fill(ms(2_000), 28_000, ms(250)), 4_000);
        // Ahead of the wall clock: nothing to add.
        assert_eq!(loopback_fill(ms(1_000), 20_000, ms(500)), 0);
    }

    #[test]
    fn converter_averages_channels_and_decodes_formats() {
        let fmt = InputFormat {
            sample: SampleKind::I16,
            channels: 2,
            sample_rate: 16_000,
            block_align: 4,
        };
        let mut c = Converter::new(fmt);
        let mut bytes = Vec::new();
        for _ in 0..4 {
            bytes.extend_from_slice(&16384i16.to_le_bytes());
            bytes.extend_from_slice(&0i16.to_le_bytes());
        }
        let mut out = Vec::new();
        c.process(&bytes, &mut out);
        assert_eq!(out, vec![0.25; 3]);

        assert_eq!(decode(SampleKind::F32, &0.5f32.to_le_bytes()), 0.5);
        assert_eq!(decode(SampleKind::I24, &[0x00, 0x00, 0x40]), 0.5);
        assert_eq!(decode(SampleKind::I24, &[0x00, 0x00, 0xC0]), -0.5);
        assert_eq!(decode(SampleKind::I32, &(1i32 << 30).to_le_bytes()), 0.5);
    }

    #[test]
    fn parses_extensible_float_and_pcm16() {
        let mut ext = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 384_000,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            ..Default::default()
        };
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        let f = unsafe { parse_wave_format(&ext as *const _ as *const WAVEFORMATEX) }.unwrap();
        assert_eq!(
            f,
            InputFormat {
                sample: SampleKind::F32,
                channels: 2,
                sample_rate: 48_000,
                block_align: 8
            }
        );
        let pcm = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 1,
            nSamplesPerSec: 44_100,
            nAvgBytesPerSec: 88_200,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let f = unsafe { parse_wave_format(&pcm) }.unwrap();
        assert_eq!(f.sample, SampleKind::I16);
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_exact_name_wins_over_substrings() {
        let n = names(&["Microphone (USB Audio Device)", "Microphone", "Headset Microphone"]);
        assert_eq!(pick_by_name(&n, "microphone", Flow::Capture).unwrap(), 1);
        assert_eq!(pick_by_name(&n, "MICROPHONE", Flow::Capture).unwrap(), 1);
        // No exact name: one substring match still works, several are ambiguous.
        assert_eq!(pick_by_name(&n, "usb", Flow::Capture).unwrap(), 0);
        let err = pick_by_name(&n, "mic", Flow::Capture).unwrap_err().to_string();
        assert!(err.contains("several"), "{err}");
        assert!(err.contains("Headset Microphone"), "{err}");
        let err = pick_by_name(&n, "realtek", Flow::Capture).unwrap_err().to_string();
        assert!(err.contains("no active"), "{err}");
        // Two endpoints with the same exact name stay ambiguous.
        let twins = names(&["Mic", "Mic", "Mic 2"]);
        assert!(pick_by_name(&twins, "mic", Flow::Capture).is_err());
    }

    #[test]
    fn only_a_refused_format_falls_back_to_the_mix_format() {
        assert!(format_refused(AUDCLNT_E_UNSUPPORTED_FORMAT));
        assert!(format_refused(E_INVALIDARG));
        assert!(!format_refused(E_ACCESSDENIED));
        assert!(!format_refused(AUDCLNT_E_DEVICE_IN_USE));
    }

    #[test]
    fn privacy_block_and_exclusive_use_are_said_plainly() {
        let text = |hr: HRESULT| format!("{:#}", wasapi_error(hr.into(), "IAudioClient::Initialize"));
        assert_eq!(
            text(E_ACCESSDENIED),
            "Windows privacy settings block the microphone \
             (Settings > Privacy > Microphone > Allow desktop apps)"
        );
        assert_eq!(
            text(AUDCLNT_E_DEVICE_IN_USE),
            "another app is using the microphone exclusively"
        );
        let other = text(AUDCLNT_E_UNSUPPORTED_FORMAT);
        assert!(other.starts_with("IAudioClient::Initialize: "), "{other}");
        assert!(!other.contains("16 kHz conversion refused"), "{other}");
    }

    #[test]
    fn only_another_default_counts_as_a_change() {
        assert!(default_moved("{usb}", Some("{realtek}")));
        assert!(!default_moved("{usb}", Some("{usb}")));
        assert!(!default_moved("{usb}", None));
    }

    #[test]
    fn a_reopen_reaches_the_reader_as_its_reason() {
        let (tx, rx) = mpsc::channel();
        let stream = CaptureStream {
            rx,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            info: CaptureInfo {
                device_id: "{usb}".into(),
                device_name: "USB".into(),
                conversion: String::new(),
                notes: Vec::new(),
                fallback: None,
            },
        };
        tx.send(Msg::Samples(vec![0.5])).unwrap();
        tx.send(Msg::Reopen(Reopen::DefaultChanged)).unwrap();
        assert_eq!(stream.recv_timeout(Duration::ZERO).unwrap(), Some(vec![0.5]));
        let err = stream.recv_timeout(Duration::ZERO).unwrap_err();
        assert_eq!(err.downcast_ref::<Reopen>(), Some(&Reopen::DefaultChanged), "{err:#}");
        assert_eq!(err.to_string(), "the Windows default microphone changed");

        tx.send(Msg::Reopen(Reopen::ChosenBack)).unwrap();
        assert_eq!(stream.drain().unwrap_err().downcast_ref::<Reopen>(), Some(&Reopen::ChosenBack));
        tx.send(Msg::Failed("unplugged".into())).unwrap();
        let err = stream.recv_timeout(Duration::ZERO).unwrap_err();
        assert!(err.downcast_ref::<Reopen>().is_none());
    }

    fn mic(id: &str, name: &str, active: bool) -> Candidate {
        Candidate { id: id.into(), name: name.into(), active }
    }

    /// This PC's microphones as `roger devices --all` lists them, the Studio unplugged.
    fn devices() -> Vec<Candidate> {
        vec![
            mic("{hd1}", "Microphone (High Definition Audio Device)", false),
            mic("{headset}", "Microphone (Gaming Headset)", true),
            mic("{realtek}", "Microphone (Realtek(R) Audio)", false),
            mic("{mix}", "Stereo Mix (Realtek(R) Audio)", true),
            mic("{studio}", "Mic/Inst (Studio USB Mic)", false),
            mic("{hd2}", "Microphone (High Definition Audio Device)", false),
            mic("{gone}", "(unknown)", false),
        ]
    }

    fn fallback(chosen: &str) -> Choice {
        Choice::Fallback { chosen: chosen.into() }
    }

    #[test]
    fn a_chosen_microphone_that_isnt_active_falls_back_to_the_default() {
        let d = devices();
        let choose = |s: &str| choose_microphone(s, &d).unwrap();
        assert_eq!(choose("default"), Choice::Default);
        assert_eq!(choose("Default"), Choice::Default);
        // By id: active opens it; any other state (or gone from Windows) falls back.
        assert_eq!(choose("{headset}"), Choice::Device(1));
        assert_eq!(choose("{studio}"), fallback("Studio USB Mic"));
        assert_eq!(choose("{realtek}"), fallback("Realtek(R) Audio"));
        assert_eq!(choose("{gone}"), fallback("the chosen microphone"));
        assert_eq!(choose("{0.0.1.00000000}.{nowhere}"), fallback("the chosen microphone"));
        // By name: active endpoints first, then the inactive one it names, else as typed.
        assert_eq!(choose("headset"), Choice::Device(1));
        assert_eq!(choose("studio"), fallback("Studio USB Mic"));
        assert_eq!(choose("High Definition"), fallback("High Definition"));
        assert_eq!(choose("blue yeti"), fallback("blue yeti"));
        // Back again: the same choice opens it.
        let mut back = devices();
        back[4].active = true;
        assert_eq!(choose_microphone("{studio}", &back).unwrap(), Choice::Device(4));
        assert_eq!(choose_microphone("studio", &back).unwrap(), Choice::Device(4));
    }

    #[test]
    fn a_name_naming_several_active_microphones_is_an_error() {
        let mut d = devices();
        assert_eq!(choose_microphone("microphone", &d).unwrap(), Choice::Device(1));
        d.push(mic("{cam}", "Microphone (USB 2.0 Camera)", true));
        let err = choose_microphone("microphone", &d).err().unwrap().to_string();
        assert!(err.contains("several"), "{err}");
        assert!(err.contains("USB 2.0 Camera"), "{err}");
        // The id still picks one.
        assert_eq!(choose_microphone("{cam}", &d).unwrap(), Choice::Device(7));
    }

    #[test]
    fn short_names_are_the_bracketed_part() {
        assert_eq!(short_name("Mic/Inst (Studio USB Mic)"), "Studio USB Mic");
        assert_eq!(short_name("Microphone (Gaming Headset)"), "Gaming Headset");
        assert_eq!(short_name("Rear Green In (Realtek(R) Audio)"), "Realtek(R) Audio");
        assert_eq!(short_name("Microphone"), "Microphone");
        assert_eq!(short_name("(unknown)"), "(unknown)");
        assert_eq!(short_name("Mic ()"), "Mic ()");
        assert_eq!(short_name("Mic (a))"), "Mic (a))");
    }

    #[test]
    fn a_fallback_says_what_is_missing_and_what_is_used() {
        let mut info = CaptureInfo {
            device_id: "{headset}".into(),
            device_name: "Microphone (Gaming Headset)".into(),
            conversion: String::new(),
            notes: Vec::new(),
            fallback: None,
        };
        assert_eq!(info.fallback_note(), None);
        info.fallback = Some("Studio USB Mic".into());
        assert_eq!(
            info.fallback_note().as_deref(),
            Some("Studio USB Mic isn't connected: using Gaming Headset")
        );
        info.fallback = Some("the chosen microphone".into());
        assert_eq!(
            info.fallback_note().as_deref(),
            Some("The chosen microphone isn't connected: using Gaming Headset")
        );
        assert_eq!(capitalized("blue yeti"), "Blue yeti");
        assert_eq!(capitalized(""), "");
    }

    #[test]
    fn only_a_vanished_device_counts_as_gone() {
        assert!(gone(AUDCLNT_E_DEVICE_INVALIDATED));
        assert!(gone(ERROR_NOT_FOUND.to_hresult()));
        assert!(!gone(AUDCLNT_E_DEVICE_IN_USE));
        assert!(!gone(E_ACCESSDENIED));
        let wrapped = anyhow::Error::new(windows::core::Error::from(AUDCLNT_E_DEVICE_INVALIDATED))
            .context("GetNextPacketSize");
        assert!(device_gone(&wrapped));
        assert!(!device_gone(&wasapi_error(AUDCLNT_E_DEVICE_IN_USE.into(), "Initialize")));
    }
}

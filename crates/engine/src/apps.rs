//! Programs and games on this PC that can be opened by name ("open league of legends").
//!
//! The index comes from three places:
//! - the Shell's Apps folder (what the Start menu and `Get-StartApps` list), enumerated with COM
//!   on its own thread; opened as `shell:AppsFolder\<id>`. Web links (http, https, mailto) and
//!   uninstallers, help files, readmes and "website" entries are left out;
//! - Steam: every library in `libraryfolders.vdf` under the install folder from the registry,
//!   each `appmanifest_*.acf`; opened as `steam://rungameid/<appid>`. Redistributables, Proton,
//!   SteamVR and Steam Linux Runtime tools and dedicated servers are left out;
//! - Epic: the launcher's `*.item` manifests; opened with the launcher's own launch link. Add-ons
//!   (another game's content) and unfinished installs are left out.
//!
//! One entry is kept per normalized name: a Steam or Epic game over its Start menu shortcut, and
//! among Start entries one whose program exists, named like its file, over the others.
//!
//! For live tests, `ROGERROGER_APPS_EXTRA` names a JSON file `[{"name", "target"}]` whose
//! entries join the index (a target may be a `.vbs` file: Windows Script Host runs it without
//! a window). They win over any other entry with the same name.
//!
//! [`launch`] uses `ShellExecuteExW` without any error UI and checks the target first: a file
//! must exist and have a program that opens it, a link's scheme must be registered. It never
//! touches focus (hard rule 1): the opened program shows itself as Windows lets it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Shell::{
    ASSOCF_INIT_IGNOREUNKNOWN, ASSOCF_NOTRUNCATE, ASSOCSTR_COMMAND, AssocQueryStringW,
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SHGetKnownFolderItem,
    SHGetKnownFolderPath, SIGDN, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR, w};

use crate::applog;
use crate::omp::{name_words, normalized_distance};

/// Test hook: a JSON file `[{"name", "target"}]` merged into the index.
pub const EXTRA_ENV: &str = "ROGERROGER_APPS_EXTRA";
/// The index is rebuilt in the background when it is older than this.
const REFRESH: Duration = Duration::from_secs(10 * 60);
/// How long the very first [`Apps::find`] waits for the index.
const FIRST_WAIT: Duration = Duration::from_secs(2);
/// Most matches [`Found::Several`] holds, and names [`Found::None`] suggests.
const MAX_SEVERAL: usize = 5;
const MAX_CLOSEST: usize = 3;
/// Same as the session names in omp.rs: edit distance / longer length.
const MAX_DISTANCE: f64 = 0.34;
const EPS: f64 = 1e-9;
const APPS_FOLDER: &str = "shell:AppsFolder\\";

/// Where an [`App`] was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The Start menu (the Shell's Apps folder).
    Start,
    Steam,
    Epic,
    /// [`EXTRA_ENV`] (tests).
    Extra,
}

/// A program or game that can be opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct App {
    /// As shown in the Start menu or the launcher.
    pub name: String,
    pub source: Source,
    /// What [`launch`] opens: `shell:AppsFolder\<id>`, `steam://rungameid/<appid>`, an Epic
    /// launch link, or (extras) a file path.
    pub target: String,
}

/// What [`Apps::find`] makes of a spoken name.
#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    One(App),
    /// Equally good matches (at most 5), by name.
    Several(Vec<App>),
    /// Nothing close enough; up to 3 names that come nearest, the nearest first.
    None { closest: Vec<String> },
    /// The first index is still being built (it took longer than 2 s): ask again shortly.
    Loading,
}

/// The process-wide app index: built in the background at first use, rebuilt every 10 minutes.
pub struct Apps;

impl Apps {
    /// Every app in the index, by name; empty while the first index is still being built.
    pub fn list() -> Vec<App> {
        INDEX.snapshot().map(|apps| apps.to_vec()).unwrap_or_default()
    }

    /// The app `query` names (see [`find_in`]). Takes well under 50 ms once the first index is
    /// built; the very first call waits up to 2 s for it, else [`Found::Loading`].
    pub fn find(query: &str) -> Found {
        match INDEX.snapshot() {
            Some(apps) => find_in(&apps, query),
            None => Found::Loading,
        }
    }
}

static INDEX: LazyLock<Arc<Cache>> = LazyLock::new(|| Cache::new(build_index, REFRESH, FIRST_WAIT));

// ---------------------------------------------------------------------------------------------
// Cache

struct Cache {
    build: fn() -> Vec<App>,
    refresh: Duration,
    first_wait: Duration,
    slot: Mutex<Slot>,
    ready: Condvar,
}

#[derive(Default)]
struct Slot {
    apps: Option<Arc<Vec<App>>>,
    built: Option<Instant>,
    building: bool,
}

impl Cache {
    fn new(build: fn() -> Vec<App>, refresh: Duration, first_wait: Duration) -> Arc<Cache> {
        Arc::new(Cache { build, refresh, first_wait, slot: Mutex::default(), ready: Condvar::new() })
    }

    /// The current index (starting a rebuild in the background when it is old); `None` when the
    /// first one isn't ready within `first_wait`.
    fn snapshot(self: &Arc<Self>) -> Option<Arc<Vec<App>>> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let stale = slot.built.is_none_or(|at| at.elapsed() >= self.refresh);
        if stale && !slot.building {
            slot.building = true;
            let cache = Arc::clone(self);
            if let Err(e) = thread::Builder::new().name("apps-index".into()).spawn(move || cache.rebuild()) {
                applog::write(&format!("apps: couldn't start the index thread: {e}"));
                slot.building = false;
            }
        }
        if slot.apps.is_none() && slot.building {
            slot = self
                .ready
                .wait_timeout_while(slot, self.first_wait, |s| s.apps.is_none() && s.building)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        slot.apps.clone()
    }

    /// Builds the index into the slot; a build that panics keeps the previous index (an empty
    /// one at first) until the next refresh.
    fn rebuild(&self) {
        let built = std::panic::catch_unwind(self.build).ok();
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(apps) = built {
            slot.apps = Some(Arc::new(apps));
        } else {
            applog::write("apps: building the index panicked");
            slot.apps.get_or_insert_with(Default::default);
        }
        slot.built = Some(Instant::now());
        slot.building = false;
        self.ready.notify_all();
    }
}

// ---------------------------------------------------------------------------------------------
// Matching

/// The app `query` names, by normalized words (lower case, punctuation as spaces, number words
/// as digits: "risk of rain two" is "Risk of Rain 2"), trying in turn:
/// 1. the exact name;
/// 2. names whose words start with the query's words, in order ("league" → "League of Legends",
///    "chrome" → "Google Chrome"); a number must match whole. Best: the fewest query words that
///    only start a name word ("word" → "Microsoft Word" over "WordPad"), then the fewest extra
///    name words ("discord" → "Discord" over "Discord Canary");
/// 3. close-sounding names (edit distance / length ≤ 0.34, with and without spaces, against the
///    whole name or a run of as many name words as the query has; different numbers never
///    match): the smallest distance, then the fewest extra name words.
///
/// Ties are [`Found::Several`]; no match is [`Found::None`] with the nearest names.
pub fn find_in(apps: &[App], query: &str) -> Found {
    let q = name_words(query);
    if q.is_empty() {
        return Found::None { closest: Vec::new() };
    }
    let names: Vec<Vec<String>> = apps.iter().map(|a| name_words(&a.name)).collect();

    let exact: Vec<(Key, &App)> = apps.iter().zip(&names).filter(|(_, n)| **n == q).map(|(a, _)| ((0.0, 0), a)).collect();
    if !exact.is_empty() {
        return best(exact);
    }

    let prefixed: Vec<(Key, &App)> = apps
        .iter()
        .zip(&names)
        .filter_map(|(a, n)| Some(((prefix_match(&q, n)? as f64, n.len() - q.len()), a)))
        .collect();
    if !prefixed.is_empty() {
        return best(prefixed);
    }

    let query = Forms::new(&q);
    let fuzzy: Vec<(Key, &App)> = apps
        .iter()
        .zip(&names)
        .filter_map(|(a, n)| {
            let d = nearest(&query, n, true)?;
            (d <= MAX_DISTANCE + EPS).then(|| ((d, n.len().saturating_sub(q.len())), a))
        })
        .collect();
    if !fuzzy.is_empty() {
        return best(fuzzy);
    }

    let mut scored: Vec<(f64, &str)> =
        apps.iter().zip(&names).filter_map(|(a, n)| Some((nearest(&query, n, false)?, a.name.as_str()))).collect();
    scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let mut closest: Vec<String> = Vec::new();
    for (_, name) in scored {
        if closest.len() == MAX_CLOSEST {
            break;
        }
        if !closest.iter().any(|c| c == name) {
            closest.push(name.to_string());
        }
    }
    Found::None { closest }
}

/// Lower is better: (distance or partial-word count, extra name words).
type Key = (f64, usize);

/// The candidates with the lowest key: one, or several by name.
fn best(cands: Vec<(Key, &App)>) -> Found {
    let Some(&(top, _)) = cands.iter().min_by(|a, b| a.0.0.total_cmp(&b.0.0).then(a.0.1.cmp(&b.0.1))) else {
        return Found::None { closest: Vec::new() };
    };
    let mut tied: Vec<App> =
        cands.into_iter().filter(|(k, _)| (k.0 - top.0).abs() <= EPS && k.1 == top.1).map(|(_, a)| a.clone()).collect();
    if tied.len() == 1 {
        return Found::One(tied.remove(0));
    }
    tied.sort_by_cached_key(|a| a.name.to_lowercase());
    tied.truncate(MAX_SEVERAL);
    Found::Several(tied)
}

/// When every query word starts a name word, in order: how many only start one (are not the
/// whole word). Numbers must be whole.
fn prefix_match(query: &[String], name: &[String]) -> Option<usize> {
    if name.len() < query.len() {
        return None;
    }
    let mut rest = name.iter();
    let mut partial = 0;
    for q in query {
        let number = q.chars().all(|c| c.is_ascii_digit());
        loop {
            let n = rest.next()?;
            if n == q {
                break;
            }
            if !number && n.starts_with(q.as_str()) {
                partial += 1;
                break;
            }
        }
    }
    Some(partial)
}

/// Words in the forms the fuzzy match compares.
struct Forms {
    spaced: Vec<char>,
    compact: Vec<char>,
    digits: String,
}

impl Forms {
    fn new(words: &[String]) -> Forms {
        let compact: Vec<char> = words.iter().flat_map(|w| w.chars()).collect();
        Forms {
            spaced: words.join(" ").chars().collect(),
            digits: compact.iter().filter(|c| c.is_ascii_digit()).collect(),
            compact,
        }
    }

    fn distance(&self, other: &Forms) -> f64 {
        normalized_distance(&self.spaced, &other.spaced).min(normalized_distance(&self.compact, &other.compact))
    }
}

/// The smallest distance between the query and the whole name or a run of as many name words
/// as the query has; with `numbers`, parts whose digits differ from the query's are skipped.
fn nearest(query: &Forms, name: &[String], numbers: bool) -> Option<f64> {
    let len = query.spaced.iter().filter(|c| **c == ' ').count() + 1;
    let whole = std::iter::once(name);
    let runs = name.windows(len).filter(|_| name.len() > len);
    whole
        .chain(runs)
        .map(Forms::new)
        .filter(|part| !part.compact.is_empty())
        .filter(|part| !numbers || query.digits.is_empty() || part.digits.is_empty() || query.digits == part.digits)
        .map(|part| query.distance(&part))
        .min_by(f64::total_cmp)
}

// ---------------------------------------------------------------------------------------------
// Building the index

/// Index candidate with its rank among same-named entries (lower wins).
#[derive(Debug)]
struct Entry {
    app: App,
    rank: u8,
}

/// Every source, merged. Logs (and skips) a source that fails.
fn build_index() -> Vec<App> {
    let started = Instant::now();
    let mut entries = Vec::new();
    match start_items() {
        Ok(items) => entries.extend(items.into_iter().filter_map(|(name, id)| start_entry(&name, &id))),
        Err(e) => applog::write(&format!("apps: couldn't read the Start menu apps: {e:#}")),
    }
    if let Some(root) = steam_root() {
        entries.extend(steam_apps(&root).into_iter().map(|app| Entry { app, rank: 1 }));
    }
    if let Some(data) = std::env::var_os("ProgramData") {
        let dir = Path::new(&data).join(r"Epic\EpicGamesLauncher\Data\Manifests");
        entries.extend(epic_apps(&dir).into_iter().map(|app| Entry { app, rank: 1 }));
    }
    if let Some(file) = std::env::var_os(EXTRA_ENV) {
        match extra_apps(Path::new(&file)) {
            Ok(apps) => entries.extend(apps.into_iter().map(|app| Entry { app, rank: 0 })),
            Err(e) => applog::write(&format!("apps: ignoring {EXTRA_ENV}: {e:#}")),
        }
    }
    let apps = merge(entries);
    applog::write(&format!("apps: indexed {} apps in {} ms", apps.len(), started.elapsed().as_millis()));
    apps
}

/// One app per normalized name (the lowest rank; the first of equals), sorted by name.
fn merge(entries: Vec<Entry>) -> Vec<App> {
    let mut by_name: HashMap<Vec<String>, Entry> = HashMap::new();
    for e in entries {
        let key = name_words(&e.app.name);
        if key.is_empty() {
            continue;
        }
        match by_name.get(&key) {
            Some(kept) if kept.rank <= e.rank => {}
            _ => {
                by_name.insert(key, e);
            }
        }
    }
    let mut apps: Vec<App> = by_name.into_values().map(|e| e.app).collect();
    apps.sort_by_cached_key(|a| (a.name.to_lowercase(), a.target.clone()));
    apps
}

/// A Start menu item as an index entry; `None` for web links and for uninstallers, help,
/// readmes and websites. Rank: 2 a program that exists and is named like its file ("Steam" →
/// `Steam.exe`), 3 another existing file, 4 a packaged or registered app id, 5 a link, 6 a
/// file that is gone.
fn start_entry(name: &str, id: &str) -> Option<Entry> {
    let name = name.trim();
    let id = id.trim();
    if name.is_empty() || id.is_empty() {
        return None;
    }
    let lower = id.to_lowercase();
    if ["http:", "https:", "mailto:"].iter().any(|s| lower.starts_with(s)) {
        return None;
    }
    let words = name_words(name);
    let skip_word = |w: &String| {
        w.starts_with("uninstall") || ["help", "readme", "website", "documentation", "manual"].contains(&w.as_str())
    };
    if words.iter().any(skip_word) || words.windows(2).any(|p| p[0] == "read" && p[1] == "me") {
        return None;
    }
    let rank = if is_path_like(id) {
        let path = id_path(id);
        let file = path.as_deref().or(Some(Path::new(id)))?;
        let stem = file.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        let ext = file.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        if stem.starts_with("unins")
            || ["chm", "txt", "pdf", "url", "htm", "html", "md", "rtf", "doc", "docx"].contains(&ext.as_str())
        {
            return None;
        }
        match path {
            Some(p) if p.is_file() && name_words(&stem).concat() == words.concat() => 2,
            Some(p) if p.exists() => 3,
            _ => 6,
        }
    } else if url_scheme(id).is_some() {
        5
    } else {
        4
    };
    Some(Entry { app: App { name: name.to_string(), source: Source::Start, target: format!("{APPS_FOLDER}{id}") }, rank })
}

/// Start menu ids that are file paths (an app id has no slashes; a link has a scheme).
fn is_path_like(id: &str) -> bool {
    url_scheme(id).is_none() && (id.contains('\\') || id.contains('/'))
}

/// The file a path-like Start menu id names: `{known folder GUID}\rest` or a plain path;
/// `None` for an unknown folder or a relative path.
fn id_path(id: &str) -> Option<PathBuf> {
    if let Some(rest) = id.strip_prefix('{') {
        let (guid, rest) = rest.split_once('}')?;
        let guid = GUID::try_from(guid).ok()?;
        let folder = unsafe { SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None) }.ok().map(take_pwstr)?;
        return Some(Path::new(&folder).join(rest.trim_start_matches(['\\', '/'])));
    }
    let path = PathBuf::from(id);
    path.is_absolute().then_some(path)
}

/// `scheme` when `target` is a link like `steam://…` (letters, digits, `+-.`, at least two
/// characters, so `C:\…` is a path).
fn url_scheme(target: &str) -> Option<&str> {
    let (scheme, _) = target.split_once(':')?;
    let ok = scheme.len() >= 2
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    ok.then_some(scheme)
}

/// (display name, parsing name) of every item in the Shell's Apps folder, read on a thread of
/// its own with COM initialized there.
fn start_items() -> Result<Vec<(String, String)>> {
    thread::Builder::new()
        .name("apps-start".into())
        .spawn(|| {
            let _com = Com::init()?;
            enumerate_apps_folder()
        })
        .context("starting the Start menu thread")?
        .join()
        .map_err(|_| anyhow!("the Start menu thread panicked"))?
}

fn enumerate_apps_folder() -> Result<Vec<(String, String)>> {
    let folder: IShellItem =
        unsafe { SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None) }.context("opening the Apps folder")?;
    let items: IEnumShellItems =
        unsafe { folder.BindToHandler(None, &BHID_EnumItems) }.context("listing the Apps folder")?;
    let mut out = Vec::new();
    loop {
        let mut batch: [Option<IShellItem>; 32] = Default::default();
        let mut fetched = 0u32;
        unsafe { items.Next(&mut batch, Some(&mut fetched)) }.context("reading the Apps folder")?;
        if fetched == 0 {
            break;
        }
        for item in batch.iter().take(fetched as usize).flatten() {
            if let (Some(name), Some(id)) =
                (display_name(item, SIGDN_NORMALDISPLAY), display_name(item, SIGDN_PARENTRELATIVEPARSING))
            {
                out.push((name, id));
            }
        }
    }
    Ok(out)
}

fn display_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    unsafe { item.GetDisplayName(kind) }.ok().map(take_pwstr).filter(|s| !s.is_empty())
}

fn take_pwstr(p: PWSTR) -> String {
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

/// COM (single-threaded apartment, as the Shell wants) for the current thread.
struct Com;

impl Com {
    fn init() -> Result<Com> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
            .ok()
            .context("CoInitializeEx")?;
        Ok(Com)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

// ---------------------------------------------------------------------------------------------
// Steam

/// Steam's install folder (`HKCU\Software\Valve\Steam`, `SteamPath`).
fn steam_root() -> Option<PathBuf> {
    reg_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath").map(PathBuf::from)
}

fn reg_string(key: HKEY, subkey: &str, value: &str) -> Option<String> {
    let (subkey, value) = (HSTRING::from(subkey), HSTRING::from(value));
    let mut bytes = 0u32;
    let err = unsafe { RegGetValueW(key, &subkey, &value, RRF_RT_REG_SZ, None, None, Some(&mut bytes)) };
    if err != ERROR_SUCCESS || bytes == 0 {
        return None;
    }
    let mut buf = vec![0u16; bytes as usize / 2 + 1];
    bytes = (buf.len() * 2) as u32;
    let err = unsafe {
        RegGetValueW(key, &subkey, &value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes))
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(bytes as usize / 2);
    let s = String::from_utf16_lossy(&buf);
    let s = s.trim_end_matches('\0');
    (!s.is_empty()).then(|| s.to_string())
}

/// The games in every Steam library: `root` and each folder in its `libraryfolders.vdf`.
fn steam_apps(root: &Path) -> Vec<App> {
    let mut libraries = vec![root.to_path_buf()];
    if let Ok(text) = fs::read_to_string(root.join(r"steamapps\libraryfolders.vdf")) {
        libraries.extend(library_paths(&text));
    }
    let mut seen = Vec::new();
    let mut apps = Vec::new();
    for lib in libraries {
        let key = lib.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let Ok(dir) = fs::read_dir(lib.join("steamapps")) else { continue };
        for file in dir.flatten() {
            let file_name = file.file_name();
            let file_name = file_name.to_string_lossy();
            if !(file_name.starts_with("appmanifest_") && file_name.ends_with(".acf")) {
                continue;
            }
            let Ok(text) = fs::read_to_string(file.path()) else { continue };
            if let Some((appid, name)) = parse_acf(&text)
                && !steam_tool(&name)
            {
                apps.push(App { name, source: Source::Steam, target: format!("steam://rungameid/{appid}") });
            }
        }
    }
    apps
}

/// Every library path in `libraryfolders.vdf` (current `"N" { "path" "…" }` and old `"N" "…"`).
fn library_paths(text: &str) -> Vec<PathBuf> {
    let Some(root) = parse_vdf(text) else { return Vec::new() };
    let Some(Vdf::Obj(folders)) = root.iter().find(|(k, _)| k.eq_ignore_ascii_case("libraryfolders")).map(|(_, v)| v)
    else {
        return Vec::new();
    };
    folders
        .iter()
        .filter(|(k, _)| k.chars().all(|c| c.is_ascii_digit()))
        .filter_map(|(_, v)| match v {
            Vdf::Str(path) => Some(path.clone()),
            Vdf::Obj(fields) => vdf_str(fields, "path").map(str::to_string),
        })
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// `(appid, name)` from an `appmanifest_*.acf`.
fn parse_acf(text: &str) -> Option<(u64, String)> {
    let root = parse_vdf(text)?;
    let (_, Vdf::Obj(state)) = root.iter().find(|(k, _)| k.eq_ignore_ascii_case("AppState"))? else {
        return None;
    };
    let appid = vdf_str(state, "appid")?.trim().parse().ok()?;
    let name = vdf_str(state, "name")?.trim();
    (!name.is_empty()).then(|| (appid, name.to_string()))
}

/// Steam entries that aren't games to open.
fn steam_tool(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["redistributable", "proton", "steamvr", "steam linux runtime", "dedicated server"].iter().any(|t| lower.contains(t))
}

/// A Valve KeyValues value.
#[derive(Debug, PartialEq)]
enum Vdf {
    Str(String),
    Obj(Vec<(String, Vdf)>),
}

fn vdf_str<'a>(fields: &'a [(String, Vdf)], key: &str) -> Option<&'a str> {
    fields.iter().find_map(|(k, v)| match v {
        Vdf::Str(s) if k.eq_ignore_ascii_case(key) => Some(s.as_str()),
        _ => None,
    })
}

/// Valve's KeyValues text: `"key" "value"` and `"key" { … }`, `//` comments, `\\` `\"` `\n`
/// `\t` escapes, unquoted tokens, `[$PLATFORM]` conditions ignored. `None` when unbalanced.
fn parse_vdf(text: &str) -> Option<Vec<(String, Vdf)>> {
    let tokens = vdf_tokens(text);
    let mut pos = 0;
    let fields = vdf_fields(&tokens, &mut pos)?;
    (pos == tokens.len()).then_some(fields)
}

#[derive(Debug, PartialEq)]
enum Token {
    Open,
    Close,
    Text(String),
}

fn vdf_tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => out.push(Token::Open),
            '}' => out.push(Token::Close),
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '"' => {
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some(other) => s.push(other),
                            None => {}
                        },
                        _ => s.push(c),
                    }
                }
                out.push(Token::Text(s));
            }
            c if c.is_whitespace() => {}
            '[' => {
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                }
            }
            c => {
                let mut s = String::from(c);
                while let Some(&n) = chars.peek() {
                    if n.is_whitespace() || n == '{' || n == '}' || n == '"' {
                        break;
                    }
                    s.push(n);
                    chars.next();
                }
                out.push(Token::Text(s));
            }
        }
    }
    out
}

fn vdf_fields(tokens: &[Token], pos: &mut usize) -> Option<Vec<(String, Vdf)>> {
    let mut fields = Vec::new();
    while let Some(t) = tokens.get(*pos) {
        let Token::Text(key) = t else { break };
        *pos += 1;
        match tokens.get(*pos)? {
            Token::Text(v) => {
                *pos += 1;
                fields.push((key.clone(), Vdf::Str(v.clone())));
            }
            Token::Open => {
                *pos += 1;
                let inner = vdf_fields(tokens, pos)?;
                (tokens.get(*pos)? == &Token::Close).then_some(())?;
                *pos += 1;
                fields.push((key.clone(), Vdf::Obj(inner)));
            }
            Token::Close => return None,
        }
    }
    Some(fields)
}

// ---------------------------------------------------------------------------------------------
// Epic

/// The games in the Epic launcher's manifests folder.
fn epic_apps(dir: &Path) -> Vec<App> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("item")))
        .filter_map(|e| parse_epic_item(&fs::read_to_string(e.path()).ok()?))
        .collect()
}

/// An Epic `*.item` manifest as an app; `None` for add-ons (another game's content, or not an
/// application) and unfinished installs.
fn parse_epic_item(json: &str) -> Option<App> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Item {
        display_name: String,
        app_name: String,
        catalog_namespace: String,
        catalog_item_id: String,
        #[serde(default)]
        main_game_app_name: String,
        #[serde(default = "yes", rename = "bIsApplication")]
        is_application: bool,
        #[serde(default, rename = "bIsIncompleteInstall")]
        incomplete: bool,
    }
    fn yes() -> bool {
        true
    }
    let item: Item = serde_json::from_str(json).ok()?;
    let addon = !item.main_game_app_name.is_empty() && item.main_game_app_name != item.app_name;
    if addon || !item.is_application || item.incomplete || item.display_name.trim().is_empty() {
        return None;
    }
    Some(App {
        name: item.display_name.trim().to_string(),
        source: Source::Epic,
        target: format!(
            "com.epicgames.launcher://apps/{}%3A{}%3A{}?action=launch&silent=true",
            item.catalog_namespace, item.catalog_item_id, item.app_name
        ),
    })
}

// ---------------------------------------------------------------------------------------------
// Extras (tests)

fn extra_apps(file: &Path) -> Result<Vec<App>> {
    #[derive(Deserialize)]
    struct Extra {
        name: String,
        target: String,
    }
    let text = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let extras: Vec<Extra> = serde_json::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
    Ok(extras.into_iter().map(|e| App { name: e.name, source: Source::Extra, target: e.target }).collect())
}

// ---------------------------------------------------------------------------------------------
// Launching

/// Opens `app` as the Start menu would: `ShellExecuteExW` "open", no error UI, waiting until the
/// shell has handed it over. Refuses first (without trying) when the target is a file that is
/// gone or that nothing opens, or a link whose scheme nothing handles.
pub fn launch(app: &App) -> Result<()> {
    check_target(&app.target).with_context(|| format!("can't open {}", app.name))?;
    let target = app.target.clone();
    thread::Builder::new()
        .name("apps-launch".into())
        .spawn(move || -> Result<()> {
            let _com = Com::init()?;
            shell_open(&target)
        })
        .context("starting the launch thread")?
        .join()
        .map_err(|_| anyhow!("the launch thread panicked"))?
        .with_context(|| format!("opening {}", app.name))
}

fn shell_open(target: &str) -> Result<()> {
    let file = HSTRING::from(target);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.context("ShellExecuteExW")
}

/// The pre-launch checks of [`launch`].
fn check_target(target: &str) -> Result<()> {
    let in_apps_folder = target.len() > APPS_FOLDER.len() && target[..APPS_FOLDER.len()].eq_ignore_ascii_case(APPS_FOLDER);
    let target = if in_apps_folder { &target[APPS_FOLDER.len()..] } else { target };
    if let Some(scheme) = url_scheme(target) {
        ensure!(has_open_command(scheme), "nothing on this PC opens {scheme}: links");
        return Ok(());
    }
    if in_apps_folder && !is_path_like(target) {
        // A packaged or registered app id: it was in the Apps folder when the index was built.
        return Ok(());
    }
    let path = id_path(target).ok_or_else(|| anyhow!("{target} isn't a full path on this PC"))?;
    check_file(&path)
}

fn check_file(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "{} isn't a full path", path.display());
    ensure!(path.is_file(), "{} isn't there", path.display());
    let Some(ext) = path.extension() else { bail!("{} has no file type", path.display()) };
    let ext = format!(".{}", ext.to_string_lossy());
    ensure!(has_open_command(&ext), "nothing on this PC opens {ext} files");
    Ok(())
}

/// Whether `assoc` (`.ext` or a link scheme) has a registered "open" command.
fn has_open_command(assoc: &str) -> bool {
    let assoc = HSTRING::from(assoc);
    let mut len = 0u32;
    let hr = unsafe {
        AssocQueryStringW(ASSOCF_INIT_IGNOREUNKNOWN | ASSOCF_NOTRUNCATE, ASSOCSTR_COMMAND, &assoc, w!("open"), None, &mut len)
    };
    hr.is_ok() && len > 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn app(name: &str) -> App {
        App { name: name.into(), source: Source::Start, target: format!("{APPS_FOLDER}{name}") }
    }

    fn apps(names: &[&str]) -> Vec<App> {
        names.iter().map(|n| app(n)).collect()
    }

    fn one(found: Found) -> String {
        match found {
            Found::One(a) => a.name,
            other => panic!("expected one match, got {other:?}"),
        }
    }

    fn several(found: Found) -> Vec<String> {
        match found {
            Found::Several(v) => v.into_iter().map(|a| a.name).collect(),
            other => panic!("expected several, got {other:?}"),
        }
    }

    fn closest(found: Found) -> Vec<String> {
        match found {
            Found::None { closest } => closest,
            other => panic!("expected none, got {other:?}"),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("roger-test-apps-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn exact_name_wins() {
        let list = apps(&["Steam", "Steamworks Tool", "Steam Deck Helper"]);
        assert_eq!(one(find_in(&list, "steam")), "Steam");
        assert_eq!(one(find_in(&list, "  STEAM! ")), "Steam");
    }

    #[test]
    fn number_words_are_digits() {
        let list = apps(&["Risk of Rain 2", "Risk of Rain Returns"]);
        assert_eq!(one(find_in(&list, "risk of rain two")), "Risk of Rain 2");
        assert_eq!(one(find_in(&list, "Risk of Rain 2")), "Risk of Rain 2");
        // A different number never matches, however close the rest is.
        assert_eq!(closest(find_in(&apps(&["Risk of Rain 2"]), "risk of rain one")), ["Risk of Rain 2"]);
    }

    #[test]
    fn query_words_start_name_words_in_order() {
        let list = apps(&["League of Legends", "Google Chrome", "Tiny Rogues"]);
        assert_eq!(one(find_in(&list, "league")), "League of Legends");
        assert_eq!(one(find_in(&list, "league of leg")), "League of Legends");
        assert_eq!(one(find_in(&list, "chrome")), "Google Chrome");
        assert_eq!(one(find_in(&list, "tiny")), "Tiny Rogues");
        let w = |s: &str| name_words(s);
        assert_eq!(prefix_match(&w("league legends"), &w("League of Legends")), Some(0));
        assert_eq!(prefix_match(&w("leg lea"), &w("League of Legends")), None);
        assert_eq!(prefix_match(&w("lea leg"), &w("League of Legends")), Some(2));
        // Numbers are whole words: "2" doesn't start "2077".
        assert_eq!(prefix_match(&w("cyberpunk 2"), &w("Cyberpunk 2077")), None);
        assert_eq!(prefix_match(&w("league of legends extra"), &w("League of Legends")), None);
    }

    #[test]
    fn whole_words_then_fewest_extra_words() {
        let list = apps(&["WordPad", "Microsoft Word"]);
        assert_eq!(one(find_in(&list, "word")), "Microsoft Word");
        let list = apps(&["Discord Canary", "Discord", "Discord PTB Canary"]);
        assert_eq!(one(find_in(&list, "discord")), "Discord");
        let list = apps(&["Discord PTB Canary", "Discord Canary"]);
        assert_eq!(one(find_in(&list, "discord")), "Discord Canary");
        let list = apps(&["Discord Canary", "Discord Beta", "Discord PTB Canary"]);
        assert_eq!(several(find_in(&list, "discord")), ["Discord Beta", "Discord Canary"]);
    }

    #[test]
    fn several_is_capped_and_sorted() {
        let list = apps(&["Tool F", "Tool E", "Tool D", "Tool C", "Tool B", "Tool A"]);
        assert_eq!(several(find_in(&list, "tool")), ["Tool A", "Tool B", "Tool C", "Tool D", "Tool E"]);
    }

    #[test]
    fn close_sounding_names_match() {
        let list = apps(&["League of Legends", "Discord", "Discord Canary", "Google Chrome", "Steam"]);
        assert_eq!(one(find_in(&list, "discort")), "Discord");
        assert_eq!(one(find_in(&list, "leage of legends")), "League of Legends");
        // Against a run of name words as long as the query.
        assert_eq!(one(find_in(&list, "crome")), "Google Chrome");
        assert_eq!(one(find_in(&list, "steem")), "Steam");
    }

    #[test]
    fn nothing_close_gives_the_nearest_names() {
        let list = apps(&["Spot Light", "Spotlight", "Notepad", "Calculator", "Paint"]);
        let near = closest(find_in(&list, "spotify"));
        assert_eq!(near, ["Spot Light", "Spotlight", "Paint"]);
        assert_eq!(closest(find_in(&list, "   ")), Vec::<String>::new());
        assert_eq!(closest(find_in(&[], "spotify")), Vec::<String>::new());
    }

    #[test]
    fn start_items_are_filtered() {
        for (name, id) in [
            ("Steam Support Center", "http://support.steampowered.com/"),
            ("Node.js website", "https://nodejs.org/"),
            ("Mail us", "mailto:a@b.c"),
            ("Uninstall Zoom Workplace", "Microsoft.AutoGenerated.{8F7B2658-B709-9EE5-8F03-DF7D490B06C8}"),
            ("RuneMate Uninstaller", r"C:\x\uninstall.exe"),
            ("Setup", r"{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\Core Temp\unins000.exe"),
            ("WinRAR help", r"{6D809377-6AF0-444B-8957-A3773F02200E}\WinRAR\WinRAR.chm"),
            ("View Readme", r"G:\swtor\readmes\readme_en.txt"),
            ("Read Me First", "Some.App.Id"),
            ("Website", r"{6D809377-6AF0-444B-8957-A3773F02200E}\AutoHotkey\AutoHotkey Website.url"),
            ("ReadMe", r"{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\MSI Afterburner\Doc\ReadMe.pdf"),
            ("Notes", r"G:\rapidminer\Notes.md"),
            ("Get Help", "Microsoft.GetHelp_8wekyb3d8bbwe!App"),
        ] {
            assert!(start_entry(name, id).is_none(), "{name} should be skipped");
        }
        let kept = start_entry("League of Legends", "Microsoft.AutoGenerated.{8BCEB1B0-4BE8-03E2-BF23-0952B1064208}")
            .unwrap();
        assert_eq!(
            kept.app,
            App {
                name: "League of Legends".into(),
                source: Source::Start,
                target: r"shell:AppsFolder\Microsoft.AutoGenerated.{8BCEB1B0-4BE8-03E2-BF23-0952B1064208}".into(),
            }
        );
        assert_eq!(kept.rank, 4);
        assert_eq!(start_entry("Discord", "com.squirrel.Discord.Discord").unwrap().rank, 4);
        assert_eq!(start_entry("Some Game", "steam://rungameid/10").unwrap().rank, 5);
    }

    #[test]
    fn same_named_start_entries_prefer_the_existing_program() {
        let dir = temp_dir("ranks");
        let steam = dir.join("Steam.exe");
        let other = dir.join("UOS.exe");
        fs::write(&steam, b"").unwrap();
        fs::write(&other, b"").unwrap();
        let gone = dir.join("gone").join("Steam.exe");
        let s = steam.to_string_lossy();
        assert_eq!(start_entry("Steam", &s).unwrap().rank, 2);
        assert_eq!(start_entry("Steam", &other.to_string_lossy()).unwrap().rank, 3);
        assert_eq!(start_entry("Steam", &gone.to_string_lossy()).unwrap().rank, 6);
        let entries = vec![
            start_entry("Steam", &gone.to_string_lossy()).unwrap(),
            start_entry("Steam", &other.to_string_lossy()).unwrap(),
            start_entry("Steam", &s).unwrap(),
            start_entry("Steam Support Center", "Valve.Support").unwrap(),
        ];
        let merged = merge(entries);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].target, format!("{APPS_FOLDER}{s}"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn launchers_win_over_start_shortcuts_and_extras_win_over_all() {
        let start = start_entry("Risk of Rain 2", "steam://rungameid/632360").unwrap();
        let steam = Entry {
            app: App { name: "Risk of Rain 2".into(), source: Source::Steam, target: "steam://rungameid/632360".into() },
            rank: 1,
        };
        let merged = merge(vec![start, steam]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source, Source::Steam);
        let extra = Entry { app: App { name: "risk of rain two".into(), source: Source::Extra, target: "x".into() }, rank: 0 };
        let steam = Entry {
            app: App { name: "Risk of Rain 2".into(), source: Source::Steam, target: "steam://rungameid/632360".into() },
            rank: 1,
        };
        assert_eq!(merge(vec![steam, extra])[0].source, Source::Extra);
    }

    #[test]
    fn known_folder_ids_resolve() {
        let x86 = id_path(r"{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\Steam\Steam.exe").unwrap();
        assert!(x86.ends_with(r"Steam\Steam.exe"));
        assert!(x86.is_absolute());
        assert_eq!(id_path(r"{00000000-0000-0000-0000-000000000000}\a.exe"), None);
        assert_eq!(id_path(r"{not a guid}\a.exe"), None);
        assert_eq!(id_path(r"G:\Riot Games\x.exe"), Some(PathBuf::from(r"G:\Riot Games\x.exe")));
        assert_eq!(id_path("relative\\x.exe"), None);
        assert_eq!(url_scheme("steam://rungameid/1"), Some("steam"));
        assert_eq!(url_scheme("com.epicgames.launcher://apps/x"), Some("com.epicgames.launcher"));
        assert_eq!(url_scheme(r"C:\x.exe"), None);
        assert_eq!(url_scheme("Microsoft.App_8wekyb3d8bbwe!App"), None);
    }

    const LIBRARY_FOLDERS: &str = r#"
"libraryfolders"
{
	// a comment
	"0"
	{
		"path"		"C:\\Program Files (x86)\\Steam"
		"label"		""
		"apps"
		{
			"228980"		"767159969"
		}
	}
	"1"
	{
		"path"		"D:\\steam"
	}
	"contentstatsid"		"123"
	"2"		"G:\\Old \"Style\" Library"
}
"#;

    const ACF: &str = r#"
"AppState"
{
	"appid"		"632360"
	"Universe"		"1"
	"name"		"Risk of Rain 2"
	"StateFlags"		"4"
	"installdir"		"Risk of Rain 2"
	"InstalledDepots"
	{
		"632361"
		{
			"manifest"		"1234567890"
		}
	}
}
"#;

    #[test]
    fn steam_files_parse() {
        assert_eq!(
            library_paths(LIBRARY_FOLDERS),
            [
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from(r"D:\steam"),
                PathBuf::from(r#"G:\Old "Style" Library"#)
            ]
        );
        assert_eq!(parse_acf(ACF), Some((632360, "Risk of Rain 2".into())));
        assert_eq!(parse_acf("\"AppState\" { \"appid\" \"x\" \"name\" \"A\" }"), None);
        assert_eq!(parse_acf("\"AppState\" { \"appid\" \"1\" "), None);
        assert_eq!(library_paths("garbage {"), Vec::<PathBuf>::new());
        for tool in [
            "Steamworks Common Redistributables",
            "Proton Experimental",
            "Proton 9.0",
            "SteamVR",
            "Steam Linux Runtime 3.0 (sniper)",
            "Counter-Strike 2 Dedicated Server",
        ] {
            assert!(steam_tool(tool), "{tool}");
        }
        assert!(!steam_tool("Risk of Rain 2"));
    }

    #[test]
    fn steam_libraries_are_scanned() {
        let root = temp_dir("steam-root");
        let lib = temp_dir("steam-lib");
        fs::create_dir_all(root.join("steamapps")).unwrap();
        fs::create_dir_all(lib.join("steamapps")).unwrap();
        let vdf = format!(
            "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} \"1\" {{ \"path\" \"{}\" }} }}",
            root.to_string_lossy().replace('\\', "\\\\"),
            lib.to_string_lossy().replace('\\', "\\\\")
        );
        fs::write(root.join(r"steamapps\libraryfolders.vdf"), vdf).unwrap();
        fs::write(root.join(r"steamapps\appmanifest_632360.acf"), ACF).unwrap();
        fs::write(
            root.join(r"steamapps\appmanifest_228980.acf"),
            "\"AppState\" { \"appid\" \"228980\" \"name\" \"Steamworks Common Redistributables\" }",
        )
        .unwrap();
        fs::write(lib.join(r"steamapps\appmanifest_2088570.acf"), "\"AppState\" { \"appid\" \"2088570\" \"name\" \"Tiny Rogues\" }")
            .unwrap();
        fs::write(lib.join(r"steamapps\notes.acf"), ACF).unwrap();
        let mut found = steam_apps(&root);
        found.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            found,
            [
                App { name: "Risk of Rain 2".into(), source: Source::Steam, target: "steam://rungameid/632360".into() },
                App { name: "Tiny Rogues".into(), source: Source::Steam, target: "steam://rungameid/2088570".into() },
            ]
        );
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&lib).unwrap();
    }

    fn epic_item(display: &str, app: &str, main: &str, application: bool, incomplete: bool) -> String {
        serde_json::json!({
            "FormatVersion": 0,
            "DisplayName": display,
            "AppName": app,
            "CatalogNamespace": "fn",
            "CatalogItemId": "4fe75bbc5a674f4f9b356b5c90567da5",
            "MainGameAppName": main,
            "bIsApplication": application,
            "bIsIncompleteInstall": incomplete,
            "InstallLocation": "C:\\Fortnite",
        })
        .to_string()
    }

    #[test]
    fn epic_manifests_parse() {
        assert_eq!(
            parse_epic_item(&epic_item("Fortnite", "Fortnite", "", true, false)),
            Some(App {
                name: "Fortnite".into(),
                source: Source::Epic,
                target: "com.epicgames.launcher://apps/fn%3A4fe75bbc5a674f4f9b356b5c90567da5%3AFortnite?action=launch&silent=true"
                    .into(),
            })
        );
        assert!(parse_epic_item(&epic_item("Fortnite", "Fortnite", "Fortnite", true, false)).is_some());
        assert!(parse_epic_item(&epic_item("Save the World", "aa31", "Fortnite", false, false)).is_none());
        assert!(parse_epic_item(&epic_item("DLC", "aa31", "Fortnite", true, false)).is_none());
        assert!(parse_epic_item(&epic_item("Fortnite", "Fortnite", "", true, true)).is_none());
        assert!(parse_epic_item("{\"DisplayName\": \"x\"}").is_none());
        let dir = temp_dir("epic");
        fs::write(dir.join("A.item"), epic_item("Fortnite", "Fortnite", "", true, false)).unwrap();
        fs::write(dir.join("B.item"), epic_item("Save the World", "aa31", "Fortnite", false, false)).unwrap();
        fs::write(dir.join("C.json"), epic_item("Other", "Other", "", true, false)).unwrap();
        let found = epic_apps(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Fortnite");
        assert!(epic_apps(&dir.join("missing")).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extras_parse() {
        let dir = temp_dir("extra");
        let file = dir.join("extra.json");
        fs::write(&file, r#"[{"name": "Marker Test", "target": "C:\\x\\marker.vbs"}]"#).unwrap();
        assert_eq!(
            extra_apps(&file).unwrap(),
            [App { name: "Marker Test".into(), source: Source::Extra, target: r"C:\x\marker.vbs".into() }]
        );
        fs::write(&file, "{").unwrap();
        assert!(extra_apps(&file).is_err());
        assert!(extra_apps(&dir.join("missing.json")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn targets_are_checked_before_launch() {
        let dir = temp_dir("check");
        let vbs = dir.join("marker.vbs");
        fs::write(&vbs, "' nothing").unwrap();
        let unknown = dir.join("file.roger-unknown-type");
        fs::write(&unknown, "").unwrap();
        assert!(check_target(&vbs.to_string_lossy()).is_ok());
        assert!(check_target(&dir.join("missing.vbs").to_string_lossy()).is_err());
        assert!(check_target(&unknown.to_string_lossy()).is_err());
        assert!(check_target(&dir.to_string_lossy()).is_err());
        assert!(check_target("relative.vbs").is_err());
        assert!(check_target("roger-no-such-scheme://x").is_err());
        assert!(check_target(&format!("{APPS_FOLDER}{}", vbs.to_string_lossy())).is_ok());
        assert!(check_target(&format!("{APPS_FOLDER}{}", dir.join("gone.exe").to_string_lossy())).is_err());
        assert!(check_target(&format!(r"{APPS_FOLDER}{{00000000-0000-0000-0000-000000000000}}\a.exe")).is_err());
        assert!(check_target(&format!("{APPS_FOLDER}com.squirrel.Discord.Discord")).is_ok());
        // Refused before anything is opened.
        let gone = App { name: "Gone".into(), source: Source::Extra, target: dir.join("gone.vbs").to_string_lossy().into() };
        assert!(launch(&gone).unwrap_err().to_string().contains("can't open Gone"));
        fs::remove_dir_all(&dir).unwrap();
    }

    static BUILDS: AtomicUsize = AtomicUsize::new(0);

    fn slow_build() -> Vec<App> {
        let n = BUILDS.fetch_add(1, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(300));
        vec![app(&format!("Build {n}"))]
    }

    #[test]
    fn cache_builds_in_the_background_and_refreshes() {
        let cache = Cache::new(slow_build, Duration::from_millis(600), Duration::from_secs(2));
        // The first call waits for the first build.
        let first = cache.snapshot().unwrap();
        assert_eq!(first[0].name, "Build 0");
        // Fresh: answered at once, no rebuild.
        let t = Instant::now();
        assert!(Arc::ptr_eq(&cache.snapshot().unwrap(), &first));
        assert!(t.elapsed() < Duration::from_millis(50));
        thread::sleep(Duration::from_millis(700));
        // Old: the old index at once while one rebuild runs.
        for _ in 0..3 {
            let t = Instant::now();
            assert!(Arc::ptr_eq(&cache.snapshot().unwrap(), &first));
            assert!(t.elapsed() < Duration::from_millis(50));
        }
        thread::sleep(Duration::from_millis(500));
        assert_eq!(cache.snapshot().unwrap()[0].name, "Build 1");
        assert_eq!(BUILDS.load(Ordering::SeqCst), 2);
    }

    fn very_slow_build() -> Vec<App> {
        thread::sleep(Duration::from_millis(400));
        vec![app("Late")]
    }

    #[test]
    fn first_call_gives_up_after_its_wait() {
        let cache = Cache::new(very_slow_build, REFRESH, Duration::from_millis(50));
        let t = Instant::now();
        assert!(cache.snapshot().is_none());
        assert!(t.elapsed() < Duration::from_millis(300));
        thread::sleep(Duration::from_millis(500));
        assert_eq!(cache.snapshot().unwrap()[0].name, "Late");
    }

    fn panicking_build() -> Vec<App> {
        panic!("test build fails")
    }

    #[test]
    fn a_failed_build_is_an_empty_index() {
        let cache = Cache::new(panicking_build, REFRESH, Duration::from_secs(2));
        assert_eq!(cache.snapshot().map(|a| a.len()), Some(0));
    }
}

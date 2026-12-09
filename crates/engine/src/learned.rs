//! Learned shortcuts: what the interpreter did twice for the same words is done at
//! once the next time they are said, without asking the model. Only actions whose meaning stays
//! put are learned: showing a tab (by its name, or the omp session in it; never by its number,
//! which changes), reading or stopping a session, the name a "tell <name> …" used for a session
//! (the message itself is still sent as said), and the host tools that only read or change what
//! is easily changed back ([`interpreter::learnable_tool`]: a session's modes and readings, its
//! text box read, Tern's view, the readings of the settings, history, prompt queue, project and
//! background commands, and opening an app by name). Dictation, shell and PC commands, keys,
//! screens, anything that ends, wipes or creates, and ignored speech always go to the
//! interpreter.
//!
//! The shortcuts are a cache in `%LOCALAPPDATA%\rogerroger\learned.json`: a missing or
//! unreadable file is an empty list.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::omp::{Session, Sessions, Status};
use crate::tern::Block;
use crate::{applog, interpreter, paths, router, util};

/// Turns with the same action before the words become a shortcut.
pub const LEARNED_AFTER: u32 = 2;
/// Entries neither seen nor used for 30 days are dropped.
const EXPIRE_MS: u64 = 30 * 24 * 3600 * 1000;
/// Most entries kept; past it the oldest go first, words still being learned before shortcuts.
const MAX_ENTRIES: usize = 300;
/// Longest session name a "tell" teaches, in words (as many as the router reads before a comma).
const MAX_NAME_WORDS: usize = 4;

static SHARED: LazyLock<Arc<Mutex<Store>>> =
    LazyLock::new(|| Arc::new(Mutex::new(Store::load(paths::learned_file(), interpreter::now_ms()))));

/// The process's shortcuts, loaded on first use: the listener learns and uses them, the settings
/// window lists and forgets them.
pub fn shared() -> Arc<Mutex<Store>> {
    Arc::clone(&SHARED)
}

/// What a shortcut does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Action {
    /// Show the Tern tab with this name.
    ShowTab { name: String },
    /// Show the Tern tab that runs this omp session (its folder).
    ShowSessionTab { session: String },
    /// Say how this session is doing, then read its last reply.
    ReadSession { session: String },
    /// Stop this session's run.
    StopSession { session: String },
    /// A "tell" name for this session: "tell <name> <text>" sends `text` to it.
    Tell { session: String },
    /// A host tool call ([`interpreter::learnable_tool`]), done again as its phrase would be; a
    /// session in `args` is its folder.
    Tool { tool: String, args: serde_json::Value },
}

impl Action {
    /// `show tab "CLEAN"`, `read inspectionreport2`, …: for Settings, the history and the log.
    pub fn label(&self) -> String {
        match self {
            Action::ShowTab { name } => format!("show tab \"{name}\""),
            Action::ShowSessionTab { session } => format!("show the tab of {session}"),
            Action::ReadSession { session } => format!("read {session}"),
            Action::StopSession { session } => format!("stop {session}"),
            Action::Tell { session } => format!("send to {session}"),
            Action::Tool { tool, args } => interpreter::action_label(tool, args),
        }
    }
}

/// Words, and what the interpreter did for them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Shortcut {
    /// What speech is matched on: its [`router::phrase_key`], or for `Tell` the normalized name.
    pub key: String,
    /// The words as last said ("tell the release bot …" for a name).
    pub said: String,
    pub action: Action,
    /// Turns that did `action` for these words; a shortcut from [`LEARNED_AFTER`] on.
    pub hits: u32,
    /// Times the shortcut was used.
    pub uses: u32,
    /// Last seen or used, ms since 1970.
    pub last: u64,
}

impl Shortcut {
    pub fn learned(&self) -> bool {
        self.hits >= LEARNED_AFTER
    }

    /// Unique in the store: `tell:<name>` or `say:<key>`.
    pub fn id(&self) -> String {
        let kind = if self.is_name() { "tell" } else { "say" };
        format!("{kind}:{}", self.key)
    }

    fn is_name(&self) -> bool {
        matches!(self.action, Action::Tell { .. })
    }
}

/// The shortcuts, and the words still being learned.
#[derive(Debug, Default)]
pub struct Store {
    entries: Vec<Shortcut>,
    /// Saved here after every change; `None` keeps them in memory only.
    path: Option<PathBuf>,
}

impl Store {
    /// The entries in `path`, expired ones dropped; none if it is missing or unreadable. A
    /// shortcut for a tool call that can't be learned any more (a tool that is gone, such as the
    /// old `app_setting`, or one that now only learns its readings) is dropped too, and logged.
    pub fn load(path: PathBuf, now: u64) -> Store {
        let entries: Vec<Shortcut> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let before = entries.len();
        let entries: Vec<Shortcut> = entries.into_iter().filter(still_learnable).collect();
        let mut store = Store { entries, path: Some(path) };
        let dropped = before - store.entries.len();
        if dropped > 0 {
            // The count only: the words are speech.
            applog::write(&format!("learned shortcuts: dropped {dropped} for tool calls that are no longer learned"));
            if let Err(e) = store.save() {
                applog::write(&format!("learned shortcuts: couldn't save after dropping: {e:#}"));
            }
        }
        store.prune(now);
        store
    }

    /// The shortcuts (not the words still being learned), most used first.
    pub fn learned(&self) -> Vec<&Shortcut> {
        let mut out: Vec<&Shortcut> = self.entries.iter().filter(|s| s.learned()).collect();
        out.sort_by(|a, b| b.uses.cmp(&a.uses).then(b.last.cmp(&a.last)));
        out
    }

    /// The shortcut for speech with this [`router::phrase_key`].
    pub fn for_words(&self, key: &str) -> Option<&Shortcut> {
        self.entries.iter().find(|s| s.learned() && !s.is_name() && s.key == key)
    }

    /// The shortcut for the "tell" name `name` (normalized).
    pub fn for_name(&self, name: &str) -> Option<&Shortcut> {
        self.entries.iter().find(|s| s.learned() && s.is_name() && s.key == name)
    }

    /// An interpreter turn did `action`, and nothing else, for `key`: one more hit if that is what
    /// it did before, else learning starts over. True when this made it a shortcut.
    pub fn saw(&mut self, key: &str, said: &str, action: Action, now: u64) -> Result<bool> {
        let name = matches!(action, Action::Tell { .. });
        let fresh = |action| Shortcut { key: key.into(), said: said.into(), action, hits: 1, uses: 0, last: now };
        let learned = match self.entries.iter_mut().find(|s| s.key == key && s.is_name() == name) {
            Some(s) if s.action == action => {
                s.hits += 1;
                s.said = said.into();
                s.last = now;
                s.hits == LEARNED_AFTER
            }
            Some(s) => {
                *s = fresh(action);
                false
            }
            None => {
                self.entries.push(fresh(action));
                false
            }
        };
        self.prune(now);
        self.save()?;
        Ok(learned)
    }

    /// The shortcut `id` ([`Shortcut::id`]) was used.
    pub fn used(&mut self, id: &str, now: u64) -> Result<()> {
        let Some(s) = self.entries.iter_mut().find(|s| s.id() == id) else {
            return Ok(());
        };
        s.uses += 1;
        s.last = now;
        self.save()
    }

    /// Forgets the shortcut `id`, or everything (words still being learned too) with `None`.
    pub fn forget(&mut self, id: Option<&str>) -> Result<()> {
        match id {
            Some(id) => self.entries.retain(|s| s.id() != id),
            None => self.entries.clear(),
        }
        self.save()
    }

    fn prune(&mut self, now: u64) {
        self.entries.retain(|s| now.saturating_sub(s.last) < EXPIRE_MS);
        if self.entries.len() > MAX_ENTRIES {
            // Shortcuts before words still being learned, newest first.
            self.entries.sort_by_key(|s| Reverse((s.learned(), s.last)));
            self.entries.truncate(MAX_ENTRIES);
        }
    }

    /// Temp file + rename, so a crash never leaves half a file.
    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let json = serde_json::to_string_pretty(&self.entries).context("serializing learned shortcuts")?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).with_context(|| format!("writing {}", tmp.display()))?;
        util::rename_retrying(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }
}

/// The session name a "tell <name> <text>" used, now that the interpreter sent `sent` (the rest,
/// as said) to a session: "tell the release bot to run the tests" and "Run the tests." give
/// "the release bot". `None` unless `said` starts with "tell", ends with `sent`, and has 1–4 words
/// between (a last "to" dropped) that don't start with "me", "us", "it", ….
pub fn tell_name(said: &str, sent: &str) -> Option<String> {
    let said = router::normalize(said);
    let sent = router::normalize(sent);
    let words: Vec<&str> = said.strip_prefix("tell ")?.split(' ').collect();
    let tail: Vec<&str> = sent.split(' ').collect();
    if sent.is_empty() || tail.len() >= words.len() || !words.ends_with(&tail) {
        return None;
    }
    let name = &words[..words.len() - tail.len()];
    let name = name.strip_suffix(&["to"]).unwrap_or(name);
    let first = *name.first()?;
    (name.len() <= MAX_NAME_WORDS && !router::NOT_NAMES.contains(&first)).then(|| name.join(" "))
}

/// The one live session in `folder` (any case); `None` if there is none, or more than one.
pub fn live_session<'a>(found: &'a Sessions, folder: &str) -> Option<&'a (Session, Status)> {
    let mut in_folder = found.live.iter().filter(|(s, _)| s.folder.eq_ignore_ascii_case(folder));
    match (in_folder.next(), in_folder.next()) {
        (Some(pair), None) => Some(pair),
        _ => None,
    }
}

/// What showing tab `n` means, to be learned: its name when no other tab has it, else the omp
/// session in it when that runs in no other tab. `None` for a tab known only by its number.
pub fn tab_meaning(blocks: &[Block], found: &Sessions, n: u32) -> Option<Action> {
    let tabs = tabs(blocks);
    let in_tab = tabs.get(&n)?;
    let name = in_tab[0].tab_name.trim();
    if !name.is_empty() && tabs.values().filter(|t| t[0].tab_name.trim().eq_ignore_ascii_case(name)).count() == 1 {
        return Some(Action::ShowTab { name: name.to_string() });
    }
    match tab_sessions(in_tab, found).as_slice() {
        [one] if tabs.values().filter(|t| tab_sessions(t, found).contains(one)).count() == 1 => {
            Some(Action::ShowSessionTab { session: one.to_string() })
        }
        _ => None,
    }
}

/// The tab a learned `ShowTab` or `ShowSessionTab` means now; `None` unless exactly one fits.
pub fn find_tab(blocks: &[Block], found: &Sessions, action: &Action) -> Option<u32> {
    let mut fits = tabs(blocks).into_iter().filter_map(|(n, in_tab)| {
        let fit = match action {
            Action::ShowTab { name } => in_tab[0].tab_name.trim().eq_ignore_ascii_case(name),
            Action::ShowSessionTab { session } => {
                tab_sessions(&in_tab, found).iter().any(|f| f.eq_ignore_ascii_case(session))
            }
            _ => false,
        };
        fit.then_some(n)
    });
    match (fits.next(), fits.next()) {
        (Some(n), None) => Some(n),
        _ => None,
    }
}

/// The tabs of the Tern session on screen, by number, with their blocks.
fn tabs(blocks: &[Block]) -> BTreeMap<u32, Vec<&Block>> {
    let mut tabs: BTreeMap<u32, Vec<&Block>> = BTreeMap::new();
    for b in blocks.iter().filter(|b| b.session_shown) {
        if let Some(n) = b.tab {
            tabs.entry(n).or_default().push(b);
        }
    }
    tabs
}

/// The folders of the omp sessions running in a tab's blocks.
fn tab_sessions<'a>(in_tab: &[&Block], found: &'a Sessions) -> Vec<&'a str> {
    in_tab
        .iter()
        .filter(|b| b.is_omp)
        .filter_map(|b| interpreter::block_session(b, found))
        .map(|(s, _)| s.folder.as_str())
        .collect()
}

/// Whether a stored shortcut can still be done: anything but a tool call the interpreter no
/// longer has, or no longer learns.
fn still_learnable(s: &Shortcut) -> bool {
    match &s.action {
        Action::Tool { tool, args } => interpreter::TOOL_NAMES.contains(&tool.as_str()) && interpreter::learnable_tool(tool, args),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 3600 * 1000;

    fn show(name: &str) -> Action {
        Action::ShowTab { name: name.into() }
    }

    fn tell(session: &str) -> Action {
        Action::Tell { session: session.into() }
    }

    fn keys(store: &Store) -> Vec<String> {
        store.learned().iter().map(|s| s.id()).collect()
    }

    #[test]
    fn the_same_action_twice_makes_a_shortcut_and_another_one_starts_over() {
        let mut store = Store::default();
        assert!(!store.saw("show me the cleanup tab", "Show me the cleanup tab.", show("CLEAN"), 1).unwrap());
        assert!(store.for_words("show me the cleanup tab").is_none());
        assert!(store.saw("show me the cleanup tab", "show me the cleanup tab", show("CLEAN"), 2).unwrap());
        let s = store.for_words("show me the cleanup tab").unwrap();
        assert_eq!((s.hits, s.said.as_str()), (2, "show me the cleanup tab"));
        // Already a shortcut: not learned again.
        assert!(!store.saw("show me the cleanup tab", "show me the cleanup tab", show("CLEAN"), 3).unwrap());

        // The interpreter did something else for the same words: learning starts over.
        assert!(!store.saw("show me the cleanup tab", "show me the cleanup tab", show("TEMP"), 4).unwrap());
        assert!(store.for_words("show me the cleanup tab").is_none());
        assert!(store.saw("show me the cleanup tab", "show me the cleanup tab", show("TEMP"), 5).unwrap());
        assert_eq!(store.for_words("show me the cleanup tab").unwrap().action, show("TEMP"));
    }

    #[test]
    fn names_and_words_are_learned_apart() {
        let mut store = Store::default();
        for now in [1, 2] {
            store.saw("the bot", "tell the bot …", tell("inspectionreport2"), now).unwrap();
            store.saw("the bot", "the bot", show("BOT"), now).unwrap();
        }
        assert_eq!(store.for_name("the bot").unwrap().action, tell("inspectionreport2"));
        assert_eq!(store.for_words("the bot").unwrap().action, show("BOT"));
        store.forget(Some("tell:the bot")).unwrap();
        assert!(store.for_name("the bot").is_none());
        assert_eq!(keys(&store), ["say:the bot"]);
    }

    #[test]
    fn unused_entries_expire_and_the_file_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("roger-learned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("learned.json");
        let mut store = Store::load(path.clone(), 0);
        for now in [0, 1] {
            store.saw("read the bot", "read the bot", Action::ReadSession { session: "bot".into() }, now).unwrap();
            store.saw("stop the bot", "stop the bot", Action::StopSession { session: "bot".into() }, now).unwrap();
        }
        store.used("say:read the bot", 20 * DAY).unwrap();
        assert_eq!(store.for_words("read the bot").unwrap().uses, 1);

        // A month after its last use only the shortcut used on day 20 is left.
        let reloaded = Store::load(path.clone(), 31 * DAY);
        assert_eq!(keys(&reloaded), ["say:read the bot"]);
        assert_eq!(reloaded.for_words("read the bot").unwrap().uses, 1);

        std::fs::write(&path, "not json").unwrap();
        assert!(Store::load(path, 0).learned().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shortcuts_for_tool_calls_no_longer_learned_are_dropped_on_load() {
        let dir = std::env::temp_dir().join(format!("roger-learned-cutover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("learned.json");
        let shortcut = |key: &str, tool: &str, args: serde_json::Value| Shortcut {
            key: key.into(),
            said: key.into(),
            action: Action::Tool { tool: tool.into(), args },
            hits: 2,
            uses: 1,
            last: 0,
        };
        let stored = vec![
            // The tool `settings` replaced, and a settings change (only readings are learned).
            shortcut("talk quicker", "app_setting", serde_json::json!({ "name": "speech_rate", "value": "faster" })),
            shortcut("mute the beeps", "settings", serde_json::json!({ "action": "set", "path": "feedback.tones", "value": false })),
            shortcut("how fast do you talk", "settings", serde_json::json!({ "action": "read", "path": "feedback.speechRate" })),
            shortcut("zoom in", "tern_layout", serde_json::json!({ "action": "zoom" })),
            Shortcut { key: "read the bot".into(), said: "read the bot".into(), action: Action::ReadSession { session: "bot".into() }, hits: 2, uses: 0, last: 0 },
        ];
        std::fs::write(&path, serde_json::to_string(&stored).unwrap()).unwrap();
        let store = Store::load(path.clone(), 1);
        let mut kept = keys(&store);
        kept.sort();
        assert_eq!(kept, ["say:how fast do you talk", "say:read the bot", "say:zoom in"]);
        // Saved without them.
        let mut again = keys(&Store::load(path, 2));
        again.sort();
        assert_eq!(again, kept);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_store_drops_words_still_being_learned_first() {
        let mut store = Store::default();
        store.saw("old shortcut", "old shortcut", show("A"), 0).unwrap();
        store.saw("old shortcut", "old shortcut", show("A"), 0).unwrap();
        for i in 0..MAX_ENTRIES as u64 {
            store.saw(&format!("words {i}"), "words", show("B"), 1 + i).unwrap();
        }
        assert_eq!(store.entries.len(), MAX_ENTRIES);
        assert!(store.for_words("old shortcut").is_some());
        assert!(!store.entries.iter().any(|s| s.key == "words 0"));
    }

    #[test]
    fn a_tell_teaches_the_words_between_tell_and_the_message() {
        let name = |said: &str, sent: &str| tell_name(said, sent);
        assert_eq!(name("tell the release bot to run the tests.", "Run the tests.").as_deref(), Some("the release bot"));
        assert_eq!(name("Tell ops, run the tests", "run the tests").as_deref(), Some("ops"));
        // Reworded, not a "tell", no name, a pronoun or too long a name: nothing to learn.
        assert_eq!(name("tell the bot to run the tests", "run all tests"), None);
        assert_eq!(name("ask the bot to run the tests", "run the tests"), None);
        assert_eq!(name("tell run the tests", "run the tests"), None);
        assert_eq!(name("tell me what changed", "what changed"), None);
        assert_eq!(name("tell the big old release bot to run the tests", "run the tests"), None);
    }

    fn block(id: &str, tab: u32, tab_name: &str, omp_session: Option<&str>) -> Block {
        Block {
            id: id.into(),
            title: String::new(),
            program: if omp_session.is_some() { "omp" } else { "pwsh" }.into(),
            cwd: String::new(),
            focused: false,
            is_omp: omp_session.is_some(),
            tab: Some(tab),
            session_shown: true,
            tab_focused: true,
            tab_name: tab_name.into(),
            omp_session_file: omp_session.map(|id| format!("2026-11-10_{id}.jsonl")),
        }
    }

    fn sessions(folders: &[&str]) -> Sessions {
        let live = folders
            .iter()
            .map(|f| {
                let s = Session {
                    file: PathBuf::from(format!("{f}.json")),
                    protocol: 1,
                    port: 1,
                    token: String::new(),
                    pid: 1,
                    session_id: format!("id-{f}"),
                    cwd: String::new(),
                    folder: (*f).into(),
                    title: None,
                    started: 0,
                };
                (s, Status::default())
            })
            .collect();
        Sessions { live, skipped: Vec::new() }
    }

    #[test]
    fn tabs_are_learned_by_name_or_session_and_found_after_they_move() {
        let found = sessions(&["inspectionreport2"]);
        let blocks = vec![
            block("a", 1, "CLEAN", None),
            block("b", 2, "", Some("id-inspectionreport2")),
            block("c", 3, "", None),
            block("d", 4, "dup", None),
            block("e", 5, "DUP", None),
        ];
        assert_eq!(tab_meaning(&blocks, &found, 1), Some(show("CLEAN")));
        let bot = Action::ShowSessionTab { session: "inspectionreport2".into() };
        assert_eq!(tab_meaning(&blocks, &found, 2), Some(bot.clone()));
        // Only a number, or a name two tabs share: nothing that stays put.
        assert_eq!(tab_meaning(&blocks, &found, 3), None);
        assert_eq!(tab_meaning(&blocks, &found, 4), None);
        assert_eq!(tab_meaning(&blocks, &found, 9), None);

        // The tabs moved: the same meaning, new numbers.
        let moved = vec![block("b", 1, "", Some("id-inspectionreport2")), block("a", 2, "clean", None)];
        assert_eq!(find_tab(&moved, &found, &show("CLEAN")), Some(2));
        assert_eq!(find_tab(&moved, &found, &bot), Some(1));
        assert_eq!(find_tab(&moved, &found, &show("TEMP")), None);
        assert_eq!(find_tab(&blocks, &found, &show("dup")), None);
    }

    #[test]
    fn tool_shortcuts_keep_their_call_and_name_it() {
        let action = Action::Tool { tool: "omp_session".into(), args: serde_json::json!({ "session": "proj", "action": "context" }) };
        assert_eq!(action.label(), "proj: context");
        let json = serde_json::to_value(&action).unwrap();
        assert_eq!(json, serde_json::json!({ "kind": "tool", "tool": "omp_session", "args": { "session": "proj", "action": "context" } }));
        assert_eq!(serde_json::from_value::<Action>(json).unwrap(), action);
        let mut store = Store::default();
        store.saw("how full is proj", "How full is proj?", action.clone(), 1).unwrap();
        assert!(store.saw("how full is proj", "How full is proj?", action.clone(), 2).unwrap());
        assert_eq!(store.for_words("how full is proj").map(|s| &s.action), Some(&action));
    }
}

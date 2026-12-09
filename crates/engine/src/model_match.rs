//! Spoken model names matched to the models an omp session can use: "opus",
//! "opus five five", "opus 5.5", "sonnet", "gpt five", "gemini pro". The words said must all be
//! in the model's name, id or provider; number words count and "point" joins a version. A family
//! said alone (or a version said in part, "gpt five") means its newest version. Also omp's
//! thinking levels, and how models and levels are said aloud.

use crate::omp::ModelRef;
use crate::router::edit_distance;

/// Most models named when a spoken name fits several, or none.
pub const CANDIDATES: usize = 3;

/// omp's thinking levels, lowest first.
pub const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Spoken words that say nothing about which model.
const FILLER: &[&str] = &["the", "a", "an", "model", "models", "version", "newest", "please", "point", "dot"];

/// Number words, by value.
const NUMBERS: [&str; 13] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
    "twelve",
];

/// Words this long may be one edit off ("sonet" for "sonnet").
const FUZZY_LEN: usize = 5;

/// What a spoken model name matched.
#[derive(Debug, PartialEq, Eq)]
pub enum Match<'a> {
    Found(&'a ModelRef),
    /// Several models fit equally well: up to `CANDIDATES` of them.
    Ambiguous(Vec<&'a ModelRef>),
    /// None fits: up to `CANDIDATES` models with the words said but another version, newest
    /// first (none when the words fit no model).
    Missing(Vec<&'a ModelRef>),
}

/// The model of `models` that `spoken` (normalized words, e.g. "opus 5 5") names. Of several
/// that fit: the newest version, then the one with the fewest name words not said (so not a
/// "batch", "fast" or "via AgentRouter" variant), then per provider the shortest id (an alias,
/// not a dated snapshot), then `current`'s provider, then a provider's own model over one routed
/// through another (`vendor/model` ids).
pub fn find<'a>(spoken: &str, models: &'a [ModelRef], current: Option<&ModelRef>) -> Match<'a> {
    let q = Query::new(spoken);
    let found = q.find(models, current);
    // "five five" may come out as "55": a lone two-digit version is tried as two digits.
    if let (Match::Missing(_), [n]) = (&found, q.version.as_slice())
        && (10..100).contains(n)
    {
        let split = Query { words: q.words.clone(), version: vec![n / 10, n % 10] };
        let again = split.find(models, current);
        if !matches!(again, Match::Missing(_)) {
            return again;
        }
    }
    found
}

/// One level up (`up`) or down from `current` among `levels`; `None` when there is none.
pub fn step<'a>(levels: &'a [String], current: &str, up: bool) -> Option<&'a str> {
    let at = rank(current)?;
    let ranked = levels.iter().filter_map(|l| Some((rank(l)?, l.as_str())));
    if up {
        ranked.filter(|(r, _)| *r > at).min().map(|(_, l)| l)
    } else {
        ranked.filter(|(r, _)| *r < at).max().map(|(_, l)| l)
    }
}

fn rank(level: &str) -> Option<usize> {
    LEVELS.iter().position(|l| *l == level)
}

/// A thinking level as said aloud: "xhigh" is "extra high".
pub fn spoken_level(level: &str) -> &str {
    if level == "xhigh" { "extra high" } else { level }
}

/// A model's name as said aloud: without a leading "Claude " ("Opus 5.5").
pub fn spoken_name(name: &str) -> &str {
    name.strip_prefix("Claude ").filter(|rest| !rest.is_empty()).unwrap_or(name)
}

/// The spoken words: what has to be in the model's name, id or provider, and the version said.
struct Query {
    words: Vec<String>,
    version: Vec<u32>,
}

impl Query {
    fn new(spoken: &str) -> Query {
        let mut pieces: Vec<String> = pieces(spoken, false)
            .into_iter()
            .map(|p| match NUMBERS.iter().position(|n| *n == p) {
                Some(n) => n.to_string(),
                None => p,
            })
            .collect();
        join_letters(&mut pieces);
        let mut words = Vec::new();
        let mut version = Vec::new();
        // The first run of numbers is the version ("point" between them is filler).
        let mut run = Run::Before;
        for p in pieces {
            if FILLER.contains(&p.as_str()) {
                continue;
            }
            match (p.parse::<u32>(), run) {
                (Ok(n), Run::Before | Run::In) => {
                    version.push(n);
                    run = Run::In;
                }
                (Ok(_), Run::After) => words.push(p),
                (Err(_), _) => {
                    if run == Run::In {
                        run = Run::After;
                    }
                    words.push(p);
                }
            }
        }
        Query { words, version }
    }

    fn find<'a>(&self, models: &'a [ModelRef], current: Option<&ModelRef>) -> Match<'a> {
        if self.words.is_empty() && self.version.is_empty() {
            return Match::Missing(Vec::new());
        }
        let described: Vec<Described<'a>> = models.iter().map(Described::new).collect();
        let worded: Vec<&Described<'a>> = described
            .iter()
            .filter(|m| self.words.iter().all(|w| m.words.iter().any(|x| same(w, x))))
            .collect();
        // A version said whole picks that version; said in part ("gpt five"), its newest.
        let exact: Vec<&Described<'a>> = worded
            .iter()
            .copied()
            .filter(|m| !self.version.is_empty() && m.version == self.version)
            .collect();
        let mut fits: Vec<&Described<'a>> = if exact.is_empty() {
            worded.iter().copied().filter(|m| m.version.starts_with(&self.version)).collect()
        } else {
            exact
        };
        if fits.is_empty() {
            return Match::Missing(newest(worded));
        }
        let top = fits.iter().map(|m| m.version.clone()).max().unwrap_or_default();
        fits.retain(|m| m.version == top);
        let extras = |m: &Described<'_>| m.name.iter().filter(|n| !self.words.iter().any(|w| same(w, n))).count();
        let fewest = fits.iter().map(|m| extras(m)).min().unwrap_or_default();
        fits.retain(|m| extras(m) == fewest);
        // The same model twice from one provider: keep the shortest id.
        let mut picked: Vec<&Described<'a>> = Vec::new();
        for m in fits {
            match picked.iter_mut().find(|p| p.model.provider == m.model.provider && p.model.name == m.model.name) {
                Some(p) if m.model.id.len() < p.model.id.len() => *p = m,
                Some(_) => {}
                None => picked.push(m),
            }
        }
        if let Some(cur) = current {
            narrow(&mut picked, |m| m.model.provider == cur.provider);
        }
        narrow(&mut picked, |m| !m.model.id.contains('/'));
        match picked.as_slice() {
            [one] => Match::Found(one.model),
            _ => Match::Ambiguous(picked.iter().take(CANDIDATES).map(|m| m.model).collect()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Run {
    Before,
    In,
    After,
}

/// Keeps only the models `keep` likes, if any.
fn narrow(models: &mut Vec<&Described<'_>>, keep: impl Fn(&Described<'_>) -> bool) {
    if models.len() > 1 && models.iter().any(|m| keep(m)) {
        models.retain(|m| keep(m));
    }
}

/// Up to `CANDIDATES` models, one per version, newest first: of each version the one with the
/// fewest name words, a provider's own model before one routed through another.
fn newest<'a>(models: Vec<&Described<'a>>) -> Vec<&'a ModelRef> {
    let key = |d: &Described<'_>| (d.name.len(), d.model.id.contains('/'));
    let mut best: Vec<&Described<'a>> = Vec::new();
    for m in models {
        match best.iter_mut().find(|b| b.version == m.version) {
            Some(b) if key(m) < key(b) => *b = m,
            Some(_) => {}
            None => best.push(m),
        }
    }
    best.sort_by(|a, b| b.version.cmp(&a.version));
    best.into_iter().take(CANDIDATES).map(|d| d.model).collect()
}

/// A spoken word and a model's word are the same: equal, or one edit apart when both are long.
fn same(spoken: &str, word: &str) -> bool {
    if spoken == word {
        return true;
    }
    let (a, b): (Vec<char>, Vec<char>) = (spoken.chars().collect(), word.chars().collect());
    a.len() >= FUZZY_LEN && b.len() >= FUZZY_LEN && edit_distance(&a, &b) <= 1
}

/// A model with the words it can be called by and its version.
struct Described<'a> {
    model: &'a ModelRef,
    /// Its name's words, without the version.
    name: Vec<String>,
    /// Its name's, id's and provider's words.
    words: Vec<String>,
    /// The first number in its name ("Claude Opus 5.5" → [5, 5]); else in its id.
    version: Vec<u32>,
}

impl<'a> Described<'a> {
    fn new(model: &'a ModelRef) -> Described<'a> {
        let mut name = pieces(&model.name, true);
        let mut version = take_version(&mut name);
        let mut id = pieces(&model.id, true);
        if version.is_empty() {
            version = take_version(&mut id);
        }
        let words = name
            .iter()
            .cloned()
            .chain(id.iter().flat_map(|p| p.split('.').map(str::to_string).collect::<Vec<_>>()))
            .chain(pieces(&model.provider, false))
            .collect();
        Described { model, name, words, version }
    }
}

/// Removes the first number from `pieces` and returns its parts ("5.6" → [5, 6]).
fn take_version(pieces: &mut Vec<String>) -> Vec<u32> {
    let Some(at) = pieces.iter().position(|p| p.starts_with(|c: char| c.is_ascii_digit())) else {
        return Vec::new();
    };
    let parts: Option<Vec<u32>> = pieces[at].split('.').map(|n| n.parse().ok()).collect();
    match parts {
        Some(v) => {
            pieces.remove(at);
            v
        }
        None => Vec::new(),
    }
}

/// The lower-case letter runs and digit runs of `s` ("GPT-5.6 Luna" → gpt, 5, 6, luna); with
/// `dots`, a dot between digits stays in the number (5.6).
fn pieces(s: &str, dots: bool) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut digits = false;
    for (i, &c) in chars.iter().enumerate() {
        let dot = dots
            && c == '.'
            && digits
            && !cur.is_empty()
            && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        if dot {
            cur.push('.');
            continue;
        }
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let is_digit = c.is_ascii_digit();
        if !cur.is_empty() && is_digit != digits {
            out.push(std::mem::take(&mut cur));
        }
        digits = is_digit;
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Single letters said apart are one word: "g p t" → "gpt".
fn join_letters(pieces: &mut Vec<String>) {
    let single = |p: &str| p.len() == 1 && p.chars().all(|c| c.is_ascii_alphabetic());
    let mut out: Vec<String> = Vec::with_capacity(pieces.len());
    let mut prev_single = false;
    for p in pieces.drain(..) {
        let s = single(&p);
        match out.last_mut() {
            Some(last) if s && prev_single => last.push_str(&p),
            _ => out.push(p),
        }
        prev_single = s;
    }
    *pieces = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(provider: &str, id: &str, name: &str) -> ModelRef {
        ModelRef { provider: provider.into(), id: id.into(), name: name.into() }
    }

    /// The models of a real omp 18.18.5 setup (`omp models --json`, 2026-11-10), cut down.
    fn models() -> Vec<ModelRef> {
        vec![
            m("agentrouter", "claude-opus-4-8", "Claude Opus 4.8 via AgentRouter"),
            m("agentrouter", "claude-opus-5", "Claude Opus 5 via AgentRouter"),
            m("anthropic", "claude-haiku-4-5", "Claude Haiku 4.5"),
            m("anthropic", "claude-haiku-4-5-20251001", "Claude Haiku 4.5"),
            m("anthropic", "claude-haiku-5-5", "Claude Haiku 5.5"),
            m("anthropic", "claude-opus-4-5", "Claude Opus 4.5"),
            m("anthropic", "claude-opus-4-8", "Claude Opus 4.8"),
            m("anthropic", "claude-opus-5", "Claude Opus 5"),
            m("anthropic", "claude-opus-5-5", "Claude Opus 5.5"),
            m("anthropic", "claude-sonnet-4-6", "Claude Sonnet 4.6"),
            m("anthropic", "claude-sonnet-5", "Claude Sonnet 5"),
            m("anthropic", "claude-sonnet-5-5", "Claude Sonnet 5.5"),
            m("openai-codex", "gpt-5.6-luna", "GPT-5.6 Luna"),
            m("openai-codex", "gpt-5.6-terra", "GPT-5.6 Terra"),
            m("openai-codex", "gpt-6-luna", "GPT-6 Luna"),
            m("openrouter", "~anthropic/claude-opus-latest", "Claude Opus Latest"),
            m("openrouter", "anthropic/claude-3.7-sonnet", "Claude 3.7 Sonnet"),
            m("openrouter", "anthropic/claude-opus-4", "Claude Opus 4"),
            m("openrouter", "anthropic/claude-opus-5", "Claude Opus 5"),
            m("openrouter", "anthropic/claude-opus-5-fast", "Claude Opus 5"),
            m("openrouter", "anthropic/claude-opus-5.5", "Claude Opus 5.5"),
            m("openrouter", "anthropic/claude-opus-5.5:batch", "Claude Opus 5.5 (batch)"),
            m("openrouter", "google/gemini-2.5-pro", "Gemini 2.5 Pro"),
            m("openrouter", "google/gemini-3-pro-preview", "Gemini 3 Pro Preview"),
            m("openrouter", "google/gemini-3.1-pro-preview", "Gemini 3.1 Pro Preview"),
            m("openrouter", "google/gemini-3.1-pro-preview:batch", "Gemini 3.1 Pro Preview (batch)"),
            m("openrouter", "google/gemini-3.8-flash", "Gemini 3.8 Flash"),
            m("openrouter", "openai/gpt-5.5", "GPT-5.5"),
            m("openrouter", "openai/gpt-5.5-pro", "GPT-5.5 Pro"),
            m("openrouter", "openai/gpt-6.1-sol", "GPT-6.1 Sol"),
        ]
    }

    /// What `spoken` picks, as `provider/id`, `ambiguous: …` or `missing: …` (names).
    fn pick(spoken: &str, current: &str) -> String {
        let all = models();
        let cur = all.iter().find(|m| format!("{}/{}", m.provider, m.id) == current);
        let ids = |ms: Vec<&ModelRef>| ms.iter().map(|m| format!("{}/{}", m.provider, m.id)).collect::<Vec<_>>().join(", ");
        match find(spoken, &all, cur) {
            Match::Found(m) => format!("{}/{}", m.provider, m.id),
            Match::Ambiguous(ms) => format!("ambiguous: {}", ids(ms)),
            Match::Missing(ms) => format!("missing: {}", ids(ms)),
        }
    }

    #[test]
    fn spoken_names_pick_models() {
        const ON: &str = "anthropic/claude-haiku-4-5";
        for (said, want) in [
            // A family alone: its newest version; the session's provider over openrouter's copy.
            ("opus", "anthropic/claude-opus-5-5"),
            ("sonnet", "anthropic/claude-sonnet-5-5"),
            ("haiku", "anthropic/claude-haiku-5-5"),
            ("claude opus", "anthropic/claude-opus-5-5"),
            // Versions: digits, number words, "point", dotted, run together.
            ("opus 5 5", "anthropic/claude-opus-5-5"),
            ("opus five five", "anthropic/claude-opus-5-5"),
            ("opus five point five", "anthropic/claude-opus-5-5"),
            ("Opus 5.5", "anthropic/claude-opus-5-5"),
            ("opus 55", "anthropic/claude-opus-5-5"),
            ("opus five", "anthropic/claude-opus-5"),
            // A version said whole picks that one: "Opus 4" is a model of its own.
            ("opus four", "openrouter/anthropic/claude-opus-4"),
            ("opus four point five", "anthropic/claude-opus-4-5"),
            ("sonnet 4 6", "anthropic/claude-sonnet-4-6"),
            // Dated snapshots and the alias: the alias.
            ("haiku four five", "anthropic/claude-haiku-4-5"),
            // Words said apart, a word one letter off.
            ("g p t six", "openai-codex/gpt-6-luna"),
            ("sonet", "anthropic/claude-sonnet-5-5"),
            // Other providers' families.
            ("gemini pro", "openrouter/google/gemini-3.1-pro-preview"),
            ("gemini 2.5 pro", "openrouter/google/gemini-2.5-pro"),
            ("gemini flash", "openrouter/google/gemini-3.8-flash"),
            ("gpt six luna", "openai-codex/gpt-6-luna"),
            ("gpt five point five pro", "openrouter/openai/gpt-5.5-pro"),
            ("gpt 6.1", "openrouter/openai/gpt-6.1-sol"),
            // A provider said picks its copy; "the" and "model" are filler.
            ("the openrouter opus model", "openrouter/anthropic/claude-opus-5.5"),
            ("agentrouter opus", "agentrouter/claude-opus-5"),
            ("opus latest", "openrouter/~anthropic/claude-opus-latest"),
            ("3.7 sonnet", "openrouter/anthropic/claude-3.7-sonnet"),
        ] {
            assert_eq!(pick(said, ON), want, "{said}");
        }
    }

    #[test]
    fn ties_go_to_the_current_provider_then_a_providers_own_model() {
        // On openrouter: its copy of the newest Opus.
        assert_eq!(pick("opus", "openrouter/openai/gpt-5.5"), "openrouter/anthropic/claude-opus-5.5");
        // Neither: anthropic's own over openrouter's routed one.
        assert_eq!(pick("opus", "openai-codex/gpt-6-luna"), "anthropic/claude-opus-5-5");
        assert_eq!(pick("opus", ""), "anthropic/claude-opus-5-5");
    }

    #[test]
    fn ambiguous_or_missing_names_up_to_three() {
        const ON: &str = "anthropic/claude-haiku-4-5";
        for (said, want) in [
            // "gpt five" is 5.6 Luna or Terra.
            ("gpt five", "ambiguous: openai-codex/gpt-5.6-luna, openai-codex/gpt-5.6-terra"),
            // Every family at 5.5.
            (
                "claude 5 5",
                "ambiguous: anthropic/claude-haiku-5-5, anthropic/claude-opus-5-5, anthropic/claude-sonnet-5-5",
            ),
            // A version that doesn't exist: the newest ones with those words.
            ("opus nine", "missing: anthropic/claude-opus-5-5, anthropic/claude-opus-5, anthropic/claude-opus-4-8"),
            ("sonnet 7", "missing: anthropic/claude-sonnet-5-5, anthropic/claude-sonnet-5, anthropic/claude-sonnet-4-6"),
            // Words no model has.
            ("llama", "missing: "),
            ("opus banana", "missing: "),
            ("", "missing: "),
            ("the model", "missing: "),
        ] {
            assert_eq!(pick(said, ON), want, "{said}");
        }
    }

    #[test]
    fn steps_through_the_models_levels() {
        let levels: Vec<String> = ["off", "low", "medium", "high"].map(String::from).to_vec();
        assert_eq!(step(&levels, "medium", true), Some("high"));
        assert_eq!(step(&levels, "medium", false), Some("low"));
        assert_eq!(step(&levels, "off", true), Some("low"));
        assert_eq!(step(&levels, "high", true), None);
        assert_eq!(step(&levels, "off", false), None);
        // A level the model doesn't take (set before a switch): the next one it does.
        assert_eq!(step(&levels, "minimal", true), Some("low"));
        assert_eq!(step(&levels, "xhigh", false), Some("high"));
        assert_eq!(step(&["off".to_string()], "off", true), None);
        assert_eq!(step(&levels, "auto", true), None);
    }

    #[test]
    fn says_models_and_levels_plainly() {
        assert_eq!(spoken_name("Claude Opus 5.5"), "Opus 5.5");
        assert_eq!(spoken_name("GPT-6 Luna"), "GPT-6 Luna");
        assert_eq!(spoken_name("Claude"), "Claude");
        assert_eq!(spoken_level("xhigh"), "extra high");
        assert_eq!(spoken_level("high"), "high");
        assert_eq!(pieces("GPT-5.6 Luna", true), ["gpt", "5.6", "luna"]);
        assert_eq!(pieces("Qwen3.8 27B", true), ["qwen", "3.8", "27", "b"]);
        assert_eq!(pieces("opus 5.5.", false), ["opus", "5", "5"]);
    }
}

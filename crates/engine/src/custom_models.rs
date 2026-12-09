//! Custom local models: any sherpa-onnx model folder for speech-to-text or
//! speech output, besides the built-in ones. [`inspect`] tells its family from the file names
//! and the ONNX metadata (nothing is loaded); [`validate`] loads it and runs it once, timed;
//! [`download`] fetches an archive from any URL into `models\custom\<id>\` (resumed like the
//! catalog downloads, its sha256 recorded in `source.json`) and unpacks it with [`unpack`],
//! which refuses absolute paths, `..`, links and anything else that would land outside the
//! folder, and stops at [`MAX_UNPACKED`] bytes.
//!
//! The shipped sherpa-onnx DLL has no espeak-ng: speech models that need it (Piper VITS, Kitten
//! and Kokoro without a lexicon file) are refused, and lexicon-based ones skip every word their
//! lexicon lacks (numbers, code words). A corrupt model file only fails to load, but sherpa-onnx
//! ends the whole process when a valid ONNX file lacks the metadata its family needs (seen: a
//! Moonshine encoder named as Whisper's): detection checks what it can, and a folder nobody has
//! tried yet is best validated in a child process.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::models::{self, Progress, Stage};
use crate::{asr, ort, tts, util, wav};

/// The custom models' folder inside `models_dir()`: one folder per model id.
pub const DIR: &str = "custom";
/// Inside a downloaded model's folder: where it came from ([`Source`]).
pub const SOURCE_FILE: &str = "source.json";
/// Most bytes an archive may unpack to.
pub const MAX_UNPACKED: u64 = 4 << 30;
/// Most bytes a download may have.
pub const MAX_DOWNLOAD: u64 = 4 << 30;
/// Most entries (files and folders) an archive may have.
const MAX_ENTRIES: usize = 20_000;
/// Longest model id ([`check_id`]).
const ID_MAX: usize = 48;
/// Most voices a model may have (Kokoro multi-lang has 103, VCTK VITS 109), and the longest
/// voice id or name, in characters (model data becomes menu text and speech-to-text hotwords).
const MAX_VOICES: usize = 256;
const VOICE_NAME_MAX: usize = 64;
/// Largest tokens file, lexicon and voice recording a model may have (each is read whole).
const TOKENS_MAX: u64 = 16 << 20;
const LEXICON_MAX: u64 = 64 << 20;
const WAV_MAX: u64 = 64 << 20;

/// Which model slot a custom model fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    /// Speech-to-text.
    Stt,
    /// Speech output.
    Tts,
}

/// A sherpa-onnx model family this app loads (each one loaded and run with the shipped DLL).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Family {
    /// Encoder, decoder and joiner: NeMo (Parakeet) and icefall transducers, non-streaming.
    Transducer,
    Whisper,
    /// Moonshine v1 (preprocessor, encoder, two decoders) or v2 (encoder, merged decoder).
    Moonshine,
    Paraformer,
    SenseVoice,
    Dolphin,
    /// NeMo CTC (Parakeet TDT-CTC's CTC branch, Citrinet, Conformer CTC).
    NemoCtc,
    ZipformerCtc,
    Supertonic,
    /// Pocket TTS: each voice is a reference recording in the folder.
    Pocket,
    Kokoro,
    Kitten,
    Vits,
}

impl Family {
    pub fn slot(self) -> Slot {
        match self {
            Family::Supertonic | Family::Pocket | Family::Kokoro | Family::Kitten | Family::Vits => Slot::Tts,
            _ => Slot::Stt,
        }
    }

    /// For messages.
    pub fn name(self) -> &'static str {
        match self {
            Family::Transducer => "transducer",
            Family::Whisper => "Whisper",
            Family::Moonshine => "Moonshine",
            Family::Paraformer => "Paraformer",
            Family::SenseVoice => "SenseVoice",
            Family::Dolphin => "Dolphin",
            Family::NemoCtc => "NeMo CTC",
            Family::ZipformerCtc => "Zipformer CTC",
            Family::Supertonic => "Supertonic",
            Family::Pocket => "Pocket",
            Family::Kokoro => "Kokoro",
            Family::Kitten => "Kitten",
            Family::Vits => "VITS",
        }
    }
}

/// A model folder [`inspect`] understood.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detected {
    /// The folder holding the files (inside the one picked when that held a single folder).
    pub folder: PathBuf,
    pub slot: Slot,
    pub family: Family,
    /// Every file (or folder) the model loads, by its sherpa-onnx config field (`encoder`,
    /// `tokens`, `lexicon`, `dict_dir`, …): its path inside `folder`, `/`-separated; in the
    /// `lexicon` field only (the one sherpa-onnx splits), a comma joins several.
    pub files: BTreeMap<String, String>,
    /// Speech models: every voice, the first the default. Empty for speech-to-text.
    pub voices: Vec<DetectedVoice>,
    /// Whether hotwords bias it (transducers with BPE tokens; no other family has them).
    pub hotwords: bool,
    /// Things to know before using it, as sentences.
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedVoice {
    /// What `tts::set_voice` takes: "F1", "af_heart", "3", a Pocket recording's name.
    pub id: String,
    /// For menus: "Female 1", "af_heart", "Voice 4".
    pub name: String,
    /// Gender and language when known, else "".
    pub detail: String,
    /// The model's speaker id.
    pub sid: i32,
    /// Pocket: the recording that is this voice, inside the folder.
    pub reference: Option<String>,
}

impl Detected {
    /// Whether it loads file `field`.
    pub fn has(&self, field: &str) -> bool {
        self.files.contains_key(field)
    }

    /// The full path of `field` for sherpa-onnx (several lexicons joined by commas); an error
    /// when it isn't there any more (sherpa-onnx ends the process on a missing file).
    pub fn path(&self, field: &str) -> Result<String> {
        let rel = self.files.get(field).with_context(|| format!("the model has no {field} file"))?;
        ensure!(!self.folder.to_string_lossy().contains(','), "the model's folder path can't hold a comma");
        let mut out = Vec::new();
        for part in field_paths(field, rel) {
            ensure!(!part.contains(','), "the model's {field} file name can't hold a comma");
            let p = self.folder.join(part);
            ensure!(p.exists(), "model file missing: {part}");
            out.push(p.to_string_lossy().into_owned());
        }
        Ok(out.join(","))
    }

    /// [`Detected::path`] when it loads `field`.
    pub fn path_if(&self, field: &str) -> Result<Option<String>> {
        if self.has(field) { self.path(field).map(Some) } else { Ok(None) }
    }

    /// Every path inside `folder` it loads (files, and folders such as `dict_dir`).
    fn kept(&self) -> BTreeSet<String> {
        self.files
            .iter()
            .flat_map(|(field, rel)| field_paths(field, rel))
            .chain(self.voices.iter().filter_map(|v| v.reference.as_deref()))
            .map(str::to_string)
            .collect()
    }
}

/// The paths in [`Detected::files`]`[field]`: several only in `lexicon` (sherpa-onnx splits
/// no other field at commas).
fn field_paths<'a>(field: &str, rel: &'a str) -> Vec<&'a str> {
    if field == "lexicon" { rel.split(',').collect() } else { vec![rel] }
}

/// Finds the model in `folder` (or in the single folder inside it, as archives unpack): its
/// family, the files it loads, its voices (at most [`MAX_VOICES`]), and notes. Reads file
/// names and ONNX metadata only. Refuses a folder on another computer, and a tokens file,
/// lexicon or voice recording too big to read whole.
pub fn inspect(folder: &Path) -> Result<Detected> {
    ensure!(local_path(folder), "a model folder on another computer (a network path) isn't accepted");
    ensure!(folder.is_dir(), "{} isn't a folder", shown(folder));
    let folder = model_root(folder)?;
    let listing = Listing::read(&folder)?;
    bounded(detect(&folder, &listing)?)
}

/// Whether `p` is on this computer: a drive path (`C:\…`, `\\?\C:\…`) or a relative one, not
/// a network share (`\\server\share`, `\\?\UNC\…`), a device (`\\.\…`) or another `\\?\` or
/// `\??\` form. Checked before the path is touched: opening a share sends the user's login.
fn local_path(p: &Path) -> bool {
    use std::path::{Component, Prefix};
    let s = p.as_os_str().to_string_lossy();
    let b = s.as_bytes();
    let sep = |i: usize| b.get(i).is_some_and(|&c| c == b'\\' || c == b'/');
    match p.components().next() {
        Some(Component::Prefix(prefix)) => matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
        _ => !(sep(0) && (sep(1) || b.get(1..3) == Some(b"??"))),
    }
}

/// A path's last part for messages, never the whole path (it holds the user's name).
fn shown(p: &Path) -> String {
    p.file_name().map_or_else(|| "the folder".to_string(), |n| n.to_string_lossy().into_owned())
}

/// `d` with its voices capped ([`MAX_VOICES`], [`VOICE_NAME_MAX`]); an error when a file it
/// reads whole is too big.
fn bounded(mut d: Detected) -> Result<Detected> {
    for v in &mut d.voices {
        v.id = v.id.chars().take(VOICE_NAME_MAX).collect();
        v.name = v.name.chars().take(VOICE_NAME_MAX).collect();
    }
    let mut ids = HashSet::new();
    d.voices.retain(|v| ids.insert(v.id.clone()));
    d.voices.truncate(MAX_VOICES);
    let fits = |rel: &str, max: u64, what: &str| -> Result<()> {
        let len = fs::metadata(d.folder.join(rel)).map_or(0, |m| m.len());
        ensure!(len <= max, "{rel} is {} MB, more than the {} MB a {what} may have", len.div_ceil(1 << 20), max >> 20);
        Ok(())
    };
    if let Some(tokens) = d.files.get("tokens") {
        fits(tokens, TOKENS_MAX, "tokens file")?;
    }
    if let Some(lexicons) = d.files.get("lexicon") {
        for l in field_paths("lexicon", lexicons) {
            fits(l, LEXICON_MAX, "lexicon")?;
        }
    }
    for r in d.voices.iter().filter_map(|v| v.reference.as_deref()) {
        fits(r, WAV_MAX, "voice recording")?;
    }
    Ok(d)
}

/// `folder`, or the folder inside it when that is all it holds (twice at most). A link
/// (symbolic link or junction) inside is refused: the files behind it could change after the
/// check without the folder changing.
fn model_root(folder: &Path) -> Result<PathBuf> {
    let mut at = folder.to_path_buf();
    for _ in 0..2 {
        let entries: Vec<fs::DirEntry> = fs::read_dir(&at)
            .with_context(|| format!("reading {}", shown(&at)))?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != SOURCE_FILE)
            .collect();
        for e in &entries {
            no_link(e)?;
        }
        match entries.as_slice() {
            [only] if only.file_type().is_ok_and(|t| t.is_dir()) => at = only.path(),
            _ => break,
        }
    }
    Ok(at)
}

/// An error for a symbolic link or junction (a name-surrogate reparse point) in a model folder.
fn no_link(e: &fs::DirEntry) -> Result<()> {
    let link = e.file_type().with_context(|| format!("reading {}", e.file_name().to_string_lossy()))?.is_symlink();
    ensure!(!link, "{} is a link (symbolic link or junction): copy the model's files into its folder", e.file_name().to_string_lossy());
    Ok(())
}

/// A model folder's contents: file names at the top, folder names, and the WAV recordings (at
/// the top or in `test_wavs/`, paths inside the folder).
struct Listing {
    files: Vec<String>,
    dirs: Vec<String>,
    wavs: Vec<String>,
}

impl Listing {
    fn read(folder: &Path) -> Result<Listing> {
        let mut l = Listing { files: Vec::new(), dirs: Vec::new(), wavs: Vec::new() };
        for e in fs::read_dir(folder).with_context(|| format!("reading {}", shown(folder)))? {
            let e = e?;
            no_link(&e)?;
            let Ok(name) = e.file_name().into_string() else { continue };
            // sherpa-onnx splits some paths at commas: such names are never used.
            if name.contains(',') {
                continue;
            }
            if e.file_type()?.is_dir() {
                l.dirs.push(name);
            } else {
                l.files.push(name);
            }
        }
        l.files.sort();
        l.dirs.sort();
        l.wavs = l.files.iter().filter(|f| lower(f).ends_with(".wav")).cloned().collect();
        if l.dirs.iter().any(|d| d == "test_wavs") {
            let mut more = Vec::new();
            for e in fs::read_dir(folder.join("test_wavs"))? {
                let e = e?;
                no_link(&e)?;
                if let Ok(f) = e.file_name().into_string()
                    && lower(&f).ends_with(".wav")
                    && !f.contains(',')
                {
                    more.push(format!("test_wavs/{f}"));
                }
            }
            more.sort();
            l.wavs.extend(more);
        }
        Ok(l)
    }

    fn has(&self, name: &str) -> bool {
        self.files.iter().any(|f| f.eq_ignore_ascii_case(name))
    }

    /// The model file (`.onnx` or `.ort`) whose lower-case name passes `test`: an int8 one
    /// first, then the shortest name.
    fn model(&self, test: impl Fn(&str) -> bool) -> Option<String> {
        self.files
            .iter()
            .filter(|f| {
                let l = lower(f);
                (l.ends_with(".onnx") || l.ends_with(".ort")) && test(&l)
            })
            .min_by_key(|f| (!lower(f).contains("int8"), f.len(), (*f).clone()))
            .cloned()
    }

    /// `tokens.txt`, else a file ending in `tokens.txt` (Whisper's `tiny.en-tokens.txt`).
    fn tokens(&self) -> Option<String> {
        if self.has("tokens.txt") {
            return Some("tokens.txt".into());
        }
        self.files.iter().filter(|f| lower(f).ends_with("tokens.txt")).min_by_key(|f| f.len()).cloned()
    }

    fn models(&self) -> impl Iterator<Item = &String> {
        self.files.iter().filter(|f| {
            let l = lower(f);
            l.ends_with(".onnx") || l.ends_with(".ort")
        })
    }
}

fn lower(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// The model's files by config field; an error naming what's missing.
fn need(what: &str, fields: Vec<(&str, Option<String>)>) -> Result<BTreeMap<String, String>> {
    let missing: Vec<&str> = fields.iter().filter(|(_, f)| f.is_none()).map(|(k, _)| *k).collect();
    ensure!(missing.is_empty(), "this looks like a {what} model, but it has no {} file", missing.join(", "));
    Ok(fields.into_iter().filter_map(|(k, f)| Some((k.to_string(), f?))).collect())
}

fn detect(folder: &Path, l: &Listing) -> Result<Detected> {
    ensure!(l.models().next().is_some(), "{} has no model files (.onnx)", shown(folder));
    let done = |family: Family, files: BTreeMap<String, String>| Detected {
        folder: folder.to_path_buf(),
        slot: family.slot(),
        family,
        files,
        voices: Vec::new(),
        hotwords: false,
        notes: Vec::new(),
    };
    let tokens = l.tokens();

    // Speech output first: their files have telling names.
    if l.model(|f| f.contains("vector_estimator")).is_some() || l.has("unicode_indexer.bin") {
        let files = need(
            "Supertonic",
            vec![
                ("duration_predictor", l.model(|f| f.contains("duration_predictor"))),
                ("text_encoder", l.model(|f| f.contains("text_encoder"))),
                ("vector_estimator", l.model(|f| f.contains("vector_estimator"))),
                ("vocoder", l.model(|f| f.contains("vocoder"))),
                ("tts_json", l.has("tts.json").then(|| "tts.json".to_string())),
                ("unicode_indexer", l.has("unicode_indexer.bin").then(|| "unicode_indexer.bin".to_string())),
                ("voice_style", l.has("voice.bin").then(|| "voice.bin".to_string())),
            ],
        )?;
        let count = supertonic_voices(&folder.join("voice.bin"))?;
        let mut d = done(Family::Supertonic, files);
        d.voices = supertonic_voice_list(count);
        return Ok(d);
    }
    if l.model(|f| f.contains("lm_flow") || f.contains("text_conditioner")).is_some() {
        let files = need(
            "Pocket",
            vec![
                ("lm_flow", l.model(|f| f.contains("lm_flow"))),
                ("lm_main", l.model(|f| f.contains("lm_main"))),
                ("encoder", l.model(|f| f.contains("encoder"))),
                ("decoder", l.model(|f| f.contains("decoder"))),
                ("text_conditioner", l.model(|f| f.contains("text_conditioner"))),
                ("vocab_json", l.has("vocab.json").then(|| "vocab.json".to_string())),
                ("token_scores_json", l.has("token_scores.json").then(|| "token_scores.json".to_string())),
            ],
        )?;
        ensure!(!l.wavs.is_empty(), "a Pocket model needs a voice recording (a .wav file) in its folder");
        let mut d = done(Family::Pocket, files);
        d.voices = l
            .wavs
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let name = Path::new(w).file_stem().map_or_else(|| format!("Voice {}", i + 1), |s| s.to_string_lossy().into_owned());
                DetectedVoice { id: name.clone(), name, detail: String::new(), sid: 0, reference: Some(w.clone()) }
            })
            .collect();
        d.notes.push("Each voice is a recording in the model's folder: add a .wav to add a voice.".into());
        return Ok(d);
    }

    // Moonshine: v1 has four models, v2 an encoder and a merged decoder.
    if l.model(|f| f.contains("uncached_decode") || f.contains("preprocess")).is_some() {
        let files = need(
            "Moonshine",
            vec![
                ("preprocessor", l.model(|f| f.contains("preprocess"))),
                ("encoder", l.model(|f| f.starts_with("encode"))),
                ("uncached_decoder", l.model(|f| f.contains("uncached_decode"))),
                ("cached_decoder", l.model(|f| f.contains("cached_decode") && !f.contains("uncached"))),
                ("tokens", tokens.clone()),
            ],
        )?;
        return Ok(done(Family::Moonshine, files));
    }
    if l.model(|f| f.contains("merged")).is_some() && l.model(|f| f.contains("encoder")).is_some() {
        let files = need(
            "Moonshine",
            vec![
                ("encoder", l.model(|f| f.contains("encoder"))),
                ("merged_decoder", l.model(|f| f.contains("merged"))),
                ("tokens", tokens.clone()),
            ],
        )?;
        return Ok(done(Family::Moonshine, files));
    }

    // Transducers: encoder, decoder, joiner.
    if let Some(joiner) = l.model(|f| f.contains("joiner")) {
        let files = need(
            "transducer",
            vec![
                ("encoder", l.model(|f| f.contains("encoder"))),
                ("decoder", l.model(|f| f.contains("decoder"))),
                ("joiner", Some(joiner)),
                ("tokens", tokens.clone()),
            ],
        )?;
        let meta = onnx_metadata(&folder.join(&files["encoder"])).unwrap_or_default();
        let streaming = meta.get("comment").is_some_and(|c| lower(c).contains("streaming"))
            || meta.contains_key("decode_chunk_len")
            || files["encoder"].contains("chunk-");
        ensure!(!streaming, "this is a streaming (online) transducer; only non-streaming (offline) models load here");
        let mut d = done(Family::Transducer, files);
        d.hotwords = bpe_tokens(&d.folder.join(&d.files["tokens"]));
        if !d.hotwords {
            d.notes.push("Its tokens aren't BPE pieces, so hotwords can't bias it.".into());
        }
        return Ok(d);
    }

    // Encoder and decoder, no joiner: Whisper.
    if let (Some(encoder), Some(decoder)) = (l.model(|f| f.contains("encoder")), l.model(|f| f.contains("decoder"))) {
        let meta = onnx_metadata(&folder.join(&encoder)).unwrap_or_default();
        let model_type = meta.get("model_type").cloned().unwrap_or_default();
        let whisper = lower(&model_type).contains("whisper") || lower(&encoder).contains("-encoder");
        ensure!(
            whisper,
            "an encoder and decoder model ({}) this app can't load yet; supported: transducers, Whisper, Moonshine, Paraformer, SenseVoice, Dolphin, NeMo CTC, Zipformer CTC",
            if model_type.is_empty() { "unknown kind" } else { model_type.as_str() }
        );
        // sherpa-onnx ends the process when a Whisper encoder lacks this.
        ensure!(meta.contains_key("n_mels"), "{encoder} isn't a sherpa-onnx Whisper export (no n_mels in its metadata)");
        let files = need("Whisper", vec![("encoder", Some(encoder)), ("decoder", Some(decoder)), ("tokens", tokens.clone())])?;
        let mut d = done(Family::Whisper, files);
        if !lower(&d.files["encoder"]).contains(".en") {
            d.notes.push("A multilingual Whisper model guesses the language of each command.".into());
        }
        return Ok(d);
    }

    // One model file: the family is in its metadata (or, failing that, the folder's name).
    // `model.int8.onnx`, else one model in variants (`vits-ljs.onnx`, `vits-ljs.int8.onnx`).
    let stems: BTreeSet<String> = l.models().map(|f| lower(f.split('.').next().unwrap_or(f))).collect();
    let model = l
        .model(|f| f.starts_with("model"))
        .or_else(|| (stems.len() == 1).then(|| l.model(|_| true)).flatten())
        .with_context(|| format!("{} has several model files and none of a kind this app knows", shown(folder)))?;
    let meta = onnx_metadata(&folder.join(&model)).unwrap_or_default();
    let model_type = lower(meta.get("model_type").map_or("", String::as_str));
    let named = lower(&folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let is = |words: &[&str]| words.iter().any(|w| model_type.contains(w) || (model_type.is_empty() && named.contains(w)));

    if is(&["kokoro"]) || is(&["kitten"]) || is(&["vits", "piper"]) {
        let family = if is(&["kokoro"]) {
            Family::Kokoro
        } else if is(&["kitten"]) {
            Family::Kitten
        } else {
            Family::Vits
        };
        return lexicon_voice(l, family, model, tokens, &meta).map(|(files, voices, notes)| Detected {
            voices,
            notes,
            ..done(family, files)
        });
    }

    let family = if is(&["sense_voice", "sense-voice", "sensevoice"]) {
        Family::SenseVoice
    } else if is(&["paraformer"]) {
        Family::Paraformer
    } else if is(&["dolphin"]) {
        Family::Dolphin
    } else if is(&["zipformer2_ctc", "zipformer_ctc", "zipformer-ctc"]) {
        Family::ZipformerCtc
    } else if is(&["encdecctc", "encdechybridrnntctc", "nemo-ctc", "nemo_ctc", "tdt_ctc", "tdt-ctc"]) {
        Family::NemoCtc
    } else {
        let what = if model_type.is_empty() { "of an unknown kind".to_string() } else { format!("of kind {model_type:?}") };
        bail!(
            "{} holds a model {what} this app can't load; supported: transducers, Whisper, Moonshine, Paraformer, SenseVoice, Dolphin, NeMo CTC, Zipformer CTC, Supertonic, Pocket, and Kokoro, Kitten or VITS with a lexicon",
            shown(folder)
        );
    };
    let files = need(family.name(), vec![("model", Some(model)), ("tokens", tokens)])?;
    Ok(done(family, files))
}

/// A lexicon model's files, voices and notes.
type LexiconModel = (BTreeMap<String, String>, Vec<DetectedVoice>, Vec<String>);

/// Kokoro, Kitten and VITS without espeak-ng: only with a lexicon file.
fn lexicon_voice(
    l: &Listing,
    family: Family,
    model: String,
    tokens: Option<String>,
    meta: &HashMap<String, String>,
) -> Result<LexiconModel> {
    let mut lexicons: Vec<String> = l
        .files
        .iter()
        .filter(|f| {
            let f = lower(f);
            f.starts_with("lexicon") && f.ends_with(".txt")
        })
        .cloned()
        .collect();
    // American and British English lexicons spell the same words two ways: American wins.
    if lexicons.iter().any(|f| lower(f) == "lexicon-us-en.txt") {
        lexicons.retain(|f| lower(f) != "lexicon-gb-en.txt");
    }
    lexicons.sort_by_key(|f| (lower(f) != "lexicon-us-en.txt", f.clone()));
    ensure!(
        !lexicons.is_empty(),
        "this {} model needs espeak-ng for its words, which the shipped sherpa-onnx doesn't have, and its folder has no lexicon file",
        family.name()
    );
    let mut fields = vec![("model", Some(model)), ("tokens", tokens), ("lexicon", Some(lexicons.join(",")))];
    if family != Family::Vits {
        fields.push(("voices", l.has("voices.bin").then(|| "voices.bin".to_string())));
    }
    if family == Family::Kokoro && l.dirs.iter().any(|d| d == "dict") {
        fields.push(("dict_dir", Some("dict".into())));
    }
    let files = need(family.name(), fields)?;

    let names: Vec<String> = meta
        .get("speaker_names")
        .map(|s| s.split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect())
        .unwrap_or_default();
    let count = match meta.get("n_speakers").and_then(|n| n.trim().parse::<usize>().ok()) {
        Some(n) if n > 0 => n,
        _ if !names.is_empty() => names.len(),
        _ => 1,
    };
    let voices = (0..count.min(MAX_VOICES))
        .map(|i| {
            let (id, name) = match names.get(i) {
                Some(n) if names.len() == count => (n.clone(), n.clone()),
                _ => ((i + 1).to_string(), format!("Voice {}", i + 1)),
            };
            DetectedVoice { id, name, detail: String::new(), sid: i as i32, reference: None }
        })
        .collect();
    let notes = vec![format!(
        "Without espeak-ng, the {} model skips every word missing from its lexicon (often numbers and code words).",
        family.name()
    )];
    Ok((files, voices, notes))
}

/// The voice count in Supertonic's `voice.bin` (its first 8 bytes, little-endian).
fn supertonic_voices(voice_bin: &Path) -> Result<usize> {
    let mut head = [0u8; 8];
    File::open(voice_bin)
        .and_then(|mut f| f.read_exact(&mut head))
        .context("reading voice.bin")?;
    let count = u64::from_le_bytes(head);
    ensure!((1..=1000).contains(&count), "voice.bin doesn't look like Supertonic voices");
    Ok(count as usize)
}

/// Supertonic's voices: ten are F1-F5 then M1-M5 (`voice.bin` holds them sorted), others
/// numbered.
pub(crate) fn supertonic_voice_list(count: usize) -> Vec<DetectedVoice> {
    (0..count)
        .map(|i| {
            let (id, name, detail) = if count == 10 {
                let (letter, word, gender) = if i < 5 { ("F", "Female", "female") } else { ("M", "Male", "male") };
                let n = i % 5 + 1;
                (format!("{letter}{n}"), format!("{word} {n}"), gender.to_string())
            } else {
                ((i + 1).to_string(), format!("Voice {}", i + 1), String::new())
            };
            DetectedVoice { id, name, detail, sid: i as i32, reference: None }
        })
        .collect()
}

/// Whether `tokens.txt` holds SentencePiece pieces (`▁the`): hotwords then work through a
/// generated `bpe.vocab`.
fn bpe_tokens(tokens: &Path) -> bool {
    let Ok(f) = File::open(tokens) else { return false };
    // A file of one huge line is read 1 MiB at most.
    BufReader::new(f.take(1 << 20)).lines().take(5000).map_while(|l| l.ok()).any(|l| l.starts_with('▁'))
}

/// The `metadata_props` of an ONNX model (sherpa-onnx's exports keep `model_type`,
/// `n_speakers`, `speaker_names`, … there), read by skipping from field to field of the
/// top-level ModelProto: the graph is never read. Empty for `.ort` files.
pub fn onnx_metadata(path: &Path) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    if lower(&path.to_string_lossy()).ends_with(".ort") {
        return Ok(out);
    }
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = file.metadata()?.len();
    let mut f = BufReader::new(file);
    let mut meta_bytes = 0u64;
    while let Some(tag) = varint(&mut f)? {
        let (field, wire) = (tag >> 3, tag & 7);
        match wire {
            0 => {
                varint(&mut f)?.context("not an ONNX model")?;
            }
            1 => f.seek_relative(8)?,
            5 => f.seek_relative(4)?,
            2 => {
                let n = varint(&mut f)?.context("not an ONNX model")?;
                ensure!(n <= len, "not an ONNX model");
                if field == 14 {
                    meta_bytes += n;
                    ensure!(meta_bytes <= 8 << 20, "{}: too much metadata", path.display());
                    let mut buf = vec![0u8; n as usize];
                    f.read_exact(&mut buf).context("not an ONNX model")?;
                    if let Some((k, v)) = metadata_entry(&buf) {
                        out.insert(k, v);
                    }
                } else {
                    f.seek_relative(n as i64)?;
                }
            }
            _ => bail!("{} isn't an ONNX model", path.display()),
        }
        if f.stream_position()? >= len {
            break;
        }
    }
    Ok(out)
}

/// A protobuf varint; `None` at the end of the file.
fn varint(r: &mut impl Read) -> Result<Option<u64>> {
    let mut out = 0u64;
    for i in 0..10 {
        let mut b = [0u8; 1];
        match r.read(&mut b)? {
            0 if i == 0 => return Ok(None),
            0 => bail!("not an ONNX model (cut short)"),
            _ => {}
        }
        out |= u64::from(b[0] & 0x7f) << (7 * i);
        if b[0] & 0x80 == 0 {
            return Ok(Some(out));
        }
    }
    bail!("not an ONNX model (bad number)")
}

/// A StringStringEntryProto: key (1) and value (2).
fn metadata_entry(mut buf: &[u8]) -> Option<(String, String)> {
    let (mut key, mut value) = (None, String::new());
    while !buf.is_empty() {
        let tag = varint(&mut buf).ok()??;
        if tag & 7 != 2 {
            return None;
        }
        let n = usize::try_from(varint(&mut buf).ok()??).ok()?;
        let bytes = buf.get(..n)?;
        let text = String::from_utf8_lossy(bytes).into_owned();
        match tag >> 3 {
            1 => key = Some(text),
            2 => value = text,
            _ => {}
        }
        buf = &buf[n..];
    }
    Some((key?, value))
}

/// What [`validate`] found.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Validation {
    pub family: Family,
    /// Loading the model.
    pub load_ms: u64,
    /// Transcribing the clip, or speaking the sentence.
    pub run_ms: u64,
    /// Seconds of audio: the clip transcribed, or the speech made.
    pub audio_seconds: f32,
    /// Speech-to-text: what the clip says, and what it heard.
    pub said: Option<String>,
    pub heard: Option<String>,
    /// Speech-to-text: the share of the clip's words it heard (0 to 1).
    pub words_right: Option<f32>,
}

/// What the speech-to-text test clip says (rendered by the Windows default voice).
pub const CLIP_TEXT: &str = "Please open the settings window and check the speech model.";
/// What a speech model says in the test.
pub const TEST_SENTENCE: &str = "This is a test.";

/// Loads `model` and runs it once, timed: speech-to-text transcribes [`CLIP_TEXT`] as the
/// Windows default voice says it; a speech model says [`TEST_SENTENCE`] into memory (nothing
/// is played). An error when it can't load or run.
pub fn validate(model: &Detected) -> Result<Validation> {
    match model.slot {
        Slot::Stt => {
            let clip = test_clip()?;
            let start = Instant::now();
            let t = asr::Transcriber::from_detected(model, 2, &[], &ort::provider()?)?;
            let load_ms = start.elapsed().as_millis() as u64;
            let start = Instant::now();
            let heard = t.transcribe(&clip)?;
            Ok(Validation {
                family: model.family,
                load_ms,
                run_ms: start.elapsed().as_millis() as u64,
                audio_seconds: clip.len() as f32 / 16_000.0,
                words_right: Some(words_right(CLIP_TEXT, &heard)),
                said: Some(CLIP_TEXT.into()),
                heard: Some(heard),
            })
        }
        Slot::Tts => {
            let start = Instant::now();
            let neural = tts::Neural::load_detected("custom", "custom model", model)?;
            let load_ms = start.elapsed().as_millis() as u64;
            let start = Instant::now();
            let (samples, rate) = neural.speak(TEST_SENTENCE, "", 1.0)?;
            let run_ms = start.elapsed().as_millis() as u64;
            ensure!(samples.iter().any(|s| s.abs() > 0.01), "the {} model made only silence", model.family.name());
            Ok(Validation {
                family: model.family,
                load_ms,
                run_ms,
                audio_seconds: samples.len() as f32 / rate as f32,
                said: None,
                heard: None,
                words_right: None,
            })
        }
    }
}

/// [`CLIP_TEXT`] as the Windows default voice says it: 16 kHz mono.
pub fn test_clip() -> Result<Vec<f32>> {
    let wav = tts::windows_wav(CLIP_TEXT, None, 1.0).context("Windows couldn't render the test clip (no Windows voice?)")?;
    let pcm = wav::parse_pcm16(&wav).context("reading the test clip")?;
    let channels = usize::from(pcm.channels);
    let mono: Vec<f32> = pcm
        .samples
        .chunks(channels)
        .map(|frame| frame.iter().map(|&s| f32::from(s) / 32768.0).sum::<f32>() / channels as f32)
        .collect();
    if pcm.sample_rate == 16_000 {
        return Ok(mono);
    }
    let rate = i32::try_from(pcm.sample_rate).context("sample rate")?;
    let resampler = sherpa_onnx::LinearResampler::create(rate, 16_000).context("no resampler")?;
    Ok(resampler.resample(&mono, true))
}

/// The share of `said`'s words found in `heard` (case, punctuation and order ignored).
fn words_right(said: &str, heard: &str) -> f32 {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
    };
    let said = words(said);
    let mut heard = words(heard);
    if said.is_empty() {
        return 0.0;
    }
    let mut right = 0;
    for w in &said {
        if let Some(i) = heard.iter().position(|h| h == w) {
            heard.remove(i);
            right += 1;
        }
    }
    right as f32 / said.len() as f32
}

/// Where a download came from, kept as `source.json` in its folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    /// The link as `scheme://host/path`: its query and fragment (which may hold a key) dropped.
    pub url: String,
    /// Of the downloaded archive.
    pub sha256: String,
    pub bytes: u64,
    /// UTC, ISO 8601.
    pub downloaded: String,
}

/// A downloaded model, in place.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Installed {
    pub model: Detected,
    pub source: Source,
}

/// Custom model `id`'s download folder in `models_dir`; an error for an id [`check_id`] refuses.
pub fn folder(models_dir: &Path, id: &str) -> Result<PathBuf> {
    check_id(id)?;
    Ok(models_dir.join(DIR).join(id))
}

/// A model id is a folder name: 1 to 48 of `a-z`, `0-9`, `-`, `_`, starting with a letter or
/// digit, and not a Windows device name (`con`, `nul`, `com1`, …).
pub fn check_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= ID_MAX
            && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
            && id.as_bytes()[0].is_ascii_alphanumeric()
            && windows_name_ok(id),
        "a model id is 1 to {ID_MAX} lower-case letters, digits, - or _, and not a Windows device name such as con or nul (got {id:?})"
    );
    Ok(())
}

/// Only http and https, with a host and no user name or password in the link.
pub fn check_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .context("only http:// and https:// links can be downloaded")?;
    ensure!(!url.chars().any(|c| c.is_control() || c.is_whitespace()), "the link has spaces or control characters");
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    ensure!(!host.is_empty(), "the link has no server name");
    ensure!(!host.contains('@'), "a link with a user name or password in it isn't accepted");
    Ok(())
}

/// `url` without its query and fragment: `scheme://host/path`.
fn plain_url(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// The custom models downloading now.
static DOWNLOADING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A model id in [`DOWNLOADING`] while this lives.
struct Downloading(String);

impl Downloading {
    /// An error when `id` is already downloading.
    fn start(id: &str) -> Result<Downloading> {
        let mut downloading = DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(!downloading.iter().any(|d| d == id), "the model {id} is already downloading");
        downloading.push(id.to_string());
        Ok(Downloading(id.to_string()))
    }
}

impl Drop for Downloading {
    fn drop(&mut self) {
        DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner()).retain(|id| *id != self.0);
    }
}

/// Downloads the archive at `url` (`.tar.bz2`, `.tar.gz`, `.tar` or `.zip`, told apart by its
/// first bytes) on a background-priority thread into `models_dir\custom\<id>\`, replacing
/// what was there: resumed from `models\.download\custom-<id>-<url hash>.part` (`Range` with
/// `If-Range`, as [`models::download_part`] does), checked against `sha256` when given (an
/// http:// link needs it; an https:// one may not redirect to http://), unpacked with
/// [`unpack`], kept only if [`inspect`] finds a model (then only its files are kept), and its
/// sha256 recorded in `source.json`. The archive's folders stay as they are inside
/// `custom\<id>\`, so the model reads the same there as it did unpacked. A download that fails
/// leaves its `.part` to resume; a resumed one that turns out damaged is fetched again from the
/// start once. One download per id at a time.
pub fn download(
    models_dir: &Path,
    id: &str,
    url: &str,
    sha256: Option<&str>,
    on_progress: &(dyn Fn(Progress<'_>) + Sync),
) -> Result<Installed> {
    check_id(id)?;
    check_url(url)?;
    if let Some(s) = sha256 {
        ensure!(s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()), "a sha256 is 64 hex digits");
    }
    ensure!(
        url.starts_with("https://") || sha256.is_some(),
        "an http:// link can be tampered with on the way: give the download's sha256, or use an https:// link"
    );
    let _downloading = Downloading::start(id)?;
    std::thread::scope(|s| {
        s.spawn(|| {
            models::background_priority();
            fetch(models_dir, id, url, sha256, on_progress)
        })
        .join()
        .unwrap_or_else(|_| Err(anyhow!("the download thread panicked")))
    })
}

/// The `.part` of `id` downloading from `url`: named after both, so a part only ever resumes
/// from the link it came from.
fn part_path(work: &Path, id: &str, url: &str) -> PathBuf {
    let hash = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(url.as_bytes()));
    work.join(format!("custom-{id}-{}.part", &hash[..12]))
}

/// Deletes every `.part` of `id` in `work` (whatever its link) and their validators.
fn remove_parts(work: &Path, id: &str) -> Result<()> {
    let prefix = format!("custom-{id}-");
    let Ok(entries) = fs::read_dir(work) else { return Ok(()) };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else { continue };
        // `<12 hex>.part`: another id's (`custom-<id>-x-…`) never matches.
        let ours = rest.get(..12).is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            && matches!(rest.get(12..), Some(".part" | ".part.validator"));
        if ours {
            models::remove_file(&e.path())?;
        }
    }
    Ok(())
}

fn fetch(
    models_dir: &Path,
    id: &str,
    url: &str,
    sha256: Option<&str>,
    on_progress: &(dyn Fn(Progress<'_>) + Sync),
) -> Result<Installed> {
    let work = models::Work::enter(models_dir)?;
    let part = part_path(work.path(), id, url);
    let tmp = work.path().join(format!("custom-{id}.unpack"));
    // Unpacked into a folder named as its home will be: `inspect` reads the same names there.
    let root = tmp.join(id);
    let agent = models::agent(url.starts_with("https://"));
    let report = |stage, done, total| on_progress(Progress { id, stage, done, total });
    let mut again = false;
    loop {
        let (resumed, bytes) = models::download_part(&agent, url, None, MAX_DOWNLOAD, &part, &report)?;
        report(Stage::Checking, bytes, bytes);
        let sum = models::sha256_file(&part)?;
        // A resumed download that turns out damaged is fetched again from the start, once.
        let retry = resumed && !again;
        if let Some(want) = sha256
            && !sum.eq_ignore_ascii_case(want)
        {
            models::remove_part(&part)?;
            ensure!(retry, "the download is damaged (sha256 {sum}, expected {})", want.to_ascii_lowercase());
            again = true;
            continue;
        }
        report(Stage::Unpacking, bytes, bytes);
        if tmp.exists() {
            fs::remove_dir_all(&tmp).with_context(|| format!("clearing the unpacked copy of {id}"))?;
        }
        fs::create_dir_all(&root).with_context(|| format!("creating the unpack folder of {id}"))?;
        let found = unpack(&part, &root, MAX_UNPACKED).and_then(|_| inspect(&root));
        let model = match found {
            Ok(m) => m,
            Err(e) => {
                let _ = fs::remove_dir_all(&tmp);
                // Complete but no model: nothing to resume.
                models::remove_part(&part)?;
                if retry {
                    again = true;
                    continue;
                }
                return Err(e);
            }
        };
        let source = Source { url: plain_url(url).into(), sha256: sum, bytes, downloaded: util::utc_iso() };
        let installed = install(models_dir, id, &root, &model, &source, work.path());
        let _ = fs::remove_dir_all(&tmp);
        let installed = installed?;
        remove_parts(work.path(), id)?;
        report(Stage::Done, bytes, bytes);
        return Ok(installed);
    }
}

/// Moves the unpacked `model` found in `root` (only the files it loads, at the same paths
/// inside `root`) to `id`'s folder with `source.json`, and checks that it reads the same there:
/// otherwise it's taken out again and the model it replaced put back.
fn install(models_dir: &Path, id: &str, root: &Path, model: &Detected, source: &Source, work: &Path) -> Result<Installed> {
    let inner = model.folder.strip_prefix(root).context("the model isn't in its unpack folder")?;
    let above: Vec<String> = inner.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let keep = model.kept().into_iter().map(|k| above.iter().cloned().chain([k]).collect::<Vec<_>>().join("/")).collect();
    prune(root, &keep)?;
    let json = serde_json::to_string_pretty(source)?;
    fs::write(root.join(SOURCE_FILE), json).with_context(|| format!("writing {SOURCE_FILE}"))?;
    let dest = folder(models_dir, id)?;
    let old = work.join(format!("custom-{id}.old"));
    if old.exists() {
        fs::remove_dir_all(&old).with_context(|| format!("clearing the old copy of {id}"))?;
    }
    if dest.exists() {
        util::rename_retrying(&dest, &old).with_context(|| format!("moving the old {id} aside"))?;
    }
    let placed = fs::create_dir_all(models_dir.join(DIR))
        .and_then(|()| util::rename_retrying(root, &dest))
        .with_context(|| format!("moving {id} into place"))
        .and_then(|()| {
            let found = inspect(&dest)?;
            ensure!(
                found.family == model.family
                    && found.files == model.files
                    && found.voices == model.voices
                    && found.folder.strip_prefix(&dest).ok() == Some(inner),
                "the {} model reads differently once in place; not installed",
                model.family.name()
            );
            Ok(found)
        });
    match placed {
        Ok(found) => {
            let _ = fs::remove_dir_all(&old);
            Ok(Installed { model: found, source: source.clone() })
        }
        Err(e) => {
            if dest.exists() {
                let _ = fs::remove_dir_all(&dest);
            }
            if old.exists() {
                let _ = util::rename_retrying(&old, &dest);
            }
            Err(e)
        }
    }
}

/// Deletes everything under `root` but the `keep` paths (`/`-separated, files or folders).
fn prune(root: &Path, keep: &BTreeSet<String>) -> Result<()> {
    fn walk(dir: &Path, rel: &str, keep: &BTreeSet<String>) -> Result<bool> {
        let mut kept_any = false;
        for e in fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let kept = keep.contains(&path);
            if e.file_type()?.is_dir() {
                if kept || walk(&e.path(), &path, keep)? {
                    kept_any = true;
                } else {
                    fs::remove_dir_all(e.path())?;
                }
            } else if kept {
                kept_any = true;
            } else {
                fs::remove_file(e.path())?;
            }
        }
        Ok(kept_any)
    }
    walk(root, "", keep).map(|_| ()).context("tidying the unpacked model")
}

/// The downloaded model `id`'s `source.json`; `None` for an id [`check_id`] refuses.
pub fn source(models_dir: &Path, id: &str) -> Option<Source> {
    let text = fs::read_to_string(folder(models_dir, id).ok()?.join(SOURCE_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Whether model `id`'s downloaded files came from `url` (its `source.json` names the same
/// link, query and fragment aside). Files of another link aren't the model's.
pub fn downloaded_from(models_dir: &Path, id: &str, url: &str) -> bool {
    source(models_dir, id).is_some_and(|s| s.url == plain_url(url.trim()))
}

/// Deletes custom model `id`'s downloaded files and any unfinished download of it; an error
/// while it downloads.
pub fn remove(models_dir: &Path, id: &str) -> Result<()> {
    let dest = folder(models_dir, id)?;
    // Held throughout: no download starts meanwhile.
    let downloading = DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner());
    ensure!(!downloading.iter().any(|d| d == id), "the model {id} is downloading; remove it once that ends");
    if dest.exists() {
        fs::remove_dir_all(&dest).with_context(|| format!("removing the model {id}"))?;
    }
    let work = models::Work::enter(models_dir)?;
    remove_parts(work.path(), id)?;
    for leftover in [format!("custom-{id}.unpack"), format!("custom-{id}.old")] {
        let p = work.path().join(leftover);
        if p.exists() {
            fs::remove_dir_all(&p).with_context(|| format!("removing the unfinished download of {id}"))?;
        }
    }
    // Only while nothing downloads: an install may be about to move a model into it.
    if downloading.is_empty() {
        let _ = fs::remove_dir(models_dir.join(DIR));
    }
    Ok(())
}

/// An archive's kind, from its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Archive {
    Tar,
    TarBz2,
    TarGz,
    Zip,
}

fn archive_kind(path: &Path) -> Result<Archive> {
    let mut head = Vec::with_capacity(512);
    File::open(path).context("opening the download")?.take(512).read_to_end(&mut head)?;
    Ok(match head.as_slice() {
        [b'B', b'Z', b'h', ..] => Archive::TarBz2,
        [0x1f, 0x8b, ..] => Archive::TarGz,
        [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] => Archive::Zip,
        h if h.get(257..262) == Some(b"ustar") || tar_checksum_ok(h) => Archive::Tar,
        [0xfd, b'7', b'z', b'X', b'Z', ..] | [0x28, 0xb5, 0x2f, 0xfd, ..] | [b'7', b'z', 0xbc, 0xaf, ..] => {
            bail!("this archive kind (xz, zstd or 7z) isn't supported: use .tar.bz2, .tar.gz, .tar or .zip")
        }
        _ => bail!("the download isn't an archive (.tar.bz2, .tar.gz, .tar or .zip)"),
    })
}

/// Whether `h` is a tar header without the `ustar` mark (old v7 tar): its checksum (the octal
/// number at 148, over all 512 bytes with that field read as spaces) adds up.
fn tar_checksum_ok(h: &[u8]) -> bool {
    let Some(field) = h.get(148..156).filter(|_| h.len() == 512) else { return false };
    let text: String = field.iter().map(|&b| b as char).filter(|c| c.is_digit(8)).collect();
    let Ok(want) = u32::from_str_radix(&text, 8) else { return false };
    let sum: u32 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u32::from(b) }).sum();
    !text.is_empty() && sum == want && h[0] != 0
}

/// Most bytes an extension entry (a GNU long name or link, a pax header) may have: the tar
/// crate reads each one whole into memory.
const TAR_EXTENSION_MAX: u64 = 64 << 10;
/// Most bytes of headers, padding and skipped data a tar stream may hold besides its files.
const TAR_SLACK: u64 = 128 << 20;
/// Longest archive entry name, in bytes.
const NAME_MAX: usize = 512;
/// Most parts (folders and the file) in an archive entry's name.
const DEPTH_MAX: usize = 16;

/// Unpacks `archive` (`.tar.bz2`, `.tar.gz`, `.tar` or `.zip`, by its first bytes) into the
/// folder `out`. Refuses the whole archive at the first entry with an absolute path, `..`, a
/// drive or stream (`:`), a comma, a name Windows can't hold, a name over [`NAME_MAX`] bytes or
/// [`DEPTH_MAX`] parts, a link (symbolic or hard) or any other special entry, past
/// [`MAX_ENTRIES`] entries and folders, or once its files pass `cap` bytes. A tar is read
/// twice: first for its extension entries (each at most [`TAR_EXTENSION_MAX`] bytes), and its
/// stream never past `cap` + [`TAR_SLACK`] bytes. Returns the bytes written.
pub fn unpack(archive: &Path, out: &Path, cap: u64) -> Result<u64> {
    let kind = archive_kind(archive)?;
    let open = || -> Result<BufReader<File>> { Ok(BufReader::new(File::open(archive).context("opening the download")?)) };
    let tar_stream = || -> Result<Bounded<Box<dyn Read>>> {
        let file = open()?;
        let inner: Box<dyn Read> = match kind {
            Archive::TarBz2 => Box::new(bzip2::read::MultiBzDecoder::new(file)),
            Archive::TarGz => Box::new(flate2::read::MultiGzDecoder::new(file)),
            _ => Box::new(file),
        };
        Ok(Bounded { inner, left: cap.saturating_add(TAR_SLACK) })
    };
    let mut u = Unpacker { out, cap, written: 0, entries: 0, max_entries: MAX_ENTRIES, dirs: HashSet::new() };
    if kind == Archive::Zip {
        u.zip(open()?)?;
    } else {
        check_tar_extensions(tar_stream()?)?;
        u.tar(tar_stream()?)?;
    }
    Ok(u.written)
}

/// A reader that fails once more than `left` bytes come (a tar stream's bound).
struct Bounded<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(io::Error::other("the archive holds more than its files may unpack to; refused")),
            };
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        self.left -= n as u64;
        Ok(n)
    }
}

/// A tar's first pass, its entries raw: refuses an extension entry over [`TAR_EXTENSION_MAX`]
/// bytes before the tar crate reads one whole.
fn check_tar_extensions(reader: impl Read) -> Result<()> {
    let mut tar = tar::Archive::new(reader);
    for (n, entry) in tar.entries().context("reading the archive")?.raw(true).enumerate() {
        // A file has at most a long name, a long link and a pax header besides itself.
        ensure!(n < 4 * MAX_ENTRIES, "the archive has more than {MAX_ENTRIES} entries");
        let entry = entry.context("reading the archive")?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_gnu_longlink() || kind.is_pax_local_extensions() || kind.is_pax_global_extensions()
        {
            let size = entry.header().entry_size().context("reading the archive")?;
            ensure!(
                size <= TAR_EXTENSION_MAX,
                "the archive has a {size}-byte extension header (a long name or pax header); refused"
            );
        }
    }
    Ok(())
}

/// One archive's unpacking into `out`, against the caps: the bytes written, and the entries
/// and folders made.
struct Unpacker<'a> {
    out: &'a Path,
    cap: u64,
    written: u64,
    /// Entries, and folders made (an archive could otherwise make millions of folders), up to
    /// `max_entries` ([`MAX_ENTRIES`]).
    entries: usize,
    max_entries: usize,
    dirs: HashSet<PathBuf>,
}

impl Unpacker<'_> {
    fn tar(&mut self, reader: impl Read) -> Result<()> {
        let mut tar = tar::Archive::new(reader);
        for entry in tar.entries().context("reading the archive")? {
            let mut entry = entry.context("reading the archive")?;
            self.count(1)?;
            let name = String::from_utf8(entry.path_bytes().into_owned()).context("the archive has a name that isn't UTF-8")?;
            let kind = entry.header().entry_type();
            if kind.is_pax_global_extensions() {
                continue;
            }
            let rel = safe_path(&name)?;
            if kind.is_dir() {
                if let Some(rel) = rel {
                    self.make_dirs(&rel)?;
                }
                continue;
            }
            ensure!(
                !kind.is_symlink() && !kind.is_hard_link(),
                "the archive has a link ({}); archives with links are refused",
                shown_name(&name)
            );
            ensure!(kind.is_file() || kind.is_contiguous(), "the archive has a special entry ({}); refused", shown_name(&name));
            let rel = rel.with_context(|| format!("the archive has a file without a name ({name:?})"))?;
            self.file(&mut entry, &rel, &name)?;
        }
        Ok(())
    }

    fn zip(&mut self, reader: impl Read + Seek) -> Result<()> {
        let mut zip = zip::ZipArchive::new(reader).context("reading the zip")?;
        ensure!(zip.len() <= MAX_ENTRIES, "the archive has more than {MAX_ENTRIES} entries");
        for i in 0..zip.len() {
            let mut file = zip.by_index(i).context("reading the zip")?;
            self.count(1)?;
            let name = file.name().context("reading the zip")?.into_owned();
            ensure!(!file.encrypted(), "the zip has an encrypted file ({}); refused", shown_name(&name));
            ensure!(!file.is_symlink(), "the archive has a link ({}); archives with links are refused", shown_name(&name));
            let rel = safe_path(&name)?;
            if file.is_dir() {
                if let Some(rel) = rel {
                    self.make_dirs(&rel)?;
                }
                continue;
            }
            let rel = rel.with_context(|| format!("the archive has a file without a name ({name:?})"))?;
            self.file(&mut file, &rel, &name)?;
        }
        Ok(())
    }

    fn count(&mut self, n: usize) -> Result<()> {
        self.entries += n;
        ensure!(self.entries <= self.max_entries, "the archive has more than {} entries (files and folders)", self.max_entries);
        Ok(())
    }

    /// Makes the folder `dir` (inside `out`) and its parents, each one new counted as an entry.
    fn make_dirs(&mut self, dir: &Path) -> Result<()> {
        let mut new = 0;
        // Deepest first: once one is known, so are the folders above it.
        for a in dir.ancestors().filter(|a| !a.as_os_str().is_empty()) {
            if !self.dirs.insert(a.to_path_buf()) {
                break;
            }
            new += 1;
        }
        self.count(new)?;
        if new > 0 {
            fs::create_dir_all(self.out.join(dir)).context("creating a folder of the archive")?;
        }
        Ok(())
    }

    /// Writes one file entry at `rel`.
    fn file(&mut self, entry: &mut impl Read, rel: &Path, name: &str) -> Result<()> {
        if let Some(parent) = rel.parent() {
            self.make_dirs(parent)?;
        }
        let room = self.cap - self.written.min(self.cap);
        self.written += write_entry(entry, &self.out.join(rel), room, name)?;
        Ok(())
    }
}

/// Copies one entry to `target`; fails past `room` bytes.
fn write_entry(entry: &mut impl Read, target: &Path, room: u64, name: &str) -> Result<u64> {
    let mut f = File::create(target).with_context(|| format!("creating {}", shown_name(name)))?;
    let n = io::copy(&mut entry.take(room + 1), &mut f).with_context(|| format!("unpacking {}", shown_name(name)))?;
    if n > room {
        drop(f);
        let _ = fs::remove_file(target);
        bail!("the archive unpacks to more than {} MB; refused", MAX_UNPACKED.min(n) / 1_000_000 + 1);
    }
    Ok(n)
}

/// An archive entry's name for messages: at most 80 characters.
fn shown_name(name: &str) -> String {
    if name.chars().count() <= 80 { name.to_string() } else { format!("{}…", name.chars().take(80).collect::<String>()) }
}

/// An archive entry's name as a path inside the target folder: `/` and `\` both separate,
/// `.` parts are dropped; `None` for the folder itself. Refuses absolute paths, `..`, drives
/// and streams (`:`), commas (sherpa-onnx splits some paths at them), names over [`NAME_MAX`]
/// bytes or [`DEPTH_MAX`] parts, and names Windows can't hold or would change (reserved device
/// names, trailing dots or spaces, `<>"|?*`, control characters).
fn safe_path(name: &str) -> Result<Option<PathBuf>> {
    let refuse = |why: &str| anyhow!("the archive has {why} ({:?}); refused", shown_name(name));
    if name.len() > NAME_MAX {
        return Err(refuse("a name longer than 512 bytes"));
    }
    if name.starts_with(['/', '\\']) {
        return Err(refuse("an absolute path"));
    }
    let mut out = PathBuf::new();
    let mut depth = 0;
    for part in name.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return Err(refuse("a path outside its folder")),
            p => {
                if !windows_name_ok(p) {
                    return Err(refuse("a name Windows can't hold or would read as a drive, stream or device"));
                }
                if p.contains(',') {
                    return Err(refuse("a comma in a name"));
                }
                depth += 1;
                if depth > DEPTH_MAX {
                    return Err(refuse("a path more than 16 folders deep"));
                }
                out.push(p);
            }
        }
    }
    Ok((!out.as_os_str().is_empty()).then_some(out))
}

fn windows_name_ok(p: &str) -> bool {
    const RESERVED: [&str; 32] = [
        "con", "prn", "aux", "nul", "conin$", "conout$", "com0", "com1", "com2", "com3", "com4", "com5", "com6", "com7",
        "com8", "com9", "com¹", "com²", "com³", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8",
        "lpt9", "lpt¹", "lpt²", "lpt³",
    ];
    let stem = lower(p.split('.').next().unwrap_or(p).trim_end());
    !p.chars().any(|c| c.is_control() || matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
        && !p.ends_with(['.', ' '])
        && !RESERVED.contains(&stem.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    fn temp_dir(name: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "roger-custom-test-{}-{name}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A protobuf length-delimited field.
    fn field(n: u64, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_varint(&mut out, (n << 3) | 2);
        put_varint(&mut out, bytes.len() as u64);
        out.extend_from_slice(bytes);
        out
    }

    fn put_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    /// A fake ONNX file: ir_version, a "graph" of junk, an opset, then `meta`.
    fn onnx(meta: &[(&str, &str)]) -> Vec<u8> {
        let mut out = vec![0x08, 0x07]; // ir_version 7
        out.extend(field(7, &vec![0xAB; 5000]));
        out.extend(field(8, &[0x10, 0x11]));
        out.extend([0x2d, 1, 2, 3, 4]); // a fixed32 field (5)
        for (k, v) in meta {
            let mut entry = field(1, k.as_bytes());
            entry.extend(field(2, v.as_bytes()));
            out.extend(field(14, &entry));
        }
        out
    }

    /// A folder of fake model files: `(name, bytes)`; names with `/` make folders.
    fn fixture(name: &str, files: &[(&str, Vec<u8>)]) -> PathBuf {
        let dir = temp_dir(name).join(name);
        for (f, bytes) in files {
            let p = dir.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        }
        dir
    }

    fn b(s: &str) -> Vec<u8> {
        s.as_bytes().to_vec()
    }

    const BPE_TOKENS: &str = "<unk> 0\n▁the 1\ns 2\n<blk> 3\n";

    #[test]
    fn onnx_metadata_skips_the_graph() {
        let dir = temp_dir("meta");
        let p = dir.join("m.onnx");
        fs::write(&p, onnx(&[("model_type", "sense_voice_ctc"), ("n_speakers", "3")])).unwrap();
        let m = onnx_metadata(&p).unwrap();
        assert_eq!(m.get("model_type").map(String::as_str), Some("sense_voice_ctc"));
        assert_eq!(m.get("n_speakers").map(String::as_str), Some("3"));
        fs::write(&p, b"not a model at all, just text").unwrap();
        assert!(onnx_metadata(&p).map(|m| m.is_empty()).unwrap_or(true));
        fs::write(dir.join("m.ort"), b"ORT").unwrap();
        assert!(onnx_metadata(&dir.join("m.ort")).unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A fixture's folder name, its files, and the family it should be found as.
    type Case = (&'static str, Vec<(&'static str, Vec<u8>)>, Family);

    #[test]
    fn detects_every_family_from_its_files() {
        let cases: Vec<Case> = vec![
            (
                "parakeet",
                vec![
                    ("encoder.int8.onnx", onnx(&[("model_type", "EncDecRNNTBPEModel")])),
                    ("decoder.int8.onnx", onnx(&[])),
                    ("joiner.int8.onnx", onnx(&[])),
                    ("tokens.txt", b(BPE_TOKENS)),
                ],
                Family::Transducer,
            ),
            (
                "whisper",
                vec![
                    ("tiny.en-encoder.onnx", onnx(&[])),
                    ("tiny.en-encoder.int8.onnx", onnx(&[("model_type", "whisper-tiny.en"), ("n_mels", "80")])),
                    ("tiny.en-decoder.int8.onnx", onnx(&[])),
                    ("tiny.en-tokens.txt", b("a 0\n")),
                ],
                Family::Whisper,
            ),
            (
                "moonshine-v1",
                vec![
                    ("preprocess.onnx", onnx(&[])),
                    ("encode.int8.onnx", onnx(&[])),
                    ("uncached_decode.int8.onnx", onnx(&[])),
                    ("cached_decode.int8.onnx", onnx(&[])),
                    ("tokens.txt", b("a 0\n")),
                ],
                Family::Moonshine,
            ),
            (
                "moonshine-v2",
                vec![("encoder_model.ort", b("x")), ("decoder_model_merged.ort", b("x")), ("tokens.txt", b("a 0\n"))],
                Family::Moonshine,
            ),
            (
                "sv",
                vec![("model.int8.onnx", onnx(&[("model_type", "sense_voice_ctc")])), ("tokens.txt", b("a 0\n"))],
                Family::SenseVoice,
            ),
            (
                "sherpa-onnx-paraformer-zh-small",
                vec![("model.int8.onnx", onnx(&[])), ("tokens.txt", b("a 0\n"))],
                Family::Paraformer,
            ),
            ("d", vec![("model.int8.onnx", onnx(&[("model_type", "dolphin_ctc")])), ("tokens.txt", b("a 0\n"))], Family::Dolphin),
            (
                "n",
                vec![("model.int8.onnx", onnx(&[("model_type", "EncDecHybridRNNTCTCBPEModel")])), ("tokens.txt", b("a 0\n"))],
                Family::NemoCtc,
            ),
            (
                "z",
                vec![("model.int8.onnx", onnx(&[("model_type", "zipformer2_ctc")])), ("tokens.txt", b("a 0\n"))],
                Family::ZipformerCtc,
            ),
            (
                "supertonic",
                vec![
                    ("duration_predictor.int8.onnx", onnx(&[])),
                    ("text_encoder.int8.onnx", onnx(&[])),
                    ("vector_estimator.int8.onnx", onnx(&[])),
                    ("vocoder.int8.onnx", onnx(&[])),
                    ("tts.json", b("{}")),
                    ("unicode_indexer.bin", b("x")),
                    ("voice.bin", [10u64.to_le_bytes().as_slice(), &[0; 16]].concat()),
                ],
                Family::Supertonic,
            ),
            (
                "pocket",
                vec![
                    ("lm_flow.int8.onnx", onnx(&[])),
                    ("lm_main.int8.onnx", onnx(&[])),
                    ("encoder.onnx", onnx(&[])),
                    ("decoder.int8.onnx", onnx(&[])),
                    ("text_conditioner.onnx", onnx(&[])),
                    ("vocab.json", b("{}")),
                    ("token_scores.json", b("{}")),
                    ("test_wavs/bria.wav", b("RIFF")),
                ],
                Family::Pocket,
            ),
            (
                "kokoro",
                vec![
                    ("model.int8.onnx", onnx(&[("model_type", "kokoro"), ("n_speakers", "2"), ("speaker_names", "af_a,am_b")])),
                    ("voices.bin", b("x")),
                    ("tokens.txt", b("a 0\n")),
                    ("lexicon-us-en.txt", b("a a\n")),
                    ("lexicon-gb-en.txt", b("a a\n")),
                    ("lexicon-zh.txt", b("a a\n")),
                    ("dict/jieba.dict.utf8", b("x")),
                    ("espeak-ng-data/phontab", b("x")),
                ],
                Family::Kokoro,
            ),
            (
                "vits-ljs",
                vec![
                    ("vits-ljs.int8.onnx", onnx(&[("model_type", "vits"), ("n_speakers", "1")])),
                    ("tokens.txt", b("a 0\n")),
                    ("lexicon.txt", b("a a\n")),
                ],
                Family::Vits,
            ),
        ];
        for (name, files, family) in cases {
            let dir = fixture(name, &files);
            // The folder above (as an archive unpacks) is found as well.
            let d = inspect(dir.parent().unwrap()).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert_eq!(d.family, family, "{name}");
            assert_eq!(d.slot, family.slot());
            assert_eq!(d.folder, dir);
            for f in d.kept() {
                assert!(dir.join(&f).exists(), "{name}: {f}");
            }
            match family {
                Family::Transducer => {
                    assert!(d.hotwords);
                    assert_eq!(d.files["encoder"], "encoder.int8.onnx");
                }
                Family::Whisper => {
                    assert_eq!(d.files["encoder"], "tiny.en-encoder.int8.onnx");
                    assert_eq!(d.files["tokens"], "tiny.en-tokens.txt");
                }
                Family::Moonshine if name == "moonshine-v1" => {
                    assert_eq!(d.files["cached_decoder"], "cached_decode.int8.onnx");
                    assert_eq!(d.files["encoder"], "encode.int8.onnx");
                }
                Family::Moonshine => assert_eq!(d.files["merged_decoder"], "decoder_model_merged.ort"),
                Family::Supertonic => {
                    let ids: Vec<&str> = d.voices.iter().map(|v| v.id.as_str()).collect();
                    assert_eq!(ids, ["F1", "F2", "F3", "F4", "F5", "M1", "M2", "M3", "M4", "M5"]);
                    assert_eq!((d.voices[6].name.as_str(), d.voices[6].sid), ("Male 2", 6));
                }
                Family::Pocket => {
                    assert_eq!(d.voices.len(), 1);
                    assert_eq!(d.voices[0].id, "bria");
                    assert_eq!(d.voices[0].reference.as_deref(), Some("test_wavs/bria.wav"));
                }
                Family::Kokoro => {
                    assert_eq!(d.files["lexicon"], "lexicon-us-en.txt,lexicon-zh.txt");
                    assert_eq!(d.files["dict_dir"], "dict");
                    let ids: Vec<(&str, i32)> = d.voices.iter().map(|v| (v.id.as_str(), v.sid)).collect();
                    assert_eq!(ids, [("af_a", 0), ("am_b", 1)]);
                    assert!(d.notes[0].contains("lexicon"), "{:?}", d.notes);
                    assert!(d.path("lexicon").unwrap().contains(','));
                }
                Family::Vits => assert_eq!(d.voices.len(), 1),
                _ => assert!(!d.hotwords && d.voices.is_empty(), "{name}"),
            }
            fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn refuses_what_it_cannot_load() {
        let refused = |name: &str, files: Vec<(&str, Vec<u8>)>, why: &str| {
            let dir = fixture(name, &files);
            let e = format!("{:#}", inspect(&dir).unwrap_err());
            assert!(e.contains(why), "{name}: {e}");
            fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        };
        refused("empty", vec![("README.md", b("x"))], "no model files");
        refused(
            "not-whisper",
            vec![("tiny.en-encoder.onnx", onnx(&[])), ("tiny.en-decoder.onnx", onnx(&[])), ("tiny.en-tokens.txt", b("a 0\n"))],
            "no n_mels",
        );
        refused(
            "piper",
            vec![
                ("en_US-amy.onnx", onnx(&[("model_type", "vits"), ("has_espeak", "1")])),
                ("tokens.txt", b("a 0\n")),
                ("espeak-ng-data/phontab", b("x")),
            ],
            "espeak-ng",
        );
        refused(
            "kitten",
            vec![("model.fp16.onnx", onnx(&[("model_type", "kitten")])), ("voices.bin", b("x")), ("tokens.txt", b("a 0\n"))],
            "espeak-ng",
        );
        refused(
            "streaming",
            vec![
                ("encoder-epoch-99-avg-1-chunk-16-left-64.int8.onnx", onnx(&[("decode_chunk_len", "32")])),
                ("decoder-epoch-99-avg-1-chunk-16-left-64.onnx", onnx(&[])),
                ("joiner-epoch-99-avg-1-chunk-16-left-64.int8.onnx", onnx(&[])),
                ("tokens.txt", b(BPE_TOKENS)),
            ],
            "streaming",
        );
        refused(
            "no-joiner-tokens",
            vec![("encoder.onnx", onnx(&[])), ("decoder.onnx", onnx(&[])), ("joiner.onnx", onnx(&[]))],
            "no tokens file",
        );
        refused(
            "mystery",
            vec![("model.onnx", onnx(&[("model_type", "telespeech")])), ("tokens.txt", b("a 0\n"))],
            "\"telespeech\"",
        );
        refused(
            "pocket-no-voice",
            vec![
                ("lm_flow.onnx", onnx(&[])),
                ("lm_main.onnx", onnx(&[])),
                ("encoder.onnx", onnx(&[])),
                ("decoder.onnx", onnx(&[])),
                ("text_conditioner.onnx", onnx(&[])),
                ("vocab.json", b("{}")),
                ("token_scores.json", b("{}")),
            ],
            "voice recording",
        );
        let dir = temp_dir("not-there");
        assert!(inspect(&dir.join("nope")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_transducer_without_bpe_tokens_has_no_hotwords() {
        let dir = fixture(
            "chars",
            &[
                ("encoder.onnx", onnx(&[])),
                ("decoder.onnx", onnx(&[])),
                ("joiner.onnx", onnx(&[])),
                ("tokens.txt", b("<blk> 0\n你 1\n好 2\n")),
            ],
        );
        let d = inspect(&dir).unwrap();
        assert!(!d.hotwords);
        assert!(d.notes.iter().any(|n| n.contains("hotwords")));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_missing_file_is_an_error_not_a_crash() {
        let dir = fixture("gone", &[("model.int8.onnx", onnx(&[("model_type", "dolphin_ctc")])), ("tokens.txt", b("a 0\n"))]);
        let d = inspect(&dir).unwrap();
        fs::remove_file(dir.join("tokens.txt")).unwrap();
        assert!(d.path("tokens").unwrap_err().to_string().starts_with("model file missing"));
        assert!(d.path("joiner").is_err());
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn ids_and_links_are_checked() {
        for ok in ["kokoro", "my-model_2", "a"] {
            check_id(ok).unwrap();
        }
        for bad in ["", "-x", "Kokoro", "a/b", "..", "a b", &"x".repeat(49), "con", "nul", "aux", "prn", "com1", "com0", "lpt9", "lpt0"] {
            assert!(check_id(bad).is_err(), "{bad:?}");
        }
        let dir = Path::new(r"C:\models");
        assert_eq!(folder(dir, "kokoro").unwrap(), dir.join(DIR).join("kokoro"));
        for bad in [r"C:\x", "..", "nul"] {
            assert!(folder(dir, bad).is_err() && source(dir, bad).is_none(), "{bad:?}");
        }
        check_url("https://github.com/x/y.tar.bz2").unwrap();
        check_url("http://127.0.0.1:8000/m.zip").unwrap();
        for bad in ["ftp://x/y", "file:///C:/x", "https://", "https://user:pw@host/x", "https://h/a b", "C:\\x.tar.bz2"] {
            assert!(check_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn words_right_counts_the_clips_words() {
        assert_eq!(words_right("Open the settings.", "open the Settings"), 1.0);
        assert_eq!(words_right("open the the window", "the window"), 0.5);
        assert_eq!(words_right("a b", ""), 0.0);
    }

    // ---- Archives ----

    /// A tar entry with any name and type, written raw (the tar crate refuses to write `..`).
    fn raw_entry(name: &str, kind: tar::EntryType, data: &[u8], link: Option<&str>) -> Vec<u8> {
        let mut h = tar::Header::new_old();
        {
            let bytes = h.as_old_mut();
            bytes.name[..name.len()].copy_from_slice(name.as_bytes());
            if let Some(l) = link {
                bytes.linkname[..l.len()].copy_from_slice(l.as_bytes());
            }
        }
        h.set_mode(0o644);
        h.set_size(data.len() as u64);
        h.set_entry_type(kind);
        h.set_cksum();
        let mut out = h.as_bytes().to_vec();
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
        out
    }

    fn tar_of(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut out: Vec<u8> = entries.concat();
        out.extend([0u8; 1024]);
        out
    }

    fn bz2(data: &[u8]) -> Vec<u8> {
        let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn zip_of(files: &[(&str, &[u8])], link: Option<(&str, &str)>) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in files {
            z.start_file(*name, opts).unwrap();
            z.write_all(data).unwrap();
        }
        if let Some((name, target)) = link {
            z.add_symlink(name, target, opts).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    fn unpack_bytes(name: &str, bytes: &[u8], cap: u64) -> (PathBuf, Result<u64>) {
        let dir = temp_dir(name);
        let archive = dir.join("archive");
        fs::write(&archive, bytes).unwrap();
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let r = unpack(&archive, &out, cap);
        (dir, r)
    }

    #[test]
    fn good_archives_of_every_kind_unpack() {
        let regular = tar::EntryType::Regular;
        let t = tar_of(&[
            raw_entry("m/", tar::EntryType::Directory, b"", None),
            raw_entry("m/tokens.txt", regular, b"a 0\n", None),
            raw_entry("./m/sub/x.onnx", regular, &[7; 1000], None),
        ]);
        let z = zip_of(&[("m/tokens.txt", b"a 0\n"), ("m/sub/x.onnx", &[7; 1000])], None);
        for (kind, bytes) in [("tar", t.clone()), ("bz2", bz2(&t)), ("gz", gz(&t)), ("zip", z)] {
            let (dir, r) = unpack_bytes(kind, &bytes, MAX_UNPACKED);
            assert_eq!(r.unwrap_or_else(|e| panic!("{kind}: {e:#}")), 1004, "{kind}");
            assert_eq!(fs::read(dir.join("out/m/tokens.txt")).unwrap(), b"a 0\n", "{kind}");
            assert_eq!(fs::read(dir.join("out/m/sub/x.onnx")).unwrap().len(), 1000, "{kind}");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn archives_that_reach_outside_are_refused() {
        let regular = tar::EntryType::Regular;
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("dotdot", tar_of(&[raw_entry("m/../../evil.txt", regular, b"x", None)]), "outside its folder"),
            ("dotdot-bs", tar_of(&[raw_entry("m\\..\\..\\evil.txt", regular, b"x", None)]), "outside its folder"),
            ("absolute", tar_of(&[raw_entry("/tmp/evil.txt", regular, b"x", None)]), "absolute path"),
            ("absolute-bs", tar_of(&[raw_entry("\\evil.txt", regular, b"x", None)]), "absolute path"),
            ("drive", tar_of(&[raw_entry("C:/evil.txt", regular, b"x", None)]), "drive"),
            ("stream", tar_of(&[raw_entry("m/a.txt:hidden", regular, b"x", None)]), "stream"),
            ("device", tar_of(&[raw_entry("m/NUL.txt", regular, b"x", None)]), "device"),
            ("trailing-dot", tar_of(&[raw_entry("m/a.", regular, b"x", None)]), "Windows"),
            (
                "symlink",
                tar_of(&[
                    raw_entry("m/ok.txt", regular, b"x", None),
                    raw_entry("m/link", tar::EntryType::Symlink, b"", Some("../../outside")),
                ]),
                "link",
            ),
            ("hardlink", tar_of(&[raw_entry("m/hard", tar::EntryType::Link, b"", Some("/etc/passwd"))]), "link"),
            ("fifo", tar_of(&[raw_entry("m/pipe", tar::EntryType::Fifo, b"", None)]), "special entry"),
            ("zip-dotdot", zip_of(&[("../evil.txt", b"x")], None), "outside its folder"),
            ("zip-absolute", zip_of(&[("/evil.txt", b"x")], None), "absolute path"),
            ("zip-link", zip_of(&[("m/ok.txt", b"x")], Some(("m/link", "../../outside"))), "link"),
            ("not-archive", b"<html>not found</html>".to_vec(), "isn't an archive"),
            ("xz", vec![0xfd, b'7', b'z', b'X', b'Z', 0, 0], "isn't supported"),
        ];
        for (name, bytes, why) in cases {
            for (kind, bytes) in [("raw", bytes.clone()), ("bz2", if name.starts_with("zip") || name == "xz" || name == "not-archive" { bytes.clone() } else { bz2(&bytes) })] {
                let (dir, r) = unpack_bytes(name, &bytes, MAX_UNPACKED);
                let e = format!("{:#}", r.unwrap_err());
                assert!(e.contains(why), "{name} {kind}: {e}");
                // Nothing landed outside the target folder.
                assert!(!dir.join("evil.txt").exists() && !dir.parent().unwrap().join("evil.txt").exists(), "{name}");
                assert!(!dir.join("out/m/link").exists(), "{name}");
                fs::remove_dir_all(&dir).unwrap();
            }
        }
    }

    #[test]
    fn archives_past_the_size_cap_are_refused() {
        let regular = tar::EntryType::Regular;
        let t = tar_of(&[raw_entry("m/a.bin", regular, &[1; 600], None), raw_entry("m/b.bin", regular, &[2; 600], None)]);
        let (dir, r) = unpack_bytes("cap", &bz2(&t), 1000);
        assert!(format!("{:#}", r.unwrap_err()).contains("more than"));
        assert!(!dir.join("out/m/b.bin").exists());
        fs::remove_dir_all(&dir).unwrap();
        let z = zip_of(&[("m/a.bin", &[1; 600]), ("m/b.bin", &[2; 600])], None);
        let (dir, r) = unpack_bytes("cap-zip", &z, 1000);
        assert!(format!("{:#}", r.unwrap_err()).contains("more than"));
        fs::remove_dir_all(&dir).unwrap();
        let (dir, r) = unpack_bytes("cap-ok", &bz2(&t), 1200);
        assert_eq!(r.unwrap(), 1200);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A GNU header of `kind` claiming `size` bytes (its data not there).
    fn gnu_header(kind: tar::EntryType, size: u64) -> Vec<u8> {
        let mut h = tar::Header::new_gnu();
        h.as_gnu_mut().unwrap().name[..13].copy_from_slice(b"././@LongLink");
        h.set_mode(0o644);
        h.set_size(size);
        h.set_entry_type(kind);
        h.set_cksum();
        h.as_bytes().to_vec()
    }

    #[test]
    fn tar_extension_bombs_are_refused_before_they_are_read() {
        use tar::EntryType::{GNULongLink, GNULongName, XGlobalHeader, XHeader};
        for kind in [GNULongName, GNULongLink, XHeader, XGlobalHeader] {
            let mut t = gnu_header(kind, 8 << 30);
            t.extend(vec![b'a'; 1 << 20]);
            for (how, bytes) in [("raw", t.clone()), ("bz2", bz2(&t))] {
                let (dir, r) = unpack_bytes("ext-bomb", &bytes, MAX_UNPACKED);
                let e = format!("{:#}", r.unwrap_err());
                assert!(e.contains("extension header"), "{kind:?} {how}: {e}");
                fs::remove_dir_all(&dir).unwrap();
            }
        }
        // A long name of a fair size still unpacks.
        let long = format!("m/{}/x.onnx", "a".repeat(150));
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(3);
        h.set_mode(0o644);
        b.append_data(&mut h, &long, &b"abc"[..]).unwrap();
        let (dir, r) = unpack_bytes("ext-ok", &bz2(&b.into_inner().unwrap()), MAX_UNPACKED);
        assert_eq!(r.unwrap(), 3);
        assert!(dir.join("out").join(&long).is_file());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_tar_stream_past_its_bound_fails() {
        let mut r = Bounded { inner: io::repeat(0).take(10), left: 5 };
        let e = r.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("more than"), "{e}");
        let mut r = Bounded { inner: io::repeat(0).take(5), left: 5 };
        assert_eq!(r.read_to_end(&mut Vec::new()).unwrap(), 5);
    }

    #[test]
    fn long_deep_comma_and_device_names_are_refused() {
        let refused = |name: &str, why: &str| {
            let e = safe_path(name).unwrap_err().to_string();
            assert!(e.contains(why), "{name}: {e}");
        };
        refused(&format!("m/{}", "a".repeat(600)), "longer than 512");
        refused(&["a"; 17].join("/"), "16 folders");
        safe_path(&["a"; 16].join("/")).unwrap();
        refused("m/encoder,x.onnx", "comma");
        for device in ["m/COM¹.txt", "m/lpt³", "m/CONIN$", "m/conout$.txt", "m/com0.onnx", "m/LPT0", "m/Lpt²"] {
            refused(device, "device");
        }
    }

    #[test]
    fn folders_count_against_the_entry_cap() {
        let regular = tar::EntryType::Regular;
        // Three files 16 parts deep: 3 entries and 45 folders.
        let deep: Vec<Vec<u8>> = (0..3).map(|i| raw_entry(&format!("d{i}/{}x", "a/".repeat(14)), regular, b"", None)).collect();
        let flat: Vec<Vec<u8>> = (0..30).map(|i| raw_entry(&format!("m/f{i}"), regular, b"", None)).collect();
        for (name, entries, ok) in [("deep", deep, false), ("flat", flat, true)] {
            let dir = temp_dir(name);
            let mut u = Unpacker { out: &dir, cap: MAX_UNPACKED, written: 0, entries: 0, max_entries: 40, dirs: HashSet::new() };
            let r = u.tar(io::Cursor::new(tar_of(&entries)));
            assert_eq!(r.is_ok(), ok, "{name}: {r:?}");
            if !ok {
                assert!(format!("{:#}", r.unwrap_err()).contains("more than 40 entries"));
            }
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn comma_names_are_never_used() {
        let dir = fixture(
            "commas",
            &[
                ("encoder,x.onnx", onnx(&[])),
                ("encoder", b("x")),
                ("x.onnx", onnx(&[])),
                ("decoder.onnx", onnx(&[])),
                ("joiner.onnx", onnx(&[])),
                ("tokens.txt", b(BPE_TOKENS)),
            ],
        );
        let e = format!("{:#}", inspect(&dir).unwrap_err());
        assert!(e.contains("no encoder file"), "{e}");
        let d = Detected {
            folder: dir.clone(),
            slot: Slot::Tts,
            family: Family::Vits,
            files: BTreeMap::from([("lexicon".to_string(), "encoder,x.onnx".to_string()), ("model".into(), "encoder,x.onnx".into())]),
            voices: Vec::new(),
            hotwords: false,
            notes: Vec::new(),
        };
        // Lexicons are split (sherpa-onnx splits them too): `encoder` and `x.onnx`.
        assert_eq!(d.path("lexicon").unwrap(), format!("{},{}", dir.join("encoder").display(), dir.join("x.onnx").display()));
        // Any other field is one name: a comma in it is refused.
        assert!(d.path("model").unwrap_err().to_string().contains("comma"));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    fn pocket_files() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("lm_flow.onnx", onnx(&[])),
            ("lm_main.onnx", onnx(&[])),
            ("encoder.onnx", onnx(&[])),
            ("decoder.onnx", onnx(&[])),
            ("text_conditioner.onnx", onnx(&[])),
            ("vocab.json", b("{}")),
            ("token_scores.json", b("{}")),
        ]
    }

    #[test]
    fn oversized_tokens_lexicons_and_recordings_are_refused() {
        let grow = |p: &Path, len: u64| File::options().write(true).open(p).unwrap().set_len(len).unwrap();
        let refused = |dir: &Path, why: &str| {
            let e = format!("{:#}", inspect(dir).unwrap_err());
            assert!(e.contains(why), "{e}");
            fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        };
        let dir = fixture("big-tokens", &[("model.int8.onnx", onnx(&[("model_type", "dolphin_ctc")])), ("tokens.txt", b("a 0\n"))]);
        inspect(&dir).unwrap();
        grow(&dir.join("tokens.txt"), TOKENS_MAX + 1);
        refused(&dir, "tokens file");
        let dir = fixture(
            "big-lexicon",
            &[("vits-x.onnx", onnx(&[("model_type", "vits")])), ("tokens.txt", b("a 0\n")), ("lexicon.txt", b("a a\n"))],
        );
        inspect(&dir).unwrap();
        grow(&dir.join("lexicon.txt"), LEXICON_MAX + 1);
        refused(&dir, "lexicon");
        let mut files = pocket_files();
        files.push(("voice.wav", b("RIFF")));
        let dir = fixture("big-wav", &files);
        inspect(&dir).unwrap();
        grow(&dir.join("voice.wav"), WAV_MAX + 1);
        refused(&dir, "voice recording");
        // Tokens are read 1 MiB at most for the BPE check: a piece after that isn't seen.
        let dir = temp_dir("bpe-cap");
        let tokens = dir.join("tokens.txt");
        fs::write(&tokens, [vec![b'x'; 2 << 20], "\n▁the 1\n".as_bytes().to_vec()].concat()).unwrap();
        assert!(!bpe_tokens(&tokens));
        fs::write(&tokens, BPE_TOKENS).unwrap();
        assert!(bpe_tokens(&tokens));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn voice_names_and_counts_are_capped() {
        let names: Vec<String> = (0..300).map(|i| format!("{i:03}{}", "n".repeat(97))).collect();
        let joined = names.join(",");
        let dir = fixture(
            "many-voices",
            &[
                ("model.onnx", onnx(&[("model_type", "kokoro"), ("n_speakers", "300"), ("speaker_names", joined.as_str())])),
                ("voices.bin", b("x")),
                ("tokens.txt", b("a 0\n")),
                ("lexicon.txt", b("a a\n")),
            ],
        );
        let d = inspect(&dir).unwrap();
        assert_eq!(d.voices.len(), MAX_VOICES);
        assert!(d.voices.iter().all(|v| v.id.chars().count() == VOICE_NAME_MAX && v.name.chars().count() == VOICE_NAME_MAX));
        assert_eq!(d.voices[MAX_VOICES - 1].sid, MAX_VOICES as i32 - 1);
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        let wavs: Vec<String> = (0..270).map(|i| format!("{i:03}-{}.wav", "w".repeat(90))).collect();
        let mut files: Vec<(&str, Vec<u8>)> = pocket_files();
        files.extend(wavs.iter().map(|w| (w.as_str(), b("RIFF"))));
        let dir = fixture("many-wavs", &files);
        let d = inspect(&dir).unwrap();
        assert_eq!(d.voices.len(), MAX_VOICES);
        assert!(d.voices.iter().all(|v| v.name.chars().count() == VOICE_NAME_MAX));
        assert_eq!(d.voices[0].reference.as_deref(), Some(wavs[0].as_str()));
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn network_paths_are_refused_before_they_are_touched() {
        for bad in [r"\\server\share\m", r"\\?\UNC\server\share\m", r"\\.\C:\m", r"\??\C:\m", "//server/share/m", r"\\?\Volume{0}\m"] {
            assert!(!local_path(Path::new(bad)), "{bad}");
            let e = format!("{:#}", inspect(Path::new(bad)).unwrap_err());
            assert!(e.contains("network path"), "{bad}: {e}");
        }
        for ok in [r"C:\m", r"\\?\C:\m", r"relative\m", r"\m", "C:/m"] {
            assert!(local_path(Path::new(ok)), "{ok}");
        }
    }

    // ---- Downloads (a server on 127.0.0.1) ----

    struct Server {
        url: String,
        /// Each request's `Range` and `If-Range`.
        ranges: Arc<Mutex<Vec<Option<String>>>>,
        if_ranges: Arc<Mutex<Vec<Option<String>>>>,
    }

    /// The test server's `ETag`.
    const ETAG: &str = "\"v1\"";

    /// Serves `body` with its [`ETAG`] and Range support (a Range whose If-Range isn't the
    /// [`ETAG`] gets the whole file); `stop_after`: the first reply sends only that many
    /// bytes, then the connection drops.
    fn serve(body: Vec<u8>, stop_after: Option<usize>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/model.tar.bz2", listener.local_addr().unwrap());
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let if_ranges = Arc::new(Mutex::new(Vec::new()));
        let (seen, seen_if) = (ranges.clone(), if_ranges.clone());
        std::thread::spawn(move || {
            let mut first = true;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut range, mut if_range) = (None, None);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("range") {
                            range = Some(v.trim().to_string());
                        } else if k.eq_ignore_ascii_case("if-range") {
                            if_range = Some(v.trim().to_string());
                        }
                    }
                }
                seen.lock().unwrap().push(range.clone());
                seen_if.lock().unwrap().push(if_range.clone());
                let len = body.len();
                let start = range
                    .filter(|_| if_range.as_deref().is_none_or(|v| v == ETAG))
                    .and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse::<usize>().ok());
                let (head, slice) = match start {
                    Some(s) if s >= len => {
                        (format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n"), &body[..0])
                    }
                    Some(s) => (
                        format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{}/{len}\r\nContent-Length: {}\r\n", len - 1, len - s),
                        &body[s..],
                    ),
                    None => (format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n"), &body[..]),
                };
                let _ = stream.write_all(format!("{head}ETag: {ETAG}\r\nConnection: close\r\n\r\n").as_bytes());
                let slice = match stop_after {
                    Some(n) if first => &slice[..n.min(slice.len())],
                    _ => slice,
                };
                first = false;
                let _ = stream.write_all(slice);
            }
        });
        Server { url, ranges, if_ranges }
    }

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(bytes))
    }

    /// A folder's entry names, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// A tiny Dolphin-looking model archive, with a README that isn't kept.
    fn model_archive() -> Vec<u8> {
        let regular = tar::EntryType::Regular;
        let mut model = onnx(&[("model_type", "dolphin_ctc")]);
        model.extend(vec![0u8; 200_000]);
        bz2(&tar_of(&[
            raw_entry("sherpa-onnx-dolphin-x/model.int8.onnx", regular, &model, None),
            raw_entry("sherpa-onnx-dolphin-x/tokens.txt", regular, b"a 0\n", None),
            raw_entry("sherpa-onnx-dolphin-x/README.md", regular, b"readme", None),
        ]))
    }

    #[test]
    fn a_download_unpacks_keeps_the_model_files_and_records_the_sha256() {
        let dir = temp_dir("dl");
        let body = model_archive();
        let sum = sha(&body);
        let server = serve(body.clone(), None);
        let url = format!("{}?token=secret#frag", server.url);
        let stages = Mutex::new(Vec::new());
        let got = download(&dir, "dolphin", &url, Some(&sum.to_uppercase()), &|p| stages.lock().unwrap().push(p.stage)).unwrap();
        let home = folder(&dir, "dolphin").unwrap();
        assert_eq!(got.model.family, Family::Dolphin);
        // The archive's top folder stays: the model reads the same as it did unpacked.
        assert_eq!(got.model.folder, home.join("sherpa-onnx-dolphin-x"));
        assert_eq!(got.source.sha256, sum);
        assert_eq!(got.source.bytes, body.len() as u64);
        // The link without its query and fragment, in source.json too.
        assert_eq!(got.source.url, server.url);
        assert!(!fs::read_to_string(home.join(SOURCE_FILE)).unwrap().contains("secret"));
        assert_eq!(names(&home), ["sherpa-onnx-dolphin-x", "source.json"]);
        assert_eq!(names(&got.model.folder), ["model.int8.onnx", "tokens.txt"]);
        assert_eq!(source(&dir, "dolphin"), Some(got.source.clone()));
        assert!(!dir.join(models::WORK_DIR).exists());
        assert_eq!(stages.lock().unwrap().last(), Some(&Stage::Done));
        // Again: replaced in place. Then removed.
        download(&dir, "dolphin", &server.url, Some(&sum), &|_| {}).unwrap();
        assert_eq!(names(&home), ["sherpa-onnx-dolphin-x", "source.json"]);
        remove(&dir, "dolphin").unwrap();
        assert!(!home.exists());
        assert!(!dir.join(models::WORK_DIR).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_model_type_less_model_keeps_its_family_once_installed() {
        let dir = temp_dir("dl-family");
        let regular = tar::EntryType::Regular;
        // No model_type: the family comes from the folder's name.
        let nested = bz2(&tar_of(&[
            raw_entry("sherpa-onnx-paraformer-zh-x/model.int8.onnx", regular, &onnx(&[]), None),
            raw_entry("sherpa-onnx-paraformer-zh-x/tokens.txt", regular, b"a 0\n", None),
        ]));
        let server = serve(nested.clone(), None);
        let got = download(&dir, "plain", &server.url, Some(&sha(&nested)), &|_| {}).unwrap();
        assert_eq!(got.model.family, Family::Paraformer);
        let again = inspect(&folder(&dir, "plain").unwrap()).unwrap();
        assert_eq!((again.family, &again.files, &again.folder), (Family::Paraformer, &got.model.files, &got.model.folder));
        // Files at the archive's top: unpacked in a folder named as the id, as its home is.
        let flat = bz2(&tar_of(&[
            raw_entry("model.int8.onnx", regular, &onnx(&[]), None),
            raw_entry("tokens.txt", regular, b"a 0\n", None),
        ]));
        let server = serve(flat.clone(), None);
        let got = download(&dir, "my-paraformer", &server.url, Some(&sha(&flat)), &|_| {}).unwrap();
        assert_eq!(got.model.family, Family::Paraformer);
        assert_eq!(got.model.folder, folder(&dir, "my-paraformer").unwrap());
        assert_eq!(inspect(&got.model.folder).unwrap().family, Family::Paraformer);
        // And under an id that names no family, it isn't a model at all: nothing is installed.
        let e = format!("{:#}", download(&dir, "plain2", &server.url, Some(&sha(&flat)), &|_| {}).unwrap_err());
        assert!(e.contains("unknown kind"), "{e}");
        assert!(!folder(&dir, "plain2").unwrap().exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_broken_download_resumes_with_range_and_if_range() {
        let dir = temp_dir("dl-resume");
        let body = model_archive();
        let sum = sha(&body);
        let server = serve(body.clone(), Some(body.len() / 2));
        // The first try stops halfway and keeps its part, with the server's validator.
        assert!(download(&dir, "resume-m", &server.url, Some(&sum), &|_| {}).is_err());
        let part = part_path(&dir.join(models::WORK_DIR), "resume-m", &server.url);
        assert_eq!(fs::metadata(&part).unwrap().len(), (body.len() / 2) as u64);
        assert_eq!(fs::read_to_string(models::validator_path(&part)).unwrap(), ETAG);
        let got = download(&dir, "resume-m", &server.url, Some(&sum), &|_| {}).unwrap();
        assert_eq!(got.source.bytes, body.len() as u64);
        assert_eq!(*server.ranges.lock().unwrap(), [None, Some(format!("bytes={}-", body.len() / 2))]);
        assert_eq!(*server.if_ranges.lock().unwrap(), [None, Some(ETAG.to_string())]);
        assert!(!dir.join(models::WORK_DIR).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_part_resumes_only_from_its_own_link() {
        let dir = temp_dir("dl-per-url");
        let body = model_archive();
        let sum = sha(&body);
        let first = serve(body.clone(), Some(body.len() / 2));
        assert!(download(&dir, "per-url", &first.url, Some(&sum), &|_| {}).is_err());
        let work = dir.join(models::WORK_DIR);
        let first_part = part_path(&work, "per-url", &first.url);
        assert!(first_part.is_file());
        let second = serve(body.clone(), None);
        assert_ne!(part_path(&work, "per-url", &second.url), first_part);
        download(&dir, "per-url", &second.url, Some(&sum), &|_| {}).unwrap();
        // Fetched whole from the second link; once installed, no part of the id is left.
        assert_eq!(*second.ranges.lock().unwrap(), [None]);
        assert!(!work.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_part_without_a_validator_or_of_a_changed_file_starts_again() {
        let dir = temp_dir("dl-validator");
        let body = model_archive();
        let sum = sha(&body);
        let server = serve(body.clone(), None);
        let work = dir.join(models::WORK_DIR);
        let part = part_path(&work, "val", &server.url);
        // No validator: not resumed.
        fs::create_dir_all(&work).unwrap();
        fs::write(&part, &body[..100]).unwrap();
        download(&dir, "val", &server.url, Some(&sum), &|_| {}).unwrap();
        // Another version's validator: the server sends the whole file, which replaces the part.
        fs::create_dir_all(&work).unwrap();
        fs::write(&part, vec![0xAA; 100]).unwrap();
        fs::write(models::validator_path(&part), "\"v0\"").unwrap();
        download(&dir, "val", &server.url, Some(&sum), &|_| {}).unwrap();
        assert_eq!(*server.ranges.lock().unwrap(), [None, Some("bytes=100-".to_string())]);
        assert_eq!(*server.if_ranges.lock().unwrap(), [None, Some("\"v0\"".to_string())]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_part_that_is_already_whole_is_used_as_it_is() {
        let dir = temp_dir("dl-whole");
        let body = model_archive();
        let server = serve(body.clone(), None);
        let work = dir.join(models::WORK_DIR);
        fs::create_dir_all(&work).unwrap();
        let part = part_path(&work, "whole", &server.url);
        fs::write(&part, &body).unwrap();
        fs::write(models::validator_path(&part), ETAG).unwrap();
        // The server answers 416 `bytes */<size>` to the Range: the part is all of it.
        let got = download(&dir, "whole", &server.url, Some(&sha(&body)), &|_| {}).unwrap();
        assert_eq!(got.source.bytes, body.len() as u64);
        assert_eq!(*server.ranges.lock().unwrap(), [Some(format!("bytes={}-", body.len()))]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bad_checksum_or_a_non_model_installs_nothing() {
        let dir = temp_dir("dl-bad");
        let server = serve(model_archive(), None);
        let e = format!("{:#}", download(&dir, "m", &server.url, Some(&"0".repeat(64)), &|_| {}).unwrap_err());
        assert!(e.contains("damaged"), "{e}");
        let junk = bz2(&tar_of(&[raw_entry("x/readme.txt", tar::EntryType::Regular, b"hi", None)]));
        let junk_server = serve(junk.clone(), None);
        let e = format!("{:#}", download(&dir, "m", &junk_server.url, Some(&sha(&junk)), &|_| {}).unwrap_err());
        assert!(e.contains("no model files"), "{e}");
        let evil = tar_of(&[raw_entry("../evil.txt", tar::EntryType::Regular, b"x", None)]);
        let evil_server = serve(evil.clone(), None);
        assert!(download(&dir, "m", &evil_server.url, Some(&sha(&evil)), &|_| {}).is_err());
        assert!(!dir.join("evil.txt").exists() && !dir.join(models::WORK_DIR).join("evil.txt").exists());
        assert!(!folder(&dir, "m").unwrap().exists());
        // Parts and the work folder are gone.
        assert!(!dir.join(models::WORK_DIR).exists());
        assert!(download(&dir, "../x", &server.url, Some(&"0".repeat(64)), &|_| {}).is_err());
        assert!(download(&dir, "m", "ftp://x/y", None, &|_| {}).is_err());
        // An http:// link needs a sha256; nothing is fetched without one.
        let e = format!("{:#}", download(&dir, "m", &server.url, None, &|_| {}).unwrap_err());
        assert!(e.contains("sha256"), "{e}");
        assert_eq!(server.ranges.lock().unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remove_refuses_while_the_model_downloads() {
        let dir = temp_dir("rm-busy");
        let busy = Downloading::start("busy-m").unwrap();
        let e = format!("{:#}", remove(&dir, "busy-m").unwrap_err());
        assert!(e.contains("downloading"), "{e}");
        assert!(Downloading::start("busy-m").is_err());
        drop(busy);
        remove(&dir, "busy-m").unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- Real models (skipped when not downloaded) ----

    /// The first folder whose name starts with `prefix` in `%LOCALAPPDATA%\rogerroger-dev\models`
    /// (the dev copies), else in the app's models folder.
    fn dev_model(prefix: &str) -> Option<PathBuf> {
        let dev = crate::paths::data_dir().with_file_name("rogerroger-dev").join("models");
        [dev, crate::paths::models_dir()]
            .into_iter()
            .filter_map(|d| fs::read_dir(d).ok())
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(prefix)) && p.is_dir())
    }

    #[test]
    fn the_dev_parakeet_and_supertonic_copies_validate() {
        let mut ran = 0;
        for prefix in ["sherpa-onnx-nemo-parakeet", "sherpa-onnx-supertonic-tts"] {
            let Some(dir) = dev_model(prefix) else {
                eprintln!("skipped: no {prefix} model");
                continue;
            };
            crate::tts::tests_support::use_app_dlls();
            let mut d = inspect(&dir).unwrap();
            // Greedy search: no hotwords vocabulary is written into the real cache.
            d.hotwords = false;
            let v = validate(&d).unwrap_or_else(|e| panic!("{}: {e:#}", dir.display()));
            eprintln!("{}: {v:?}", dir.display());
            if d.slot == Slot::Stt {
                assert!(v.words_right.unwrap() >= 0.7, "{v:?}");
            } else {
                assert!((0.5..5.0).contains(&v.audio_seconds), "{v:?}");
            }
            ran += 1;
        }
        eprintln!("validated {ran} dev models");
    }

    /// Every model folder in `ROGER_CUSTOM_MODELS` (`;`-separated unpacked sherpa-onnx model
    /// folders): inspected and validated, results printed. Not run by default (it loads every
    /// model; one folder per run keeps a model that ends the process from hiding the others).
    #[test]
    #[ignore = "loads every model in ROGER_CUSTOM_MODELS"]
    fn every_model_in_roger_custom_models_validates() {
        let Some(list) = std::env::var_os("ROGER_CUSTOM_MODELS") else { return };
        crate::tts::tests_support::use_app_dlls();
        for dir in std::env::split_paths(&list) {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            match inspect(&dir) {
                Err(e) => eprintln!("RESULT {name}: refused: {e:#}"),
                Ok(d) => match validate(&d) {
                    Ok(v) => eprintln!(
                        "RESULT {name}: {} ok: load {} ms, run {} ms, {:.2} s audio{}{}",
                        d.family.name(),
                        v.load_ms,
                        v.run_ms,
                        v.audio_seconds,
                        v.heard.map(|h| format!(", heard {h:?}")).unwrap_or_default(),
                        v.words_right.map(|w| format!(", {:.0}% words", w * 100.0)).unwrap_or_default()
                    ),
                    Err(e) => eprintln!("RESULT {name}: {} failed: {e:#}", d.family.name()),
                },
            }
            // A speech model's words, as the dev Parakeet hears them.
            if let (Ok(d), Some(asr)) = (inspect(&dir), dev_model("sherpa-onnx-nemo-parakeet"))
                && d.slot == Slot::Tts
            {
                let heard = (|| -> Result<String> {
                    let n = tts::Neural::load_detected("t", "t", &d)?;
                    let (samples, rate) = n.speak(CLIP_TEXT, "", 1.0)?;
                    let resampler = sherpa_onnx::LinearResampler::create(rate as i32, 16_000).context("resampler")?;
                    let t = asr::Transcriber::from_detected(&inspect(&asr)?, 2, &[], &ort::provider()?)?;
                    t.transcribe(&resampler.resample(&samples, true))
                })();
                match heard {
                    Ok(h) => eprintln!("RESULT {name}: says {h:?}, {:.0}% words", words_right(CLIP_TEXT, &h) * 100.0),
                    Err(e) => eprintln!("RESULT {name}: round trip failed: {e:#}"),
                }
            }
        }
    }

    /// Downloads `ROGER_CUSTOM_URL` (a real model archive) into a temp models folder, validates
    /// it and deletes it. Not run by default (it uses the network).
    #[test]
    #[ignore = "downloads ROGER_CUSTOM_URL"]
    fn a_real_download_installs_and_validates() {
        let Ok(url) = std::env::var("ROGER_CUSTOM_URL") else { return };
        crate::tts::tests_support::use_app_dlls();
        let dir = temp_dir("real");
        let start = Instant::now();
        let got = download(&dir, "real", &url, None, &|_| {}).unwrap();
        eprintln!("RESULT downloaded in {:.1} s: {:?}, {:?}", start.elapsed().as_secs_f32(), got.source, got.model.files);
        eprintln!("RESULT {:?}", validate(&got.model).unwrap());
        remove(&dir, "real").unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}

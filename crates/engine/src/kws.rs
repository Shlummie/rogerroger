//! Wake words: sherpa-onnx keyword spotting with typed phrases, all in one stream
//! per model. The zh-en model always listens; the English GigaSpeech model listens alongside it
//! when its folder is present, and a hit from either one wakes. GigaSpeech hears the phrase that
//! zh-en misses under background voices; the wake check filters the extra false fires.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use sherpa_onnx::{KeywordSpotter, KeywordSpotterConfig, OnlineStream};

use crate::paths;
use crate::tokenize::{Lexicon, SentencePiece, keyword_line};

/// A transducer's model files.
struct Files {
    encoder: &'static str,
    decoder: &'static str,
    joiner: &'static str,
}

const ZH_EN: Files = Files {
    encoder: "encoder-epoch-13-avg-2-chunk-16-left-64.int8.onnx",
    decoder: "decoder-epoch-13-avg-2-chunk-16-left-64.onnx",
    joiner: "joiner-epoch-13-avg-2-chunk-16-left-64.int8.onnx",
};
const GIGASPEECH: Files = Files {
    encoder: "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
    decoder: "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
    joiner: "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
};
const TOKENS: &str = "tokens.txt";
const LEXICON: &str = "en.phone";
const SENTENCEPIECE: &str = "bpe.model";

/// GigaSpeech misses more than zh-en at the same setting, so it listens at the typed
/// sensitivity plus this, capped at 1 (the default 0.5 → 1.0). On the synthetic wake sets it
/// never fired falsely even at 1.0.
const GIGASPEECH_EXTRA: f32 = 0.5;

/// The zh-en model's dictionary, once read ([`dictionary`]).
static DICTIONARY: Mutex<Option<Arc<Lexicon>>> = Mutex::new(None);

/// The dictionary the wake model spells wake phrases with (`en.phone` in the zh-en model under
/// [`paths::models_dir`]), read once; `None` while the model isn't in place (tried again next
/// time). Settings check a new wake phrase with it before saving.
pub fn dictionary() -> Option<Arc<Lexicon>> {
    let mut held = DICTIONARY.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_none() {
        let path = paths::models_dir().join(paths::KWS_MODEL).join(LEXICON);
        *held = path.is_file().then(|| Lexicon::load(&path).ok()).flatten().map(Arc::new);
    }
    held.clone()
}

#[derive(Clone, Debug)]
pub struct WakeWord {
    pub phrase: String,
    pub sensitivity: f32,
}

/// One model's spotter and its stream.
struct Model {
    // Declared before `kws` so the stream is destroyed before the spotter that made it.
    stream: OnlineStream,
    kws: KeywordSpotter,
    /// sherpa-onnx keyword name → the phrase as given.
    names: HashMap<String, String>,
}

impl Model {
    /// `keywords`: (phrase, its tokens, sensitivity) for every phrase this model spots.
    fn load(dir: &Path, files: &Files, keywords: &[(&str, String, f32)], provider: &str) -> Result<Model> {
        // sherpa-onnx exits the process on some missing files, so check them first.
        for name in [files.encoder, files.decoder, files.joiner, TOKENS] {
            let p = dir.join(name);
            if !p.is_file() {
                bail!("wake model file missing: {}", p.display());
            }
        }
        let mut lines = String::new();
        let mut names = HashMap::new();
        for (i, (phrase, tokens, sensitivity)) in keywords.iter().enumerate() {
            // The index keeps names unique; keyword_line turns spaces into `_`.
            let name = format!("w{i}_{}", phrase.split_whitespace().collect::<Vec<_>>().join("_"));
            lines.push_str(&keyword_line(tokens, *sensitivity, &name));
            lines.push('\n');
            names.insert(name, phrase.to_string());
        }

        let path = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
        let mut c = KeywordSpotterConfig::default();
        c.model_config.transducer.encoder = path(files.encoder);
        c.model_config.transducer.decoder = path(files.decoder);
        c.model_config.transducer.joiner = path(files.joiner);
        c.model_config.tokens = path(TOKENS);
        c.model_config.num_threads = 1;
        c.model_config.provider = Some(provider.to_string());
        c.keywords_buf = Some(lines);
        let kws = KeywordSpotter::create(&c)
            .ok_or_else(|| anyhow!("couldn't load the wake model in {}", dir.display()))?;
        let stream = kws.create_stream();
        Ok(Model { stream, kws, names })
    }

    /// Decodes the audio that's ready; the phrase (as given) once a wake word fires.
    fn decode(&self) -> Option<String> {
        while self.kws.is_ready(&self.stream) {
            self.kws.decode(&self.stream);
            let Some(r) = self.kws.get_result(&self.stream) else { continue };
            if !r.keyword.is_empty() {
                return Some(self.names.get(&r.keyword).cloned().unwrap_or(r.keyword));
            }
        }
        None
    }
}

pub struct Spotter {
    /// zh-en, then GigaSpeech when it loaded.
    models: Vec<Model>,
}

impl Spotter {
    /// Load the zh-en model in `zh_en_dir` and the GigaSpeech model in `gigaspeech_dir`, and spot
    /// every phrase in `words`. GigaSpeech is optional: when its folder is missing or broken it
    /// is left out, and so is any phrase it can't spell.
    pub fn new(zh_en_dir: &Path, gigaspeech_dir: &Path, words: &[WakeWord], provider: &str) -> Result<Spotter> {
        if words.is_empty() {
            bail!("no wake words to listen for");
        }
        let lexicon_path = zh_en_dir.join(LEXICON);
        if !lexicon_path.is_file() {
            bail!("wake model file missing: {}", lexicon_path.display());
        }
        let lexicon = Lexicon::load(&lexicon_path)?;
        let keywords = words
            .iter()
            .map(|w| Ok((w.phrase.as_str(), lexicon.phones(&w.phrase)?, w.sensitivity)))
            .collect::<Result<Vec<_>>>()?;
        let mut models = vec![Model::load(zh_en_dir, &ZH_EN, &keywords, provider)?];
        if let Some(m) = gigaspeech(gigaspeech_dir, words, provider) {
            models.push(m);
        }
        Ok(Spotter { models })
    }

    /// Feed 16 kHz mono samples; returns the phrase (as given) when a wake word fires.
    pub fn accept(&mut self, samples: &[f32]) -> Option<String> {
        for m in &self.models {
            m.stream.accept_waveform(16000, samples);
        }
        let hit = self.models.iter().find_map(Model::decode)?;
        // sherpa-onnx keeps reporting a hit until the stream is reset, and the other model may be
        // midway through the same words. Audio still buffered in a stream is decoded on the next
        // call.
        for m in &self.models {
            m.kws.reset(&m.stream);
        }
        Some(hit)
    }

    /// Drop all buffered audio and start fresh streams.
    pub fn reset(&mut self) {
        for m in &mut self.models {
            m.stream = m.kws.create_stream();
        }
    }
}

/// The GigaSpeech spotter for the phrases its pieces can spell; `None` when it can't listen.
fn gigaspeech(dir: &Path, words: &[WakeWord], provider: &str) -> Option<Model> {
    let sp = SentencePiece::load(&dir.join(SENTENCEPIECE), &dir.join(TOKENS)).ok()?;
    let keywords: Vec<_> = words
        .iter()
        .filter_map(|w| {
            let pieces = sp.pieces(&w.phrase).ok()?;
            Some((w.phrase.as_str(), pieces, (w.sensitivity + GIGASPEECH_EXTRA).min(1.0)))
        })
        .collect();
    if keywords.is_empty() {
        return None;
    }
    Model::load(dir, &GIGASPEECH, &keywords, provider).ok()
}

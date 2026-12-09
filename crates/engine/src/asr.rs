//! Speech-to-text: Parakeet TDT 0.6B v2 int8 (NeMo transducer) through sherpa-onnx
//!. Always modified beam search with a `bpe.vocab` generated from the model's
//! `tokens.txt` (the Parakeet folder ships none), so hotwords work: the configured ones for all
//! audio, and extra ones for one stream (the wake check adds the wake phrase, a command its live
//! hotwords at a lower boost). A custom model folder ([`custom_models::inspect`]) loads with
//! [`Transcriber::from_detected`]: hotwords only for transducers with BPE tokens, ignored by
//! every other family.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use sha2::{Digest, Sha256};
use sherpa_onnx::{
    OfflineDolphinModelConfig, OfflineMoonshineModelConfig, OfflineNemoEncDecCtcModelConfig, OfflineParaformerModelConfig,
    OfflineRecognizer, OfflineRecognizerConfig, OfflineSenseVoiceModelConfig, OfflineTransducerModelConfig,
    OfflineWhisperModelConfig, OfflineZipformerCtcModelConfig,
};

use crate::custom_models::{Detected, Family, Slot};
use crate::{model_check, paths, util};

const SAMPLE_RATE: i32 = 16000;
const HOTWORDS_SCORE: f32 = 2.0;
/// Boost of each live hotword ([`Transcriber::transcribe_live`]). At the configured 2.0 the long
/// live list was heard in silence ("Temporary switch to switch to …"): WER on synthetic-commands
/// 6.9% → 10.7%; at 0.5 it helps.
const LIVE_HOTWORDS_SCORE: f32 = 0.5;
const VOCAB_FILE: &str = "parakeet-v2-bpe.vocab";
const HOTWORDS_FILE: &str = "parakeet-v2-hotwords.txt";

pub struct Transcriber {
    recognizer: OfflineRecognizer,
    /// Whether streams take hotwords (modified beam search over BPE pieces).
    hotwords: bool,
}

impl Transcriber {
    /// Loads the model in `model_dir`. sherpa-onnx exits the process on a missing file, so every
    /// file is checked first.
    pub fn new(
        model_dir: &Path,
        threads: i32,
        hotwords: &[String],
        provider: &str,
    ) -> Result<Transcriber> {
        ensure!(threads >= 1, "speech-to-text threads must be at least 1 (got {threads})");
        let file = |name: &str| -> Result<String> {
            let p = model_dir.join(name);
            ensure!(p.is_file(), "speech-to-text model file missing: {}", p.display());
            Ok(p.to_string_lossy().into_owned())
        };
        let mut c = OfflineRecognizerConfig::default();
        c.model_config.transducer = OfflineTransducerModelConfig {
            encoder: Some(file("encoder.int8.onnx")?),
            decoder: Some(file("decoder.int8.onnx")?),
            joiner: Some(file("joiner.int8.onnx")?),
        };
        let tokens = model_dir.join("tokens.txt");
        c.model_config.tokens = Some(file("tokens.txt")?);
        c.model_config.num_threads = threads;
        c.model_config.provider = Some(provider.to_string());
        with_hotwords(&mut c, &tokens, VOCAB_FILE, HOTWORDS_FILE, hotwords)?;
        let recognizer = OfflineRecognizer::create(&c).ok_or_else(|| {
            anyhow!("could not load the speech-to-text model in {}", model_dir.display())
        })?;
        Ok(Transcriber { recognizer, hotwords: true })
    }

    /// Loads a custom model folder of any family [`custom_models::inspect`] detects. `hotwords`
    /// apply only when it takes them ([`Detected::hotwords`]); the per-stream ones of
    /// [`Transcriber::transcribe_with`] and [`Transcriber::transcribe_live`] likewise.
    pub fn from_detected(model: &Detected, threads: i32, hotwords: &[String], provider: &str) -> Result<Transcriber> {
        ensure!(threads >= 1, "speech-to-text threads must be at least 1 (got {threads})");
        ensure!(model.slot == Slot::Stt, "the {} model is a speech model, not speech-to-text", model.family.name());
        // sherpa-onnx may end the process on a bad folder: only one that passed its check.
        model_check::may_load(&model.folder)?;
        let mut c = OfflineRecognizerConfig::default();
        let m = &mut c.model_config;
        m.num_threads = threads;
        m.provider = Some(provider.to_string());
        m.tokens = Some(model.path("tokens")?);
        match model.family {
            Family::Transducer => {
                m.transducer = OfflineTransducerModelConfig {
                    encoder: Some(model.path("encoder")?),
                    decoder: Some(model.path("decoder")?),
                    joiner: Some(model.path("joiner")?),
                };
            }
            Family::Whisper => {
                m.whisper = OfflineWhisperModelConfig {
                    encoder: Some(model.path("encoder")?),
                    decoder: Some(model.path("decoder")?),
                    task: Some("transcribe".into()),
                    tail_paddings: -1,
                    ..Default::default()
                };
            }
            Family::Moonshine => {
                m.moonshine = OfflineMoonshineModelConfig {
                    preprocessor: model.path_if("preprocessor")?,
                    encoder: Some(model.path("encoder")?),
                    uncached_decoder: model.path_if("uncached_decoder")?,
                    cached_decoder: model.path_if("cached_decoder")?,
                    merged_decoder: model.path_if("merged_decoder")?,
                };
            }
            Family::Paraformer => m.paraformer = OfflineParaformerModelConfig { model: Some(model.path("model")?) },
            Family::SenseVoice => {
                m.sense_voice = OfflineSenseVoiceModelConfig {
                    model: Some(model.path("model")?),
                    language: Some("auto".into()),
                    use_itn: true,
                };
            }
            Family::Dolphin => m.dolphin = OfflineDolphinModelConfig { model: Some(model.path("model")?) },
            Family::NemoCtc => m.nemo_ctc = OfflineNemoEncDecCtcModelConfig { model: Some(model.path("model")?) },
            Family::ZipformerCtc => m.zipformer_ctc = OfflineZipformerCtcModelConfig { model: Some(model.path("model")?) },
            other => anyhow::bail!("the {} model is a speech model, not speech-to-text", other.name()),
        }
        if model.hotwords {
            // Named after the folder, so it never overwrites Parakeet's (both may be loaded).
            let key = format!("{:x}", Sha256::digest(model.folder.to_string_lossy().as_bytes()));
            let key = &key[..12];
            let tokens = model.folder.join(&model.files["tokens"]);
            with_hotwords(&mut c, &tokens, &format!("custom-{key}-bpe.vocab"), &format!("custom-{key}-hotwords.txt"), hotwords)?;
        } else {
            c.decoding_method = Some("greedy_search".into());
        }
        let _loading = model_check::loading(&model.folder);
        let recognizer = OfflineRecognizer::create(&c).ok_or_else(|| {
            anyhow!("could not load the {} speech-to-text model in {}", model.family.name(), model.folder.display())
        })?;
        Ok(Transcriber { recognizer, hotwords: model.hotwords })
    }

    /// Transcribes 16 kHz mono audio. Returns an empty string for an empty slice or no speech.
    pub fn transcribe(&self, samples: &[f32]) -> Result<String> {
        self.transcribe_with(samples, &[])
    }

    /// [`Transcriber::transcribe`] with `extra` hotwords added to the configured ones for this
    /// audio only.
    pub fn transcribe_with(&self, samples: &[f32], extra: &[&str]) -> Result<String> {
        self.decode(samples, &stream_hotwords(extra, None))
    }

    /// [`Transcriber::transcribe_with`] for a command's live hotwords (Tern tabs, omp sessions,
    /// commands, …): boosted by 0.5 instead of 2.0.
    pub fn transcribe_live(&self, samples: &[f32], live: &[&str]) -> Result<String> {
        self.decode(samples, &stream_hotwords(live, Some(LIVE_HOTWORDS_SCORE)))
    }

    /// `hotwords`: per-stream hotwords as [`stream_hotwords`] writes them.
    fn decode(&self, samples: &[f32], hotwords: &str) -> Result<String> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        let stream = if hotwords.is_empty() || !self.hotwords {
            self.recognizer.create_stream()
        } else {
            self.recognizer.create_stream_with_hotwords(hotwords)
        };
        stream.accept_waveform(SAMPLE_RATE, samples);
        self.recognizer.decode(&stream);
        Ok(stream.get_result().map(|r| r.text.trim().to_string()).unwrap_or_default())
    }
}

/// Modified beam search over BPE pieces with hotwords: a `bpe.vocab` (`vocab`, in the cache)
/// generated from `tokens`, and the configured `hotwords` (written to `hotwords_file`).
fn with_hotwords(
    c: &mut OfflineRecognizerConfig,
    tokens: &Path,
    vocab: &str,
    hotwords_file: &str,
    hotwords: &[String],
) -> Result<()> {
    let cache = paths::cache_dir();
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let vocab = cache.join(vocab);
    write_vocab_if_stale(tokens, &vocab)?;
    ensure!(vocab.is_file(), "{} is missing", vocab.display());
    c.decoding_method = Some("modified_beam_search".into());
    c.model_config.modeling_unit = Some("bpe".into());
    c.model_config.bpe_vocab = Some(vocab.to_string_lossy().into_owned());
    c.hotwords_score = HOTWORDS_SCORE;
    let hotwords = hotwords_text(hotwords);
    if !hotwords.is_empty() {
        let hot = cache.join(hotwords_file);
        if fs::read_to_string(&hot).ok().as_deref() != Some(hotwords.as_str()) {
            write_atomic(&hot, &hotwords)?;
        }
        ensure!(hot.is_file(), "{} is missing", hot.display());
        c.hotwords_file = Some(hot.to_string_lossy().into_owned());
    }
    Ok(())
}

/// One hotword per line; blank entries dropped, inner line breaks turned into spaces.
fn hotwords_text(hotwords: &[String]) -> String {
    let mut out = String::new();
    for h in hotwords {
        let h = h.split_whitespace().collect::<Vec<_>>().join(" ");
        if !h.is_empty() {
            out.push_str(&h);
            out.push('\n');
        }
    }
    out
}

/// Per-stream hotwords for sherpa-onnx: separated by `/`, so `/` (and NUL, which C strings
/// can't hold) inside one becomes a space; blank entries dropped. A word's leading `:` is
/// dropped: sherpa reads it as a score and then skips every hotword of the stream. With
/// `score`, each ends in ` :<score>`, its boost.
fn stream_hotwords(hotwords: &[&str], score: Option<f32>) -> String {
    let mut out = Vec::new();
    for h in hotwords {
        let h = h.replace(['/', '\0'], " ");
        let mut h = h
            .split_whitespace()
            .map(|w| w.trim_start_matches(':'))
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if h.is_empty() {
            continue;
        }
        if let Some(s) = score {
            h.push_str(&format!(" :{s}"));
        }
        out.push(h);
    }
    out.join("/")
}

/// `bpe.vocab` from `tokens.txt` (`<piece> <id>` per line): `<piece>\t<-id>`, `<blk>` skipped.
fn bpe_vocab_text(tokens: &str) -> Result<String> {
    let mut out = String::new();
    for line in tokens.lines() {
        let mut parts = line.rsplitn(2, ' ');
        let (Some(id), Some(piece)) = (parts.next(), parts.next()) else {
            continue;
        };
        if piece == "<blk>" {
            continue;
        }
        let id: i64 = id.parse().with_context(|| format!("bad token id in {line:?}"))?;
        out.push_str(&format!("{piece}\t{}\n", -id));
    }
    ensure!(!out.is_empty(), "tokens.txt has no pieces");
    Ok(out)
}

/// Rewrites `vocab` when it is missing or older than `tokens`.
fn write_vocab_if_stale(tokens: &Path, vocab: &Path) -> Result<()> {
    let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    let fresh = match (modified(vocab), modified(tokens)) {
        (Some(v), Some(t)) => v >= t,
        _ => false,
    };
    if fresh {
        return Ok(());
    }
    let text = fs::read_to_string(tokens).with_context(|| format!("reading {}", tokens.display()))?;
    let vocab_text = bpe_vocab_text(&text).with_context(|| format!("parsing {}", tokens.display()))?;
    write_atomic(vocab, &vocab_text)
}

/// Temp file + rename, so sherpa-onnx never reads a half-written file.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp: PathBuf = path.with_extension("tmp");
    fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    util::rename_retrying(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocab_negates_ids_and_skips_blank() {
        let tokens = "<unk> 0\n▁the 1\ns 2\n<blk> 3\n";
        assert_eq!(bpe_vocab_text(tokens).unwrap(), "<unk>\t0\n▁the\t-1\ns\t-2\n");
    }

    #[test]
    fn vocab_rejects_bad_id() {
        assert!(bpe_vocab_text("▁the x\n").is_err());
        assert!(bpe_vocab_text("").is_err());
    }

    #[test]
    fn hotwords_one_per_line() {
        let h = ["omp".to_string(), "  ".to_string(), "cargo\nclippy".to_string()];
        assert_eq!(hotwords_text(&h), "omp\ncargo clippy\n");
        assert_eq!(hotwords_text(&[]), "");
    }

    #[test]
    fn stream_hotwords_slash_separated() {
        assert_eq!(stream_hotwords(&["hey  computer", " ", "a/b\0c"], None), "hey computer/a b c");
        assert_eq!(stream_hotwords(&[], None), "");
    }

    #[test]
    fn stream_hotwords_drop_score_marks_and_add_the_score() {
        // A leading ":" would make sherpa skip the whole stream's hotwords.
        assert_eq!(stream_hotwords(&[":x tab", "::", "a :b"], None), "x tab/a b");
        assert_eq!(stream_hotwords(&["tab one", " ", "CLEAN"], Some(0.5)), "tab one :0.5/CLEAN :0.5");
    }
}

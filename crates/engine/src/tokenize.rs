//! Typed wake phrases → keyword tokens for the keyword-spotting models.
//!
//! sherpa-onnx can't turn text into keyword tokens at runtime (it exits on a keyword token that
//! isn't in `tokens.txt`), so the engine encodes the phrase itself, the way
//! `sherpa-onnx-cli text2token` does: zh-en looks each word up in the model's `en.phone` lexicon
//! (CMU phonemes); GigaSpeech splits it into the pieces of its sentencepiece model.
//! Goldens: `fixtures/kws-tokens.json`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};

/// Entries that replace `en.phone`'s own (it gives TERN the sounds of "terns").
const OVERRIDES: &[(&str, &str)] = &[("TERN", "T ER1 N")];

/// Upper-case word → its phones joined by single spaces.
pub struct Lexicon {
    words: HashMap<String, String>,
}

impl Lexicon {
    /// Read `en.phone` (`WORD PH1 PH2 ...` per line) and apply the overrides.
    pub fn load(en_phone: &Path) -> Result<Lexicon> {
        let text = std::fs::read_to_string(en_phone)
            .with_context(|| format!("read the wake model's dictionary {}", en_phone.display()))?;
        Ok(Lexicon::parse(&text))
    }

    pub(crate) fn parse(text: &str) -> Lexicon {
        let mut words = HashMap::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let Some(word) = parts.next() else { continue };
            let phones = parts.collect::<Vec<_>>().join(" ");
            if !phones.is_empty() {
                // The last entry wins, as in sherpa-onnx's text2token.
                words.insert(word.to_string(), phones);
            }
        }
        for (word, phones) in OVERRIDES {
            words.insert(word.to_string(), phones.to_string());
        }
        Lexicon { words }
    }

    /// The phones of `phrase`, e.g. "hey jarvis" → "HH EY1 JH AA1 R V AH0 S".
    pub fn phones(&self, phrase: &str) -> Result<String> {
        let cleaned = clean(phrase);
        let mut out = Vec::new();
        for word in cleaned.split_whitespace() {
            match self.words.get(&word.to_uppercase()) {
                Some(p) => out.push(p.as_str()),
                None => bail!(
                    "\"{word}\" isn't in the wake model's dictionary; type it the way it sounds (for example \"ohm pee\" for \"omp\")"
                ),
            }
        }
        if out.is_empty() {
            bail!("the wake phrase is empty");
        }
        Ok(out.join(" "))
    }
}

/// GigaSpeech's sentencepiece model (`bpe.model`; despite the name a unigram model): piece →
/// log probability. sherpa-onnx's `text2token` encodes with it; this does the same.
pub struct SentencePiece {
    scores: HashMap<String, f32>,
}

impl SentencePiece {
    /// Read `bpe.model` and keep its normal pieces that `tokens.txt` also has: sherpa-onnx exits
    /// on a keyword token it doesn't know.
    pub fn load(bpe_model: &Path, tokens: &Path) -> Result<SentencePiece> {
        let bytes = std::fs::read(bpe_model)
            .with_context(|| format!("read the wake model's pieces {}", bpe_model.display()))?;
        let pieces = model_pieces(&bytes).with_context(|| format!("parse {}", bpe_model.display()))?;
        let tokens = std::fs::read_to_string(tokens)
            .with_context(|| format!("read the wake model's tokens {}", tokens.display()))?;
        let known: HashSet<&str> = tokens.lines().filter_map(|l| Some(l.rsplit_once(' ')?.0)).collect();
        SentencePiece::new(pieces.into_iter().filter(|(p, _)| known.contains(p.as_str())))
    }

    fn new(pieces: impl IntoIterator<Item = (String, f32)>) -> Result<SentencePiece> {
        let scores: HashMap<_, _> = pieces.into_iter().collect();
        if scores.is_empty() {
            bail!("no pieces");
        }
        Ok(SentencePiece { scores })
    }

    /// The pieces of `phrase` as sentencepiece encodes it, e.g. "hey computer" →
    /// "▁HE Y ▁COMP U TER": each upper-cased word, after a `▁`, splits into the pieces whose
    /// scores add up to the most (Viterbi).
    pub fn pieces(&self, phrase: &str) -> Result<String> {
        let cleaned = clean(phrase).to_uppercase();
        let mut out = Vec::new();
        for word in cleaned.split_whitespace() {
            let text = format!("▁{word}");
            let at: Vec<usize> = text.char_indices().map(|(i, _)| i).chain([text.len()]).collect();
            // best[e]: the best score of text[..at[e]] and where its last piece starts.
            let mut best: Vec<Option<(f32, usize)>> = vec![None; at.len()];
            best[0] = Some((0.0, 0));
            for e in 1..at.len() {
                for s in 0..e {
                    let (Some((before, _)), Some(score)) = (best[s], self.scores.get(&text[at[s]..at[e]]))
                    else {
                        continue;
                    };
                    if best[e].is_none_or(|(b, _)| before + score > b) {
                        best[e] = Some((before + score, s));
                    }
                }
            }
            let mut pieces = Vec::new();
            let mut e = at.len() - 1;
            while e > 0 {
                let Some((_, s)) = best[e] else {
                    bail!("\"{word}\" can't be spelled with the GigaSpeech wake model's pieces");
                };
                pieces.push(&text[at[s]..at[e]]);
                e = s;
            }
            out.extend(pieces.into_iter().rev().map(str::to_string));
        }
        if out.is_empty() {
            bail!("the wake phrase is empty");
        }
        Ok(out.join(" "))
    }
}

/// (piece, score) of the normal pieces in a sentencepiece `ModelProto` (protobuf): field 1 holds
/// the pieces, each with `piece` = 1, `score` = 2 and `type` = 3 (1 = normal, the default).
fn model_pieces(bytes: &[u8]) -> Result<Vec<(String, f32)>> {
    let mut out = Vec::new();
    let mut model = Proto(bytes);
    while let Some((field, wire)) = model.key()? {
        if (field, wire) != (1, 2) {
            model.skip(wire)?;
            continue;
        }
        let mut m = Proto(model.bytes()?);
        let (mut piece, mut score, mut kind) = (None, 0.0, 1);
        while let Some((field, wire)) = m.key()? {
            match (field, wire) {
                (1, 2) => piece = Some(std::str::from_utf8(m.bytes()?)?.to_string()),
                (2, 5) => score = f32::from_le_bytes(m.take(4)?.try_into()?),
                (3, 0) => kind = m.varint()?,
                _ => m.skip(wire)?,
            }
        }
        if kind == 1
            && let Some(piece) = piece
        {
            out.push((piece, score));
        }
    }
    Ok(out)
}

/// A protobuf reader over the bytes not read yet.
struct Proto<'a>(&'a [u8]);

impl<'a> Proto<'a> {
    fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let Some((&b, rest)) = self.0.split_first() else { bail!("truncated varint") };
            self.0 = rest;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        bail!("varint too long")
    }

    /// The next (field number, wire type), or `None` at the end.
    fn key(&mut self) -> Result<Option<(u64, u64)>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let key = self.varint()?;
        Ok(Some((key >> 3, key & 7)))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.0.len() {
            bail!("truncated field");
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = usize::try_from(self.varint()?)?;
        self.take(n)
    }

    fn skip(&mut self, wire: u64) -> Result<()> {
        match wire {
            0 => drop(self.varint()?),
            1 => drop(self.take(8)?),
            2 => drop(self.bytes()?),
            5 => drop(self.take(4)?),
            _ => bail!("unsupported wire type {wire}"),
        }
        Ok(())
    }
}

/// Words are runs of letters, digits and apostrophes (curly ones made straight); anything else
/// separates them.
fn clean(phrase: &str) -> String {
    phrase
        .chars()
        .map(|c| match c {
            '\u{2019}' => '\'',
            c if c == '\'' || c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect()
}

/// One line of sherpa-onnx's keyword list: `<tokens> :<boost> #<threshold> @<name>`.
/// Sensitivity `s` (0..1) maps to threshold `0.50 − 0.40·s` and boost `1.0 + 1.0·s`.
/// sherpa-onnx reports a hit by `name`, which must be one token, so whitespace becomes `_`.
pub fn keyword_line(tokens: &str, sensitivity: f32, name: &str) -> String {
    let s = sensitivity.clamp(0.0, 1.0);
    let threshold = 0.50 - 0.40 * s;
    let boost = (1.0 + 1.0 * s).min(2.0);
    let name = name.split_whitespace().collect::<Vec<_>>().join("_");
    format!("{tokens} :{boost:.2} #{threshold:.2} @{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lines copied from en.phone, plus a repeated word to check that the last entry wins.
    const SAMPLE: &str = "\
'CAUSE K AH0 Z
DON'T D OW1 N T
HEY HH EY1
JARVIS JH AA1 R V AH0 S
OKAY OW2 K EY1
COMPUTER K AH0 M P Y UW1 T ER0
TERN T ER1 N Z
RUN R AH1 N
LISTEN L IH1 S AH0 N
LISTEN L IH1 S AH0 N Z

WEIRD   W  IH1 R D
LONELY
";

    fn lex() -> Lexicon {
        Lexicon::parse(SAMPLE)
    }

    #[test]
    fn looks_up_goldens() {
        // fixtures/kws-tokens.json, zh-en model.
        let l = lex();
        assert_eq!(l.phones("hey jarvis").unwrap(), "HH EY1 JH AA1 R V AH0 S");
        assert_eq!(l.phones("okay computer").unwrap(), "OW2 K EY1 K AH0 M P Y UW1 T ER0");
        assert_eq!(l.phones("okay tern run").unwrap(), "OW2 K EY1 T ER1 N R AH1 N");
    }

    #[test]
    fn tern_override_beats_the_dictionary() {
        assert_eq!(lex().phones("hey tern").unwrap(), "HH EY1 T ER1 N");
    }

    #[test]
    fn last_entry_wins() {
        assert_eq!(lex().phones("listen").unwrap(), "L IH1 S AH0 N Z");
    }

    #[test]
    fn collapses_extra_whitespace_and_skips_bad_lines() {
        let l = lex();
        assert_eq!(l.phones("weird").unwrap(), "W IH1 R D");
        assert!(l.phones("lonely").is_err());
    }

    #[test]
    fn case_and_punctuation() {
        let l = lex();
        assert_eq!(l.phones("Hey, JARVIS!").unwrap(), "HH EY1 JH AA1 R V AH0 S");
        assert_eq!(l.phones("  hey\tjarvis?  ").unwrap(), "HH EY1 JH AA1 R V AH0 S");
        assert_eq!(l.phones("hey-jarvis").unwrap(), "HH EY1 JH AA1 R V AH0 S");
        // Apostrophes stay part of the word, straight or curly.
        assert_eq!(l.phones("don't").unwrap(), "D OW1 N T");
        assert_eq!(l.phones("don\u{2019}t").unwrap(), "D OW1 N T");
        assert_eq!(l.phones("'cause").unwrap(), "K AH0 Z");
    }

    #[test]
    fn unknown_word_names_the_word() {
        let e = lex().phones("hey omp").unwrap_err().to_string();
        assert_eq!(
            e,
            "\"omp\" isn't in the wake model's dictionary; type it the way it sounds (for example \"ohm pee\" for \"omp\")"
        );
    }

    #[test]
    fn empty_phrase_is_an_error() {
        assert!(lex().phones("").is_err());
        assert!(lex().phones("  ,.! ").is_err());
    }

    #[test]
    fn keyword_line_math() {
        assert_eq!(keyword_line("HH EY1", 0.0, "hey"), "HH EY1 :1.00 #0.50 @hey");
        assert_eq!(keyword_line("HH EY1", 0.5, "hey"), "HH EY1 :1.50 #0.30 @hey");
        assert_eq!(keyword_line("HH EY1", 1.0, "hey"), "HH EY1 :2.00 #0.10 @hey");
        assert_eq!(keyword_line("HH EY1", 1.7, "hey"), "HH EY1 :2.00 #0.10 @hey");
        assert_eq!(keyword_line("HH EY1", -0.3, "hey"), "HH EY1 :1.00 #0.50 @hey");
    }

    #[test]
    fn keyword_line_name_is_one_token() {
        assert_eq!(
            keyword_line("HH EY1 JH AA1 R V AH0 S", 0.5, "hey  jarvis"),
            "HH EY1 JH AA1 R V AH0 S :1.50 #0.30 @hey_jarvis"
        );
    }

    // The normal pieces of the GigaSpeech model's bpe.model, `<piece> <score>` per line.
    fn sp() -> SentencePiece {
        let text = include_str!("../../../fixtures/kws-gigaspeech-pieces.txt");
        SentencePiece::new(text.lines().map(|l| {
            let (piece, score) = l.rsplit_once(' ').unwrap();
            (piece.to_string(), score.parse().unwrap())
        }))
        .unwrap()
    }

    #[test]
    fn sentencepiece_goldens() {
        let sp = sp();
        assert_eq!(sp.pieces("computer").unwrap(), "▁COMP U TER");
        assert_eq!(sp.pieces("hey computer").unwrap(), "▁HE Y ▁COMP U TER");
        assert_eq!(sp.pieces("okay computer").unwrap(), "▁OKAY ▁COMP U TER");
        assert_eq!(sp.pieces("hey jarvis").unwrap(), "▁HE Y ▁JA R VI S");
    }

    #[test]
    fn sentencepiece_matches_text2token_on_the_fixture() {
        // sherpa-onnx-cli text2token (sentencepiece with bpe.model) on 200 phrases.
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../fixtures/kws-tokens.json")).unwrap();
        let items = fixture["models"]["sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01"]["items"]
            .as_array()
            .unwrap();
        assert_eq!(items.len(), 200);
        let sp = sp();
        for it in items {
            let phrase = it["phrase"].as_str().unwrap();
            assert_eq!(sp.pieces(phrase).unwrap(), it["tokens"].as_str().unwrap(), "{phrase}");
        }
    }

    #[test]
    fn sentencepiece_case_punctuation_and_apostrophes() {
        let sp = sp();
        assert_eq!(sp.pieces("  Hey, COMPUTER! ").unwrap(), "▁HE Y ▁COMP U TER");
        assert_eq!(sp.pieces("don\u{2019}t").unwrap(), sp.pieces("don't").unwrap());
        assert!(sp.pieces("don't").unwrap().contains('\''));
    }

    #[test]
    fn sentencepiece_rejects_what_it_cannot_spell() {
        let sp = sp();
        let e = sp.pieces("hey café").unwrap_err().to_string();
        assert!(e.contains("\"CAFÉ\""), "{e}");
        assert!(sp.pieces("").is_err());
        assert!(sp.pieces(" ,.! ").is_err());
        assert!(SentencePiece::new([]).is_err());
    }

    /// A `ModelProto` piece: field 1 = piece, 2 = score, 3 = type (left out = normal).
    fn proto_piece(piece: &str, score: f32, kind: Option<u8>) -> Vec<u8> {
        let mut m = vec![0x0a, piece.len() as u8];
        m.extend(piece.as_bytes());
        m.push(0x15);
        m.extend(score.to_le_bytes());
        if let Some(k) = kind {
            m.extend([0x18, k]);
        }
        let mut out = vec![0x0a, m.len() as u8];
        out.extend(m);
        out
    }

    #[test]
    fn model_pieces_keeps_normal_pieces_and_skips_other_fields() {
        let mut bytes = proto_piece("<unk>", 0.0, Some(2));
        bytes.extend(proto_piece("▁A", -1.5, Some(1)));
        // A trainer spec (field 2) with a varint, then a piece with the default type.
        bytes.extend([0x12, 0x02, 0x18, 0x01]);
        bytes.extend(proto_piece("B", -2.25, None));
        assert_eq!(model_pieces(&bytes).unwrap(), vec![("▁A".to_string(), -1.5), ("B".to_string(), -2.25)]);
        assert!(model_pieces(&bytes[..bytes.len() - 1]).is_err());
        assert!(model_pieces(&[0x0b]).is_err());
    }
}

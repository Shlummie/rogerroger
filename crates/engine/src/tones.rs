//! Feedback tones: short sine tones built once as in-memory WAVs and played asynchronously with
//! `PlaySoundW` on the Windows default output device. No window, no child process.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::core::PCWSTR;

use crate::speech;
use crate::wav::{f32_to_i16, header};

#[derive(Clone, Copy, Debug)]
pub enum Tone {
    Wake,
    Sent,
    Queued,
    Cancel,
    Error,
    Done,
    Question,
}

const RATE: u32 = 16_000;
/// Peak level: about -12 dBFS.
const PEAK: f32 = 0.25;
const FADE_MS: u32 = 5;

/// (frequency in Hz, length in ms); frequency 0 is a pause.
type Note = (f32, u32);

/// Notes and whether the tone is a buzz (fundamental plus a third harmonic) rather than a sine.
fn recipe(t: Tone) -> (&'static [Note], bool) {
    match t {
        // Rising two-note chime, 150 ms.
        Tone::Wake => (&[(660.0, 70), (990.0, 80)], false),
        // Short high blip, 90 ms.
        Tone::Sent => (&[(1320.0, 90)], false),
        // Two low blips, 170 ms.
        Tone::Queued => (&[(440.0, 60), (0.0, 50), (440.0, 60)], false),
        // Falling two-note, 180 ms.
        Tone::Cancel => (&[(880.0, 80), (587.0, 100)], false),
        // Low buzz, 250 ms.
        Tone::Error => (&[(220.0, 250)], true),
        // Soft descending three-note (G5, E5, C5), 300 ms: a run finished.
        Tone::Done => (&[(784.0, 100), (659.0, 100), (523.0, 100)], false),
        // Two rising notes with a gap, 250 ms: omp asks something.
        Tone::Question => (&[(587.0, 90), (0.0, 70), (880.0, 90)], false),
    }
}

/// Samples of the notes, each with a 5 ms fade in and out so nothing clicks.
fn synth(notes: &[Note], buzz: bool) -> Vec<f32> {
    let fade = (RATE * FADE_MS / 1000) as usize;
    let mut out = Vec::new();
    for &(hz, ms) in notes {
        let n = (RATE * ms / 1000) as usize;
        for i in 0..n {
            if hz == 0.0 {
                out.push(0.0);
                continue;
            }
            let phase = 2.0 * std::f32::consts::PI * hz * i as f32 / RATE as f32;
            // sin x + sin 3x / 3 peaks at about 0.94, so the peak stays under PEAK.
            let wave = if buzz {
                phase.sin() + (3.0 * phase).sin() / 3.0
            } else {
                phase.sin()
            };
            let gain = (i.min(n - 1 - i) as f32 / fade as f32).min(1.0);
            out.push(PEAK * gain * wave);
        }
    }
    out
}

/// A complete mono 16-bit PCM WAV file in memory.
fn wav_bytes(samples: &[f32]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + samples.len() * 2);
    b.extend_from_slice(&header(RATE, data_bytes));
    for s in samples {
        b.extend_from_slice(&f32_to_i16(*s).to_le_bytes());
    }
    b
}

const ALL: [Tone; 7] = [
    Tone::Wake,
    Tone::Sent,
    Tone::Queued,
    Tone::Cancel,
    Tone::Error,
    Tone::Done,
    Tone::Question,
];

/// Every tone's WAV, built once. They stay alive for the whole process, as `SND_ASYNC |
/// SND_MEMORY` requires.
static WAVS: LazyLock<[Vec<u8>; 7]> = LazyLock::new(|| {
    ALL.map(|t| {
        let (notes, buzz) = recipe(t);
        wav_bytes(&synth(notes, buzz))
    })
});

static ENABLED: AtomicBool = AtomicBool::new(true);

fn length(wav: &[u8]) -> Duration {
    let samples = (wav.len() - 44) as u64 / 2;
    Duration::from_micros(samples * 1_000_000 / u64::from(RATE))
}

/// Turns tones on or off (on by default).
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Starts the tone and returns at once with how long it sounds; `Duration::ZERO` when tones are
/// off or Windows refused to play it. A new tone cuts off one still playing, and speech too, as
/// a new sound does: `PlaySoundW` ends a Windows voice's, [`speech::stop_neural`] a neural
/// model's.
pub fn play(t: Tone) -> Duration {
    if !ENABLED.load(Ordering::Relaxed) {
        return Duration::ZERO;
    }
    play_with(
        t,
        |wav| unsafe { PlaySoundW(PCWSTR(wav.as_ptr().cast()), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT) }.as_bool(),
        speech::stop_neural,
    )
}

/// [`play`] with what plays the tone's WAV (false: refused) and what cuts off neural speech
/// once it plays.
pub(crate) fn play_with(t: Tone, play: impl FnOnce(&'static [u8]) -> bool, cut_off_speech: impl FnOnce()) -> Duration {
    let wav: &'static [u8] = &WAVS[t as usize];
    if !play(wav) {
        return Duration::ZERO;
    }
    cut_off_speech();
    length(wav)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
    }

    #[test]
    fn every_tone_is_a_valid_16k_mono_pcm_wav() {
        for (t, wav) in ALL.iter().zip(WAVS.iter()) {
            assert_eq!(&wav[0..4], b"RIFF", "{t:?}");
            assert_eq!(u32_at(wav, 4) as usize, wav.len() - 8, "{t:?}");
            assert_eq!(&wav[8..16], b"WAVEfmt ", "{t:?}");
            assert_eq!(u32_at(wav, 24), RATE, "{t:?}");
            assert_eq!(&wav[36..40], b"data", "{t:?}");
            assert_eq!(u32_at(wav, 40) as usize, wav.len() - 44, "{t:?}");
            let pcm = crate::wav::parse_pcm16(wav).unwrap();
            assert_eq!((pcm.sample_rate, pcm.channels), (RATE, 1), "{t:?}");
        }
    }

    #[test]
    fn lengths() {
        let ms = |t: Tone| length(&WAVS[t as usize]).as_millis();
        assert_eq!(ms(Tone::Wake), 150);
        assert_eq!(ms(Tone::Sent), 90);
        assert_eq!(ms(Tone::Queued), 170);
        assert_eq!(ms(Tone::Cancel), 180);
        assert_eq!(ms(Tone::Error), 250);
        assert_eq!(ms(Tone::Done), 300);
        assert_eq!(ms(Tone::Question), 250);
    }

    #[test]
    fn table_order_matches_the_enum() {
        for (i, t) in ALL.iter().enumerate() {
            assert_eq!(*t as usize, i, "{t:?}");
        }
    }

    #[test]
    fn gentle_and_click_free() {
        let limit = f32_to_i16(PEAK);
        for (t, wav) in ALL.iter().zip(WAVS.iter()) {
            let pcm = crate::wav::parse_pcm16(wav).unwrap();
            let peak = pcm.samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!(peak <= limit as u16, "{t:?} peak {peak}");
            assert!(peak > limit as u16 / 2, "{t:?} too quiet: {peak}");
            assert_eq!(pcm.samples[0], 0, "{t:?}");
            assert!(pcm.samples.last().unwrap().unsigned_abs() < 100, "{t:?}");
        }
    }

    #[test]
    fn notes_fade_in() {
        let s = synth(&[(1000.0, 20)], false);
        // Within the first millisecond the fade keeps the level far below the peak.
        assert!(s[..16].iter().all(|x| x.abs() < PEAK * 0.25));
        assert!(s.iter().any(|x| x.abs() > PEAK * 0.9));
    }
}

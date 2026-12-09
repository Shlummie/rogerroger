//! Endpointing: Silero VAD through sherpa-onnx decides when an utterance ended,
//! and finds the speech in a capture so speech-to-text gets just that.
//! The timing rules live in [`Clock`], a pure state machine fed one speech flag per window.

use std::ops::Range;
use std::path::Path;

use anyhow::{Result, anyhow, ensure};
use sherpa_onnx::{SileroVadModelConfig, VadModelConfig, VoiceActivityDetector};

const SAMPLE_RATE: u32 = 16000;
/// Silero window: 512 samples = 32 ms at 16 kHz.
const WINDOW: usize = 512;
const THRESHOLD: f32 = 0.5;
const MIN_SPEECH_MS: u32 = 250;
/// sherpa-onnx keeps reporting speech for this long after it stops, so [`Clock`] waits that
/// much less to make the total silence `silence_ms`.
const MIN_SILENCE_MS: u32 = 250;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// Speech was heard, then `silence_ms` of non-speech.
    Silence,
    /// No speech within `no_speech_ms`.
    NoSpeech,
    /// `max_ms` of audio was pushed.
    MaxLength,
}

pub struct Endpointer {
    vad: VoiceActivityDetector,
    pending: Vec<f32>,
    clock: Clock,
    /// A second detector for [`Endpointer::speech`], so finding speech in a capture never
    /// disturbs the endpointing of the next part.
    spans: VoiceActivityDetector,
}

impl Endpointer {
    pub fn new(
        model_path: &Path,
        provider: &str,
        silence_ms: u32,
        no_speech_ms: u32,
        max_ms: u32,
    ) -> Result<Endpointer> {
        // sherpa-onnx exits the process on a missing model file.
        ensure!(model_path.is_file(), "VAD model file missing: {}", model_path.display());
        let max_s = max_ms as f32 / 1000.0;
        let config = VadModelConfig {
            silero_vad: SileroVadModelConfig {
                model: Some(model_path.to_string_lossy().into_owned()),
                threshold: THRESHOLD,
                min_silence_duration: MIN_SILENCE_MS as f32 / 1000.0,
                min_speech_duration: MIN_SPEECH_MS as f32 / 1000.0,
                window_size: WINDOW as i32,
                // Longer than any utterance, so sherpa never splits one (our clock ends it).
                max_speech_duration: max_s + 1.0,
            },
            ten_vad: Default::default(),
            sample_rate: SAMPLE_RATE as i32,
            num_threads: 1,
            provider: Some(provider.to_string()),
            debug: false,
        };
        let create = || {
            VoiceActivityDetector::create(&config, max_s + 2.0)
                .ok_or_else(|| anyhow!("could not load the VAD model {}", model_path.display()))
        };
        Ok(Endpointer {
            vad: create()?,
            pending: Vec::with_capacity(WINDOW),
            clock: Clock::from_ms(silence_ms, no_speech_ms, max_ms),
            spans: create()?,
        })
    }

    /// Clears the VAD state, buffered samples and counters for the next utterance.
    pub fn reset(&mut self) {
        self.vad.reset();
        self.pending.clear();
        self.clock.reset();
    }

    /// Feeds samples (any length). Returns why the utterance ended, once it has; the same
    /// reason is returned on every later call until [`reset`](Self::reset).
    pub fn push(&mut self, samples: &[f32]) -> Option<EndReason> {
        if let Some(r) = self.clock.done() {
            return Some(r);
        }
        let mut rest = samples;
        while !rest.is_empty() {
            let take = (WINDOW - self.pending.len()).min(rest.len());
            self.pending.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.pending.len() < WINDOW {
                break;
            }
            self.vad.accept_waveform(&self.pending);
            self.pending.clear();
            let speech = self.vad.detected();
            // Finished segments are not used; drop them so they don't pile up.
            self.vad.clear();
            if let Some(r) = self.clock.step(speech) {
                return Some(r);
            }
        }
        None
    }

    /// Whether any speech was detected since the last reset.
    pub fn heard_speech(&self) -> bool {
        self.clock.heard
    }

    /// After a `Silence` end, listens on (an end word wasn't said yet): the next `Silence` needs
    /// new speech first, no-speech no longer ends it, and `MaxLength` still counts from the
    /// reset. Any other end stays.
    pub fn resume(&mut self) {
        self.clock.resume();
    }

    /// Where speech is in `samples` (16 kHz), as sample ranges in order. A pass of its own over
    /// the whole audio, on a second detector: the endpointing state is left as it is.
    pub fn speech(&mut self, samples: &[f32]) -> Vec<Range<usize>> {
        let vad = &self.spans;
        vad.reset();
        let mut spans = Vec::new();
        let mut take = || {
            while let Some(seg) = vad.front() {
                let start = usize::try_from(seg.start()).unwrap_or(0).min(samples.len());
                let end = (start + seg.samples().len()).min(samples.len());
                if end > start {
                    spans.push(start..end);
                }
                vad.pop();
            }
        };
        for chunk in samples.chunks(WINDOW) {
            vad.accept_waveform(chunk);
            take();
        }
        vad.flush();
        take();
        vad.reset();
        spans
    }
}

/// Number of whole windows that cover `ms` (at least 1).
fn windows(ms: u32) -> u32 {
    let samples = u64::from(ms) * u64::from(SAMPLE_RATE) / 1000;
    (samples.div_ceil(WINDOW as u64) as u32).max(1)
}

/// Endpoint timing, counted in VAD windows.
#[derive(Debug)]
struct Clock {
    silence: u32,
    no_speech: u32,
    max: u32,
    elapsed: u32,
    quiet: u32,
    /// Speech since the reset.
    heard: bool,
    /// Speech since the reset or the last resume: what a `Silence` end follows.
    pending: bool,
    done: Option<EndReason>,
}

impl Clock {
    fn new(silence: u32, no_speech: u32, max: u32) -> Clock {
        Clock { silence, no_speech, max, elapsed: 0, quiet: 0, heard: false, pending: false, done: None }
    }

    fn from_ms(silence_ms: u32, no_speech_ms: u32, max_ms: u32) -> Clock {
        Clock::new(
            windows(silence_ms.saturating_sub(MIN_SILENCE_MS)),
            windows(no_speech_ms),
            windows(max_ms),
        )
    }

    fn reset(&mut self) {
        *self = Clock::new(self.silence, self.no_speech, self.max);
    }

    fn done(&self) -> Option<EndReason> {
        self.done
    }

    fn resume(&mut self) {
        if self.done == Some(EndReason::Silence) {
            self.done = None;
            self.quiet = 0;
            self.pending = false;
        }
    }

    /// One window: `speech` is the VAD's verdict for it.
    fn step(&mut self, speech: bool) -> Option<EndReason> {
        if self.done.is_some() {
            return self.done;
        }
        self.elapsed += 1;
        if speech {
            self.heard = true;
            self.pending = true;
            self.quiet = 0;
        } else if self.pending {
            self.quiet += 1;
        }
        self.done = if self.pending && self.quiet >= self.silence {
            Some(EndReason::Silence)
        } else if !self.heard && self.elapsed >= self.no_speech {
            Some(EndReason::NoSpeech)
        } else if self.elapsed >= self.max {
            Some(EndReason::MaxLength)
        } else {
            None
        };
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(c: &mut Clock, speech: bool, n: u32) -> Option<EndReason> {
        let mut last = None;
        for _ in 0..n {
            last = c.step(speech);
            if last.is_some() {
                break;
            }
        }
        last
    }

    #[test]
    fn silence_after_speech_ends() {
        let mut c = Clock::new(5, 100, 1000);
        assert_eq!(run(&mut c, false, 10), None);
        assert_eq!(run(&mut c, true, 20), None);
        assert!(c.heard);
        assert_eq!(run(&mut c, false, 4), None);
        assert_eq!(c.step(false), Some(EndReason::Silence));
        // Sticky until reset.
        assert_eq!(c.step(true), Some(EndReason::Silence));
        assert_eq!(c.done(), Some(EndReason::Silence));
        c.reset();
        assert_eq!(c.done(), None);
        assert!(!c.heard);
    }

    #[test]
    fn no_speech_timeout() {
        let mut c = Clock::new(5, 10, 1000);
        assert_eq!(run(&mut c, false, 9), None);
        assert_eq!(c.step(false), Some(EndReason::NoSpeech));
        assert!(!c.heard);
        assert_eq!(c.step(true), Some(EndReason::NoSpeech));
    }

    #[test]
    fn speech_before_timeout_prevents_no_speech() {
        let mut c = Clock::new(50, 10, 1000);
        assert_eq!(run(&mut c, false, 9), None);
        assert_eq!(c.step(true), None);
        assert_eq!(run(&mut c, false, 20), None);
    }

    #[test]
    fn max_length() {
        let mut c = Clock::new(5, 10, 30);
        assert_eq!(run(&mut c, true, 29), None);
        assert_eq!(c.step(true), Some(EndReason::MaxLength));
        assert_eq!(c.step(false), Some(EndReason::MaxLength));
    }

    #[test]
    fn short_pause_continues() {
        let mut c = Clock::new(5, 10, 1000);
        assert_eq!(run(&mut c, true, 10), None);
        assert_eq!(run(&mut c, false, 4), None);
        assert_eq!(run(&mut c, true, 10), None);
        assert_eq!(run(&mut c, false, 4), None);
        assert_eq!(c.step(true), None);
        assert_eq!(run(&mut c, false, 4), None);
        assert_eq!(c.step(false), Some(EndReason::Silence));
    }

    #[test]
    fn resume_waits_for_new_speech_then_silence_and_keeps_the_max() {
        let mut c = Clock::new(5, 10, 100);
        assert_eq!(run(&mut c, true, 10), None);
        assert_eq!(run(&mut c, false, 5), Some(EndReason::Silence));
        c.resume();
        // A long quiet after resuming: no Silence (nothing new to end) and no NoSpeech.
        assert_eq!(run(&mut c, false, 40), None);
        assert_eq!(run(&mut c, true, 3), None);
        assert_eq!(run(&mut c, false, 5), Some(EndReason::Silence));
        c.resume();
        // The max counts from the reset: 63 windows so far.
        assert_eq!(run(&mut c, true, 36), None);
        assert_eq!(c.step(true), Some(EndReason::MaxLength));
        // Only a Silence end resumes.
        c.resume();
        assert_eq!(c.done(), Some(EndReason::MaxLength));
    }

    #[test]
    fn ms_to_windows() {
        // 512 samples = 32 ms.
        assert_eq!(windows(32), 1);
        assert_eq!(windows(33), 2);
        assert_eq!(windows(0), 1);
        assert_eq!(windows(4000), 125);
        let c = Clock::from_ms(1000, 4000, 60_000);
        // 1000 ms minus the VAD's own 250 ms hangover.
        assert_eq!((c.silence, c.no_speech, c.max), (24, 125, 1875));
    }
}

//! Where audio comes from: the microphone, or a 16 kHz mono WAV file (for tests and replays).
//! Every source yields 16 kHz mono f32 blocks.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use crate::capture::{CaptureConfig, CaptureInfo, CaptureStream, SAMPLE_RATE};
use crate::wav;

/// File blocks: 100 ms.
const BLOCK: usize = SAMPLE_RATE as usize / 10;
/// Silence appended to a file so endpointing can finish: 2.0 s.
const TAIL: usize = SAMPLE_RATE as usize * 2;

pub enum Read {
    Samples(Vec<f32>),
    /// Nothing arrived within the timeout.
    Timeout,
    /// The file is over (never for the microphone).
    End,
}

pub struct Source {
    kind: Kind,
    label: String,
}

enum Kind {
    Mic(CaptureStream),
    File(FileBlocks),
}

impl Source {
    /// `device`: `default`, an endpoint id, or part of an endpoint name (see `roger devices`). A
    /// chosen microphone that isn't connected opens the Windows default instead.
    pub fn microphone(device: &str) -> Result<Source> {
        let stream = CaptureStream::start(CaptureConfig::microphone(device))
            .with_context(|| format!("opening microphone {device:?}"))?;
        let info = stream.info();
        let label = match &info.fallback {
            Some(chosen) => format!("mic: {} instead of {chosen}, which isn't connected", info.device_name),
            None => format!("mic: {}", info.device_name),
        };
        Ok(Source {
            kind: Kind::Mic(stream),
            label,
        })
    }

    /// The microphone's stream details; `None` for a file.
    pub fn capture_info(&self) -> Option<&CaptureInfo> {
        match &self.kind {
            Kind::Mic(stream) => Some(stream.info()),
            Kind::File(_) => None,
        }
    }

    /// A 16 kHz mono 16-bit PCM WAV. With `realtime`, blocks arrive at the pace of the audio, as
    /// from a microphone; without it, as fast as they are read.
    pub fn file(path: &Path, realtime: bool) -> Result<Source> {
        let need = "need a 16 kHz mono 16-bit PCM WAV";
        let pcm = wav::read_pcm16(path).context(need)?;
        ensure!(
            pcm.sample_rate == SAMPLE_RATE && pcm.channels == 1,
            "{}: {} Hz, {} channel(s); {need}",
            path.display(),
            pcm.sample_rate,
            pcm.channels
        );
        let samples: Vec<f32> = pcm
            .samples
            .iter()
            .map(|&s| f32::from(s) / 32768.0)
            .collect();
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let label = format!(
            "file: {name} ({:.1} s)",
            samples.len() as f64 / f64::from(SAMPLE_RATE)
        );
        Ok(Source {
            kind: Kind::File(FileBlocks::new(samples, realtime)),
            label,
        })
    }

    /// `mic: Mic/Inst (Studio USB Mic)` or `file: wake.wav (12.3 s)`.
    pub fn describe(&self) -> String {
        self.label.clone()
    }

    /// The next block, `Timeout` if none arrived within `timeout`, `End` after a file's last
    /// block; an error if the microphone failed (unplugged, invalidated).
    pub fn read(&mut self, timeout: Duration) -> Result<Read> {
        match &mut self.kind {
            Kind::Mic(stream) => Ok(match stream.recv_timeout(timeout)? {
                Some(samples) => Read::Samples(samples),
                None => Read::Timeout,
            }),
            Kind::File(blocks) => Ok(blocks.read(timeout)),
        }
    }
}

/// A file's samples (plus the silent tail) handed out in 100 ms blocks.
struct FileBlocks {
    samples: Vec<f32>,
    pos: usize,
    realtime: bool,
    /// Set at the first read; every block is due at `start` plus the audio time up to its end,
    /// so the pace never drifts.
    start: Option<Instant>,
}

impl FileBlocks {
    fn new(mut samples: Vec<f32>, realtime: bool) -> Self {
        samples.resize(samples.len() + TAIL, 0.0);
        Self {
            samples,
            pos: 0,
            realtime,
            start: None,
        }
    }

    fn read(&mut self, timeout: Duration) -> Read {
        if self.pos >= self.samples.len() {
            return Read::End;
        }
        let end = (self.pos + BLOCK).min(self.samples.len());
        if self.realtime {
            let start = *self.start.get_or_insert_with(Instant::now);
            let wait = (start + audio_time(end)).saturating_duration_since(Instant::now());
            if wait > timeout {
                std::thread::sleep(timeout);
                return Read::Timeout;
            }
            std::thread::sleep(wait);
        }
        let block = self.samples[self.pos..end].to_vec();
        self.pos = end;
        Read::Samples(block)
    }
}

/// How long `samples` samples last at 16 kHz (62.5 µs each, exact).
fn audio_time(samples: usize) -> Duration {
    Duration::from_nanos(samples as u64 * 62_500)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lens(b: &mut FileBlocks) -> Vec<usize> {
        let mut out = Vec::new();
        loop {
            match b.read(Duration::ZERO) {
                Read::Samples(s) => out.push(s.len()),
                Read::Timeout => panic!("timeout without realtime"),
                Read::End => return out,
            }
        }
    }

    #[test]
    fn blocks_of_100_ms_with_a_2_s_silent_tail_then_end() {
        // 1.05 s of audio + 2 s of silence = 48 800 samples: 30 full blocks and one of 800.
        let mut b = FileBlocks::new(vec![0.5; 16_800], false);
        let l = lens(&mut b);
        assert_eq!(l.len(), 31);
        assert!(l[..30].iter().all(|&n| n == 1600));
        assert_eq!(l[30], 800);
        assert!(matches!(b.read(Duration::ZERO), Read::End));
        assert_eq!(b.samples[16_799], 0.5);
        assert!(b.samples[16_800..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn empty_file_is_just_the_tail() {
        let mut b = FileBlocks::new(Vec::new(), false);
        assert_eq!(lens(&mut b), vec![1600; 20]);
    }

    #[test]
    fn realtime_paces_to_the_wall_clock() {
        let mut b = FileBlocks::new(Vec::new(), true);
        // The first block is due 100 ms after the first read.
        assert!(matches!(b.read(Duration::ZERO), Read::Timeout));
        let t = Instant::now();
        assert!(matches!(b.read(Duration::from_secs(1)), Read::Samples(_)));
        assert!(matches!(b.read(Duration::from_secs(1)), Read::Samples(_)));
        // Two blocks are due at 100 and 200 ms after the start.
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(190), "{took:?}");
        assert!(took < Duration::from_millis(400), "{took:?}");
    }

    #[test]
    fn audio_time_is_exact() {
        assert_eq!(audio_time(1600), Duration::from_millis(100));
        assert_eq!(audio_time(16_000 * 3600), Duration::from_secs(3600));
    }

    #[test]
    fn file_needs_16k_mono() {
        let dir = std::env::temp_dir().join(format!("roger-test-source-{}", std::process::id()));
        let ok = dir.join("ok.wav");
        let slow = dir.join("8k.wav");
        wav::write_pcm16(&ok, 16_000, &[0.25; 8000]).unwrap();
        wav::write_pcm16(&slow, 8000, &[0.25; 8000]).unwrap();
        let mut s = Source::file(&ok, false).unwrap();
        assert_eq!(s.describe(), "file: ok.wav (0.5 s)");
        let want = f32::from(wav::f32_to_i16(0.25)) / 32768.0;
        match s.read(Duration::ZERO).unwrap() {
            Read::Samples(b) => assert_eq!(b, vec![want; 1600]),
            _ => panic!("expected samples"),
        }
        let err = format!("{:#}", Source::file(&slow, false).err().unwrap());
        assert!(err.contains("8000 Hz"), "{err}");
        assert!(Source::file(&dir.join("missing.wav"), false).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

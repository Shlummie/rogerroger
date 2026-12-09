//! 16-bit PCM mono WAV files: whole-file write (atomic), a streaming writer whose header is kept
//! valid while recording (so a killed recording is still readable), and a reader.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

const HEADER_LEN: u32 = 44;

pub fn f32_to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// The 44-byte header of a mono 16-bit PCM WAV with `data_bytes` of samples.
pub(crate) fn header(sample_rate: u32, data_bytes: u32) -> [u8; HEADER_LEN as usize] {
    let mut h = [0u8; HEADER_LEN as usize];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&(sample_rate * 2).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    path.with_file_name(name)
}

/// Writes a whole mono 16-bit PCM WAV atomically (temp file, then rename). If writing fails the
/// temp file is removed; if only the rename fails, the complete temp file is kept and the error
/// names it.
pub fn write_pcm16(path: &Path, sample_rate: u32, samples: &[f32]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = tmp_path(path);
    let written = (|| -> Result<()> {
        let mut w = BufWriter::new(
            File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?,
        );
        let data_bytes = u32::try_from(samples.len() * 2).context("WAV too long")?;
        w.write_all(&header(sample_rate, data_bytes))?;
        for s in samples {
            w.write_all(&f32_to_i16(*s).to_le_bytes())?;
        }
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        return written;
    }
    crate::util::rename_retrying(&tmp, path).with_context(|| {
        format!(
            "renaming to {}; the complete file is kept as {}",
            path.display(),
            tmp.display()
        )
    })
}

/// Streaming mono 16-bit PCM WAV writer. Call [`WavWriter::update_header`] now and then so the
/// file stays valid if the process is killed; [`WavWriter::finish`] writes the final header, and
/// dropping an unfinished writer (early return on an error) rewrites it too.
pub struct WavWriter {
    file: BufWriter<File>,
    sample_rate: u32,
    data_bytes: u32,
    path: PathBuf,
    finished: bool,
}

impl WavWriter {
    pub fn create(path: &Path, sample_rate: u32) -> Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut file = BufWriter::new(
            File::create(path).with_context(|| format!("creating {}", path.display()))?,
        );
        file.write_all(&header(sample_rate, 0))?;
        Ok(Self {
            file,
            sample_rate,
            data_bytes: 0,
            path: path.to_path_buf(),
            finished: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn samples_written(&self) -> u64 {
        u64::from(self.data_bytes / 2)
    }

    pub fn write_samples(&mut self, samples: &[f32]) -> Result<()> {
        let add = u32::try_from(samples.len() * 2).context("chunk too long")?;
        self.data_bytes = self.data_bytes.checked_add(add).context("WAV over 4 GB")?;
        for s in samples {
            self.file.write_all(&f32_to_i16(*s).to_le_bytes())?;
        }
        Ok(())
    }

    /// Flushes the samples and rewrites the header sizes.
    pub fn update_header(&mut self) -> Result<()> {
        self.file.flush()?;
        let f = self.file.get_mut();
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&header(self.sample_rate, self.data_bytes))?;
        f.seek(SeekFrom::End(0))?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<PathBuf> {
        self.update_header()?;
        self.file.get_ref().sync_all()?;
        self.finished = true;
        Ok(std::mem::take(&mut self.path))
    }
}

impl Drop for WavWriter {
    fn drop(&mut self) {
        if !self.finished {
            // Best effort: keep every sample written so far inside the header's data size.
            let _ = self.update_header();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pcm16 {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

/// Reads a 16-bit PCM WAV (any channel count; samples stay interleaved).
pub fn read_pcm16(path: &Path) -> Result<Pcm16> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .read_to_end(&mut bytes)?;
    parse_pcm16(&bytes).with_context(|| format!("reading {}", path.display()))
}

pub fn parse_pcm16(bytes: &[u8]) -> Result<Pcm16> {
    ensure!(
        bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "not a RIFF/WAVE file"
    );
    let mut pos = 12;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into()?) as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(len).min(bytes.len());
        let body = &bytes[body_start..body_end];
        match id {
            b"fmt " => {
                ensure!(body.len() >= 16, "short fmt chunk");
                let mut tag = u16::from_le_bytes([body[0], body[1]]);
                if tag == 0xFFFE {
                    // WAVE_FORMAT_EXTENSIBLE: the SubFormat GUID (offset 24) starts with the tag.
                    ensure!(body.len() >= 40, "short WAVE_FORMAT_EXTENSIBLE fmt chunk");
                    tag = u16::from_le_bytes([body[24], body[25]]);
                }
                fmt = Some((
                    tag,
                    u16::from_le_bytes([body[2], body[3]]),
                    u32::from_le_bytes(body[4..8].try_into()?),
                    u16::from_le_bytes([body[14], body[15]]),
                ));
            }
            b"data" => {
                let Some((tag, channels, sample_rate, bits)) = fmt else {
                    bail!("data chunk before fmt chunk");
                };
                ensure!(tag == 1, "not PCM (format tag {tag})");
                ensure!(bits == 16, "not 16-bit ({bits} bits)");
                ensure!(channels > 0, "0 channels");
                ensure!(sample_rate > 0, "sample rate 0");
                let samples = body
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c))
                    .collect();
                return Ok(Pcm16 {
                    sample_rate,
                    channels,
                    samples,
                });
            }
            _ => {}
        }
        pos = body_start + len + (len & 1);
    }
    bail!("no data chunk")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("roger-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn conversion_clamps_and_rounds() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), 32767);
        assert_eq!(f32_to_i16(-1.0), -32767);
        assert_eq!(f32_to_i16(2.5), 32767);
        assert_eq!(f32_to_i16(-3.0), -32767);
        assert_eq!(f32_to_i16(0.5), 16384);
    }

    #[test]
    fn whole_file_round_trip() {
        let dir = temp_dir("wav-rt");
        let path = dir.join("sub").join("a.wav");
        let samples: Vec<f32> = (0..1600)
            .map(|i| ((i as f32) / 1600.0) * 2.0 - 1.0)
            .collect();
        write_pcm16(&path, 16_000, &samples).unwrap();
        assert!(!tmp_path(&path).exists());
        let pcm = read_pcm16(&path).unwrap();
        assert_eq!(pcm.sample_rate, 16_000);
        assert_eq!(pcm.channels, 1);
        assert_eq!(pcm.samples.len(), samples.len());
        for (a, b) in samples.iter().zip(&pcm.samples) {
            assert_eq!(f32_to_i16(*a), *b);
        }
        assert_eq!(fs::metadata(&path).unwrap().len(), 44 + 3200);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streaming_writer_header_is_valid_mid_recording_and_at_the_end() {
        let dir = temp_dir("wav-stream");
        let path = dir.join("noise.wav");
        let mut w = WavWriter::create(&path, 16_000).unwrap();
        w.write_samples(&[0.25; 1000]).unwrap();
        w.update_header().unwrap();
        // Readable while still open, with the samples written so far.
        let mid = read_pcm16(&path).unwrap();
        assert_eq!(mid.samples.len(), 1000);
        w.write_samples(&[-0.25; 500]).unwrap();
        assert_eq!(w.samples_written(), 1500);
        let path = w.finish().unwrap();
        let end = read_pcm16(&path).unwrap();
        assert_eq!(end.samples.len(), 1500);
        assert_eq!(end.samples[0], f32_to_i16(0.25));
        assert_eq!(end.samples[1499], f32_to_i16(-0.25));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dropped_writer_keeps_samples_written_since_the_last_header_update() {
        let dir = temp_dir("wav-drop");
        let path = dir.join("early-exit.wav");
        {
            let mut w = WavWriter::create(&path, 16_000).unwrap();
            w.write_samples(&[0.25; 700]).unwrap();
            // Dropped without update_header or finish, as on an early `?` return.
        }
        assert_eq!(read_pcm16(&path).unwrap().samples.len(), 700);
        fs::remove_dir_all(dir).unwrap();
    }

    /// RIFF with a WAVE_FORMAT_EXTENSIBLE fmt (SubFormat tag `sub`), an odd-sized LIST chunk and
    /// 4 samples of stereo data.
    fn extensible(sub: u16, channels: u16) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&0xFFFEu16.to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&16_000u32.to_le_bytes());
        fmt.extend_from_slice(&64_000u32.to_le_bytes());
        fmt.extend_from_slice(&4u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        fmt.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        fmt.extend_from_slice(&16u16.to_le_bytes()); // valid bits
        fmt.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        fmt.extend_from_slice(&sub.to_le_bytes());
        fmt.extend_from_slice(&[0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
        let mut b = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        b.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        b.extend_from_slice(&fmt);
        b.extend_from_slice(b"LIST\x03\0\0\0abc\0");
        b.extend_from_slice(b"data\x08\0\0\0");
        for s in [1i16, -1, 2, -2] {
            b.extend_from_slice(&s.to_le_bytes());
        }
        let riff = (b.len() - 8) as u32;
        b[4..8].copy_from_slice(&riff.to_le_bytes());
        b
    }

    #[test]
    fn extensible_reads_pcm_and_rejects_other_subformats() {
        let pcm = parse_pcm16(&extensible(1, 2)).unwrap();
        assert_eq!(pcm.channels, 2);
        assert_eq!(pcm.samples, vec![1, -1, 2, -2]);
        assert!(parse_pcm16(&extensible(3, 2)).is_err());
        assert!(parse_pcm16(&extensible(1, 0)).is_err());
    }

    #[test]
    fn rejects_non_wav_and_float() {
        assert!(parse_pcm16(b"nope").is_err());
        let mut h = header(16_000, 0).to_vec();
        h[20] = 3; // IEEE float tag
        h[34] = 32;
        assert!(parse_pcm16(&h).is_err());
    }
}

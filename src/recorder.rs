//! Call recording to 16-bit, 16 kHz, two-channel WAV files: the left channel
//! is what we sent (microphone, silent while muted), the right channel is
//! what the far end sent. Files go to `$XDG_STATE_HOME/rphone/recordings`.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use anyhow::{Context, Result};

use crate::audio::{Reporter, Resampler};

/// Recording sample rate (the microphone's rate).
const RATE: u32 = 16_000;
const CHANNELS: u16 = 2;
/// If one side has this much audio queued while the other has none, the
/// other side is treated as silent (stalled or one-way media) and padded.
const MAX_SKEW: usize = (RATE as usize) * 3 / 10; // 300 ms
/// Rewrite the WAV header about once a second so a crash leaves a playable file.
const HEADER_EVERY: u64 = RATE as u64 * 4;

pub fn recordings_dir() -> Result<PathBuf> {
    Ok(crate::logfile::log_dir()?.join("recordings"))
}

/// `2026-12-04T23-45-00Z_+61291645159_telstra.wav`: an RFC 3339 UTC
/// timestamp with `-` in place of `:` (not allowed in filenames everywhere).
pub fn file_name(when: chrono::DateTime<chrono::Utc>, peer: &str, account: &str) -> String {
    format!(
        "{}_{}_{}.wav",
        when.format("%Y-%m-%dT%H-%M-%SZ"),
        sanitize(&peer_number(peer)),
        sanitize(account)
    )
}

/// The user part of a SIP URI or name-addr (`"Bob" <sip:+6140@host;x=y>` ->
/// `+6140`); anything else is returned trimmed.
pub fn peer_number(peer: &str) -> String {
    let s = peer.trim();
    let s = match (s.find('<'), s.rfind('>')) {
        (Some(a), Some(b)) if a < b => &s[a + 1..b],
        _ => s,
    };
    let s = s.split_once(':').filter(|(scheme, _)| scheme.eq_ignore_ascii_case("sip") || scheme.eq_ignore_ascii_case("sips") || scheme.eq_ignore_ascii_case("tel")).map_or(s, |(_, rest)| rest);
    let s = s.split('@').next().unwrap_or(s);
    let s = s.split(';').next().unwrap_or(s);
    if s.is_empty() { "unknown".into() } else { s.to_string() }
}

fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') { c } else { '-' })
        .collect();
    let out = out.trim_matches(['-', '.']).to_string();
    if out.is_empty() { "unknown".into() } else { out }
}

enum Chunk {
    /// 16 kHz mono microphone samples.
    Local(Vec<i16>),
    /// Far-end samples at their negotiated rate, interleaved if `channels > 1`.
    Remote { samples: Vec<i16>, rate: u32, channels: u8 },
}

/// Handle used by the audio tasks. Cloneable; the file is finalised once the
/// last clone is dropped.
#[derive(Clone)]
pub struct Recorder {
    tx: mpsc::Sender<Chunk>,
}

impl Recorder {
    pub fn start(path: &Path, report: Reporter) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let file = File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
        let mut wav = Wav::new(BufWriter::new(file))?;
        let (tx, rx) = mpsc::channel::<Chunk>();
        let shown = path.display().to_string();
        std::thread::Builder::new().name("rphone-recorder".into()).spawn(move || {
            let mut mixer = Mixer::default();
            let result = (|| -> std::io::Result<()> {
                for chunk in rx {
                    mixer.push(chunk);
                    mixer.drain(&mut wav, false)?;
                }
                mixer.drain(&mut wav, true)?;
                wav.finish()
            })();
            if let Err(e) = result {
                report(format!("recording {shown}: {e}"));
            }
        })?;
        Ok(Self { tx })
    }

    pub fn local(&self, samples: &[i16]) {
        let _ = self.tx.send(Chunk::Local(samples.to_vec()));
    }

    pub fn remote(&self, samples: &[i16], rate: u32, channels: u8) {
        let _ = self.tx.send(Chunk::Remote { samples: samples.to_vec(), rate, channels });
    }
}

/// Lines the two directions up: each arrives in real time at roughly 20 ms
/// a frame, so pairing samples in arrival order keeps them in step; a side
/// that stops sending is filled with silence.
#[derive(Default)]
struct Mixer {
    local: VecDeque<i16>,
    remote: VecDeque<i16>,
    resampler: Option<(u32, Resampler)>,
}

impl Mixer {
    fn push(&mut self, chunk: Chunk) {
        match chunk {
            Chunk::Local(s) => self.local.extend(s),
            Chunk::Remote { samples, rate, channels } => {
                let channels = usize::from(channels.max(1));
                let mono: Vec<i16> = if channels == 1 {
                    samples
                } else {
                    samples
                        .chunks(channels)
                        .map(|c| (c.iter().map(|&s| i32::from(s)).sum::<i32>() / c.len() as i32) as i16)
                        .collect()
                };
                let rate = if rate == 0 { RATE } else { rate };
                if self.resampler.as_ref().is_none_or(|(r, _)| *r != rate) {
                    self.resampler = Some((rate, Resampler::new(rate, RATE)));
                }
                let (_, resampler) = self.resampler.as_mut().expect("set above");
                self.remote.extend(resampler.process(&mono));
            }
        }
    }

    /// Write every sample pair available; pad a side that has fallen silent
    /// (or everything, at the end of the call).
    fn drain<W: Write + Seek>(&mut self, wav: &mut Wav<W>, all: bool) -> std::io::Result<()> {
        let (l, r) = (self.local.len(), self.remote.len());
        let n = if all || (r == 0 && l > MAX_SKEW) || (l == 0 && r > MAX_SKEW) {
            l.max(r)
        } else {
            l.min(r)
        };
        for _ in 0..n {
            let a = self.local.pop_front().unwrap_or(0);
            let b = self.remote.pop_front().unwrap_or(0);
            wav.frame(a, b)?;
        }
        Ok(())
    }
}

struct Wav<W: Write + Seek> {
    out: W,
    data_bytes: u64,
    since_header: u64,
}

impl<W: Write + Seek> Wav<W> {
    fn new(mut out: W) -> std::io::Result<Self> {
        out.write_all(&header(0))?;
        Ok(Self { out, data_bytes: 0, since_header: 0 })
    }

    fn frame(&mut self, left: i16, right: i16) -> std::io::Result<()> {
        self.out.write_all(&left.to_le_bytes())?;
        self.out.write_all(&right.to_le_bytes())?;
        self.data_bytes += 4;
        self.since_header += 4;
        if self.since_header >= HEADER_EVERY {
            self.since_header = 0;
            self.patch_header()?;
        }
        Ok(())
    }

    fn patch_header(&mut self) -> std::io::Result<()> {
        let data = u32::try_from(self.data_bytes).unwrap_or(u32::MAX - 36);
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&header(data))?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()
    }

    fn finish(&mut self) -> std::io::Result<()> {
        self.patch_header()
    }
}

fn header(data_bytes: u32) -> [u8; 44] {
    let block_align = CHANNELS * 2;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    h[24..28].copy_from_slice(&RATE.to_le_bytes());
    h[28..32].copy_from_slice(&(RATE * u32::from(block_align)).to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frames(wav: &Wav<Cursor<Vec<u8>>>) -> Vec<(i16, i16)> {
        wav.out.get_ref()[44..]
            .chunks_exact(4)
            .map(|c| (i16::from_le_bytes([c[0], c[1]]), i16::from_le_bytes([c[2], c[3]])))
            .collect()
    }

    #[test]
    fn names_start_with_timestamp_then_number_then_trunk() {
        use chrono::TimeZone;
        let t = chrono::Utc.with_ymd_and_hms(2026, 12, 4, 23, 45, 0).unwrap();
        assert_eq!(file_name(t, "+61291645159", "telstra"), "2026-12-04T23-45-00Z_+61291645159_telstra.wav");
        assert_eq!(
            file_name(t, "\"Bob\" <sip:+61473431564@192.148.164.7;user=phone>", "my trunk/2"),
            "2026-12-04T23-45-00Z_+61473431564_my-trunk-2.wav"
        );
        assert_eq!(peer_number("sips:1001@pbx"), "1001");
        assert_eq!(peer_number(""), "unknown");
    }

    #[test]
    fn mixes_local_left_and_resampled_remote_right() {
        let mut wav = Wav::new(Cursor::new(Vec::new())).unwrap();
        let mut m = Mixer::default();
        m.push(Chunk::Local(vec![1000; 320]));
        m.drain(&mut wav, false).unwrap();
        assert!(frames(&wav).is_empty(), "waits for the far end");
        m.push(Chunk::Remote { samples: vec![-500; 160], rate: 8000, channels: 1 });
        m.drain(&mut wav, false).unwrap();
        let f = frames(&wav);
        assert_eq!(f.len(), 320, "8 kHz far end is upsampled to 16 kHz");
        assert!(f.iter().all(|&(l, _)| l == 1000));
        assert_eq!(f[100].1, -500);
        wav.finish().unwrap();
        let bytes = wav.out.into_inner();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 320 * 4);
    }

    #[test]
    fn silent_far_end_is_padded() {
        let mut wav = Wav::new(Cursor::new(Vec::new())).unwrap();
        let mut m = Mixer::default();
        for _ in 0..20 {
            m.push(Chunk::Local(vec![7; 320])); // 400 ms with nothing back
            m.drain(&mut wav, false).unwrap();
        }
        let f = frames(&wav);
        assert!(f.len() > MAX_SKEW, "local audio is written once the far end has been silent 300 ms");
        assert!(f.iter().all(|&(l, r)| l == 7 && r == 0));
        m.push(Chunk::Local(vec![7; 100]));
        m.drain(&mut wav, true).unwrap();
        assert_eq!(frames(&wav).len(), 20 * 320 + 100, "nothing lost at hang-up");
    }
}

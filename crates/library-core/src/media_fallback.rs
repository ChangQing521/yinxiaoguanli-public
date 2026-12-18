//! Compatibility decoding for containers/codecs unsupported by Symphonia.
//! PCM is streamed through bounded pipes; original files are never rewritten.
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, OnceLock},
    time::{Duration, Instant},
};

use crate::{
    audio::{ParsedWaveform, NO_AUDIO_TRACK},
    waveform_cache::{resample_envelope, WaveformEnvelope},
};

pub const UNAVAILABLE: &str = "未找到 FFmpeg 兼容解码器";
pub fn available() -> bool {
    tools().is_ok()
}
static TOOLS: OnceLock<Option<(PathBuf, PathBuf)>> = OnceLock::new();

fn tools() -> Result<&'static (PathBuf, PathBuf), String> {
    TOOLS
        .get_or_init(|| {
            // Prefer a pair deployed alongside the application, then the user's PATH.
            let mut directories = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .into_iter()
                .collect::<Vec<_>>();
            if let Some(path) = std::env::var_os("PATH") {
                directories.extend(std::env::split_paths(&path));
            }
            directories.into_iter().find_map(|directory| {
                let extension = if cfg!(windows) { ".exe" } else { "" };
                let ffmpeg = directory.join(format!("ffmpeg{extension}"));
                let ffprobe = directory.join(format!("ffprobe{extension}"));
                (ffmpeg.is_file() && ffprobe.is_file()).then_some((ffmpeg, ffprobe))
            })
        })
        .as_ref()
        .ok_or_else(|| UNAVAILABLE.into())
}

fn command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    command
}

/// Drain both pipes concurrently, retaining only a small diagnostic tail.
/// Cancellation kills and reaps the child even if its output pipe is stalled.
fn stream(
    command: &mut Command,
    cancelled: &impl Fn() -> bool,
    timeout: Duration,
    mut consume: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    if cancelled() {
        return Err(crate::foreground::CANCELLED.into());
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动兼容音频解码器：{error}"))?;
    let mut stdout = child.stdout.take().ok_or("无法读取兼容解码输出")?;
    let mut stderr = child.stderr.take().ok_or("无法读取兼容解码诊断")?;
    let (sender, receiver) = mpsc::sync_channel::<Result<Vec<u8>, String>>(2);
    let reader = std::thread::spawn(move || loop {
        let mut buffer = vec![0; 64 * 1024];
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) => {
                buffer.truncate(length);
                if sender.send(Ok(buffer)).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = sender.send(Err(format!("读取兼容解码输出失败：{error}")));
                break;
            }
        }
    });
    let diagnostics = std::thread::spawn(move || {
        let mut tail = Vec::new();
        let mut buffer = [0; 8192];
        while let Ok(length) = stderr.read(&mut buffer) {
            if length == 0 {
                break;
            }
            tail.extend_from_slice(&buffer[..length]);
            if tail.len() > 16 * 1024 {
                tail.drain(..tail.len() - 16 * 1024);
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    });
    let mut active_elapsed = Duration::ZERO;
    let mut last_tick = Instant::now();
    let result = loop {
        active_elapsed += last_tick.elapsed();
        if cancelled() {
            break Err(crate::foreground::CANCELLED.into());
        }
        // A background cancellation callback can wait while foreground work
        // has priority. Such waits must not consume the decoder's timeout.
        last_tick = Instant::now();
        if active_elapsed > timeout {
            break Err("兼容音频解码超时，请检查源文件是否损坏或源盘是否可用".into());
        }
        match receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(buffer)) => {
                if let Err(error) = consume(&buffer) {
                    break Err(error);
                }
            }
            Ok(Err(error)) => break Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(()),
        }
    };
    if result.is_err() {
        let _ = child.kill();
    }
    drop(receiver);
    let status = child
        .wait()
        .map_err(|error| format!("等待兼容解码器失败：{error}"));
    let _ = reader.join();
    let diagnostic = diagnostics.join().unwrap_or_default();
    result?;
    if !status?.success() {
        let message = diagnostic
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("没有可解码的音频帧");
        return Err(format!(
            "音频文件损坏或格式无法解码：{}",
            message
                .replace(r"\\?\UNC\", r"\\")
                .replace(r"\\?\", "")
                .chars()
                .take(250)
                .collect::<String>()
        ));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct Probe {
    streams: Vec<AudioStream>,
}
#[derive(serde::Deserialize)]
struct AudioStream {
    sample_rate: Option<String>,
    channels: Option<u16>,
    duration: Option<String>,
}

fn probe(path: &Path, cancelled: &impl Fn() -> bool) -> Result<(u32, u16, f64), String> {
    let (_, ffprobe) = tools()?;
    let mut process = command(ffprobe);
    process
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=sample_rate,channels,duration",
            "-of",
            "json",
        ])
        .arg(path);
    let mut bytes = Vec::new();
    stream(&mut process, cancelled, Duration::from_secs(20), |chunk| {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err("音频容器的元数据过大".into());
        }
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    let metadata: Probe =
        serde_json::from_slice(&bytes).map_err(|error| format!("读取兼容音频信息失败：{error}"))?;
    let stream = metadata.streams.first().ok_or(NO_AUDIO_TRACK)?;
    let rate = stream
        .sample_rate
        .as_ref()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|rate| *rate > 0);
    let channels = stream
        .channels
        .filter(|channels| *channels > 0 && *channels <= 64);
    let (Some(rate), Some(channels)) = (rate, channels) else {
        return Err("音频文件损坏：无法读取有效的采样率或声道信息，请重新获取原始音频".into());
    };
    let seconds = stream
        .duration
        .as_ref()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    Ok((rate, channels, seconds))
}

struct Envelope {
    channels: usize,
    bucket_frames: u64,
    samples: u64,
    min: Vec<f32>,
    max: Vec<f32>,
    pending: Vec<u8>,
}
impl Envelope {
    fn consume(&mut self, chunk: &[u8]) -> Result<(), String> {
        self.pending.extend_from_slice(chunk);
        let length = self.pending.len() / 4 * 4;
        let mut offset = 0;
        while offset < length {
            let mut bucket = self.samples / (self.channels as u64 * self.bucket_frames);
            if bucket >= 65536 {
                // Bound memory for streams whose header duration is absent/wrong.
                for index in 0..self.min.len().div_ceil(2) {
                    let other = (index * 2 + 1).min(self.min.len() - 1);
                    self.min[index] = self.min[index * 2].min(self.min[other]);
                    self.max[index] = self.max[index * 2].max(self.max[other]);
                }
                self.min.truncate(self.min.len().div_ceil(2));
                self.max.truncate(self.max.len().div_ceil(2));
                self.bucket_frames *= 2;
                bucket /= 2;
            }
            let bucket = bucket as usize;
            if bucket == self.min.len() {
                self.min.push(1.0);
                self.max.push(-1.0);
            }
            let boundary = (bucket as u64 + 1) * self.bucket_frames * self.channels as u64;
            let count = (boundary - self.samples).min(((length - offset) / 4) as u64) as usize;
            let end = offset + count * 4;
            let (mut low, mut high) = (self.min[bucket], self.max[bucket]);
            for bytes in self.pending[offset..end].chunks_exact(4) {
                let sample = f32::from_le_bytes(bytes.try_into().unwrap());
                if !sample.is_finite() {
                    return Err("音频文件损坏：解码得到无效采样值".into());
                }
                let sample = sample.clamp(-1.0, 1.0);
                low = low.min(sample);
                high = high.max(sample);
            }
            self.min[bucket] = low;
            self.max[bucket] = high;
            self.samples += count as u64;
            offset = end;
        }
        self.pending.drain(..length);
        Ok(())
    }
}

pub fn waveform(
    path: &Path,
    requested_points: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<ParsedWaveform, String> {
    let (ffmpeg, _) = tools()?;
    let (rate, channels, seconds) = probe(path, cancelled)?;
    let points = requested_points.clamp(128, 4096);
    let mut envelope = Envelope {
        channels: usize::from(channels),
        bucket_frames: ((seconds * f64::from(rate) / (points * 8) as f64) as u64).clamp(1, 4096),
        samples: 0,
        min: Vec::new(),
        max: Vec::new(),
        pending: Vec::new(),
    };
    let mut process = command(ffmpeg);
    process
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-nostdin",
            "-xerror",
            "-threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]);
    stream(
        &mut process,
        cancelled,
        Duration::from_secs(15 * 60),
        |chunk| envelope.consume(chunk),
    )?;
    if envelope.samples == 0
        || !envelope.pending.is_empty()
        || envelope.samples % u64::from(channels) != 0
    {
        return Err("音频没有完整可解码的采样帧，请重新获取原始音频".into());
    }
    let frames = envelope.samples / u64::from(channels);
    let signed = resample_envelope(
        &WaveformEnvelope {
            min: envelope.min,
            max: envelope.max,
        },
        points,
    );
    Ok(ParsedWaveform {
        seconds: frames as f64 / f64::from(rate),
        sample_rate: Some(rate),
        channels: Some(channels),
        min: signed.min,
        max: signed.max,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_stream_retains_polarities_transients_and_partial_reads() {
        let mut envelope = Envelope {
            channels: 2,
            bucket_frames: 1,
            samples: 0,
            min: Vec::new(),
            max: Vec::new(),
            pending: Vec::new(),
        };
        let pcm = [0.0f32, 0.75, -0.9, 0.2]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        for chunk in pcm.chunks(3) {
            envelope.consume(chunk).unwrap();
        }
        assert_eq!(envelope.min, vec![0.0, -0.9]);
        assert_eq!(envelope.max, vec![0.75, 0.2]);
        assert!(envelope.pending.is_empty());
    }

    #[test]
    fn cancellation_does_not_spawn_a_child() {
        let mut process = Command::new("nonexistent-decoder");
        assert_eq!(
            stream(&mut process, &|| true, Duration::from_secs(1), |_| Ok(())).unwrap_err(),
            crate::foreground::CANCELLED
        );
    }

    #[test]
    fn compatibility_decodes_wma_and_rejects_video_only_mp4() {
        let Ok((ffmpeg, _)) = tools() else {
            return;
        };
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("sound-library-compatibility-{suffix}"));
        std::fs::create_dir_all(&root).unwrap();
        let wma = root.join("兼容音频.wma");
        let mut encode = command(ffmpeg);
        encode
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.3",
                "-c:a",
                "wmav2",
            ])
            .arg(&wma);
        stream(&mut encode, &|| false, Duration::from_secs(10), |_| Ok(())).unwrap();
        let parsed = crate::audio::parse_audio_waveform(&wma, 512).unwrap();
        assert_eq!(parsed.sample_rate, Some(44100));
        assert!(parsed.seconds > 0.2 && parsed.seconds < 0.4);
        assert!(parsed.min.iter().any(|sample| *sample < -0.05));
        assert!(parsed.max.iter().any(|sample| *sample > 0.05));
        let video = root.join("只有画面.mp4");
        let mut encode = command(ffmpeg);
        encode
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=16x16:duration=0.2",
                "-an",
                "-c:v",
                "mpeg4",
            ])
            .arg(&video);
        stream(&mut encode, &|| false, Duration::from_secs(10), |_| Ok(())).unwrap();
        assert_eq!(
            crate::audio::parse_audio_waveform(&video, 512).unwrap_err(),
            NO_AUDIO_TRACK
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn running_decoder_can_be_cancelled_when_its_stdout_is_silent() {
        let Ok((ffmpeg, _)) = tools() else {
            return;
        };
        let mut process = command(ffmpeg);
        process.args([
            "-v",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-f",
            "null",
            "-",
        ]);
        let started = Instant::now();
        assert_eq!(
            stream(
                &mut process,
                &|| started.elapsed() > Duration::from_millis(150),
                Duration::from_secs(10),
                |_| Ok(())
            )
            .unwrap_err(),
            crate::foreground::CANCELLED
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}

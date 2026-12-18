use std::{fs::File, io::Read, path::Path};

use symphonia::{
    core::{
        audio::{AudioBufferRef, SampleBuffer},
        codecs::DecoderOptions,
        errors::Error as SymphoniaError,
        formats::{FormatOptions, SeekMode, SeekTo},
        io::MediaSourceStream,
        meta::MetadataOptions,
        probe::Hint,
    },
    default::{get_codecs, get_probe},
};

const WAVEFORM_POINTS: usize = 96;
const CACHE_WAVEFORM_POINTS: usize = 16;
const LONG_CACHE_WAVEFORM_POINTS: usize = CACHE_WAVEFORM_POINTS / 2;
const LONG_CACHE_SECONDS: f64 = 120.0;

pub const NO_AUDIO_TRACK: &str = "文件只有视频或图片，没有音轨，已从音频索引排除";
pub const HTML_DOCUMENT: &str = "文件实际为网页内容，不是音频，已从音频索引排除";

pub fn is_non_audio_error(error: &str) -> bool {
    matches!(error, NO_AUDIO_TRACK | HTML_DOCUMENT)
}

pub(crate) fn check_audio_source(path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|error| format!("无法读取音频文件：{error}"))?;
    let mut prefix = [0u8; 512];
    let length = file
        .read(&mut prefix)
        .map_err(|error| format!("无法读取音频文件：{error}"))?;
    if length == 0 {
        return Err("音频文件为空（0 字节），请重新获取原始音频".into());
    }
    let text = String::from_utf8_lossy(&prefix[..length]);
    let text = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if text.starts_with("<!doctype html") || text.starts_with("<html") {
        return Err(HTML_DOCUMENT.into());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ParsedAudio {
    pub seconds: f64,
    pub duration: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub waveform: Vec<f64>,
}

#[derive(Debug, Clone)]
pub struct ParsedWaveform {
    pub seconds: f64,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub min: Vec<f32>,
    pub max: Vec<f32>,
}

/// Decode the complete audio stream once and retain a signed min/max envelope.
/// The cache layer quantizes this envelope to i16 pairs, so short transients are
/// preserved without storing decoded PCM data.
pub fn parse_audio_waveform(
    path: &Path,
    requested_points: usize,
) -> Result<ParsedWaveform, String> {
    parse_audio_waveform_cancellable(path, requested_points, || false)
}

pub fn parse_audio_waveform_cancellable(
    path: &Path,
    requested_points: usize,
    cancelled: impl Fn() -> bool,
) -> Result<ParsedWaveform, String> {
    if cancelled() {
        return Err(crate::foreground::CANCELLED.into());
    }
    if needs_compatibility_decoder(path) && crate::media_fallback::available() {
        check_audio_source(path)?;
        return crate::media_fallback::waveform(path, requested_points, &cancelled);
    }
    match parse_symphonia_waveform(path, requested_points, &cancelled) {
        Ok(parsed) => Ok(parsed),
        Err(error)
            if error == crate::foreground::CANCELLED || error.starts_with("无法读取音频文件") =>
        {
            Err(error)
        }
        Err(error) => {
            check_audio_source(path)?;
            crate::media_fallback::waveform(path, requested_points, &cancelled).map_err(
                |fallback| {
                    if fallback == crate::media_fallback::UNAVAILABLE {
                        error
                    } else {
                        fallback
                    }
                },
            )
        }
    }
}

fn parse_symphonia_waveform(
    path: &Path,
    requested_points: usize,
    cancelled: impl Fn() -> bool,
) -> Result<ParsedWaveform, String> {
    if cancelled() {
        return Err(crate::foreground::CANCELLED.into());
    }
    let target_points = requested_points.clamp(128, 4096);
    let file = File::open(path).map_err(|error| format!("无法读取音频文件：{error}"))?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(&extension.to_ascii_lowercase());
    }

    let media_source = MediaSourceStream::new(Box::new(file), Default::default());
    let probed = get_probe()
        .format(
            &hint,
            media_source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|error| format!("无法识别音频容器：{error}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|track| {
            track.codec_params.channels.is_some() || track.codec_params.sample_rate.is_some()
        })
        .ok_or_else(|| NO_AUDIO_TRACK.to_string())?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let declared_frames = codec_params.n_frames.filter(|frames| *frames > 0);
    let mut sample_rate = codec_params.sample_rate;
    let mut channels = codec_params
        .channels
        .map(|channels| channels.count() as u16);
    let mut decoder = get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|error| format!("无法创建音频解码器：{error}"))?;

    let mut min = vec![1.0f32; target_points];
    let mut max = vec![-1.0f32; target_points];
    let mut fallback = Vec::<(f32, f32)>::new();
    let fallback_bucket_frames = 2048usize;
    let mut decoded_frames = 0usize;
    let mut decode_errors = 0u64;
    let mut sample_buffer = None::<SampleBuffer<f32>>;
    let mut buffer_capacity = 0usize;
    let mut buffer_channels = 0usize;

    loop {
        if cancelled() {
            return Err(crate::foreground::CANCELLED.into());
        }
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::DecodeError(_)) => {
                decode_errors = decode_errors.saturating_add(1);
                continue;
            }
            Err(error) => return Err(format!("读取音频数据失败：{error}")),
        };
        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => {
                decode_errors = decode_errors.saturating_add(1);
                continue;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(error) => return Err(format!("解码音频数据失败：{error}")),
        };
        let spec = *decoded.spec();
        let channel_count = spec.channels.count().max(1);
        sample_rate = sample_rate.or(Some(spec.rate));
        channels.get_or_insert(channel_count as u16);
        if sample_buffer.is_none()
            || decoded.capacity() > buffer_capacity
            || channel_count != buffer_channels
        {
            buffer_capacity = decoded.capacity();
            buffer_channels = channel_count;
            sample_buffer = Some(SampleBuffer::<f32>::new(buffer_capacity as u64, spec));
        }
        let buffer = sample_buffer.as_mut().expect("sample buffer initialized");
        buffer.copy_interleaved_ref(decoded);
        let samples = buffer.samples();
        let packet_frames = samples.len() / channel_count;

        // Reduce contiguous frames belonging to one envelope bucket together.
        // This visits every sample once, while moving bucket division out of
        // the per-frame loop and reusing the packet conversion buffer.
        let mut frame = 0usize;
        while frame < packet_frames {
            let global_frame = decoded_frames as u64;
            let (bucket, boundary) = if let Some(total_frames) = declared_frames {
                let bucket = ((u128::from(global_frame) * target_points as u128)
                    / u128::from(total_frames))
                .min((target_points - 1) as u128) as usize;
                let boundary = if bucket == target_points - 1 {
                    u64::MAX
                } else {
                    (((bucket + 1) as u128 * u128::from(total_frames))
                        .div_ceil(target_points as u128)) as u64
                };
                (bucket, boundary)
            } else {
                let bucket = decoded_frames / fallback_bucket_frames;
                (bucket, ((bucket + 1) * fallback_bucket_frames) as u64)
            };
            let span = boundary
                .saturating_sub(global_frame)
                .max(1)
                .min((packet_frames - frame) as u64) as usize;
            let mut frame_min = 1.0f32;
            let mut frame_max = -1.0f32;
            for sample in &samples[frame * channel_count..(frame + span) * channel_count] {
                let sample = sample.clamp(-1.0, 1.0);
                frame_min = frame_min.min(sample);
                frame_max = frame_max.max(sample);
            }
            if declared_frames.is_some() {
                min[bucket] = min[bucket].min(frame_min);
                max[bucket] = max[bucket].max(frame_max);
            } else {
                if bucket >= fallback.len() {
                    fallback.push((frame_min, frame_max));
                } else {
                    fallback[bucket].0 = fallback[bucket].0.min(frame_min);
                    fallback[bucket].1 = fallback[bucket].1.max(frame_max);
                }
            }
            frame += span;
            decoded_frames += span;
        }
    }

    if decoded_frames == 0 {
        return Err(if decode_errors > 0 {
            format!("音频没有成功解码的帧（跳过 {decode_errors} 个损坏数据包）")
        } else {
            "音频没有可解码的音频帧".to_string()
        });
    }

    if declared_frames.is_none() {
        let mut fallback_min = Vec::with_capacity(fallback.len());
        let mut fallback_max = Vec::with_capacity(fallback.len());
        for (low, high) in fallback {
            fallback_min.push(low);
            fallback_max.push(high);
        }
        let fallback_envelope = crate::waveform_cache::WaveformEnvelope {
            min: fallback_min,
            max: fallback_max,
        };
        let resampled = crate::waveform_cache::resample_envelope(&fallback_envelope, target_points);
        min = resampled.min;
        max = resampled.max;
    }

    for index in 0..target_points {
        if min[index] > max[index] {
            min[index] = 0.0;
            max[index] = 0.0;
        }
    }
    let frame_count = declared_frames.unwrap_or(decoded_frames as u64);
    let seconds = sample_rate
        .filter(|rate| *rate > 0)
        .map(|rate| frame_count as f64 / f64::from(rate))
        .unwrap_or(0.0);
    Ok(ParsedWaveform {
        seconds,
        sample_rate,
        channels,
        min,
        max,
    })
}

/// Probe the container and decode one packet without generating a waveform.
/// This is used by the full-library audit so a failed header/codec is classified
/// quickly without spending the cost of a complete waveform decode.
#[cfg(test)]
pub fn probe_audio_file(path: &Path) -> Result<(), String> {
    let file = File::open(path).map_err(|error| format!("无法读取音频文件：{error}"))?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(&extension.to_ascii_lowercase());
    }

    let media_source = MediaSourceStream::new(Box::new(file), Default::default());
    let probed = get_probe()
        .format(
            &hint,
            media_source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|error| format!("无法识别音频容器：{error}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|track| {
            track.codec_params.channels.is_some() || track.codec_params.sample_rate.is_some()
        })
        .or_else(|| format.default_track())
        .ok_or_else(|| "音频文件没有可用的音轨".to_string())?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let mut decoder = get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|error| format!("无法创建音频解码器：{error}"))?;
    let mut decode_errors = 0u64;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::DecodeError(_)) => {
                decode_errors = decode_errors.saturating_add(1);
                continue;
            }
            Err(error) => return Err(format!("读取音频数据失败：{error}")),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(_) => return Ok(()),
            Err(SymphoniaError::DecodeError(_)) => {
                decode_errors = decode_errors.saturating_add(1);
            }
            Err(SymphoniaError::ResetRequired) => decoder.reset(),
            Err(error) => return Err(format!("解码音频数据失败：{error}")),
        }
    }

    if decode_errors > 0 {
        Err(format!(
            "音频没有成功解码的首个数据包（跳过 {decode_errors} 个损坏数据包）"
        ))
    } else {
        Err("音频没有可解码的音频帧".to_string())
    }
}

/// Parse metadata with a bounded number of coarse seeks. This is used by the
/// background cache pass so a long music file does not require decoding every
/// frame just to draw a small preview. Interactive metadata loading continues
/// to use `parse_audio_file` for a full waveform pass.
pub fn parse_audio_file_for_cache(path: &Path) -> Result<ParsedAudio, String> {
    if needs_compatibility_decoder(path) && crate::media_fallback::available() {
        check_audio_source(path)?;
        return fallback_audio(path);
    }
    match parse_symphonia_file_for_cache(path) {
        Ok(parsed) => Ok(parsed),
        Err(error) if error.starts_with("无法读取音频文件") => Err(error),
        Err(error) => {
            check_audio_source(path)?;
            fallback_audio(path).map_err(|fallback| {
                if fallback == crate::media_fallback::UNAVAILABLE {
                    error
                } else {
                    fallback
                }
            })
        }
    }
}

fn fallback_audio(path: &Path) -> Result<ParsedAudio, String> {
    let parsed = crate::media_fallback::waveform(path, WAVEFORM_POINTS, &|| false)?;
    let peaks = parsed
        .min
        .iter()
        .zip(&parsed.max)
        .map(|(low, high)| f64::from(low.abs().max(high.abs())))
        .collect::<Vec<_>>();
    Ok(ParsedAudio {
        seconds: parsed.seconds,
        duration: format_duration(parsed.seconds),
        sample_rate: parsed.sample_rate,
        channels: parsed.channels,
        waveform: resample_peaks(&peaks, WAVEFORM_POINTS),
    })
}

fn needs_compatibility_decoder(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("wma") || extension.eq_ignore_ascii_case("ape")
        })
}

fn parse_symphonia_file_for_cache(path: &Path) -> Result<ParsedAudio, String> {
    let file = File::open(path).map_err(|error| format!("无法读取音频文件：{error}"))?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(&extension.to_ascii_lowercase());
    }

    let media_source = MediaSourceStream::new(Box::new(file), Default::default());
    let probed = get_probe()
        .format(
            &hint,
            media_source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|error| format!("无法识别音频容器：{error}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|track| {
            track.codec_params.channels.is_some() || track.codec_params.sample_rate.is_some()
        })
        .ok_or_else(|| NO_AUDIO_TRACK.to_string())?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let Some(total_frames) = codec_params.n_frames.filter(|frames| *frames > 0) else {
        return parse_symphonia_file(path);
    };
    let Some(rate) = codec_params.sample_rate.filter(|rate| *rate > 0) else {
        return parse_symphonia_file(path);
    };
    let mut sample_rate = Some(rate);
    let mut channels = codec_params
        .channels
        .map(|channels| channels.count() as u16);
    let mut decoder = get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|error| format!("无法创建音频解码器：{error}"))?;
    let sample_points = if total_frames as f64 / f64::from(rate) >= LONG_CACHE_SECONDS {
        LONG_CACHE_WAVEFORM_POINTS
    } else {
        CACHE_WAVEFORM_POINTS
    };
    let mut sampled_waveform = vec![0.0; sample_points];
    let mut decoded_points = 0usize;

    for bucket in 0..sample_points {
        let timestamp =
            ((u128::from(total_frames) * bucket as u128) / sample_points as u128) as u64;
        if format
            .seek(
                SeekMode::Coarse,
                SeekTo::TimeStamp {
                    ts: timestamp,
                    track_id,
                },
            )
            .is_err()
        {
            return parse_symphonia_file(path);
        }
        decoder.reset();

        let mut point_peak = None;
        for _ in 0..8 {
            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(error))
                    if error.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break
                }
                Err(SymphoniaError::ResetRequired) => {
                    decoder.reset();
                    continue;
                }
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(_) => break,
            };
            if packet.track_id() != track_id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    sample_rate = sample_rate.or(Some(spec.rate));
                    channels.get_or_insert(spec.channels.count().max(1) as u16);
                    point_peak = Some(peak_for_decoded(decoded));
                    break;
                }
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(SymphoniaError::ResetRequired) => decoder.reset(),
                Err(_) => break,
            }
        }
        if let Some(peak) = point_peak {
            sampled_waveform[bucket] = peak;
            decoded_points += 1;
        }
    }

    if decoded_points < sample_points / 2 {
        return parse_symphonia_file(path);
    }
    let seconds = total_frames as f64 / f64::from(rate);
    Ok(ParsedAudio {
        seconds,
        duration: format_duration(seconds),
        sample_rate,
        channels,
        waveform: normalize_waveform(resample_peaks(&sampled_waveform, WAVEFORM_POINTS)),
    })
}

fn peak_for_decoded(decoded: AudioBufferRef<'_>) -> f64 {
    let spec = *decoded.spec();
    let channel_count = spec.channels.count().max(1);
    let mut sample_buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
    sample_buffer.copy_interleaved_ref(decoded);
    sample_buffer
        .samples()
        .chunks(channel_count)
        .map(|samples| {
            samples
                .iter()
                .map(|sample| f64::from(sample.abs()))
                .fold(0.0, f64::max)
        })
        .fold(0.0, f64::max)
        .min(1.0)
}

pub fn parse_audio_file(path: &Path) -> Result<ParsedAudio, String> {
    if needs_compatibility_decoder(path) && crate::media_fallback::available() {
        check_audio_source(path)?;
        return fallback_audio(path);
    }
    match parse_symphonia_file(path) {
        Ok(parsed) => Ok(parsed),
        Err(error) if error.starts_with("无法读取音频文件") => Err(error),
        Err(error) => {
            check_audio_source(path)?;
            fallback_audio(path).map_err(|fallback| {
                if fallback == crate::media_fallback::UNAVAILABLE {
                    error
                } else {
                    fallback
                }
            })
        }
    }
}

fn parse_symphonia_file(path: &Path) -> Result<ParsedAudio, String> {
    let file = File::open(path).map_err(|error| format!("无法读取音频文件：{error}"))?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(&extension.to_ascii_lowercase());
    }

    let media_source = MediaSourceStream::new(Box::new(file), Default::default());
    let probed = get_probe()
        .format(
            &hint,
            media_source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|error| format!("无法识别音频容器：{error}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|track| {
            track.codec_params.channels.is_some() || track.codec_params.sample_rate.is_some()
        })
        .ok_or_else(|| NO_AUDIO_TRACK.to_string())?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let declared_frames = codec_params.n_frames;
    let mut sample_rate = codec_params.sample_rate;
    let mut channels = codec_params
        .channels
        .map(|channels| channels.count() as u16);
    let mut decoder = get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|error| format!("无法创建音频解码器：{error}"))?;

    let total_frames = declared_frames.unwrap_or(0);
    let bucket_size = if total_frames > 0 {
        ((total_frames as usize).saturating_add(WAVEFORM_POINTS - 1) / WAVEFORM_POINTS).max(1)
    } else {
        2048
    };
    let mut waveform: Vec<f64> = vec![0.0; WAVEFORM_POINTS];
    let mut fallback_peaks = Vec::new();
    let mut decoded_frames = 0usize;
    let mut decode_errors = 0u64;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::DecodeError(_)) => {
                decode_errors = decode_errors.saturating_add(1);
                continue;
            }
            Err(error) => return Err(format!("读取音频数据失败：{error}")),
        };
        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => {
                decode_errors = decode_errors.saturating_add(1);
                continue;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(error) => return Err(format!("解码音频数据失败：{error}")),
        };
        let spec = *decoded.spec();
        let channel_count = spec.channels.count().max(1);
        sample_rate = sample_rate.or(Some(spec.rate));
        channels.get_or_insert(channel_count as u16);
        let mut sample_buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        sample_buffer.copy_interleaved_ref(decoded);
        let samples = sample_buffer.samples();
        let packet_frames = samples.len() / channel_count;

        for frame in 0..packet_frames {
            let start = frame * channel_count;
            let end = start + channel_count;
            let amplitude = samples[start..end]
                .iter()
                .map(|sample| f64::from(sample.abs()))
                .fold(0.0, f64::max)
                .min(1.0);
            if total_frames > 0 {
                let bucket = ((decoded_frames as u64 * WAVEFORM_POINTS as u64) / total_frames)
                    .min((WAVEFORM_POINTS - 1) as u64) as usize;
                waveform[bucket] = waveform[bucket].max(amplitude);
            } else {
                let bucket = decoded_frames / bucket_size;
                if bucket >= fallback_peaks.len() {
                    fallback_peaks.push(amplitude);
                } else {
                    fallback_peaks[bucket] = fallback_peaks[bucket].max(amplitude);
                }
            }
            decoded_frames += 1;
        }
    }

    if decoded_frames == 0 {
        return Err(if decode_errors > 0 {
            format!("音频没有成功解码的帧（跳过 {decode_errors} 个损坏数据包）")
        } else {
            "音频没有可解码的音频帧".to_string()
        });
    }

    if total_frames == 0 && !fallback_peaks.is_empty() {
        waveform = resample_peaks(&fallback_peaks, WAVEFORM_POINTS);
    }
    let frame_count = declared_frames.unwrap_or(decoded_frames as u64);
    let seconds = sample_rate
        .filter(|rate| *rate > 0)
        .map(|rate| frame_count as f64 / f64::from(rate))
        .unwrap_or(0.0);
    let normalized_waveform = normalize_waveform(waveform);

    Ok(ParsedAudio {
        seconds,
        duration: format_duration(seconds),
        sample_rate,
        channels,
        waveform: normalized_waveform,
    })
}

fn resample_peaks(peaks: &[f64], target: usize) -> Vec<f64> {
    if peaks.is_empty() {
        return vec![0.0; target];
    }
    (0..target)
        .map(|index| {
            let start = index * peaks.len() / target;
            let end = ((index + 1) * peaks.len() / target)
                .max(start + 1)
                .min(peaks.len());
            peaks[start..end].iter().copied().fold(0.0, f64::max)
        })
        .collect()
}

fn normalize_waveform(mut waveform: Vec<f64>) -> Vec<f64> {
    let peak = waveform.iter().copied().fold(0.0, f64::max);
    if peak > 0.0 {
        for value in &mut waveform {
            *value = (*value / peak).clamp(0.04, 1.0);
        }
    } else {
        waveform.fill(0.04);
    }
    waveform
}

pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "--:--".to_string();
    }
    let rounded = seconds.round() as u64;
    let hours = rounded / 3600;
    let minutes = (rounded % 3600) / 60;
    let remaining_seconds = rounded % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{remaining_seconds:02}")
    } else {
        format!("{minutes:02}:{remaining_seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_short_and_long_durations() {
        assert_eq!(format_duration(0.0), "--:--");
        assert_eq!(format_duration(43.4), "00:43");
        assert_eq!(format_duration(3661.0), "01:01:01");
    }

    #[test]
    fn parses_generated_pcm_wave() {
        let path =
            std::env::temp_dir().join(format!("sound-library-test-{}.wav", std::process::id()));
        let sample_rate = 8_000u32;
        let frames = 800u32;
        let mut data = Vec::with_capacity(44 + frames as usize * 2);
        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&(36 + frames * 2).to_le_bytes());
        data.extend_from_slice(b"WAVEfmt ");
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&sample_rate.to_le_bytes());
        data.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        data.extend_from_slice(&2u16.to_le_bytes());
        data.extend_from_slice(&16u16.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&(frames * 2).to_le_bytes());
        for index in 0..frames {
            let sample = if index % 4 < 2 { 24_000i16 } else { -24_000i16 };
            data.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&path, data).expect("write wav fixture");

        probe_audio_file(&path).expect("probe wav fixture");
        let parsed = parse_audio_file(&path).expect("parse wav fixture");
        assert!((parsed.seconds - 0.1).abs() < 0.01);
        assert_eq!(parsed.duration, "00:00");
        assert_eq!(parsed.sample_rate, Some(sample_rate));
        assert_eq!(parsed.channels, Some(1));
        assert_eq!(parsed.waveform.len(), WAVEFORM_POINTS);
        assert!(parsed.waveform.iter().any(|value| *value > 0.5));

        let cached = parse_audio_file_for_cache(&path).expect("parse cached wav fixture");
        assert!((cached.seconds - 0.1).abs() < 0.01);
        assert_eq!(cached.waveform.len(), WAVEFORM_POINTS);
        assert!(cached.waveform.iter().any(|value| *value > 0.5));

        // The new cache format keeps the signed envelope instead of only an
        // absolute peak. Both polarities must survive the decode pass so the
        // renderer can draw the waveform around its zero line accurately.
        let envelope = parse_audio_waveform(&path, 512).expect("parse signed waveform");
        assert_eq!(envelope.min.len(), 512);
        assert_eq!(envelope.max.len(), 512);
        assert!(envelope.min.iter().any(|value| *value < -0.5));
        assert!(envelope.max.iter().any(|value| *value > 0.5));
        assert!(envelope
            .min
            .iter()
            .zip(&envelope.max)
            .all(|(low, high)| low <= high));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn parses_long_pcm_wave_without_truncating_duration() {
        let path = std::env::temp_dir().join(format!(
            "sound-library-long-audio-test-{}.wav",
            std::process::id()
        ));
        let sample_rate = 8_000u32;
        let duration_seconds = 180u32;
        let frames = sample_rate * duration_seconds;
        let mut data = Vec::with_capacity(44 + frames as usize * 2);
        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&(36 + frames * 2).to_le_bytes());
        data.extend_from_slice(b"WAVEfmt ");
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&sample_rate.to_le_bytes());
        data.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        data.extend_from_slice(&2u16.to_le_bytes());
        data.extend_from_slice(&16u16.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&(frames * 2).to_le_bytes());
        for index in 0..frames {
            let sample = if index % sample_rate < sample_rate / 2 {
                18_000i16
            } else {
                -18_000i16
            };
            data.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&path, data).expect("write long wav fixture");

        let parsed = parse_audio_file(&path).expect("parse long wav fixture");
        assert!((parsed.seconds - f64::from(duration_seconds)).abs() < 0.01);
        assert_eq!(parsed.duration, "03:00");
        assert_eq!(parsed.waveform.len(), WAVEFORM_POINTS);
        assert!(parsed.waveform.iter().any(|value| *value > 0.5));

        let cached = parse_audio_file_for_cache(&path).expect("parse cached long wav fixture");
        assert!((cached.seconds - f64::from(duration_seconds)).abs() < 0.01);
        assert_eq!(cached.duration, "03:00");
        assert_eq!(cached.waveform.len(), WAVEFORM_POINTS);
        assert!(cached.waveform.iter().any(|value| *value > 0.5));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejects_corrupt_audio_without_panicking() {
        let path = std::env::temp_dir().join(format!("声库-损坏样本-{}.mp3", std::process::id()));
        std::fs::write(&path, b"this is not an audio stream").expect("write corrupt fixture");
        let result = parse_audio_file(&path);
        assert!(result.is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    #[ignore = "requires SOUND_LIBRARY_ROOT"]
    fn parses_a_real_library_sample() {
        let root = std::env::var("SOUND_LIBRARY_ROOT").expect("SOUND_LIBRARY_ROOT");
        let path = walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
            .find(|entry| entry.file_type().is_file() && is_supported_extension(entry.path()))
            .map(|entry| entry.into_path())
            .expect("real audio sample");
        let parsed = parse_audio_file(&path).expect("parse real audio sample");
        assert!(
            parsed.seconds > 0.0,
            "sample duration should be positive: {:?}",
            path
        );
        assert_eq!(parsed.waveform.len(), WAVEFORM_POINTS);
        println!(
            "parsed {:?}: {} ({:.3}s)",
            path, parsed.duration, parsed.seconds
        );
    }

    #[test]
    #[ignore = "requires SOUND_LIBRARY_FILE"]
    fn parses_requested_real_audio_file() {
        let path = std::path::PathBuf::from(
            std::env::var("SOUND_LIBRARY_FILE").expect("SOUND_LIBRARY_FILE"),
        );
        let started = std::time::Instant::now();
        let parsed = parse_audio_file_for_cache(&path).expect("parse requested real audio file");
        assert!(parsed.seconds > 0.0);
        assert_eq!(parsed.waveform.len(), WAVEFORM_POINTS);
        println!(
            "parsed requested {:?}: {} ({:.3}s) in {} ms",
            path,
            parsed.duration,
            parsed.seconds,
            started.elapsed().as_millis()
        );
    }

    #[test]
    #[ignore = "requires SOUND_LIBRARY_FILE"]
    fn benchmarks_requested_real_waveform() {
        let path = std::path::PathBuf::from(
            std::env::var("SOUND_LIBRARY_FILE").expect("SOUND_LIBRARY_FILE"),
        );
        let mut samples = Vec::new();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let parsed = parse_audio_waveform(&path, 512).expect("decode exact waveform");
            samples.push(started.elapsed().as_secs_f64() * 1000.0);
            let hash = parsed
                .min
                .iter()
                .chain(&parsed.max)
                .fold(0xcbf29ce484222325u64, |hash, value| {
                    (hash ^ u64::from(value.to_bits())).wrapping_mul(0x100000001b3)
                });
            println!(
                "exact waveform seconds={:.3} hash={hash:016x}",
                parsed.seconds
            );
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "exact waveform samples_ms={samples:?} median_ms={:.2}",
            samples[1]
        );
    }

    fn is_supported_extension(path: &Path) -> bool {
        matches!(
            path.extension()
                .and_then(|value| value.to_str())
                .map(|value| value.to_ascii_lowercase())
                .as_deref(),
            Some(
                "wav"
                    | "wave"
                    | "aif"
                    | "aiff"
                    | "mp3"
                    | "flac"
                    | "m4a"
                    | "mp4"
                    | "ogg"
                    | "oga"
                    | "opus"
                    | "aac"
                    | "caf"
                    | "mka"
                    | "mp2"
            )
        )
    }
}

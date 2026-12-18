//! One audio worker owns decoding and the Windows output device. UI commands
//! are non-blocking; obsolete opens/seeks are cancelled by intent generation.
use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
use serde::Serialize;
use std::{
    collections::VecDeque,
    fs::File,
    io::Read,
    num::{NonZeroU16, NonZeroU32},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, Serialize)]
pub struct PlaybackStatus {
    pub id: Option<i64>,
    pub generation: u64,
    pub playing: bool,
    pub loading: bool,
    pub position: f64,
    pub seconds: f64,
    pub ended: bool,
    pub underrun_frames: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AudioClip {
    pub id: i64,
    pub path: PathBuf,
    pub seconds: f64,
}
enum AudioCommand {
    Play(AudioClip, f64, u64),
    Seek(f64, u64, u64),
    Toggle(u64),
    Stop(u64),
    Volume(f32),
    Loop(bool),
    Prewarm,
    Quit,
}

#[derive(Default)]
struct SeekTarget {
    generation: u64,
    fraction: f64,
    serial: u64,
}
impl SeekTarget {
    fn update(&mut self, generation: u64, fraction: f64) -> u64 {
        self.generation = generation;
        self.fraction = fraction;
        self.serial += 1;
        self.serial
    }
}

#[derive(Clone)]
pub struct AudioEngine {
    sender: mpsc::Sender<AudioCommand>,
    status: Arc<Mutex<PlaybackStatus>>,
    desired: Arc<AtomicU64>,
    seek_target: Arc<Mutex<SeekTarget>>,
}
impl AudioEngine {
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::channel();
        let status = Arc::new(Mutex::new(PlaybackStatus::default()));
        let desired = Arc::new(AtomicU64::new(0));
        let seek_target = Arc::new(Mutex::new(SeekTarget::default()));
        let out = status.clone();
        let generation = desired.clone();
        let target = seek_target.clone();
        thread::Builder::new()
            .name("native-audition".into())
            .spawn(move || worker(receiver, out, generation, target))
            .expect("audio worker");
        let engine = Self {
            sender,
            status,
            desired,
            seek_target,
        };
        engine.prewarm();
        engine
    }
    fn next(&self) -> u64 {
        self.desired.fetch_add(1, Ordering::SeqCst) + 1
    }
    pub fn play(&self, clip: AudioClip, fraction: f64) {
        let generation = self.next();
        let fraction = fraction.clamp(0.0, 1.0);
        self.seek_target
            .lock()
            .unwrap()
            .update(generation, fraction);
        let _ = self
            .sender
            .send(AudioCommand::Play(clip, fraction, generation));
    }
    pub fn seek(&self, fraction: f64) {
        // Moving inside the same waveform changes position, not track intent.
        // Invalidating `desired` here used to abort an in-flight open/FFmpeg
        // stream before the worker could apply the queued seek.
        let generation = self.desired.load(Ordering::SeqCst);
        let fraction = fraction.clamp(0.0, 1.0);
        let serial = self
            .seek_target
            .lock()
            .unwrap()
            .update(generation, fraction);
        let _ = self
            .sender
            .send(AudioCommand::Seek(fraction, generation, serial));
    }
    pub fn toggle(&self) {
        let _ = self
            .sender
            .send(AudioCommand::Toggle(self.desired.load(Ordering::SeqCst)));
    }
    pub fn stop(&self) {
        let _ = self.sender.send(AudioCommand::Stop(self.next()));
    }
    pub fn volume(&self, value: f32) {
        let _ = self
            .sender
            .send(AudioCommand::Volume(value.clamp(0.0, 1.0)));
    }
    pub fn looping(&self, value: bool) {
        let _ = self.sender.send(AudioCommand::Loop(value));
    }
    pub fn status(&self) -> PlaybackStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }
    pub fn prewarm(&self) {
        let _ = self.sender.send(AudioCommand::Prewarm);
    }
    pub fn shutdown(&self) {
        self.next();
        let _ = self.sender.send(AudioCommand::Quit);
    }
}

fn worker(
    receiver: mpsc::Receiver<AudioCommand>,
    status: Arc<Mutex<PlaybackStatus>>,
    desired: Arc<AtomicU64>,
    seek_target: Arc<Mutex<SeekTarget>>,
) {
    let mut device = None;
    let mut commands = Vec::with_capacity(16);
    let mut foreground: Option<(
        Instant,
        sound_library_core::waveform_warmup::InteractiveGuard,
    )> = None;
    let mut player = None::<Player>;
    let mut clip = None::<AudioClip>;
    let mut volume = 0.72;
    let mut looping = false;
    let mut offset = 0.0;
    let mut using_pipe = false;
    let mut underrun_samples = None::<Arc<AtomicU64>>;
    let mut current_generation = 0;
    let mut applied_seek_serial = 0;
    loop {
        if foreground
            .as_ref()
            .is_some_and(|(until, _)| Instant::now() >= *until)
        {
            foreground = None;
        }
        commands.clear();
        if let Ok(command) = receiver.recv_timeout(Duration::from_millis(16)) {
            commands.push(command);
        }
        while let Ok(next) = receiver.try_recv() {
            if matches!(next, AudioCommand::Seek(..))
                && matches!(commands.last(), Some(AudioCommand::Seek(..)))
            {
                *commands.last_mut().unwrap() = next;
            } else {
                commands.push(next);
            }
        }
        let mut pending_play = None;
        let mut pending_pause = false;
        for command in commands.drain(..) {
            match command {
                AudioCommand::Prewarm => {
                    if device.is_none() {
                        let started = Instant::now();
                        device = DeviceSinkBuilder::open_default_sink().ok();
                        crate::metrics::elapsed("audio_device_prewarm", started);
                    }
                }
                AudioCommand::Quit => {
                    if let Some(p) = player.take() {
                        p.stop();
                    }
                    return;
                }
                AudioCommand::Volume(value) => {
                    volume = value;
                    if let Some(p) = &player {
                        p.set_volume(value);
                    }
                }
                AudioCommand::Loop(value) => looping = value,
                AudioCommand::Stop(generation) => {
                    if let Some(p) = player.take() {
                        p.stop();
                    }
                    clip = None;
                    current_generation = generation;
                    pending_play = None;
                    *status.lock().unwrap() = PlaybackStatus {
                        generation,
                        ..Default::default()
                    };
                }
                AudioCommand::Toggle(generation) => {
                    current_generation = generation;
                    if pending_play.is_some() {
                        pending_pause = !pending_pause;
                    } else if let Some(p) = &player {
                        if p.is_paused() {
                            p.play();
                        } else {
                            p.pause();
                        }
                    }
                }
                AudioCommand::Seek(fraction, generation, serial) => {
                    if generation != desired.load(Ordering::SeqCst) || serial <= applied_seek_serial
                    {
                        crate::metrics::count("audio_obsolete_seek_skipped");
                        continue;
                    }
                    let (fraction, serial) = latest_target(&seek_target, generation, fraction);
                    foreground = Some((
                        Instant::now() + Duration::from_millis(750),
                        sound_library_core::waveform_warmup::InteractiveGuard::new(),
                    ));
                    current_generation = generation;
                    if let Some((_, pending_fraction, pending_generation)) = &mut pending_play {
                        *pending_fraction = fraction;
                        *pending_generation = generation;
                        continue;
                    }
                    if let (Some(current), Some(p)) = (&clip, &player) {
                        let seconds = current.seconds * fraction;
                        if !using_pipe
                            && p.try_seek(Duration::from_secs_f64(seconds.max(0.0)))
                                .is_ok()
                        {
                            offset = 0.0;
                            applied_seek_serial = serial;
                        } else {
                            pending_play = Some((current.clone(), fraction, generation));
                            pending_pause = p.is_paused();
                        }
                    }
                }
                AudioCommand::Play(current, fraction, generation) => {
                    foreground = Some((
                        Instant::now() + Duration::from_millis(750),
                        sound_library_core::waveform_warmup::InteractiveGuard::new(),
                    ));
                    pending_play = Some((current, fraction, generation));
                    pending_pause = false;
                }
            }
        }
        if let Some((mut current, fraction, generation)) = pending_play {
            if generation != desired.load(Ordering::SeqCst) {
                continue;
            }
            if let Some(p) = player.take() {
                p.stop();
            }
            current_generation = generation;
            let opened = Instant::now();
            *status.lock().unwrap() = PlaybackStatus {
                id: Some(current.id),
                generation,
                loading: true,
                seconds: current.seconds,
                ..Default::default()
            };
            let result =
                (|| -> Result<(Player, bool, f64, Option<Arc<AtomicU64>>, u64), String> {
                    if device.is_none() {
                        device = Some(
                            DeviceSinkBuilder::open_default_sink()
                                .map_err(|e| format!("无法打开声音输出：{e}"))?,
                        );
                    }
                    let sink = Player::connect_new(device.as_ref().unwrap().mixer());
                    sink.pause();
                    sink.set_volume(volume);
                    let unsupported = current
                        .path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| {
                            e.eq_ignore_ascii_case("wma") || e.eq_ignore_ascii_case("ape")
                        });
                    if !unsupported {
                        if let Ok(file) = File::open(&current.path) {
                            if let Ok(mut decoder) = Decoder::try_from(file) {
                                if current.seconds <= 0. {
                                    current.seconds = decoder
                                        .total_duration()
                                        .map(|d| d.as_secs_f64())
                                        .unwrap_or(0.);
                                }
                                let (fraction, serial) =
                                    latest_target(&seek_target, generation, fraction);
                                let seek = current.seconds * fraction;
                                if seek <= 0.0
                                    || decoder.try_seek(Duration::from_secs_f64(seek)).is_ok()
                                {
                                    if generation != desired.load(Ordering::SeqCst) {
                                        return Err("已取消试听".into());
                                    }
                                    sink.append(decoder);
                                    return Ok((sink, false, seek, None, serial));
                                }
                            }
                        }
                    }
                    let (fraction, serial) = latest_target(&seek_target, generation, fraction);
                    let seek = current.seconds * fraction;
                    let source =
                        PipeSource::open(&current.path, seek, desired.clone(), generation)?;
                    if generation != desired.load(Ordering::SeqCst) {
                        return Err("已取消试听".into());
                    }
                    let underruns = source.underruns.clone();
                    sink.append(source);
                    Ok((sink, true, seek, Some(underruns), serial))
                })();
            match result {
                Ok((sink, pipe, start, underruns, serial)) => {
                    if generation != desired.load(Ordering::SeqCst) {
                        sink.stop();
                        continue;
                    }
                    underrun_samples = underruns;
                    applied_seek_serial = serial;
                    crate::metrics::elapsed("audio_open_seek_submit", opened);
                    if pending_pause {
                        sink.pause();
                    } else {
                        sink.play();
                    }
                    player = Some(sink);
                    clip = Some(current);
                    using_pipe = pipe;
                    offset = start;
                }
                Err(error) => {
                    if generation == desired.load(Ordering::SeqCst) {
                        *status.lock().unwrap() = PlaybackStatus {
                            id: Some(current.id),
                            generation,
                            error: Some(error),
                            ..Default::default()
                        };
                    }
                    clip = None;
                }
            }
        }
        if let (Some(current), Some(p)) = (&clip, &player) {
            let ended = p.empty();
            let missing_samples = underrun_samples
                .as_ref()
                .map(|n| n.load(Ordering::Relaxed))
                .unwrap_or(0);
            let elapsed =
                (offset + p.get_pos().as_secs_f64() - missing_samples as f64 / 96000.).max(0.);
            let position = if current.seconds > 0. {
                elapsed.min(current.seconds)
            } else {
                elapsed
            };
            *status.lock().unwrap() = PlaybackStatus {
                id: Some(current.id),
                generation: current_generation,
                playing: !p.is_paused() && !ended,
                seconds: current.seconds,
                position,
                ended,
                underrun_frames: missing_samples / 2,
                loading: false,
                error: None,
            };
            if ended && looping {
                let generation = desired.fetch_add(1, Ordering::SeqCst) + 1;
                let result = (|| -> Result<Player, String> {
                    let sink = Player::connect_new(device.as_ref().unwrap().mixer());
                    sink.pause();
                    sink.set_volume(volume);
                    if using_pipe {
                        let source =
                            PipeSource::open(&current.path, 0., desired.clone(), generation)?;
                        underrun_samples = Some(source.underruns.clone());
                        sink.append(source);
                    } else {
                        sink.append(
                            Decoder::try_from(
                                File::open(&current.path).map_err(|e| e.to_string())?,
                            )
                            .map_err(|e| e.to_string())?,
                        );
                    }
                    sink.play();
                    Ok(sink)
                })();
                if let Ok(sink) = result {
                    player = Some(sink);
                    offset = 0.0;
                    current_generation = generation;
                }
            }
        }
    }
}

fn latest_target(target: &Mutex<SeekTarget>, generation: u64, fallback: f64) -> (f64, u64) {
    let target = target.lock().unwrap();
    if target.generation == generation {
        (target.fraction, target.serial)
    } else {
        (fallback, 0)
    }
}

/// A bounded compatibility stream. FFmpeg decodes in a producer thread and
/// at most ~700ms of PCM is resident, so long music files aren't decoded into
/// huge in-memory buffers or converted into temporary files.
struct PipeSource {
    receiver: mpsc::Receiver<Vec<f32>>,
    samples: VecDeque<f32>,
    silence_remaining: usize,
    stopped: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    desired: Arc<AtomicU64>,
    generation: u64,
}
impl PipeSource {
    fn open(
        path: &std::path::Path,
        seek: f64,
        desired: Arc<AtomicU64>,
        generation: u64,
    ) -> Result<Self, String> {
        let executable = find_ffmpeg().ok_or("此格式需要已安装的 FFmpeg 解码器")?;
        let mut command = Command::new(executable);
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-threads",
            "1",
        ]);
        if seek > 0.0 {
            command.args(["-ss", &format!("{seek:.6}")]);
        }
        command
            .arg("-i")
            .arg(path)
            .args([
                "-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "2", "-ar", "48000", "-f", "f32le",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut process = command
            .spawn()
            .map_err(|e| format!("无法启动音频解码：{e}"))?;
        let mut output = process.stdout.take().ok_or("没有解码输出")?;
        let stopped = Arc::new(AtomicBool::new(false));
        let reaper_stop = stopped.clone();
        let reaper_desired = desired.clone();
        // The reaper owns the process. Source::drop can run on the output
        // callback, where neither a mutex nor a blocking process API is allowed.
        thread::Builder::new()
            .name("audio-decoder-reaper".into())
            .spawn(move || {
                loop {
                    if reaper_stop.load(Ordering::Acquire)
                        || reaper_desired.load(Ordering::Relaxed) != generation
                    {
                        let _ = process.kill();
                        let _ = process.wait();
                        break;
                    }
                    match process.try_wait() {
                        Ok(Some(_)) => break,
                        Err(_) => {
                            let _ = process.kill();
                            let _ = process.wait();
                            break;
                        }
                        _ => {}
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            })
            .map_err(|e| format!("无法启动解码回收线程：{e}"))?;
        let task_desired = desired.clone();
        let task_stop = stopped.clone();
        let (sender, receiver) = mpsc::sync_channel(16);
        thread::spawn(move || {
            let mut pending = Vec::new();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                if task_stop.load(Ordering::Acquire)
                    || task_desired.load(Ordering::Relaxed) != generation
                {
                    break;
                }
                let Ok(length) = output.read(&mut buffer) else {
                    break;
                };
                if length == 0 {
                    break;
                }
                pending.extend_from_slice(&buffer[..length]);
                let length = pending.len() / 8 * 8;
                let samples = pending[..length]
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes(b.try_into().unwrap()).clamp(-1.0, 1.0))
                    .collect::<Vec<_>>();
                pending.drain(..length);
                if !samples.is_empty() && sender.send(samples).is_err() {
                    break;
                }
            }
            task_stop.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let initial = loop {
            if desired.load(Ordering::SeqCst) != generation
                || started.elapsed() > Duration::from_secs(10)
            {
                stopped.store(true, Ordering::Release);
                return Err("试听已取消或音频无法解码".into());
            }
            match receiver.recv_timeout(Duration::from_millis(20)) {
                Ok(samples) => break samples,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err("音频没有可试听的采样帧".into()),
            }
        };
        Ok(Self {
            receiver,
            samples: initial.into(),
            silence_remaining: 0,
            stopped,
            underruns: Arc::new(AtomicU64::new(0)),
            desired,
            generation,
        })
    }
}
impl Iterator for PipeSource {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.desired.load(Ordering::SeqCst) != self.generation {
            return None;
        }
        if self.silence_remaining > 0 {
            self.silence_remaining -= 1;
            return Some(0.);
        }
        if let Some(sample) = self.samples.pop_front() {
            return Some(sample);
        }
        // This iterator runs in the output callback. Never wait for FFmpeg here.
        match self.receiver.try_recv() {
            Ok(samples) => {
                self.samples = samples.into();
                self.samples.pop_front()
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.underruns.fetch_add(2, Ordering::Relaxed);
                self.silence_remaining = 1;
                Some(0.0)
            }
            Err(_) => None,
        }
    }
}
impl Source for PipeSource {
    fn current_span_len(&self) -> Option<usize> {
        Some(self.samples.len().max(2))
    }
    fn channels(&self) -> NonZeroU16 {
        NonZeroU16::new(2).unwrap()
    }
    fn sample_rate(&self) -> NonZeroU32 {
        NonZeroU32::new(48000).unwrap()
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}
impl Drop for PipeSource {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}
fn find_ffmpeg() -> Option<PathBuf> {
    let mut directories = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .into_iter()
        .collect::<Vec<_>>();
    if let Some(path) = std::env::var_os("PATH") {
        directories.extend(std::env::split_paths(&path));
    }
    directories
        .into_iter()
        .map(|p| {
            p.join(if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            })
        })
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::{PipeSource, find_ffmpeg};
    use std::{
        collections::VecDeque,
        process::Command,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    #[test]
    fn moving_within_loading_audio_does_not_cancel_it_but_switching_tracks_does() {
        use super::{AudioClip, AudioEngine, PlaybackStatus, SeekTarget, latest_target};
        let (commands, _receiver) = mpsc::channel();
        let desired = Arc::new(AtomicU64::new(1));
        let seek_target = Arc::new(std::sync::Mutex::new(SeekTarget {
            generation: 1,
            fraction: 0.2,
            serial: 0,
        }));
        let engine = AudioEngine {
            sender: commands,
            status: Arc::new(std::sync::Mutex::new(PlaybackStatus::default())),
            desired: desired.clone(),
            seek_target: seek_target.clone(),
        };
        let (_samples, receiver) = mpsc::channel();
        let mut source = PipeSource {
            receiver,
            samples: VecDeque::from(vec![0.1, 0.2, 0.3]),
            silence_remaining: 0,
            stopped: Arc::new(AtomicBool::new(false)),
            underruns: Arc::new(AtomicU64::new(0)),
            desired: desired.clone(),
            generation: 1,
        };
        // Pointer seeks during the open must preserve its first PCM samples.
        engine.seek(0.4);
        engine.seek(0.6);
        engine.seek(0.8);
        assert_eq!(source.next(), Some(0.1));
        let applied = latest_target(&seek_target, 1, 0.2);
        assert_eq!(applied, (0.8, 3));
        assert_eq!(
            latest_target(&seek_target, 1, 0.2).1,
            applied.1,
            "queued seeks used by the open can be skipped without reopening"
        );
        engine.play(
            AudioClip {
                id: 2,
                path: "next.wav".into(),
                seconds: 4.,
            },
            0.25,
        );
        assert_eq!(source.next(), None);
        assert_eq!(
            latest_target(&seek_target, 1, 0.2),
            (0.2, 0),
            "a new track must not redirect an obsolete open"
        );
        engine.seek(0.75);
        assert_eq!(latest_target(&seek_target, 2, 0.25), (0.75, 5));
        engine.stop();
        assert_eq!(desired.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn underrun_keeps_stereo_channels_aligned_when_data_arrives_mid_frame() {
        let (sender, receiver) = mpsc::channel();
        let mut source = PipeSource {
            receiver,
            samples: VecDeque::new(),
            silence_remaining: 0,
            stopped: Arc::new(AtomicBool::new(false)),
            underruns: Arc::new(AtomicU64::new(0)),
            desired: Arc::new(AtomicU64::new(1)),
            generation: 1,
        };
        assert_eq!(source.next(), Some(0.));
        sender.send(vec![0.25, -0.25]).unwrap();
        assert_eq!(
            source.next(),
            Some(0.),
            "finish the silent stereo frame before new PCM"
        );
        assert_eq!(source.next(), Some(0.25));
        assert_eq!(source.next(), Some(-0.25));
        assert_eq!(source.underruns.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn compatibility_pipe_seeks_and_cancels_without_blocking_source_drop() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let temporary = sound_library_core::storage::paths()
            .unwrap()
            .temporary_directory;
        let fixture = temporary.join(format!("native-pipe-test-{}", std::process::id()));
        std::fs::create_dir_all(&fixture).unwrap();
        let path = fixture.join("fixture.wma");
        let mut command = Command::new(ffmpeg);
        command
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=6",
                "-ac",
                "2",
                "-c:a",
                "wmav2",
                "-y",
            ])
            .arg(&path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        assert!(command.status().unwrap().success());
        let desired = Arc::new(AtomicU64::new(1));
        let mut source = PipeSource::open(&path, 2., desired.clone(), 1).unwrap();
        let samples = source.by_ref().take(2048).collect::<Vec<_>>();
        assert!(samples.iter().any(|s| s.abs() > 0.01));
        desired.store(2, Ordering::SeqCst);
        assert_eq!(source.next(), None);
        let stopped = source.stopped.clone();
        drop(source);
        assert!(stopped.load(Ordering::Acquire));
        let started = Instant::now();
        loop {
            if std::fs::remove_file(&path).is_ok() {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "decoder did not release its source"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let resolved = fixture.canonicalize().unwrap();
        assert!(resolved.starts_with(temporary.canonicalize().unwrap()));
        std::fs::remove_dir_all(resolved).unwrap();
    }
}

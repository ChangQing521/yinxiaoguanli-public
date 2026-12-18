//! Resumable, low-concurrency generation of the persistent signed wave cache.

use crate::{
    audio,
    library::{
        source_still_current, trim_index_errors, update_warmup_progress, write_cached_metadata,
        MetadataSource, MetadataWarmupHandle, TrackMetadata,
    },
    path_identity,
    waveform_cache::{self, WaveformEnvelope, LIST_WAVEFORM_POINTS},
};
use rusqlite::{params, Connection, OpenFlags};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static INTERACTIVE_TASKS: AtomicUsize = AtomicUsize::new(0);
static WORKER_LIMIT: AtomicUsize = AtomicUsize::new(2);

pub fn set_worker_limit(workers: usize) {
    WORKER_LIMIT.store(
        workers.clamp(1, crate::storage::max_waveform_workers()),
        Ordering::SeqCst,
    );
}

struct ImportInner {
    queue: Mutex<VecDeque<MetadataSource>>,
    scan_finished: AtomicBool,
    scan_succeeded: AtomicBool,
    errors: Mutex<Vec<(MetadataSource, String)>>,
    write_gate: Mutex<()>,
    handle: MetadataWarmupHandle,
}

/// A bounded, non-blocking handoff from the scanner. Overflow is picked up by
/// the post-scan full pass, so indexing never waits for audio decoding.
#[derive(Clone)]
pub(crate) struct ImportWaveformQueue {
    inner: Arc<ImportInner>,
}

pub(crate) struct ImportFinishGuard(pub Option<ImportWaveformQueue>);
impl ImportFinishGuard {
    pub fn finish(&mut self, succeeded: bool) {
        if let Some(queue) = self.0.take() {
            queue.finish(succeeded);
        }
    }
}
impl Drop for ImportFinishGuard {
    fn drop(&mut self) {
        self.finish(false);
    }
}

impl ImportWaveformQueue {
    pub fn enqueue(&self, source: MetadataSource) {
        if self.inner.handle.cancel.load(Ordering::SeqCst) {
            return;
        }
        update_warmup_progress(&self.inner.handle, |p| {
            p.total += 1;
        });
        if let Ok(mut queue) = self.inner.queue.lock() {
            if queue.len() < 512 {
                queue.push_back(source);
            }
        }
    }

    pub fn finish(&self, succeeded: bool) {
        self.inner.scan_succeeded.store(succeeded, Ordering::SeqCst);
        self.inner.scan_finished.store(true, Ordering::SeqCst);
    }

    pub fn spawn(
        database_path: PathBuf,
        handle: MetadataWarmupHandle,
    ) -> (Self, std::thread::JoinHandle<()>) {
        let queue = Self {
            inner: Arc::new(ImportInner {
                queue: Mutex::new(VecDeque::new()),
                scan_finished: AtomicBool::new(false),
                scan_succeeded: AtomicBool::new(false),
                errors: Mutex::new(Vec::new()),
                write_gate: Mutex::new(()),
                handle,
            }),
        };
        let task = queue.clone();
        let job = std::thread::spawn(move || task.run(database_path));
        (queue, job)
    }

    fn import_worker(
        &self,
        worker_index: usize,
        database_path: &Path,
        started: Instant,
    ) -> Result<(), String> {
        let mut cache = None;
        loop {
            if self.inner.handle.cancel.load(Ordering::SeqCst) {
                break;
            }
            let source = {
                let mut queue = self
                    .inner
                    .queue
                    .lock()
                    .map_err(|_| "导入缓存队列锁已损坏")?;
                if self.inner.scan_finished.load(Ordering::SeqCst) && queue.is_empty() {
                    break;
                }
                if worker_index >= WORKER_LIMIT.load(Ordering::SeqCst)
                    || INTERACTIVE_TASKS.load(Ordering::SeqCst) > 0
                {
                    None
                } else {
                    queue.pop_front()
                }
            };
            let Some(source) = source else {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            };
            if cache.is_none() {
                cache = Some(waveform_cache::open_worker(
                    &waveform_cache::cache_path_for(database_path),
                )?);
            }
            let cache = cache.as_ref().expect("active import cache initialized");
            let cached: bool = cache.query_row(
                "SELECT EXISTS(SELECT 1 FROM waveform_cache WHERE source_key=?1 AND size_bytes=?2
                 AND mtime_ns=?3 AND format_version=?4 AND points>=?5 AND length(data)=12+points*4
                 AND substr(data,1,4)=X'534C5746')",
                params![waveform_cache::source_key(&source.path),source.size_bytes,source.mtime_ns,
                    waveform_cache::CACHE_FORMAT_VERSION,LIST_WAVEFORM_POINTS as i64], |row| row.get(0),
            ).map_err(database_error)?;
            let result = if cached {
                Ok(())
            } else {
                audio::parse_audio_waveform_cancellable(&source.path, LIST_WAVEFORM_POINTS, || {
                    wait_for_foreground(&self.inner.handle).is_err()
                })
                .and_then(|parsed| {
                    if self.inner.handle.cancel.load(Ordering::SeqCst) {
                        return Ok(());
                    }
                    let _write = self
                        .inner
                        .write_gate
                        .lock()
                        .map_err(|_| "导入缓存写入锁已损坏")?;
                    waveform_cache::write(
                        &cache,
                        &source.path,
                        source.size_bytes,
                        source.mtime_ns,
                        parsed.seconds,
                        parsed.sample_rate,
                        parsed.channels,
                        &WaveformEnvelope {
                            min: parsed.min,
                            max: parsed.max,
                        },
                    )
                })
            };
            if self.inner.handle.cancel.load(Ordering::SeqCst) {
                break;
            }
            let ready = result.is_ok();
            if let Err(error) = result {
                let _write = self
                    .inner
                    .write_gate
                    .lock()
                    .map_err(|_| "导入缓存写入锁已损坏")?;
                if !audio::is_non_audio_error(&error) {
                    waveform_cache::record_failure(
                        cache,
                        &source.path,
                        source.size_bytes,
                        source.mtime_ns,
                        &error,
                    )?;
                }
                let mut errors = self.inner.errors.lock().map_err(|_| "导入错误锁已损坏")?;
                if errors.len() < 10_000 {
                    errors.push((source, error));
                }
            }
            update_warmup_progress(&self.inner.handle, |p| {
                p.status = "running".to_string();
                p.processed += 1;
                if ready {
                    p.ready += 1;
                } else {
                    p.errors += 1;
                }
                p.elapsed_ms = started.elapsed().as_millis();
                p.message =
                    Some("正在导入并预生成波形；扫描优先，待生成任务会在导入后继续".to_string());
            });
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    fn run(&self, database_path: PathBuf) {
        let started = Instant::now();
        if let Err(error) = waveform_cache::open(&waveform_cache::cache_path_for(&database_path)) {
            self.inner.handle.cancel.store(true, Ordering::SeqCst);
            update_warmup_progress(&self.inner.handle, |p| {
                p.status = "failed".to_string();
                p.message = Some(error);
            });
            return;
        }
        if let Ok((workers, _)) = crate::storage::waveform_preferences() {
            set_worker_limit(workers);
        }
        let result = std::thread::scope(|scope| {
            let jobs = (0..crate::storage::max_waveform_workers())
                .map(|worker_index| {
                    let path = &database_path;
                    scope.spawn(move || {
                        self.import_worker(worker_index, path, started)
                            .map_err(|error| {
                                self.inner.handle.cancel.store(true, Ordering::SeqCst);
                                error
                            })
                    })
                })
                .collect::<Vec<_>>();
            for job in jobs {
                job.join()
                    .map_err(|_| "导入缓存线程异常终止".to_string())??;
            }
            Ok::<(), String>(())
        });
        if let Err(error) = result {
            update_warmup_progress(&self.inner.handle, |p| {
                p.status = "failed".to_string();
                p.message = Some(error);
            });
            return;
        }
        if self.inner.handle.cancel.load(Ordering::SeqCst) {
            update_warmup_progress(&self.inner.handle, |p| {
                p.status = "cancelled".to_string();
                p.message = Some("预生成已暂停，导入不受影响，已完成波形会保留".to_string());
            });
            return;
        }
        if !self.inner.scan_succeeded.load(Ordering::SeqCst) {
            update_warmup_progress(&self.inner.handle, |p| {
                p.status = "failed".to_string();
                p.message = Some("索引导入未完成，已生成波形会保留，可重新导入后继续".to_string());
            });
            return;
        }
        let followup = (|| -> Result<Vec<PathBuf>, String> {
            let connection = Connection::open(fs_path(&database_path)).map_err(database_error)?;
            connection
                .busy_timeout(Duration::from_secs(5))
                .map_err(database_error)?;
            let roots = crate::library::stored_library_roots(&connection)?;
            let errors = self.inner.errors.lock().map_err(|_| "导入错误锁已损坏")?;
            crate::library::log_import_waveform_errors(&connection, &roots, &errors)?;
            Ok(roots)
        })();
        match followup {
            Ok(roots) => run(database_path, roots, self.inner.handle.clone()),
            Err(error) => update_warmup_progress(&self.inner.handle, |p| {
                p.status = "failed".to_string();
                p.message = Some(error);
            }),
        }
    }
}

pub struct InteractiveGuard;
impl InteractiveGuard {
    pub fn new() -> Self {
        INTERACTIVE_TASKS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        INTERACTIVE_TASKS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn database_error(error: rusqlite::Error) -> String {
    format!("波形预生成数据库错误：{error}")
}
fn fs_path(path: &Path) -> PathBuf {
    path_identity::ensure_extended_prefix(path)
}

pub(crate) struct PreparedSources {
    pub pending: Vec<MetadataSource>,
    pub total: u64,
    pub cached: u64,
    pub errors: u64,
}

fn wait_for_foreground(handle: &MetadataWarmupHandle) -> Result<(), String> {
    while INTERACTIVE_TASKS.load(Ordering::SeqCst) > 0 && !handle.cancel.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(25));
    }
    if handle.cancel.load(Ordering::SeqCst) {
        Err("波形预生成已暂停".into())
    } else {
        Ok(())
    }
}

pub(crate) fn prepare_sources(
    database_path: &Path,
    roots: &[PathBuf],
    handle: &MetadataWarmupHandle,
) -> Result<PreparedSources, String> {
    wait_for_foreground(handle)?;
    let cache = waveform_cache::open(&waveform_cache::cache_path_for(database_path))?;
    cache
        .execute_batch("PRAGMA cache_size=-65536; PRAGMA temp_store=MEMORY;")
        .map_err(database_error)?;
    let connection =
        Connection::open_with_flags(fs_path(database_path), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(database_error)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(database_error)?;
    connection
        .execute_batch("PRAGMA cache_size=-8192; PRAGMA mmap_size=268435456;")
        .map_err(database_error)?;
    let mut prepared = PreparedSources {
        pending: Vec::new(),
        total: 0,
        cached: 0,
        errors: 0,
    };
    let mut after_id = 0i64;
    loop {
        wait_for_foreground(handle)?;
        // Finish and drop each read snapshot before yielding to the foreground.
        let batch = {
            let mut statement = connection
                .prepare_cached(
                    "SELECT f.id,f.relative_path,f.size_bytes,f.mtime_ns,
                 COALESCE(m.status,''),COALESCE(m.size_bytes,-1),COALESCE(m.mtime_ns,-1),
                 COALESCE(m.error,''),COALESCE(m.retry_count,0)
                 FROM files f LEFT JOIN app_audio_metadata m ON m.track_id=f.id
                 WHERE f.id>?1 ORDER BY f.id LIMIT 512",
                )
                .map_err(database_error)?;
            let rows = statement
                .query_map(params![after_id], |row| {
                    let path: String = row.get(1)?;
                    Ok((
                        MetadataSource {
                            track_id: row.get(0)?,
                            path: path_identity::resolve_source_uri(&path, roots),
                            size_bytes: row.get(2)?,
                            mtime_ns: row.get(3)?,
                        },
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, i64>(8)?,
                    ))
                })
                .map_err(database_error)?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(database_error)?
        };
        if batch.is_empty() {
            break;
        }
        after_id = batch.last().expect("nonempty source batch").0.track_id;
        wait_for_foreground(handle)?;
        let keys = batch
            .iter()
            .map(|row| waveform_cache::source_key(&row.0.path))
            .collect::<Vec<_>>();
        let signatures = {
            let sql = format!(
                "SELECT source_key,size_bytes,mtime_ns FROM waveform_signatures
                WHERE format_version={} AND points>={} AND source_key IN ({})",
                waveform_cache::CACHE_FORMAT_VERSION,
                LIST_WAVEFORM_POINTS,
                vec!["?"; keys.len()].join(",")
            );
            let mut statement = cache.prepare_cached(&sql).map_err(database_error)?;
            let rows = statement
                .query_map(rusqlite::params_from_iter(keys.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?),
                    ))
                })
                .map_err(database_error)?;
            rows.collect::<Result<HashMap<_, _>, _>>()
                .map_err(database_error)?
        };
        for ((source, status, size, mtime, error, retries), key) in batch.into_iter().zip(keys) {
            if handle.cancel.load(Ordering::SeqCst) {
                return Err("波形预生成已暂停".into());
            }
            prepared.total += 1;
            if signatures.get(&key) == Some(&(source.size_bytes, source.mtime_ns)) {
                if status == "ready" && size == source.size_bytes && mtime == source.mtime_ns {
                    prepared.cached += 1;
                } else {
                    prepared.pending.push(source);
                }
            } else if status == "error"
                && size == source.size_bytes
                && mtime == source.mtime_ns
                && (!error.starts_with("无法读取音频文件") || retries >= 3)
            {
                prepared.errors += 1;
            } else {
                prepared.pending.push(source);
            }
        }
        update_warmup_progress(handle, |progress| {
            progress.total = prepared.total;
            progress.ready = prepared.cached;
            progress.errors = prepared.errors;
            progress.message = Some(format!("正在检查已有缓存，已检查 {} 条…", prepared.total));
        });
    }
    prepared
        .pending
        .sort_unstable_by_key(|source| (source.size_bytes, source.track_id));
    Ok(prepared)
}

fn worker(
    worker_index: usize,
    database_path: &Path,
    sources: &[MetadataSource],
    next: &AtomicUsize,
    write_gate: &Mutex<()>,
    handle: &MetadataWarmupHandle,
    started: Instant,
) -> Result<(), String> {
    let mut connections = None;
    loop {
        while (INTERACTIVE_TASKS.load(Ordering::SeqCst) > 0
            || worker_index >= WORKER_LIMIT.load(Ordering::SeqCst))
            && next.load(Ordering::SeqCst) < sources.len()
            && !handle.cancel.load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        if handle.cancel.load(Ordering::SeqCst) || next.load(Ordering::SeqCst) >= sources.len() {
            break;
        }
        let index = next.fetch_add(1, Ordering::SeqCst);
        let Some(source) = sources.get(index) else {
            break;
        };
        if connections.is_none() {
            let metadata = Connection::open(fs_path(database_path)).map_err(database_error)?;
            metadata
                .busy_timeout(Duration::from_secs(5))
                .map_err(database_error)?;
            metadata
                .execute_batch(
                    "PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-8192;",
                )
                .map_err(database_error)?;
            let cache =
                waveform_cache::open_worker(&waveform_cache::cache_path_for(database_path))?;
            connections = Some((metadata, cache));
        }
        let (metadata, cache) = connections
            .as_ref()
            .expect("active waveform connections initialized");
        let cached = waveform_cache::read(
            &cache,
            &source.path,
            source.size_bytes,
            source.mtime_ns,
            LIST_WAVEFORM_POINTS,
        )
        .ok()
        .flatten();
        let parsed = if let Some(cached) = cached {
            Ok((cached.seconds, cached.sample_rate, cached.channels, None))
        } else {
            audio::parse_audio_waveform_cancellable(&source.path, LIST_WAVEFORM_POINTS, || {
                wait_for_foreground(handle).is_err()
            })
            .map(|parsed| {
                (
                    parsed.seconds,
                    parsed.sample_rate,
                    parsed.channels,
                    Some(WaveformEnvelope {
                        min: parsed.min,
                        max: parsed.max,
                    }),
                )
            })
        };
        // Scans/root removal cancel this task. Do not enter a fresh write while
        // another library operation is replacing the indexed source snapshot.
        if handle.cancel.load(Ordering::SeqCst) {
            break;
        }
        let _write_guard = write_gate
            .lock()
            .map_err(|_| "波形缓存写入锁已损坏".to_string())?;
        if handle.cancel.load(Ordering::SeqCst) {
            break;
        }
        if !source_still_current(&metadata, source)? {
            update_warmup_progress(handle, |progress| {
                progress.processed += 1;
                progress.errors += 1;
                progress.elapsed_ms = started.elapsed().as_millis();
            });
            continue;
        }
        let record = match parsed {
            Ok((seconds, sample_rate, channels, envelope)) => {
                if let Some(envelope) = envelope {
                    waveform_cache::write(
                        &cache,
                        &source.path,
                        source.size_bytes,
                        source.mtime_ns,
                        seconds,
                        sample_rate,
                        channels,
                        &envelope,
                    )?;
                }
                TrackMetadata {
                    seconds,
                    duration: audio::format_duration(seconds),
                    sample_rate,
                    channels,
                    waveform: Vec::new(),
                    waveform_min: Vec::new(),
                    waveform_max: Vec::new(),
                    waveform_points: 0,
                    status: "ready".to_string(),
                    error: None,
                }
            }
            Err(error) => TrackMetadata {
                seconds: 0.0,
                duration: "--:--".to_string(),
                sample_rate: None,
                channels: None,
                waveform: Vec::new(),
                waveform_min: Vec::new(),
                waveform_max: Vec::new(),
                waveform_points: 0,
                status: "error".to_string(),
                error: Some(error),
            },
        };
        write_cached_metadata(&metadata, source, &record)?;
        if record.status == "error"
            && !record
                .error
                .as_deref()
                .is_some_and(audio::is_non_audio_error)
        {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            metadata.execute(
                "INSERT INTO app_index_errors(run_id,relative_path,kind,message,created_at)
                 VALUES(COALESCE((SELECT id FROM app_index_runs ORDER BY id DESC LIMIT 1),0),?1,'waveform_cache',?2,?3)",
                params![source.path.to_string_lossy(), record.error.as_deref().unwrap_or(""), now],
            ).map_err(database_error)?;
            trim_index_errors(&metadata)?;
        }
        drop(_write_guard);
        update_warmup_progress(handle, |progress| {
            progress.processed += 1;
            if record.status == "ready" {
                progress.ready += 1;
            } else if !record
                .error
                .as_deref()
                .is_some_and(audio::is_non_audio_error)
            {
                progress.errors += 1;
            }
            progress.elapsed_ms = started.elapsed().as_millis();
        });
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

pub(crate) fn repair_sources(
    database_path: &Path,
    sources: &[MetadataSource],
    handle: &MetadataWarmupHandle,
    concurrency: usize,
) -> Result<(), String> {
    let concurrency = concurrency.clamp(1, crate::storage::max_waveform_workers());
    set_worker_limit(concurrency);
    let next = AtomicUsize::new(0);
    let write_gate = Mutex::new(());
    let started = Instant::now();
    std::thread::scope(|scope| {
        let jobs = (0..concurrency.min(sources.len()))
            .map(|index| {
                let next = &next;
                let write_gate = &write_gate;
                scope.spawn(move || {
                    worker(
                        index,
                        database_path,
                        sources,
                        next,
                        write_gate,
                        handle,
                        started,
                    )
                })
            })
            .collect::<Vec<_>>();
        for job in jobs {
            job.join()
                .map_err(|_| "索引修复线程异常终止".to_string())??;
        }
        Ok(())
    })
}

pub(crate) fn run(database_path: PathBuf, roots: Vec<PathBuf>, handle: MetadataWarmupHandle) {
    let started = Instant::now();
    if let Ok((workers, _)) = crate::storage::waveform_preferences() {
        set_worker_limit(workers);
    }
    update_warmup_progress(&handle, |progress| {
        progress.kind = "waveform".to_string();
    });
    let result = (|| -> Result<(), String> {
        let prepared = prepare_sources(&database_path, &roots, &handle)?;
        update_warmup_progress(&handle, |progress| {
            progress.kind = "waveform".to_string();
            progress.status = "running".to_string();
            progress.total = prepared.total;
            progress.ready = prepared.cached;
            progress.errors = prepared.errors;
            progress.processed = prepared.cached + prepared.errors;
            progress.message =
                Some("正在后台预生成真实波形，浏览素材时优先处理可见区域".to_string());
        });
        let sources = Arc::new(prepared.pending);
        let next = AtomicUsize::new(0);
        let write_gate = Mutex::new(());
        let workers = crate::storage::max_waveform_workers().min(sources.len());
        std::thread::scope(|scope| {
            let jobs = (0..workers)
                .map(|worker_index| {
                    let sources = &sources;
                    let next = &next;
                    let write_gate = &write_gate;
                    let database_path = &database_path;
                    let handle = &handle;
                    scope.spawn(move || {
                        worker(
                            worker_index,
                            database_path,
                            sources,
                            next,
                            write_gate,
                            handle,
                            started,
                        )
                        .map_err(|error| {
                            handle.cancel.store(true, Ordering::SeqCst);
                            error
                        })
                    })
                })
                .collect::<Vec<_>>();
            for job in jobs {
                job.join()
                    .map_err(|_| "波形预生成工作线程异常终止".to_string())??;
            }
            Ok::<(), String>(())
        })?;
        Ok(())
    })();
    update_warmup_progress(&handle, |progress| {
        progress.elapsed_ms = started.elapsed().as_millis();
        if handle.cancel.load(Ordering::SeqCst)
            && result
                .as_ref()
                .err()
                .is_none_or(|error| error == "波形预生成已暂停")
        {
            progress.status = "cancelled".to_string();
            progress.message = Some("预生成已暂停，已完成波形保存在数据库中，可继续".to_string());
        } else if let Err(error) = result {
            progress.status = "failed".to_string();
            progress.message = Some(error);
        } else {
            progress.status = "completed".to_string();
            progress.message = Some(format!(
                "波形预生成完成 · 已缓存 {} 条 · {} 条读取失败",
                progress.ready, progress.errors
            ));
        }
    });
}

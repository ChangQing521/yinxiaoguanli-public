use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::audio::{parse_audio_file, parse_audio_file_for_cache};
use crate::foreground::{CountCache, DecodeRegistry, QueryLane, QueryToken};
use crate::path_identity;
use crate::search_index;
use crate::waveform_cache::{self, WaveformEnvelope, LIST_WAVEFORM_POINTS};
use rusqlite::{params, types::Value, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use walkdir::WalkDir;

#[path = "tag_search.rs"]
mod tag_search;

#[derive(Default)]
pub struct LibraryState {
    database: Mutex<Option<LibraryDatabase>>,
    open_gate: Mutex<()>,
    query_path: Mutex<Option<PathBuf>>,
    warmup: Mutex<Option<MetadataWarmupHandle>>,
    waveform_reader: Mutex<waveform_cache::WaveformReader>,
    track_queries: QueryLane,
    folder_queries: QueryLane,
    count_queries: QueryLane,
    count_reader: Mutex<Option<QueryReader>>,
    queue_queries: QueryLane,
    queue_reader: Mutex<Option<QueryReader>>,
    track_reader: Mutex<Option<QueryReader>>,
    folder_reader: Mutex<Option<QueryReader>>,
    tree_reader: Mutex<Option<QueryReader>>,
    waveform_source_reader: Mutex<Option<QueryReader>>,
    decodes: DecodeRegistry,
}

struct QueryReader {
    database: LibraryDatabase,
    counts: CountCache,
}

struct LibraryDatabase {
    connection: Connection,
    root_path: Option<PathBuf>,
    database_path: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenLibraryRequest {
    pub database_path: String,
    pub root_path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexRequest {
    pub database_path: String,
    pub root_path: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexReport {
    pub run_id: i64,
    pub status: String,
    pub error_message: Option<String>,
    pub reconciliation_skipped: bool,
    pub examined: u64,
    pub audio_candidates: u64,
    pub added: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub missing: u64,
    pub directory_errors: u64,
    pub file_errors: u64,
    pub error_count: u64,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryInfo {
    pub database_path: String,
    pub root_path: Option<String>,
    pub root_paths: Vec<String>,
    pub root_available: Option<bool>,
    pub available_root_count: usize,
    pub total_files: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryFolder {
    pub id: String,
    pub name: String,
    pub path: String,
    pub source_path: Option<String>,
    pub count: i64,
    pub has_children: bool,
    pub is_root: bool,
    pub available: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRequest {
    #[serde(default)]
    pub generation: Option<u64>,
    #[serde(default)]
    pub after_id: Option<i64>,
    #[serde(default)]
    pub page_cursor: Option<crate::paging::PageCursor>,
    pub query: String,
    pub folder: String,
    pub tag: String,
    pub favorite_only: bool,
    pub type_filter: Option<String>,
    pub min_seconds: Option<f64>,
    pub max_seconds: Option<f64>,
    pub metadata_status: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackRecord {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub folder: String,
    #[serde(rename = "type")]
    pub file_type: String,
    pub duration: String,
    pub seconds: f64,
    pub note: String,
    pub tags: Vec<String>,
    pub favorite: bool,
    pub color: String,
    #[serde(skip_serializing_if = "vec_is_empty")]
    pub waveform: Vec<f64>,
    #[serde(skip_serializing_if = "vec_is_empty")]
    pub waveform_min: Vec<f32>,
    #[serde(skip_serializing_if = "vec_is_empty")]
    pub waveform_max: Vec<f32>,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub waveform_points: usize,
    #[serde(skip_serializing_if = "is_false")]
    pub waveform_ready: bool,
    pub source_path: Option<String>,
    pub metadata_status: String,
    pub metadata_error: Option<String>,
}

fn vec_is_empty<T>(value: &Vec<T>) -> bool {
    value.is_empty()
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TrackMetadata {
    pub seconds: f64,
    pub duration: String,
    pub waveform: Vec<f64>,
    pub waveform_min: Vec<f32>,
    pub waveform_max: Vec<f32>,
    pub waveform_points: usize,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TagSummary {
    pub tag: String,
    pub count: i64,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct IndexErrorRecord {
    pub id: i64,
    pub run_id: i64,
    pub path: String,
    pub kind: String,
    pub message: String,
    pub created_at: i64,
}

struct PendingIndexError {
    path: String,
    kind: String,
    message: String,
}

const MAX_PENDING_INDEX_ERRORS: usize = 10_000;
const MAX_STORED_INDEX_ERRORS: i64 = 10_000;
const MAX_METADATA_RETRY_COUNT: i64 = 3;

/// Process-wide scan gate: at most one index build may run at a time.
static SCAN_GATE: Mutex<()> = Mutex::new(());

struct ScanGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

impl ScanGuard {
    fn try_acquire() -> Result<Self, String> {
        SCAN_GATE
            .try_lock()
            .map(ScanGuard)
            .map_err(|_| "已有索引任务正在进行，无法同时扫描".to_string())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub tracks: Vec<TrackRecord>,
    pub total: i64,
    pub has_more: bool,
    pub next_cursor: Option<i64>,
    pub next_page_cursor: Option<crate::paging::PageCursor>,
    pub revision: Option<crate::paging::Revision>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveformRequest {
    #[serde(default)]
    pub request_id: Option<u64>,
    pub ids: Vec<i64>,
    pub points: Option<u32>,
    #[serde(default)]
    pub cache_only: bool,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WaveformRecord {
    pub id: i64,
    pub seconds: f64,
    pub duration: String,
    pub waveform_min: Vec<f32>,
    pub waveform_max: Vec<f32>,
    pub waveform_points: usize,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WaveformResponse {
    pub records: Vec<WaveformRecord>,
}

#[derive(Debug, Clone)]
pub struct MetadataSource {
    pub track_id: i64,
    pub path: PathBuf,
    pub size_bytes: i64,
    pub mtime_ns: i64,
}

#[derive(Clone)]
pub struct MetadataWarmupHandle {
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) progress: Arc<Mutex<MetadataWarmupProgress>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataWarmupProgress {
    pub kind: String,
    pub status: String,
    pub total: u64,
    pub processed: u64,
    pub ready: u64,
    pub errors: u64,
    pub elapsed_ms: u128,
    pub message: Option<String>,
}

impl Default for MetadataWarmupProgress {
    fn default() -> Self {
        Self {
            kind: "metadata".to_string(),
            status: "idle".to_string(),
            total: 0,
            processed: 0,
            ready: 0,
            errors: 0,
            elapsed_ms: 0,
            message: None,
        }
    }
}

fn read_cached_metadata(
    connection: &Connection,
    source: &MetadataSource,
) -> Result<Option<TrackMetadata>, String> {
    let cached = connection
        .query_row(
            "SELECT duration, seconds, waveform_json, sample_rate, channels, status, error
             FROM app_audio_metadata
             WHERE track_id = ?1 AND size_bytes = ?2 AND mtime_ns = ?3",
            params![source.track_id, source.size_bytes, source.mtime_ns],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<u32>>(3)?,
                    row.get::<_, Option<u16>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()
        .map_err(database_error)?;

    let Some((duration, seconds, _waveform_json, sample_rate, channels, status, error)) = cached
    else {
        return Ok(None);
    };
    Ok(Some(TrackMetadata {
        seconds,
        duration,
        waveform: Vec::new(),
        waveform_min: Vec::new(),
        waveform_max: Vec::new(),
        waveform_points: 0,
        sample_rate,
        channels,
        status,
        error: (!error.is_empty()).then_some(error),
    }))
}

fn is_unreadable_audio_error(error: &str) -> bool {
    error.starts_with("无法读取音频文件")
}

pub(crate) fn write_cached_metadata(
    connection: &Connection,
    source: &MetadataSource,
    metadata: &TrackMetadata,
) -> Result<(), String> {
    if metadata
        .error
        .as_deref()
        .is_some_and(crate::audio::is_non_audio_error)
    {
        return exclude_non_audio_source(connection, source, metadata.error.as_deref().unwrap());
    }
    let was_error: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM app_audio_metadata WHERE track_id=?1 AND status='error')",
            params![source.track_id],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if was_error || matches!(metadata.status.as_str(), "error" | "ready") {
        clear_source_errors(connection, source)?;
    }
    let waveform_json = serde_json::to_string(&metadata.waveform)
        .map_err(|error| format!("波形缓存序列化失败：{error}"))?;
    let error_message = metadata.error.clone().unwrap_or_default();
    // Transient open failures keep a retry budget so a permanently broken file
    // cannot starve warmup forever; any other write resets the budget.
    let initial_retry_count =
        if metadata.status == "error" && is_unreadable_audio_error(&error_message) {
            1
        } else {
            0
        };
    connection
        .execute(
            "INSERT INTO app_audio_metadata(
               track_id, size_bytes, mtime_ns, duration, seconds, waveform_json,
               sample_rate, channels, status, error, retry_count
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(track_id) DO UPDATE SET
               size_bytes = excluded.size_bytes,
               mtime_ns = excluded.mtime_ns,
               duration = excluded.duration,
               seconds = excluded.seconds,
               waveform_json = excluded.waveform_json,
               sample_rate = excluded.sample_rate,
               channels = excluded.channels,
               status = excluded.status,
               error = excluded.error,
               retry_count = CASE
                 WHEN excluded.status = 'error' AND excluded.error LIKE '无法读取音频文件%'
                   THEN app_audio_metadata.retry_count + 1
                 ELSE 0
               END",
            params![
                source.track_id,
                source.size_bytes,
                source.mtime_ns,
                metadata.duration,
                metadata.seconds,
                waveform_json,
                metadata.sample_rate,
                metadata.channels,
                metadata.status,
                error_message,
                initial_retry_count,
            ],
        )
        .map_err(database_error)?;
    Ok(())
}

fn clear_source_errors(connection: &Connection, source: &MetadataSource) -> Result<(), String> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT relative_path FROM files WHERE id=?1",
            params![source.track_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    let native = source.path.to_string_lossy();
    let normalized = native.replace('\\', "/");
    let plain = path_identity::strip_extended_prefix_text(&normalized);
    connection
        .execute(
            "DELETE FROM app_index_errors WHERE kind IN ('waveform_cache','audio_metadata')
        AND relative_path IN (?1,?2,?3,?4,?5)",
            params![stored, native, normalized, plain, plain.replace('/', "\\")],
        )
        .map_err(database_error)?;
    Ok(())
}

fn excluded_media_signatures(
    connection: &Connection,
) -> Result<HashMap<String, (i64, i64)>, String> {
    let mut statement = connection
        .prepare("SELECT source_key,size_bytes,mtime_ns FROM app_non_audio_sources")
        .map_err(database_error)?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))
        .map_err(database_error)?;
    rows.collect::<Result<HashMap<_, _>, _>>()
        .map_err(database_error)
}

/// Confirmed web documents and video-only files leave the searchable index.
/// Keep their signature and user annotations so rescans neither re-add them nor
/// retry unchanged content. Changed content can be indexed again.
fn exclude_non_audio_source(
    connection: &Connection,
    source: &MetadataSource,
    reason: &str,
) -> Result<(), String> {
    if !source_still_current(connection, source)? {
        return Ok(());
    }
    connection
        .execute_batch("SAVEPOINT exclude_media;")
        .map_err(database_error)?;
    let result = (|| {
        let (mut directory, stored_path): (Option<i64>, String) = connection
            .query_row(
                "SELECT directory_id,relative_path FROM files WHERE id=?1",
                params![source.track_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(database_error)?;
        clear_source_errors(connection, source)?;
        connection.execute("INSERT INTO app_non_audio_sources(source_key,size_bytes,mtime_ns,reason,original_id,stored_path)
            VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(source_key) DO UPDATE SET size_bytes=excluded.size_bytes,mtime_ns=excluded.mtime_ns,reason=excluded.reason,original_id=excluded.original_id,stored_path=excluded.stored_path",
            params![path_identity::canonical_compare_key(&source.path), source.size_bytes, source.mtime_ns, reason, source.track_id, stored_path]).map_err(database_error)?;
        for sql in [
            "DELETE FROM files_fts WHERE rowid=?1",
            "DELETE FROM file_name_grams WHERE file_id=?1",
            "DELETE FROM app_audio_metadata WHERE track_id=?1",
            "DELETE FROM files WHERE id=?1",
        ] {
            connection
                .execute(sql, params![source.track_id])
                .map_err(database_error)?;
        }
        while let Some(id) = directory {
            let (parent, count): (Option<i64>, i64) = connection
                .query_row(
                    "SELECT parent_id,descendant_count FROM directories WHERE id=?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(database_error)?;
            connection.execute("UPDATE directories SET descendant_count=MAX(0,descendant_count-1),
                has_children=EXISTS(SELECT 1 FROM directories child WHERE child.parent_id=?1 AND child.descendant_count>0) WHERE id=?1",params![id]).map_err(database_error)?;
            if count <= 1 && parent.is_some() {
                connection
                    .execute(
                        "DELETE FROM directory_name_grams WHERE directory_id=?1",
                        params![id],
                    )
                    .map_err(database_error)?;
                connection
                    .execute("DELETE FROM directories WHERE id=?1", params![id])
                    .map_err(database_error)?;
            }
            directory = parent;
        }
        Ok(())
    })();
    if result.is_ok() {
        connection
            .execute_batch("RELEASE exclude_media;")
            .map_err(database_error)?;
    } else {
        let _ = connection.execute_batch("ROLLBACK TO exclude_media; RELEASE exclude_media;");
    }
    result
}

pub(crate) fn warmup_progress_snapshot(
    handle: &MetadataWarmupHandle,
) -> Result<MetadataWarmupProgress, String> {
    handle
        .progress
        .lock()
        .map_err(|_| "元数据补齐进度锁已损坏".to_string())
        .map(|progress| progress.clone())
}

pub(crate) fn update_warmup_progress(
    handle: &MetadataWarmupHandle,
    update: impl FnOnce(&mut MetadataWarmupProgress),
) {
    if let Ok(mut progress) = handle.progress.lock() {
        update(&mut progress);
    }
}

fn warmup_is_active(status: &str) -> bool {
    matches!(status, "starting" | "running")
}

fn cancel_existing_warmup(state: &&LibraryState) -> Result<(), String> {
    let warmup = state
        .warmup
        .lock()
        .map_err(|_| "元数据补齐任务锁已损坏".to_string())?;
    if let Some(handle) = warmup.as_ref() {
        let active = handle
            .progress
            .lock()
            .map(|progress| warmup_is_active(&progress.status))
            .unwrap_or(false);
        if active {
            handle.cancel.store(true, Ordering::SeqCst);
        }
    }
    Ok(())
}

fn is_absolute_file_key(relative_path: &str) -> bool {
    path_identity::is_absolute_key(relative_path)
}

fn resolve_source_path(roots: &[PathBuf], relative_path: &str) -> PathBuf {
    path_identity::resolve_source_uri(relative_path, roots)
}

pub(crate) fn collect_pending_metadata_sources(
    database_path: &Path,
    roots: &[PathBuf],
) -> Result<Vec<MetadataSource>, String> {
    if !roots.iter().any(|root| filesystem_path(root).is_dir()) {
        return Err("素材源盘当前不可用，无法开始元数据补齐".to_string());
    }

    let connection = Connection::open(filesystem_path(database_path)).map_err(database_error)?;
    connection
        .busy_timeout(Duration::from_secs(3))
        .map_err(database_error)?;
    ensure_local_state_schema(&connection)?;
    let mut statement = connection
        .prepare(
            "SELECT f.id, f.relative_path, f.size_bytes, f.mtime_ns
             FROM files f
             LEFT JOIN app_audio_metadata m ON m.track_id = f.id
             WHERE f.extension IN (
                 'wav', 'wave', 'aif', 'aiff', 'mp3', 'flac', 'm4a', 'mp4', 'wma',
                 'ogg', 'oga', 'opus', 'aac', 'ape', 'caf', 'mka', 'mp2', 'amr'
             )
             AND (
                 m.track_id IS NULL
                 OR m.size_bytes != f.size_bytes
                 OR m.mtime_ns != f.mtime_ns
                 OR (
                     m.status = 'error'
                     AND m.error LIKE '无法读取音频文件%'
                     AND m.retry_count < ?1
                 )
             )
             ORDER BY f.id",
        )
        .map_err(database_error)?;
    let rows = statement
        .query_map(params![MAX_METADATA_RETRY_COUNT], |row| {
            let relative_path: String = row.get(1)?;
            Ok(MetadataSource {
                track_id: row.get(0)?,
                path: resolve_source_path(roots, &relative_path),
                size_bytes: row.get(2)?,
                mtime_ns: row.get(3)?,
            })
        })
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

pub(crate) fn source_still_current(
    connection: &Connection,
    source: &MetadataSource,
) -> Result<bool, String> {
    connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM files
               WHERE id = ?1 AND size_bytes = ?2 AND mtime_ns = ?3
             )",
            params![source.track_id, source.size_bytes, source.mtime_ns],
            |row| row.get(0),
        )
        .map_err(database_error)
}

pub(crate) fn log_import_waveform_errors(
    connection: &Connection,
    roots: &[PathBuf],
    errors: &[(MetadataSource, String)],
) -> Result<(), String> {
    let absolute_keys = uses_absolute_file_keys(connection)?;
    let transaction = connection.unchecked_transaction().map_err(database_error)?;
    for (source, error) in errors {
        let Some(root) = roots
            .iter()
            .find(|root| path_identity::is_under_roots(&source.path, std::slice::from_ref(*root)))
        else {
            continue;
        };
        let key =
            path_identity::relative_key_for(&filesystem_path(root), &source.path, absolute_keys);
        let id: Option<i64> = transaction
            .query_row(
                "SELECT id FROM files WHERE relative_path=?1 AND size_bytes=?2 AND mtime_ns=?3",
                params![key, source.size_bytes, source.mtime_ns],
                |row| row.get(0),
            )
            .optional()
            .map_err(database_error)?;
        let Some(track_id) = id else {
            continue;
        };
        let source = MetadataSource {
            track_id,
            ..source.clone()
        };
        write_cached_metadata(
            &transaction,
            &source,
            &TrackMetadata {
                seconds: 0.0,
                duration: "--:--".to_string(),
                sample_rate: None,
                channels: None,
                waveform: Vec::new(),
                waveform_min: Vec::new(),
                waveform_max: Vec::new(),
                waveform_points: 0,
                status: "error".to_string(),
                error: Some(error.clone()),
            },
        )?;
        if crate::audio::is_non_audio_error(error) {
            continue;
        }
        transaction.execute("INSERT INTO app_index_errors(run_id,relative_path,kind,message,created_at)
            VALUES(COALESCE((SELECT id FROM app_index_runs ORDER BY id DESC LIMIT 1),0),?1,'waveform_cache',?2,?3)",
            params![key, error, unix_timestamp()]).map_err(database_error)?;
    }
    trim_index_errors(&transaction)?;
    transaction.commit().map_err(database_error)
}

fn metadata_for_parse(source: &MetadataSource) -> TrackMetadata {
    match parse_audio_file_for_cache(&source.path) {
        Ok(parsed) => TrackMetadata {
            seconds: parsed.seconds,
            duration: parsed.duration,
            waveform: Vec::new(),
            waveform_min: Vec::new(),
            waveform_max: Vec::new(),
            waveform_points: 0,
            sample_rate: parsed.sample_rate,
            channels: parsed.channels,
            status: "ready".to_string(),
            error: None,
        },
        Err(error) => TrackMetadata {
            seconds: 0.0,
            duration: "--:--".to_string(),
            waveform: Vec::new(),
            waveform_min: Vec::new(),
            waveform_max: Vec::new(),
            waveform_points: 0,
            sample_rate: None,
            channels: None,
            status: "error".to_string(),
            error: Some(error),
        },
    }
}

pub(crate) fn run_metadata_warmup(
    database_path: PathBuf,
    sources: Vec<MetadataSource>,
    handle: MetadataWarmupHandle,
) {
    let started = Instant::now();
    let total = sources.len() as u64;
    update_warmup_progress(&handle, |progress| {
        progress.status = "running".to_string();
        progress.total = total;
        progress.processed = 0;
        progress.ready = 0;
        progress.errors = 0;
        progress.elapsed_ms = 0;
        progress.message = None;
    });

    if total == 0 {
        update_warmup_progress(&handle, |progress| {
            progress.status = "completed".to_string();
            progress.elapsed_ms = started.elapsed().as_millis();
            progress.message = Some("没有需要补齐的音频元数据".to_string());
        });
        return;
    }
    if handle.cancel.load(Ordering::SeqCst) {
        update_warmup_progress(&handle, |progress| {
            progress.status = "cancelled".to_string();
            progress.elapsed_ms = started.elapsed().as_millis();
            progress.message = Some("元数据补齐已取消".to_string());
        });
        return;
    }

    let setup_result = (|| -> Result<(), String> {
        let connection =
            Connection::open(filesystem_path(&database_path)).map_err(database_error)?;
        connection
            .busy_timeout(Duration::from_secs(3))
            .map_err(database_error)?;
        let journal_mode: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(database_error)?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            connection
                .execute_batch("PRAGMA journal_mode = WAL;")
                .map_err(database_error)?;
        }
        connection
            .execute_batch("PRAGMA synchronous = NORMAL;")
            .map_err(database_error)?;
        ensure_local_state_schema(&connection)
    })();
    if let Err(error) = setup_result {
        update_warmup_progress(&handle, |progress| {
            progress.status = "failed".to_string();
            progress.elapsed_ms = started.elapsed().as_millis();
            progress.message = Some(error);
        });
        return;
    }

    let sources = Arc::new(sources);
    let next_index = Arc::new(AtomicUsize::new(0));
    let worker_count = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get().min(6))
        .unwrap_or(4)
        .min(sources.len())
        .max(1);
    let write_gate = Arc::new(Mutex::new(()));

    let worker_results = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..worker_count)
            .map(|_| {
                let database_path = database_path.clone();
                let sources = Arc::clone(&sources);
                let next_index = Arc::clone(&next_index);
                let write_gate = Arc::clone(&write_gate);
                let handle = handle.clone();
                scope.spawn(move || -> Result<(), String> {
                    let connection = Connection::open(filesystem_path(&database_path))
                        .map_err(database_error)?;
                    connection
                        .busy_timeout(Duration::from_secs(3))
                        .map_err(database_error)?;
                    connection
                        .execute_batch("PRAGMA synchronous = NORMAL;")
                        .map_err(database_error)?;
                    let run_id: i64 = connection
                        .query_row(
                            "SELECT COALESCE((SELECT id FROM app_index_runs ORDER BY id DESC LIMIT 1), 0)",
                            [],
                            |row| row.get(0),
                        )
                        .map_err(database_error)?;

                    loop {
                        if handle.cancel.load(Ordering::SeqCst) {
                            break;
                        }
                        let index = next_index.fetch_add(1, Ordering::SeqCst);
                        let Some(source) = sources.get(index) else {
                            break;
                        };
                        let metadata = metadata_for_parse(source);
                        let _write_guard = write_gate
                            .lock()
                            .map_err(|_| "metadata warmup write gate poisoned".to_string())?;
                        // The source may have been rescanned, renamed, or replaced
                        // while parsing; never write a stale cache row.
                        if !source_still_current(&connection, source)? {
                            drop(_write_guard);
                            update_warmup_progress(&handle, |progress| {
                                progress.processed = progress.processed.saturating_add(1);
                                progress.elapsed_ms = started.elapsed().as_millis();
                            });
                            continue;
                        }
                        write_cached_metadata(&connection, source, &metadata)?;
                        if metadata.status == "error" && !metadata.error.as_deref().is_some_and(crate::audio::is_non_audio_error) {
                            connection
                                .execute(
                                    "INSERT INTO app_index_errors(run_id, relative_path, kind, message, created_at)
                                     VALUES (?1, ?2, 'audio_metadata', ?3, ?4)",
                                    params![
                                        run_id,
                                        source.path.to_string_lossy(),
                                        metadata.error.clone().unwrap_or_default(),
                                        unix_timestamp(),
                                    ],
                                )
                                .map_err(database_error)?;
                            trim_index_errors(&connection)?;
                        }
                        drop(_write_guard);
                        update_warmup_progress(&handle, |progress| {
                            progress.processed = progress.processed.saturating_add(1);
                            if metadata.status == "ready" {
                                progress.ready = progress.ready.saturating_add(1);
                            } else if !metadata.error.as_deref().is_some_and(crate::audio::is_non_audio_error) {
                                progress.errors = progress.errors.saturating_add(1);
                            }
                            progress.elapsed_ms = started.elapsed().as_millis();
                        });
                    }
                    Ok(())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(result) => result,
                Err(_) => Err("元数据补齐工作线程异常终止".to_string()),
            })
            .collect::<Vec<_>>()
    });

    let fatal_error = worker_results.into_iter().find_map(Result::err);
    update_warmup_progress(&handle, |progress| {
        progress.elapsed_ms = started.elapsed().as_millis();
        if let Some(error) = fatal_error {
            handle.cancel.store(true, Ordering::SeqCst);
            progress.status = "failed".to_string();
            progress.message = Some(error);
        } else if handle.cancel.load(Ordering::SeqCst) {
            progress.status = "cancelled".to_string();
            progress.message = Some("元数据补齐已取消".to_string());
        } else {
            progress.status = "completed".to_string();
            progress.message = if progress.errors > 0 {
                Some(format!(
                    "{} 条素材解析失败，已记录到错误列表",
                    progress.errors
                ))
            } else {
                Some("音频时长已补齐".to_string())
            };
        }
    });
}

pub fn default_library_database_path() -> Result<String, String> {
    Ok(crate::storage::paths()?
        .database_path
        .to_string_lossy()
        .into_owned())
}

fn migrate_storage_directory(
    state: &&LibraryState,
    path: String,
) -> Result<crate::storage::StorageSettings, String> {
    let _scan = ScanGuard::try_acquire()?;
    let warmup = state
        .warmup
        .lock()
        .map_err(|_| "元数据补齐任务锁已损坏".to_string())?;
    if let Some(handle) = warmup.as_ref() {
        if warmup_is_active(&warmup_progress_snapshot(handle)?.status) {
            return Err("后台音频任务进行中，请完成或暂停后再迁移数据目录".to_string());
        }
    }

    let target_input = PathBuf::from(path.trim());
    let current = crate::storage::paths()?;
    let database = state
        .database
        .lock()
        .map_err(|_| "索引库锁已损坏".to_string())?;
    let roots = if let Some(open) = database.as_ref() {
        if open.database_path != current.database_path {
            return Err("当前打开的索引库与数据目录设置不一致".to_string());
        }
        stored_library_roots(&open.connection)?
    } else {
        Vec::new()
    };
    let target = crate::storage::validate_destination(&target_input, &roots)?;
    let destination = crate::storage::paths_for(target)?;
    if path_identity::canonical_compare_key(&current.data_directory)
        == path_identity::canonical_compare_key(&destination.data_directory)
    {
        return Ok(crate::storage::details(&current, false));
    }
    if destination.database_path.exists() || destination.waveform_path.exists() {
        return Err("目标文件夹已包含声库数据，请选择其他文件夹".to_string());
    }

    let migrate = (|| -> Result<(), String> {
        if let Some(open) = database.as_ref() {
            crate::storage::snapshot_sqlite(&open.connection, &destination.database_path)?;
        } else {
            crate::storage::snapshot_sqlite_file(
                &current.database_path,
                &destination.database_path,
            )?;
        }
        crate::storage::snapshot_sqlite_file(&current.waveform_path, &destination.waveform_path)?;
        std::fs::create_dir_all(&destination.temporary_directory)
            .map_err(|error| format!("创建新临时目录失败：{error}"))?;
        std::fs::create_dir_all(&destination.webview_directory)
            .map_err(|error| format!("创建新 WebView 数据目录失败：{error}"))?;
        crate::storage::persist_directory(&destination.data_directory)
    })();
    if let Err(error) = migrate {
        // Both paths were absent before this call. Remove only copies created
        // by this migration; the source database and current setting remain.
        for created in [&destination.database_path, &destination.waveform_path] {
            if created.is_file() {
                let _ = std::fs::remove_file(created);
            }
        }
        return Err(error);
    }
    Ok(crate::storage::details(&destination, true))
}

/// Warmup service entry: start a background metadata hydration pass.
pub(crate) fn warmup_service_start(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
    let (database_path, root_paths) = {
        let database = state
            .database
            .lock()
            .map_err(|_| "索引库锁已损坏".to_string())?;
        let database = database
            .as_ref()
            .ok_or_else(|| "素材库尚未初始化".to_string())?;
        let root_paths = stored_library_roots(&database.connection)?;
        if root_paths.is_empty() {
            return Err("请先添加音效文件夹".to_string());
        }
        (database.database_path.clone(), root_paths)
    };
    if !root_paths.iter().any(|root| filesystem_path(root).is_dir()) {
        return Err("素材源盘当前不可用，无法开始元数据补齐".to_string());
    }

    let handle = MetadataWarmupHandle {
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(Mutex::new(MetadataWarmupProgress {
            status: "starting".to_string(),
            ..MetadataWarmupProgress::default()
        })),
    };
    {
        let mut warmup = state
            .warmup
            .lock()
            .map_err(|_| "元数据补齐任务锁已损坏".to_string())?;
        if let Some(existing) = warmup.as_ref() {
            let active = existing
                .progress
                .lock()
                .map(|progress| warmup_is_active(&progress.status))
                .unwrap_or(false);
            if active {
                return Err("已有元数据补齐任务正在运行".to_string());
            }
        }
        *warmup = Some(handle.clone());
    }

    let task_handle = handle.clone();
    crate::runtime::spawn_blocking(move || {
        if task_handle.cancel.load(Ordering::SeqCst) {
            update_warmup_progress(&task_handle, |progress| {
                progress.status = "cancelled".to_string();
                progress.message = Some("元数据补齐已取消".to_string());
            });
            return;
        }
        match crate::services::ScanService::collect_metadata_sources(&database_path, &root_paths) {
            Ok(sources) => crate::services::WarmupService::run(database_path, sources, task_handle),
            Err(error) => update_warmup_progress(&task_handle, |progress| {
                progress.status = "failed".to_string();
                progress.message = Some(error);
            }),
        }
    });

    warmup_progress_snapshot(&handle)
}

/// Warmup service entry: snapshot of the current task progress.
pub(crate) fn warmup_service_status(
    state: &LibraryState,
) -> Result<MetadataWarmupProgress, String> {
    let warmup = state
        .warmup
        .lock()
        .map_err(|_| "元数据补齐任务锁已损坏".to_string())?;
    match warmup.as_ref() {
        Some(handle) => warmup_progress_snapshot(handle),
        None => Ok(MetadataWarmupProgress::default()),
    }
}

/// Warmup service entry: request cancellation of an active pass.
pub(crate) fn warmup_service_cancel(
    state: &LibraryState,
) -> Result<MetadataWarmupProgress, String> {
    let warmup = state
        .warmup
        .lock()
        .map_err(|_| "元数据补齐任务锁已损坏".to_string())?;
    let Some(handle) = warmup.as_ref() else {
        return Ok(MetadataWarmupProgress::default());
    };
    let active = handle
        .progress
        .lock()
        .map(|progress| warmup_is_active(&progress.status))
        .unwrap_or(false);
    if active {
        handle.cancel.store(true, Ordering::SeqCst);
        update_warmup_progress(handle, |progress| {
            progress.message = Some(
                if progress.kind == "waveform" {
                    "正在暂停预生成，已完成的波形会保留…"
                } else {
                    "正在取消元数据补齐…"
                }
                .to_string(),
            );
        });
    }
    warmup_progress_snapshot(handle)
}

pub async fn start_metadata_warmup(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
    crate::services::WarmupService::start(state)
}

pub fn metadata_warmup_status(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
    crate::services::WarmupService::status(state)
}

pub fn cancel_metadata_warmup(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
    crate::services::WarmupService::cancel(state)
}

fn start_waveform_warmup_impl(
    state: &&LibraryState,
    save_preference: bool,
) -> Result<MetadataWarmupProgress, String> {
    let _scan = ScanGuard::try_acquire()?;
    let (database_path, roots) = {
        let database = state
            .database
            .lock()
            .map_err(|_| "索引库锁已损坏".to_string())?;
        let database = database.as_ref().ok_or("素材库尚未初始化")?;
        (
            database.database_path.clone(),
            stored_library_roots(&database.connection)?,
        )
    };
    if roots.is_empty() {
        return Err("请先添加素材文件夹".to_string());
    }
    if roots.iter().any(|root| !filesystem_path(root).is_dir()) {
        return Err("部分素材目录离线，请连接源盘后继续预生成".to_string());
    }
    let handle = MetadataWarmupHandle {
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(Mutex::new(MetadataWarmupProgress {
            kind: "waveform".to_string(),
            status: "starting".to_string(),
            message: Some("正在检查已有波形缓存…".to_string()),
            ..MetadataWarmupProgress::default()
        })),
    };
    {
        let mut warmup = state
            .warmup
            .lock()
            .map_err(|_| "后台任务锁已损坏".to_string())?;
        if let Some(existing) = warmup.as_ref() {
            let progress = warmup_progress_snapshot(existing)?;
            if warmup_is_active(&progress.status) {
                if progress.kind == "waveform" {
                    return Ok(progress);
                }
                return Err("已有音频补齐任务正在进行".to_string());
            }
        }
        if save_preference {
            crate::storage::set_precompute_enabled(true)?;
        }
        *warmup = Some(handle.clone());
    }
    let task_handle = handle.clone();
    crate::runtime::spawn_blocking(move || {
        crate::waveform_warmup::run(database_path, roots, task_handle);
    });
    warmup_progress_snapshot(&handle)
}

fn cancel_warmup_for_database_change(state: &&LibraryState, path: &Path) -> Result<(), String> {
    let changed = state
        .database
        .lock()
        .map_err(|_| "索引库锁已损坏")?
        .as_ref()
        .is_some_and(|db| {
            path_identity::canonical_compare_key(&db.database_path)
                != path_identity::canonical_compare_key(path)
        });
    if changed {
        cancel_existing_warmup(state)?;
    }
    Ok(())
}

pub fn start_waveform_warmup(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
    start_waveform_warmup_impl(&state, true)
}

pub fn pause_waveform_warmup(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
    crate::storage::set_precompute_enabled(false)?;
    warmup_service_cancel(state)
}

pub fn library_info(state: &LibraryState) -> Result<LibraryInfo, String> {
    with_database(&state, |database| {
        let root_paths = stored_library_roots(&database.connection)?;
        Ok(LibraryInfo {
            database_path: database.database_path.to_string_lossy().into_owned(),
            root_path: database
                .root_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            root_paths: root_paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            root_available: database
                .root_path
                .as_ref()
                .map(|path| filesystem_path(path).is_dir()),
            available_root_count: root_paths
                .iter()
                .filter(|path| filesystem_path(path).is_dir())
                .count(),
            total_files: count_files(&database.connection)?,
        })
    })
}

pub fn remove_library_root(state: &LibraryState, root_path: String) -> Result<LibraryInfo, String> {
    cancel_existing_warmup(&state)?;
    let _scan_guard = ScanGuard::try_acquire()?;
    let requested_root = PathBuf::from(root_path.trim());
    if requested_root.as_os_str().is_empty() {
        return Err("要移除的素材目录不能为空".to_string());
    }

    let mut database = state
        .database
        .lock()
        .map_err(|_| "索引库锁已损坏".to_string())?;
    let database = database
        .as_mut()
        .ok_or_else(|| "素材库尚未初始化".to_string())?;
    remove_library_root_from_database(database, &requested_root)?;
    database.root_path = stored_library_roots(&database.connection)?.first().cloned();
    let root_paths = stored_library_roots(&database.connection)?;
    let root_path = database.root_path.clone();
    Ok(LibraryInfo {
        database_path: database.database_path.to_string_lossy().into_owned(),
        root_path: root_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        root_paths: root_paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        root_available: root_path
            .as_ref()
            .map(|path| filesystem_path(path).is_dir()),
        available_root_count: root_paths
            .iter()
            .filter(|path| filesystem_path(path).is_dir())
            .count(),
        total_files: count_files(&database.connection)?,
    })
}

pub fn cancel_query(state: &LibraryState, stream: String, generation: u64) -> Result<(), String> {
    match stream.as_str() {
        "tracks" => state.track_queries.cancel(Some(generation)),
        "folders" => state.folder_queries.cancel(Some(generation)),
        _ => return Err("未知查询通道".into()),
    }
    Ok(())
}

pub fn cancel_waveform_load(state: &LibraryState, request_id: u64) {
    state.decodes.cancel(request_id);
}

pub fn toggle_favorite(state: &LibraryState, id: i64) -> Result<bool, String> {
    with_database(&state, |database| {
        let current: i64 = database
            .connection
            .query_row(
                "SELECT favorite FROM app_favorites WHERE track_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(database_error)?
            .unwrap_or(0);
        let next = if current == 0 { 1 } else { 0 };
        database
            .connection
            .execute(
                "INSERT INTO app_favorites(track_id, favorite) VALUES (?1, ?2)
             ON CONFLICT(track_id) DO UPDATE SET favorite = excluded.favorite",
                params![id, next],
            )
            .map_err(database_error)?;
        Ok(next == 1)
    })
}

pub fn update_note(state: &LibraryState, track_id: i64, note: String) -> Result<(), String> {
    with_database(&state, |database| {
        database
            .connection
            .execute(
                "INSERT INTO app_notes(track_id, note) VALUES (?1, ?2)
             ON CONFLICT(track_id) DO UPDATE SET note = excluded.note",
                params![track_id, note],
            )
            .map_err(database_error)?;
        Ok(())
    })
}

pub fn update_tags(state: &LibraryState, track_id: i64, tags: Vec<String>) -> Result<(), String> {
    let tags = tags
        .into_iter()
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect::<Vec<_>>();
    with_database(&state, |database| {
        let transaction = database
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let previous_tags = {
            let mut statement = transaction
                .prepare("SELECT tag FROM app_tags WHERE track_id=?1")
                .map_err(database_error)?;
            let rows = statement
                .query_map(params![track_id], |row| row.get::<_, String>(0))
                .map_err(database_error)?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(database_error)?
        };
        transaction
            .execute(
                "DELETE FROM app_tags WHERE track_id = ?1",
                params![track_id],
            )
            .map_err(database_error)?;
        for tag in &tags {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO app_tags(track_id, tag) VALUES (?1, ?2)",
                    params![track_id, tag],
                )
                .map_err(database_error)?;
        }
        for tag in &previous_tags {
            tag_search::remove_unused_tag(&transaction, tag)?;
        }
        for tag in &tags {
            tag_search::index_tag(&transaction, tag)?;
        }
        transaction.commit().map_err(database_error)?;
        Ok(())
    })
}

pub fn list_tags(state: &LibraryState) -> Result<Vec<TagSummary>, String> {
    with_database(&state, |database| {
        let mut statement = database
            .connection
            .prepare(
                "SELECT tag, COUNT(*)
                 FROM app_tags
                 GROUP BY tag
                 ORDER BY COUNT(*) DESC, tag COLLATE NOCASE",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok(TagSummary {
                    tag: row.get(0)?,
                    count: row.get(1)?,
                })
            })
            .map_err(database_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
    })
}

pub fn rename_tag(state: &LibraryState, from_tag: String, to_tag: String) -> Result<(), String> {
    let from_tag = from_tag.trim().to_string();
    let to_tag = to_tag.trim().to_string();
    if from_tag.is_empty() || to_tag.is_empty() {
        return Err("标签名称不能为空".to_string());
    }
    if from_tag == to_tag {
        return Ok(());
    }
    with_database(&state, |database| {
        let transaction = database
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        transaction
            .execute(
                "INSERT OR IGNORE INTO app_tags(track_id, tag)
                 SELECT track_id, ?2 FROM app_tags WHERE tag = ?1",
                params![from_tag, to_tag],
            )
            .map_err(database_error)?;
        transaction
            .execute("DELETE FROM app_tags WHERE tag = ?1", params![from_tag])
            .map_err(database_error)?;
        tag_search::remove_unused_tag(&transaction, &from_tag)?;
        tag_search::index_tag(&transaction, &to_tag)?;
        transaction.commit().map_err(database_error)
    })
}

pub fn delete_tag(state: &LibraryState, tag: String) -> Result<(), String> {
    let tag = tag.trim().to_string();
    if tag.is_empty() {
        return Err("标签名称不能为空".to_string());
    }
    with_database(&state, |database| {
        let transaction = database
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        transaction
            .execute("DELETE FROM app_tags WHERE tag = ?1", params![tag])
            .map_err(database_error)?;
        tag_search::remove_unused_tag(&transaction, &tag)?;
        transaction.commit().map_err(database_error)?;
        Ok(())
    })
}

pub fn list_index_errors(
    state: &LibraryState,
    limit: Option<u32>,
) -> Result<Vec<IndexErrorRecord>, String> {
    let limit = i64::from(limit.unwrap_or(100).clamp(1, 500));
    with_database(&state, |database| {
        let mut statement = database
            .connection
            .prepare(
                "SELECT id, run_id, relative_path, kind, message, created_at
                 FROM app_index_errors
                 ORDER BY id DESC
                 LIMIT ?1",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map(params![limit], |row| {
                Ok(IndexErrorRecord {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    path: row.get(2)?,
                    kind: row.get(3)?,
                    message: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })
            .map_err(database_error)?;
        let mut errors = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(database_error)?;
        let roots = stored_library_roots(&database.connection)?;
        let mut seen = errors
            .iter()
            .filter(|error| error.kind == "waveform_cache")
            .map(|error| {
                (
                    waveform_cache::source_key(&resolve_source_path(&roots, &error.path)),
                    error.message.clone(),
                )
            })
            .collect::<std::collections::HashSet<_>>();
        for (id, path, message, created_at) in waveform_cache::read_failures(
            &waveform_cache::cache_path_for(&database.database_path),
            limit,
        )? {
            let key = waveform_cache::source_key(&PathBuf::from(&path));
            if seen.insert((key, message.clone())) {
                errors.push(IndexErrorRecord {
                    id,
                    run_id: 0,
                    path,
                    kind: "waveform_cache".to_string(),
                    message,
                    created_at,
                });
            }
        }
        errors.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then(right.id.cmp(&left.id))
        });
        errors.truncate(limit as usize);
        for error in &mut errors {
            error.path = path_identity::strip_extended_prefix_text(&error.path);
        }
        Ok(errors)
    })
}

pub fn clear_index_errors(state: &LibraryState) -> Result<(), String> {
    with_database(&state, |database| {
        database
            .connection
            .execute("DELETE FROM app_index_errors", [])
            .map_err(database_error)?;
        waveform_cache::clear_failures(&waveform_cache::cache_path_for(&database.database_path))?;
        Ok(())
    })
}

pub async fn load_track_metadata(state: &LibraryState, id: i64) -> Result<TrackMetadata, String> {
    let (database_path, database_root_path, source, cached) = {
        let database = state
            .database
            .lock()
            .map_err(|_| "索引数据库锁已损坏".to_string())?;
        let database = database
            .as_ref()
            .ok_or_else(|| "尚未连接本地索引".to_string())?;
        let root_paths = stored_library_roots(&database.connection)?;
        if root_paths.is_empty() {
            return Err("请先添加音效文件夹".to_string());
        }
        let source = database
            .connection
            .query_row(
                "SELECT relative_path, size_bytes, mtime_ns FROM files WHERE id = ?1",
                params![id],
                |row| {
                    let relative_path: String = row.get(0)?;
                    Ok(MetadataSource {
                        track_id: id,
                        path: resolve_source_path(&root_paths, &relative_path),
                        size_bytes: row.get(1)?,
                        mtime_ns: row.get(2)?,
                    })
                },
            )
            .map_err(database_error)?;
        let cached = read_cached_metadata(&database.connection, &source)?;
        (
            database.database_path.clone(),
            database.root_path.clone(),
            source,
            cached,
        )
    };

    if let Some(cached) = cached {
        return Ok(cached);
    }

    let source_path = source.path.clone();
    let parsed = crate::runtime::spawn_blocking(move || parse_audio_file(&source_path))
        .await
        .map_err(|error| format!("音频解析任务异常：{error}"))?;
    let metadata = match parsed {
        Ok(parsed) => TrackMetadata {
            seconds: parsed.seconds,
            duration: parsed.duration,
            waveform: parsed.waveform,
            waveform_min: Vec::new(),
            waveform_max: Vec::new(),
            waveform_points: 0,
            sample_rate: parsed.sample_rate,
            channels: parsed.channels,
            status: "ready".to_string(),
            error: None,
        },
        Err(error) => TrackMetadata {
            seconds: 0.0,
            duration: "--:--".to_string(),
            waveform: Vec::new(),
            waveform_min: Vec::new(),
            waveform_max: Vec::new(),
            waveform_points: 0,
            sample_rate: None,
            channels: None,
            status: "error".to_string(),
            error: Some(error),
        },
    };

    let database = state
        .database
        .lock()
        .map_err(|_| "索引数据库锁已损坏".to_string())?;
    let database = database
        .as_ref()
        .ok_or_else(|| "本地索引连接已关闭".to_string())?;
    if database.database_path != database_path || database.root_path != database_root_path {
        return Ok(metadata);
    }
    write_cached_metadata(&database.connection, &source, &metadata)?;
    if metadata.status == "error"
        && !metadata
            .error
            .as_deref()
            .is_some_and(crate::audio::is_non_audio_error)
    {
        database
            .connection
            .execute(
                "INSERT INTO app_index_errors(run_id, relative_path, kind, message, created_at)
                 VALUES (COALESCE((SELECT id FROM app_index_runs ORDER BY id DESC LIMIT 1), 0), ?1, 'audio_metadata', ?2, ?3)",
                params![source.path.to_string_lossy(), metadata.error.clone().unwrap_or_default(), unix_timestamp()],
            )
            .map_err(database_error)?;
        trim_index_errors(&database.connection)?;
    }
    Ok(metadata)
}

fn read_waveform_batch(
    reader: &mut waveform_cache::WaveformReader,
    database_path: &Path,
    sources: &[MetadataSource],
    requested_points: usize,
) -> Result<WaveformResponse, String> {
    let cache_path = waveform_cache::cache_path_for(&filesystem_path(database_path));
    let Some(connection) = reader.connection(&cache_path)? else {
        return Ok(WaveformResponse {
            records: Vec::new(),
        });
    };
    let mut records = Vec::with_capacity(sources.len());
    for source in sources {
        // A damaged entry is a per-file miss, never a reason to discard the
        // other hits. Normal on-demand decoding repairs that entry afterwards.
        if let Ok(Some(cached)) = waveform_cache::read(
            connection,
            &source.path,
            source.size_bytes,
            source.mtime_ns,
            requested_points,
        ) {
            records.push(WaveformRecord {
                id: source.track_id,
                seconds: cached.seconds,
                duration: crate::audio::format_duration(cached.seconds),
                waveform_points: cached.envelope.points(),
                waveform_min: cached.envelope.min,
                waveform_max: cached.envelope.max,
                sample_rate: cached.sample_rate,
                channels: cached.channels,
                status: "ready".to_string(),
                error: None,
            });
        }
    }
    Ok(WaveformResponse { records })
}

#[cfg(test)]
fn load_waveform_batch(
    database_path: PathBuf,
    sources: Vec<MetadataSource>,
    requested_points: usize,
    cache_only: bool,
) -> Result<WaveformResponse, String> {
    load_waveform_batch_cancellable(database_path, sources, requested_points, cache_only, None)
}

fn load_waveform_batch_cancellable(
    database_path: PathBuf,
    sources: Vec<MetadataSource>,
    requested_points: usize,
    cache_only: bool,
    cancelled: Option<&AtomicBool>,
) -> Result<WaveformResponse, String> {
    let is_cancelled = || cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst));
    if is_cancelled() {
        return Err(crate::foreground::CANCELLED.into());
    }
    if cache_only {
        return read_waveform_batch(
            &mut waveform_cache::WaveformReader::default(),
            &database_path,
            &sources,
            requested_points,
        );
    }
    let cache_path = waveform_cache::cache_path_for(&filesystem_path(&database_path));
    let cache_connection = waveform_cache::open(&cache_path)?;
    let metadata_connection =
        Connection::open(filesystem_path(&database_path)).map_err(database_error)?;
    metadata_connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(database_error)?;
    let mut records = Vec::with_capacity(sources.len());

    for source in sources {
        if is_cancelled() {
            return Err(crate::foreground::CANCELLED.into());
        }
        let cached = match waveform_cache::read(
            &cache_connection,
            &source.path,
            source.size_bytes,
            source.mtime_ns,
            requested_points,
        ) {
            Ok(cached) => cached,
            Err(_) => None,
        };
        let record = if let Some(cached) = cached {
            let metadata = TrackMetadata {
                seconds: cached.seconds,
                duration: crate::audio::format_duration(cached.seconds),
                waveform: Vec::new(),
                waveform_min: cached.envelope.min.clone(),
                waveform_max: cached.envelope.max.clone(),
                waveform_points: cached.envelope.points(),
                sample_rate: cached.sample_rate,
                channels: cached.channels,
                status: "ready".to_string(),
                error: None,
            };
            // A cache write must not abort the rest of the batch.
            let metadata_ready = read_cached_metadata(&metadata_connection, &source)
                .ok()
                .flatten()
                .is_some_and(|metadata| metadata.status == "ready");
            if !metadata_ready {
                if let Err(error) = write_cached_metadata(&metadata_connection, &source, &metadata)
                {
                    eprintln!("写入音频元数据缓存失败：{error}");
                }
            }
            metadata
        } else {
            match crate::audio::parse_audio_waveform_cancellable(
                &source.path,
                requested_points,
                is_cancelled,
            ) {
                Ok(parsed) => {
                    if is_cancelled() {
                        return Err(crate::foreground::CANCELLED.into());
                    }
                    let envelope = WaveformEnvelope {
                        min: parsed.min,
                        max: parsed.max,
                    };
                    if let Err(error) = waveform_cache::write(
                        &cache_connection,
                        &source.path,
                        source.size_bytes,
                        source.mtime_ns,
                        parsed.seconds,
                        parsed.sample_rate,
                        parsed.channels,
                        &envelope,
                    ) {
                        eprintln!("写入波形缓存失败：{error}");
                    }
                    let metadata = TrackMetadata {
                        seconds: parsed.seconds,
                        duration: crate::audio::format_duration(parsed.seconds),
                        waveform: Vec::new(),
                        waveform_min: envelope.min.clone(),
                        waveform_max: envelope.max.clone(),
                        waveform_points: envelope.points(),
                        sample_rate: parsed.sample_rate,
                        channels: parsed.channels,
                        status: "ready".to_string(),
                        error: None,
                    };
                    if let Err(error) =
                        write_cached_metadata(&metadata_connection, &source, &metadata)
                    {
                        eprintln!("写入音频元数据缓存失败：{error}");
                    }
                    metadata
                }
                Err(error) => {
                    if error == crate::foreground::CANCELLED || is_cancelled() {
                        return Err(crate::foreground::CANCELLED.into());
                    }
                    let metadata = TrackMetadata {
                        seconds: 0.0,
                        duration: "--:--".to_string(),
                        waveform: Vec::new(),
                        waveform_min: Vec::new(),
                        waveform_max: Vec::new(),
                        waveform_points: 0,
                        sample_rate: None,
                        channels: None,
                        status: "error".to_string(),
                        error: Some(error),
                    };
                    if let Err(error) =
                        write_cached_metadata(&metadata_connection, &source, &metadata)
                    {
                        eprintln!("写入音频元数据缓存失败：{error}");
                    }
                    metadata
                }
            }
        };
        records.push(WaveformRecord {
            id: source.track_id,
            seconds: record.seconds,
            duration: record.duration,
            waveform_min: record.waveform_min,
            waveform_max: record.waveform_max,
            waveform_points: record.waveform_points,
            sample_rate: record.sample_rate,
            channels: record.channels,
            status: record.status,
            error: record.error,
        });
    }
    Ok(WaveformResponse { records })
}

#[cfg(test)]
fn search_database(
    database: &LibraryDatabase,
    request: &SearchRequest,
) -> Result<SearchResponse, String> {
    search_database_cached(database, request, None)
}

fn search_database_cached(
    database: &LibraryDatabase,
    request: &SearchRequest,
    counts: Option<&mut CountCache>,
) -> Result<SearchResponse, String> {
    search_database_parts(database, request, counts, true, false)
}

fn search_database_parts(
    database: &LibraryDatabase,
    request: &SearchRequest,
    mut counts: Option<&mut CountCache>,
    include_count: bool,
    count_only: bool,
) -> Result<SearchResponse, String> {
    let limit = i64::from(request.limit.unwrap_or(200).clamp(1, 500));
    let cursor_enabled = matches!(request.sort.as_deref(), None | Some("relevance"));
    let after_id = request
        .after_id
        .filter(|id| *id > 0)
        .filter(|_| cursor_enabled);
    let offset = if after_id.is_some() && request.page_cursor.is_none() {
        0
    } else {
        i64::from(request.offset.unwrap_or(0))
    };
    let normalized_sort = request.sort.as_deref().unwrap_or("relevance");
    let duration_sort = matches!(normalized_sort, "duration" | "duration_desc");
    let min_seconds = request
        .min_seconds
        .filter(|value| value.is_finite() && *value >= 0.0);
    let max_seconds = request
        .max_seconds
        .filter(|value| value.is_finite() && *value >= 0.0);
    let metadata_status = request
        .metadata_status
        .as_deref()
        .map(str::trim)
        .filter(|value| matches!(*value, "ready" | "error"));
    let metadata_filter =
        min_seconds.is_some() || max_seconds.is_some() || metadata_status.is_some();
    let type_filter = request
        .type_filter
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let folder = (request.folder != "all" && !request.folder.trim().is_empty()).then(|| {
        request
            .folder
            .trim()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string()
    });
    let query = request.query.trim();
    let unfiltered_single_term = folder.is_none()
        && request.tag.trim().is_empty()
        && !request.favorite_only
        && type_filter.is_none()
        && !metadata_filter
        && query.split_whitespace().count() == 1;
    let mut conditions = Vec::<String>::new();
    let mut values = Vec::<Value>::new();
    if !query.is_empty() {
        conditions.push(track_search_filter(query, None, &mut values));
    }
    if let Some(folder) = &folder {
        conditions.push("f.directory_id IN (WITH RECURSIVE subtree(id) AS (SELECT id FROM directories WHERE path=? UNION ALL SELECT child.id FROM directories child JOIN subtree parent ON child.parent_id=parent.id) SELECT id FROM subtree)".into());
        values.push(Value::Text(folder.clone()));
    }
    if request.favorite_only {
        conditions.push(
            "EXISTS(SELECT 1 FROM app_favorites fav WHERE fav.track_id=f.id AND fav.favorite=1)"
                .into(),
        );
    }
    if !request.tag.trim().is_empty() {
        conditions.push(
            "EXISTS(SELECT 1 FROM app_tags tags WHERE tags.track_id=f.id AND tags.tag=?)".into(),
        );
        values.push(Value::Text(request.tag.trim().into()));
    }
    if let Some(extension) = type_filter {
        conditions.push("UPPER(f.extension)=?".into());
        values.push(Value::Text(extension.to_ascii_uppercase()));
    }
    if let Some(seconds) = min_seconds {
        conditions.push("COALESCE(audio_meta.seconds,0)>=?".into());
        values.push(Value::Real(seconds));
    }
    if let Some(seconds) = max_seconds {
        conditions.push("COALESCE(audio_meta.seconds,0)<=?".into());
        values.push(Value::Real(seconds));
    }
    if let Some(status) = metadata_status {
        conditions.push("COALESCE(audio_meta.status,'pending')=?".into());
        values.push(Value::Text(status.into()));
    }
    let base = |metadata: bool, sorted: bool| {
        let mut sql = if sorted {
            String::from(
                " FROM app_sort_values sort_values JOIN files f ON f.id=sort_values.track_id",
            )
        } else {
            String::from(" FROM files f")
        };
        if metadata {
            sql.push_str(" LEFT JOIN app_audio_metadata audio_meta ON audio_meta.track_id=f.id");
        }
        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "));
        }
        sql
    };
    let count_key = serde_json::to_string(&(
        query,
        &folder,
        request.tag.trim(),
        request.favorite_only,
        type_filter,
        min_seconds,
        max_seconds,
        metadata_status,
    ))
    .map_err(|error| error.to_string())?;
    let simple_folder = query.is_empty()
        && folder.is_some()
        && request.tag.trim().is_empty()
        && !request.favorite_only
        && type_filter.is_none()
        && !metadata_filter;
    let cached = counts.as_ref().and_then(|counts| counts.get(&count_key));
    let total = if !include_count {
        -1
    } else if let Some(count) = cached {
        count
    } else {
        let directory_count = if simple_folder {
            search_index::directory_stats(&database.connection, folder.as_deref().unwrap())?
                .map(|stats| stats.0)
        } else if unfiltered_single_term {
            full_root_match_count(&database.connection, query)?
        } else {
            None
        };
        let count = match directory_count {
            Some(count) => count,
            None => database
                .connection
                .query_row(
                    &format!("SELECT COUNT(*){}", base(metadata_filter, false)),
                    rusqlite::params_from_iter(values.iter()),
                    |row| row.get(0),
                )
                .map_err(database_error)?,
        };
        if let Some(counts) = counts.as_mut() {
            counts.insert(count_key.clone(), count);
        }
        count
    };
    if count_only {
        return Ok(SearchResponse {
            tracks: Vec::new(),
            total,
            next_cursor: None,
            next_page_cursor: None,
            revision: None,
            has_more: false,
        });
    }
    let revision = crate::paging::revision(
        &database.connection,
        request.favorite_only || !request.tag.trim().is_empty() || !query.is_empty(),
        metadata_filter || duration_sort,
    )?;
    if let Some(cursor) = &request.page_cursor {
        if cursor.filter != count_key
            || cursor.sort != normalized_sort
            || cursor.revision != revision
        {
            return Err(crate::paging::CURSOR_EXPIRED.into());
        }
        if cursor.id <= 0 {
            return Err("无效的分页游标".into());
        }
    }
    let mut page = format!("SELECT f.id{}", base(metadata_filter, duration_sort));
    let cursor_clause = if let Some(cursor) = &request.page_cursor {
        let comparison = if normalized_sort.ends_with("_desc") {
            "<"
        } else {
            ">"
        };
        match normalized_sort {
            "name" | "name_desc" => {
                values.push(Value::Text(cursor.name.clone().ok_or("分页游标缺少名称")?));
                values.push(Value::Integer(cursor.id));
                Some(format!("(f.name,f.id) {comparison} (? COLLATE NOCASE,?)"))
            }
            "duration" | "duration_desc" => {
                let seconds = cursor
                    .seconds
                    .filter(|v| v.is_finite())
                    .ok_or("分页游标缺少有效时长")?;
                values.push(Value::Real(seconds));
                values.push(Value::Integer(cursor.id));
                Some(format!(
                    "(sort_values.seconds,sort_values.track_id) {comparison} (?,?)"
                ))
            }
            "relevance" => {
                values.push(Value::Integer(cursor.id));
                Some("f.id>?".into())
            }
            _ => return Err("此排序方式不支持分页游标".into()),
        }
    } else if let Some(after_id) = after_id {
        values.push(Value::Integer(after_id));
        Some("f.id>?".into())
    } else {
        None
    };
    if let Some(clause) = cursor_clause {
        page.push_str(if conditions.is_empty() {
            " WHERE "
        } else {
            " AND "
        });
        page.push_str(&clause);
    }
    page.push_str(" ORDER BY ");
    page.push_str(if duration_sort {
        if normalized_sort.ends_with("_desc") {
            "sort_values.seconds DESC,sort_values.track_id DESC"
        } else {
            "sort_values.seconds,sort_values.track_id"
        }
    } else {
        search_order_clause(request.sort.as_deref(), false)
    });
    page.push_str(" LIMIT ? OFFSET ?");
    values.push(Value::Integer(limit + 1));
    values.push(Value::Integer(offset));
    if cursor_enabled
        && offset == 0
        && unfiltered_single_term
    {
        let cursor_id = request.page_cursor.as_ref().map(|cursor| cursor.id).or(after_id);
        if let Some(ids) = search_id_window(&database.connection, query, cursor_id, limit + 1)? {
            page = "SELECT value AS id FROM json_each(?)".into();
            values = vec![Value::Text(serde_json::to_string(&ids).map_err(|error| error.to_string())?)];
        }
    }
    // Only current-page rows hydrate annotations and metadata. Filters and
    // duration ordering have already been applied inside the page snapshot.
    let sql = format!(
        "WITH page AS MATERIALIZED ({page})
        SELECT f.id,f.name,f.relative_path,f.extension,f.size_bytes,f.mtime_ns,
          COALESCE(fav.favorite,0),COALESCE(notes.note,''),audio_meta.duration,audio_meta.seconds,
          audio_meta.sample_rate,audio_meta.channels,audio_meta.status,audio_meta.error
        FROM page JOIN files f ON f.id=page.id
        LEFT JOIN app_favorites fav ON fav.track_id=f.id
        LEFT JOIN app_notes notes ON notes.track_id=f.id
        LEFT JOIN app_audio_metadata audio_meta ON audio_meta.track_id=f.id
        ORDER BY {}",
        search_order_clause(request.sort.as_deref(), false)
    );

    let mut statement = database.connection.prepare(&sql).map_err(database_error)?;
    let mut rows = statement
        .query(rusqlite::params_from_iter(values.iter()))
        .map_err(database_error)?;
    let mut raw_records = Vec::new();
    while let Some(row) = rows.next().map_err(database_error)? {
        let id: i64 = row.get(0).map_err(database_error)?;
        let name: String = row.get(1).map_err(database_error)?;
        let relative_path: String = row.get(2).map_err(database_error)?;
        let extension: String = row.get(3).map_err(database_error)?;
        let size_bytes: i64 = row.get(4).map_err(database_error)?;
        let mtime_ns: i64 = row.get(5).map_err(database_error)?;
        let favorite: i64 = row.get(6).map_err(database_error)?;
        let note: String = row.get(7).map_err(database_error)?;
        let metadata_status: Option<String> = row.get(12).map_err(database_error)?;
        let cached = metadata_status.map(|status| TrackMetadata {
            duration: row.get(8).unwrap_or_else(|_| "--:--".to_string()),
            seconds: row.get(9).unwrap_or(0.0),
            waveform: Vec::new(),
            waveform_min: Vec::new(),
            waveform_max: Vec::new(),
            waveform_points: 0,
            sample_rate: row.get(10).ok(),
            channels: row.get(11).ok(),
            status,
            error: row
                .get::<_, String>(13)
                .ok()
                .filter(|message| !message.is_empty()),
        });
        raw_records.push((
            id,
            name,
            relative_path,
            extension,
            size_bytes,
            mtime_ns,
            favorite != 0,
            note,
            cached,
        ));
    }
    drop(rows);
    drop(statement);

    let has_more = raw_records.len() > limit as usize;
    if has_more {
        raw_records.truncate(limit as usize);
    }

    let track_ids = raw_records
        .iter()
        .map(|record| record.0)
        .collect::<Vec<_>>();
    let mut tags_by_track = tags_for_tracks(&database.connection, &track_ids)?;
    let mut tracks = Vec::with_capacity(raw_records.len());
    for (id, name, relative_path, extension, _size_bytes, _mtime_ns, favorite, note, cached) in
        raw_records
    {
        let tags = tags_by_track.remove(&id).unwrap_or_default();
        tracks.push(to_track_record(
            database,
            id,
            name,
            relative_path,
            extension,
            favorite,
            note,
            tags,
            cached,
        )?);
    }
    let next_cursor = if cursor_enabled {
        tracks.last().map(|track| track.id)
    } else {
        None
    };
    let next_page_cursor = if has_more
        && matches!(
            normalized_sort,
            "relevance" | "name" | "name_desc" | "duration" | "duration_desc"
        ) {
        tracks.last().map(|track| crate::paging::PageCursor {
            id: track.id,
            sort: normalized_sort.into(),
            name: Some(track.name.clone()),
            seconds: Some(track.seconds),
            filter: count_key,
            revision,
        })
    } else {
        None
    };
    Ok(SearchResponse {
        tracks,
        total,
        next_cursor,
        next_page_cursor,
        revision: Some(revision),
        has_more,
    })
}

fn search_order_clause(sort: Option<&str>, uses_fts_match: bool) -> &'static str {
    match sort {
        Some("name") => "f.name COLLATE NOCASE, f.id",
        Some("name_desc") => "f.name COLLATE NOCASE DESC, f.id DESC",
        Some("duration") => "COALESCE(audio_meta.seconds, 0), f.id",
        Some("duration_desc") => "COALESCE(audio_meta.seconds, 0) DESC, f.id DESC",
        Some("type") => "f.extension COLLATE NOCASE, f.name COLLATE NOCASE, f.id",
        _ if uses_fts_match => "files_fts.rowid",
        _ => "f.id",
    }
}

pub(crate) fn build_index(request: IndexRequest) -> Result<IndexReport, String> {
    build_index_roots(
        PathBuf::from(request.database_path),
        vec![PathBuf::from(request.root_path)],
    )
}

/// Picks the root that owns the existing relative keys before they are rewritten.
/// Never assumes `roots[0]` after length-sorting.
fn resolve_relative_key_prefix_root(
    connection: &Connection,
    prior_roots: &[PathBuf],
    candidate_roots: &[PathBuf],
) -> Result<PathBuf, String> {
    let mut sample = connection
        .prepare(
            "SELECT relative_path FROM files
             WHERE relative_path NOT LIKE '//?/%'
               AND relative_path NOT LIKE '//%'
               AND relative_path NOT GLOB '[A-Za-z]:/*'
             LIMIT 32",
        )
        .and_then(|mut statement| {
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()
        })
        .map_err(database_error)?;
    sample.truncate(8);
    if sample.is_empty() {
        return Err("没有需要迁移的相对路径键".to_string());
    }

    // The single root registered before this scan is the owner of existing keys.
    if prior_roots.len() == 1 {
        return Ok(prior_roots[0].clone());
    }

    let mut best: Option<(usize, PathBuf)> = None;
    let mut ambiguous = false;
    for root in candidate_roots {
        let score = sample
            .iter()
            .filter(|key| source_path_for(root, key).is_file())
            .count();
        if score == 0 {
            continue;
        }
        match &best {
            Some((best_score, _)) if *best_score > score => {}
            Some((best_score, _)) if *best_score == score => ambiguous = true,
            _ => {
                best = Some((score, root.clone()));
                ambiguous = false;
            }
        }
    }
    if ambiguous {
        return Err(
            "无法确定相对路径键的归属根目录（多个根匹配），已中止迁移以保护收藏/备注/标签"
                .to_string(),
        );
    }
    best.map(|(_, root)| root)
        .ok_or_else(|| "无法确定相对路径键的归属根目录，已中止迁移以保护收藏/备注/标签".to_string())
}

#[allow(dead_code)]
fn build_index_slow(request: IndexRequest) -> Result<IndexReport, String> {
    let started = Instant::now();
    let requested_root_path = PathBuf::from(request.root_path);
    let root_path = filesystem_path(&requested_root_path);
    if !root_path.is_dir() {
        return Err(format!(
            "素材目录不存在：{}",
            requested_root_path.to_string_lossy()
        ));
    }

    let database_path = filesystem_path(&PathBuf::from(request.database_path));
    if let Some(parent) = database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| format!("无法创建索引库目录：{error}"))?;
    }
    let mut connection = Connection::open(&database_path).map_err(database_error)?;
    connection
        .busy_timeout(Duration::from_secs(3))
        .map_err(database_error)?;
    connection
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
        .map_err(database_error)?;
    ensure_index_schema(&connection)?;
    ensure_local_state_schema(&connection)?;
    mark_interrupted_runs(&connection)?;
    let started_at = unix_timestamp();
    connection
        .execute(
            "INSERT INTO app_index_runs(root_path, started_at, status) VALUES (?1, ?2, 'running')",
            params![requested_root_path.to_string_lossy(), started_at],
        )
        .map_err(database_error)?;
    let run_id = connection.last_insert_rowid();

    let transaction = connection.transaction().map_err(database_error)?;
    transaction
        .execute(
            "CREATE TEMP TABLE IF NOT EXISTS scan_seen (relative_path TEXT PRIMARY KEY)",
            [],
        )
        .map_err(database_error)?;
    transaction
        .execute("DELETE FROM scan_seen", [])
        .map_err(database_error)?;

    let mut report = IndexReport {
        run_id,
        ..IndexReport::default()
    };
    let mut index_errors = Vec::new();
    let mut error_count = 0u64;
    for entry_result in WalkDir::new(&root_path).follow_links(false).into_iter() {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(error) => {
                report.directory_errors += 1;
                record_pending_index_error(
                    &mut index_errors,
                    &mut error_count,
                    relative_path_for(&root_path, error.path()),
                    "directory_walk",
                    error.to_string(),
                );
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        report.examined += 1;
        let path = entry.path();
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_audio_extension(&extension) {
            continue;
        }
        report.audio_candidates += 1;

        let relative_path = path
            .strip_prefix(&root_path)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                report.file_errors += 1;
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO scan_seen(relative_path) VALUES (?1)",
                        params![relative_path],
                    )
                    .map_err(database_error)?;
                record_pending_index_error(
                    &mut index_errors,
                    &mut error_count,
                    relative_path.clone(),
                    "file_metadata",
                    error.to_string(),
                );
                continue;
            }
        };
        let size_bytes = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        let previous: Option<(i64, i64)> = transaction
            .query_row(
                "SELECT size_bytes, mtime_ns FROM files WHERE relative_path = ?1",
                params![relative_path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(database_error)?;
        let metadata_changed = match previous {
            None => {
                report.added += 1;
                true
            }
            Some((old_size, old_mtime)) if old_size != size_bytes || old_mtime != mtime_ns => {
                report.updated += 1;
                true
            }
            Some(_) => {
                report.unchanged += 1;
                false
            }
        };

        transaction
            .execute(
                "INSERT INTO files(relative_path, name, extension, size_bytes, mtime_ns)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(relative_path) DO UPDATE SET
               name = excluded.name,
               extension = excluded.extension,
               size_bytes = excluded.size_bytes,
               mtime_ns = excluded.mtime_ns",
                params![relative_path, name, extension, size_bytes, mtime_ns],
            )
            .map_err(database_error)?;
        let id: i64 = transaction
            .query_row(
                "SELECT id FROM files WHERE relative_path = ?1",
                params![relative_path],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if metadata_changed {
            transaction
                .execute(
                    "DELETE FROM app_audio_metadata WHERE track_id = ?1",
                    params![id],
                )
                .map_err(database_error)?;
        }
        transaction
            .execute("DELETE FROM files_fts WHERE rowid = ?1", params![id])
            .map_err(database_error)?;
        transaction.execute(
            "INSERT INTO files_fts(rowid, name, relative_path, extension) VALUES (?1, ?2, ?3, ?4)",
            params![id, name, relative_path, extension],
        ).map_err(database_error)?;
        transaction
            .execute(
                "INSERT INTO scan_seen(relative_path) VALUES (?1)",
                params![relative_path],
            )
            .map_err(database_error)?;
    }

    let root_accessible = root_path.is_dir();
    if !root_accessible {
        report.directory_errors += 1;
        record_pending_index_error(
            &mut index_errors,
            &mut error_count,
            root_path.to_string_lossy().into_owned(),
            "root_access",
            "素材根目录在扫描结束时不可访问，已保留未发现的索引记录".to_string(),
        );
    }
    let scan_complete = root_accessible && report.directory_errors == 0;
    report.missing = reconcile_missing_if_complete(&transaction, scan_complete)?;
    if !scan_complete {
        report.reconciliation_skipped = true;
    }
    transaction.commit().map_err(database_error)?;

    report.error_count = error_count;
    report.status = if report.directory_errors == 0 && report.file_errors == 0 {
        "completed".to_string()
    } else {
        "completed_with_errors".to_string()
    };
    report.error_message = if report.reconciliation_skipped {
        Some("扫描存在目录读取错误，已保留未发现的索引记录".to_string())
    } else if report.file_errors > 0 {
        Some("部分文件元数据读取失败，已记录到错误列表".to_string())
    } else {
        None
    };
    report.elapsed_ms = started.elapsed().as_millis();
    let finish_at = unix_timestamp();
    let run_transaction = connection.transaction().map_err(database_error)?;
    for error in index_errors {
        run_transaction
            .execute(
                "INSERT INTO app_index_errors(run_id, relative_path, kind, message, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![run_id, error.path, error.kind, error.message, finish_at],
            )
            .map_err(database_error)?;
    }
    trim_index_errors(&run_transaction)?;
    run_transaction
        .execute(
            "UPDATE app_index_runs
             SET finished_at = ?1, status = ?2, error_message = ?3,
                 examined = ?4, audio_candidates = ?5, added = ?6,
                 updated = ?7, unchanged = ?8, missing = ?9,
                 directory_errors = ?10, file_errors = ?11
             WHERE id = ?12",
            params![
                finish_at,
                report.status,
                report.error_message.clone().unwrap_or_default(),
                sqlite_count(report.examined),
                sqlite_count(report.audio_candidates),
                sqlite_count(report.added),
                sqlite_count(report.updated),
                sqlite_count(report.unchanged),
                sqlite_count(report.missing),
                sqlite_count(report.directory_errors),
                sqlite_count(report.file_errors),
                run_id,
            ],
        )
        .map_err(database_error)?;
    run_transaction.commit().map_err(database_error)?;
    Ok(report)
}

pub(crate) fn build_index_roots(
    database_path: PathBuf,
    requested_roots: Vec<PathBuf>,
) -> Result<IndexReport, String> {
    build_index_roots_with_waveforms(database_path, requested_roots, None, None)
}

fn build_index_roots_with_waveforms(
    database_path: PathBuf,
    requested_roots: Vec<PathBuf>,
    waveform_queue: Option<&crate::waveform_warmup::ImportWaveformQueue>,
    scan_guard: Option<ScanGuard>,
) -> Result<IndexReport, String> {
    let _scan_guard = match scan_guard {
        Some(guard) => guard,
        None => ScanGuard::try_acquire()?,
    };
    let started = Instant::now();
    let requested_roots = compact_root_paths(requested_roots);
    if requested_roots.is_empty() {
        return Err("请至少提供一个音效素材文件夹".to_string());
    }
    if !requested_roots
        .iter()
        .any(|path| filesystem_path(path).is_dir())
    {
        return Err(format!(
            "素材目录不存在：{}",
            requested_roots[0].to_string_lossy()
        ));
    }

    let database_path = filesystem_path(&database_path);
    if let Some(parent) = database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| format!("无法创建索引库目录：{error}"))?;
    }
    let mut connection = Connection::open(&database_path).map_err(database_error)?;
    connection
        .busy_timeout(Duration::from_secs(3))
        .map_err(database_error)?;
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -65536;
             PRAGMA mmap_size = 268435456;",
        )
        .map_err(database_error)?;
    ensure_index_schema(&connection)?;
    ensure_local_state_schema(&connection)?;
    let excluded_media = excluded_media_signatures(&connection)?;
    directory_removal::restore_explicit_directories(&connection, &requested_roots)?;
    let excluded_directories = directory_removal::excluded_directories(&connection)?;
    // Capture the previously registered roots BEFORE merging in the new ones,
    // so relative keys can be prefixed with the root that actually owns them.
    let prior_roots = stored_library_roots(&connection)?;
    register_library_roots(&connection, &requested_roots)?;
    mark_interrupted_runs(&connection)?;
    let roots = stored_library_roots(&connection)?;
    if roots.is_empty() {
        return Err("没有可扫描的音效素材文件夹".to_string());
    }
    let roots_changed = prior_roots
        .iter()
        .map(|root| path_identity::canonical_compare_key(root))
        .collect::<HashSet<_>>()
        != roots
            .iter()
            .map(|root| path_identity::canonical_compare_key(root))
            .collect::<HashSet<_>>();
    let accelerators_incomplete = !search_index::is_complete(&connection)?;

    let absolute_keys = roots.len() > 1 || uses_absolute_file_keys(&connection)?;
    if absolute_keys {
        let has_relative_keys = connection
            .query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM files
                   WHERE relative_path NOT LIKE '//?/%'
                     AND relative_path NOT LIKE '//%'
                     AND relative_path NOT GLOB '[A-Za-z]:/*'
                   LIMIT 1
                 )",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(database_error)?;
        if has_relative_keys {
            let prefix_root = resolve_relative_key_prefix_root(&connection, &prior_roots, &roots)?;
            migrate_relative_file_keys(&connection, &prefix_root)?;
        }
    }

    let started_at = unix_timestamp();
    let roots_label = roots
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\n");
    connection
        .execute(
            "INSERT INTO app_index_runs(root_path, started_at, status) VALUES (?1, ?2, 'running')",
            params![roots_label, started_at],
        )
        .map_err(database_error)?;
    let run_id = connection.last_insert_rowid();

    let transaction = connection.transaction().map_err(database_error)?;
    transaction
        .execute_batch(
            "DROP TABLE IF EXISTS temp.scan_files;
             DROP TABLE IF EXISTS temp.scan_changed;
             DROP TABLE IF EXISTS temp.scan_seen;
             CREATE TEMP TABLE scan_files (
               relative_path TEXT PRIMARY KEY,
               name TEXT NOT NULL,
               extension TEXT NOT NULL,
               size_bytes INTEGER NOT NULL,
               mtime_ns INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE TEMP TABLE scan_seen (relative_path TEXT PRIMARY KEY) WITHOUT ROWID;",
        )
        .map_err(database_error)?;

    let mut report = IndexReport {
        run_id,
        ..IndexReport::default()
    };
    let mut index_errors = Vec::new();
    let mut error_count = 0u64;
    let mut scanned_root_count = 0usize;
    {
        let mut insert_file = transaction
            .prepare_cached(
                "INSERT INTO scan_files(relative_path, name, extension, size_bytes, mtime_ns)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(relative_path) DO UPDATE SET
                   name = excluded.name,
                   extension = excluded.extension,
                   size_bytes = excluded.size_bytes,
                   mtime_ns = excluded.mtime_ns",
            )
            .map_err(database_error)?;

        for requested_root in &roots {
            let root = filesystem_path(requested_root);
            if !root.is_dir() {
                report.directory_errors = report.directory_errors.saturating_add(1);
                record_pending_index_error(
                    &mut index_errors,
                    &mut error_count,
                    requested_root.to_string_lossy().into_owned(),
                    "root_access",
                    "素材文件夹不存在或当前不可访问，已保留原有索引".to_string(),
                );
                continue;
            }
            scanned_root_count += 1;
            for entry_result in WalkDir::new(&root)
                .follow_links(false)
                .into_iter()
                .filter_entry(|entry| {
                    !path_identity::is_under_roots(entry.path(), &excluded_directories)
                })
            {
                let entry = match entry_result {
                    Ok(entry) => entry,
                    Err(error) => {
                        report.directory_errors = report.directory_errors.saturating_add(1);
                        record_pending_index_error(
                            &mut index_errors,
                            &mut error_count,
                            relative_path_for(&root, error.path()),
                            "directory_walk",
                            error.to_string(),
                        );
                        continue;
                    }
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                report.examined = report.examined.saturating_add(1);
                let path = entry.path();
                let extension = path
                    .extension()
                    .and_then(|value| value.to_str())
                    .map(|value| value.to_ascii_lowercase())
                    .unwrap_or_default();
                if !is_audio_extension(&extension) {
                    continue;
                }
                report.audio_candidates = report.audio_candidates.saturating_add(1);
                let relative_path = path_identity::relative_key_for(&root, path, absolute_keys);
                let name = path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default();
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        report.file_errors = report.file_errors.saturating_add(1);
                        record_pending_index_error(
                            &mut index_errors,
                            &mut error_count,
                            relative_path,
                            "file_metadata",
                            error.to_string(),
                        );
                        continue;
                    }
                };
                let size_bytes = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
                let mtime_ns = metadata
                    .modified()
                    .ok()
                    .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
                    .unwrap_or(0);
                if excluded_media.get(&path_identity::canonical_compare_key(path))
                    == Some(&(size_bytes, mtime_ns))
                {
                    report.audio_candidates = report.audio_candidates.saturating_sub(1);
                    continue;
                }
                insert_file
                    .execute(params![
                        relative_path,
                        name,
                        extension,
                        size_bytes,
                        mtime_ns
                    ])
                    .map_err(database_error)?;
                if let Some(queue) = waveform_queue {
                    queue.enqueue(MetadataSource {
                        track_id: 0,
                        path: path.to_path_buf(),
                        size_bytes,
                        mtime_ns,
                    });
                }
            }
        }
    }

    if scanned_root_count == 0 {
        return Err("所有素材文件夹都不可访问，未修改现有索引".to_string());
    }

    report.added = transaction
        .query_row(
            "SELECT COUNT(*) FROM scan_files s
             LEFT JOIN files f ON f.relative_path = s.relative_path
             WHERE f.id IS NULL",
            [],
            |row| row.get::<_, i64>(0).map(|value| value.max(0) as u64),
        )
        .map_err(database_error)?;
    report.updated = transaction
        .query_row(
            "SELECT COUNT(*) FROM scan_files s
             JOIN files f ON f.relative_path = s.relative_path
             WHERE f.size_bytes != s.size_bytes OR f.mtime_ns != s.mtime_ns
                OR f.name != s.name OR f.extension != s.extension",
            [],
            |row| row.get::<_, i64>(0).map(|value| value.max(0) as u64),
        )
        .map_err(database_error)?;
    report.unchanged = report
        .audio_candidates
        .saturating_sub(report.added)
        .saturating_sub(report.updated);

    transaction
        .execute_batch(
            "CREATE TEMP TABLE scan_changed AS
               SELECT s.relative_path
               FROM scan_files s
               LEFT JOIN files f ON f.relative_path = s.relative_path
               WHERE f.id IS NULL OR f.size_bytes != s.size_bytes OR f.mtime_ns != s.mtime_ns
                  OR f.name != s.name OR f.extension != s.extension;
             CREATE UNIQUE INDEX scan_changed_path_idx ON scan_changed(relative_path);
             DELETE FROM app_audio_metadata
             WHERE track_id IN (
               SELECT f.id FROM files f JOIN scan_changed c ON c.relative_path = f.relative_path
             );
             INSERT INTO files(relative_path, name, extension, size_bytes, mtime_ns)
             SELECT s.relative_path,s.name,s.extension,s.size_bytes,s.mtime_ns
             FROM scan_files s JOIN scan_changed c ON c.relative_path=s.relative_path WHERE 1
             ON CONFLICT(relative_path) DO UPDATE SET
               name = excluded.name,
               extension = excluded.extension,
               size_bytes = excluded.size_bytes,
               mtime_ns = excluded.mtime_ns;
             DELETE FROM files_fts
             WHERE rowid IN (
               SELECT f.id FROM files f JOIN scan_changed c ON c.relative_path = f.relative_path
             );
             INSERT INTO files_fts(rowid, name, relative_path, extension)
             SELECT f.id, f.name, f.relative_path, f.extension
             FROM files f JOIN scan_changed c ON c.relative_path = f.relative_path;
             INSERT INTO scan_seen(relative_path) SELECT relative_path FROM scan_files;",
        )
        .map_err(database_error)?;

    transaction.execute_batch(
        "INSERT OR IGNORE INTO app_favorites(track_id,favorite)
           SELECT f.id,a.favorite FROM app_non_audio_sources n JOIN files f ON f.relative_path=n.stored_path JOIN app_favorites a ON a.track_id=n.original_id;
         INSERT OR IGNORE INTO app_notes(track_id,note)
           SELECT f.id,a.note FROM app_non_audio_sources n JOIN files f ON f.relative_path=n.stored_path JOIN app_notes a ON a.track_id=n.original_id;
         INSERT OR IGNORE INTO app_tags(track_id,tag)
           SELECT f.id,a.tag FROM app_non_audio_sources n JOIN files f ON f.relative_path=n.stored_path JOIN app_tags a ON a.track_id=n.original_id;
         DELETE FROM app_non_audio_sources WHERE stored_path IN (SELECT relative_path FROM scan_files);"
    ).map_err(database_error)?;

    if accelerators_incomplete {
        search_index::rebuild_file_grams(&transaction)?;
    } else {
        search_index::refresh_changed_file_grams(&transaction)?;
    }

    let scan_complete = scanned_root_count == roots.len()
        && report.directory_errors == 0
        && report.file_errors == 0;
    if scan_complete {
        search_index::purge_missing_file_grams(&transaction)?;
    }
    report.missing =
        reconcile_missing_with_cache(&transaction, scan_complete, &database_path, &roots)?;
    report.reconciliation_skipped = !scan_complete;
    if accelerators_incomplete || roots_changed || report.added > 0 || report.missing > 0 {
        search_index::rebuild_directories(&transaction, &roots)?;
    }
    tag_search::ensure(&transaction)?;
    transaction.commit().map_err(database_error)?;

    report.error_count = error_count;
    report.status = if report.directory_errors == 0 && report.file_errors == 0 {
        "completed".to_string()
    } else {
        "completed_with_errors".to_string()
    };
    report.error_message = if report.reconciliation_skipped {
        Some("部分文件夹或文件不可读取，未删除任何旧索引记录".to_string())
    } else {
        None
    };
    report.elapsed_ms = started.elapsed().as_millis();
    let finished_at = unix_timestamp();
    let finish = connection.transaction().map_err(database_error)?;
    for error in index_errors {
        finish
            .execute(
                "INSERT INTO app_index_errors(run_id, relative_path, kind, message, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![run_id, error.path, error.kind, error.message, finished_at],
            )
            .map_err(database_error)?;
    }
    trim_index_errors(&finish)?;
    finish
        .execute(
            "UPDATE app_index_runs
             SET finished_at = ?1, status = ?2, error_message = ?3,
                 examined = ?4, audio_candidates = ?5, added = ?6,
                 updated = ?7, unchanged = ?8, missing = ?9,
                 directory_errors = ?10, file_errors = ?11
             WHERE id = ?12",
            params![
                finished_at,
                report.status,
                report.error_message.clone().unwrap_or_default(),
                sqlite_count(report.examined),
                sqlite_count(report.audio_candidates),
                sqlite_count(report.added),
                sqlite_count(report.updated),
                sqlite_count(report.unchanged),
                sqlite_count(report.missing),
                sqlite_count(report.directory_errors),
                sqlite_count(report.file_errors),
                run_id,
            ],
        )
        .map_err(database_error)?;
    finish.commit().map_err(database_error)?;
    Ok(report)
}

fn uses_absolute_file_keys(connection: &Connection) -> Result<bool, String> {
    connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM files
               WHERE relative_path LIKE '//?/%'
                  OR relative_path LIKE '//%'
                  OR relative_path GLOB '[A-Za-z]:/*'
               LIMIT 1
             )",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)
}

fn migrate_relative_file_keys(connection: &Connection, root: &Path) -> Result<(), String> {
    if !connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM files
               WHERE relative_path NOT LIKE '//?/%'
                 AND relative_path NOT LIKE '//%'
                 AND relative_path NOT GLOB '[A-Za-z]:/*'
               LIMIT 1
             )",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(database_error)?
    {
        return Ok(());
    }
    let prefix = format!("{}/", normalized_root_text(root));
    let transaction = connection.unchecked_transaction().map_err(database_error)?;
    transaction
        .execute(
            "UPDATE files
             SET relative_path = ?1 || ltrim(replace(relative_path, '\\', '/'), '/')
             WHERE relative_path NOT LIKE '//?/%'
               AND relative_path NOT LIKE '//%'
               AND relative_path NOT GLOB '[A-Za-z]:/*'",
            params![prefix],
        )
        .map_err(database_error)?;
    transaction
        .execute_batch(
            "DELETE FROM files_fts;
             INSERT INTO files_fts(rowid, name, relative_path, extension)
             SELECT id, name, relative_path, extension FROM files;",
        )
        .map_err(database_error)?;
    transaction.commit().map_err(database_error)
}

fn relative_path_for(root_path: &Path, path: Option<&Path>) -> String {
    path.and_then(|path| path.strip_prefix(root_path).ok().or(Some(path)))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| root_path.to_string_lossy().into_owned())
}

fn filesystem_path(path: &Path) -> PathBuf {
    path_identity::ensure_extended_prefix(path)
}

fn source_path_for(root_path: &Path, relative_path: &str) -> PathBuf {
    path_identity::resolve_source_uri(relative_path, &[root_path.to_path_buf()])
}

fn record_pending_index_error(
    errors: &mut Vec<PendingIndexError>,
    total: &mut u64,
    path: String,
    kind: &str,
    message: String,
) {
    *total = total.saturating_add(1);
    if errors.len() < MAX_PENDING_INDEX_ERRORS {
        errors.push(PendingIndexError {
            path,
            kind: kind.to_string(),
            message,
        });
    }
}

fn reconcile_missing(transaction: &Transaction<'_>) -> Result<u64, String> {
    let missing = transaction
        .query_row(
            "SELECT COUNT(*) FROM files WHERE relative_path NOT IN (SELECT relative_path FROM scan_seen)",
            [],
            |row| row.get::<_, i64>(0).map(|count| count.max(0) as u64),
        )
        .map_err(database_error)?;
    transaction
        .execute(
            "DELETE FROM files_fts WHERE rowid IN (
           SELECT f.id FROM files f LEFT JOIN scan_seen s ON s.relative_path = f.relative_path
           WHERE s.relative_path IS NULL
         )",
            [],
        )
        .map_err(database_error)?;
    transaction
        .execute(
            "DELETE FROM app_audio_metadata WHERE track_id IN (
           SELECT f.id FROM files f LEFT JOIN scan_seen s ON s.relative_path = f.relative_path
           WHERE s.relative_path IS NULL
         )",
            [],
        )
        .map_err(database_error)?;
    // Favorites / notes / tags are user data: keep them as orphan rows instead
    // of destroying them when a path key disappears (rename, drive letter
    // change, partial rewrite). They can be reattached if the file returns.
    transaction
        .execute(
            "DELETE FROM files WHERE relative_path NOT IN (SELECT relative_path FROM scan_seen)",
            [],
        )
        .map_err(database_error)?;
    Ok(missing)
}

/// Removes waveform-cache rows whose source no longer has an indexed file.
fn cleanup_orphan_waveform_cache(
    database_path: &Path,
    roots: &[PathBuf],
    removed_relative_paths: &[String],
) -> Result<(), String> {
    if removed_relative_paths.is_empty() {
        return Ok(());
    }
    let cache_path = waveform_cache::cache_path_for(&filesystem_path(database_path));
    let connection = waveform_cache::open(&cache_path)?;
    // Prepared statements and bounded transactions avoid two durable commits
    // per file while allowing foreground cache readers between batches.
    for batch in removed_relative_paths.chunks(1024) {
        let transaction = connection.unchecked_transaction().map_err(database_error)?;
        {
            let mut remove_cache = transaction
                .prepare("DELETE FROM waveform_cache WHERE source_key=?1")
                .map_err(database_error)?;
            let mut remove_error = transaction
                .prepare("DELETE FROM waveform_cache_errors WHERE source_key=?1")
                .map_err(database_error)?;
            for relative_path in batch {
                let source = resolve_source_path(roots, relative_path);
                let key = waveform_cache::source_key(&source);
                remove_cache.execute(params![key]).map_err(database_error)?;
                remove_error.execute(params![key]).map_err(database_error)?;
            }
        }
        transaction.commit().map_err(database_error)?;
    }
    Ok(())
}

fn collect_missing_relative_paths(transaction: &Transaction<'_>) -> Result<Vec<String>, String> {
    let mut statement = transaction
        .prepare(
            "SELECT f.relative_path FROM files f
             LEFT JOIN scan_seen s ON s.relative_path = f.relative_path
             WHERE s.relative_path IS NULL",
        )
        .map_err(database_error)?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

fn reconcile_missing_if_complete(
    transaction: &Transaction<'_>,
    scan_complete: bool,
) -> Result<u64, String> {
    if scan_complete {
        reconcile_missing(transaction)
    } else {
        Ok(0)
    }
}

/// Reconcile missing index rows and drop matching waveform-cache entries.
fn reconcile_missing_with_cache(
    transaction: &Transaction<'_>,
    scan_complete: bool,
    database_path: &Path,
    roots: &[PathBuf],
) -> Result<u64, String> {
    if !scan_complete {
        return Ok(0);
    }
    let removed = collect_missing_relative_paths(transaction)?;
    let missing = reconcile_missing(transaction)?;
    cleanup_orphan_waveform_cache(database_path, roots, &removed)?;
    Ok(missing)
}

pub(crate) fn trim_index_errors(connection: &Connection) -> Result<(), String> {
    connection
        .execute(
            "DELETE FROM app_index_errors
             WHERE id NOT IN (
               SELECT id FROM app_index_errors ORDER BY id DESC LIMIT ?1
             )",
            params![MAX_STORED_INDEX_ERRORS],
        )
        .map_err(database_error)?;
    Ok(())
}

fn sqlite_count(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn ensure_index_schema(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS files (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           relative_path TEXT NOT NULL UNIQUE,
           name TEXT NOT NULL,
           extension TEXT NOT NULL,
           size_bytes INTEGER NOT NULL,
           mtime_ns INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS files_extension_idx ON files(extension);
         CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
           name,
           relative_path,
           extension,
           tokenize = 'unicode61 remove_diacritics 2',
           prefix = '2 3'
         );
         CREATE TABLE IF NOT EXISTS app_audio_metadata (
           track_id INTEGER PRIMARY KEY,
           size_bytes INTEGER NOT NULL,
           mtime_ns INTEGER NOT NULL,
           duration TEXT NOT NULL DEFAULT '--:--',
           seconds REAL NOT NULL DEFAULT 0,
           waveform_json TEXT NOT NULL DEFAULT '[]',
           sample_rate INTEGER,
           channels INTEGER,
           status TEXT NOT NULL DEFAULT 'pending',
           error TEXT NOT NULL DEFAULT '',
           retry_count INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS app_index_runs (
           id INTEGER PRIMARY KEY,
           root_path TEXT NOT NULL,
           started_at INTEGER NOT NULL,
           finished_at INTEGER,
           status TEXT NOT NULL,
           examined INTEGER NOT NULL DEFAULT 0,
           audio_candidates INTEGER NOT NULL DEFAULT 0,
           added INTEGER NOT NULL DEFAULT 0,
           updated INTEGER NOT NULL DEFAULT 0,
           unchanged INTEGER NOT NULL DEFAULT 0,
           missing INTEGER NOT NULL DEFAULT 0,
           directory_errors INTEGER NOT NULL DEFAULT 0,
           file_errors INTEGER NOT NULL DEFAULT 0,
           error_message TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS app_index_runs_status_idx ON app_index_runs(status);
         CREATE TABLE IF NOT EXISTS app_index_errors (
           id INTEGER PRIMARY KEY,
           run_id INTEGER NOT NULL,
           relative_path TEXT NOT NULL,
           kind TEXT NOT NULL,
           message TEXT NOT NULL,
           created_at INTEGER NOT NULL
         );",
        )
        .map_err(database_error)?;
    ensure_files_autoincrement(connection)?;
    ensure_metadata_retry_column(connection)?;
    search_index::ensure_schema(connection)?;
    // Always (re)raise the watermark so orphan annotation ids cannot collide
    // with future AUTOINCREMENT values.
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'files')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(database_error)?
    {
        raise_autoincrement_watermark(connection)?;
    }
    Ok(())
}

fn ensure_search_index_ready(connection: &Connection, roots: &[PathBuf]) -> Result<(), String> {
    let transaction = connection.unchecked_transaction().map_err(database_error)?;
    tag_search::ensure(&transaction)?;
    transaction.commit().map_err(database_error)?;
    if !search_index::is_complete(connection)? {
        let transaction = connection.unchecked_transaction().map_err(database_error)?;
        search_index::rebuild_file_grams(&transaction)?;
        search_index::rebuild_directories(&transaction, roots)?;
        transaction.commit().map_err(database_error)?;
    }
    Ok(())
}

/// Rebuild `files` with AUTOINCREMENT when an older DB used plain
/// `INTEGER PRIMARY KEY`. Without AUTOINCREMENT, deleting the max row id lets
/// SQLite reuse it for the next insert, which would rebind orphan
/// favorites/notes/tags to an unrelated new file.
fn ensure_files_autoincrement(connection: &Connection) -> Result<(), String> {
    let has_autoincrement: bool = connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM sqlite_master
               WHERE type = 'table' AND name = 'files' AND sql LIKE '%AUTOINCREMENT%'
             )",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if has_autoincrement {
        return Ok(());
    }
    let has_files: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'files')",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !has_files {
        return Ok(());
    }
    connection
        .execute_batch(
            "BEGIN;
             CREATE TABLE files_autoinc (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               relative_path TEXT NOT NULL UNIQUE,
               name TEXT NOT NULL,
               extension TEXT NOT NULL,
               size_bytes INTEGER NOT NULL,
               mtime_ns INTEGER NOT NULL
             );
             INSERT INTO files_autoinc(id, relative_path, name, extension, size_bytes, mtime_ns)
               SELECT id, relative_path, name, extension, size_bytes, mtime_ns FROM files;
             DROP TABLE files;
             ALTER TABLE files_autoinc RENAME TO files;
             CREATE INDEX IF NOT EXISTS files_extension_idx ON files(extension);
             COMMIT;",
        )
        .map_err(database_error)?;
    raise_autoincrement_watermark(connection)
}

/// Keep `files` AUTOINCREMENT above every id currently referenced by sidecar
/// tables so orphan annotations cannot collide with a future insert.
fn raise_autoincrement_watermark(connection: &Connection) -> Result<(), String> {
    let tables = [
        "app_favorites",
        "app_notes",
        "app_tags",
        "app_audio_metadata",
    ];
    let mut watermark: i64 = connection
        .query_row("SELECT COALESCE(MAX(id), 0) FROM files", [], |row| {
            row.get(0)
        })
        .map_err(database_error)?;
    for table in tables {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                params![table],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if !exists {
            continue;
        }
        let max_id: i64 = connection
            .query_row(
                &format!("SELECT COALESCE(MAX(track_id), 0) FROM {table}"),
                [],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        watermark = watermark.max(max_id);
    }
    if watermark <= 0 {
        return Ok(());
    }
    let has_sequence: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_sequence')",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !has_sequence {
        return Ok(());
    }
    let sequence: Option<i64> = connection
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name='files'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    if sequence.is_some_and(|sequence| sequence >= watermark) {
        return Ok(());
    }
    connection
        .execute("DELETE FROM sqlite_sequence WHERE name = 'files'", [])
        .map_err(database_error)?;
    connection
        .execute(
            "INSERT INTO sqlite_sequence(name, seq) VALUES ('files', ?1)",
            params![watermark],
        )
        .map_err(database_error)?;
    Ok(())
}

fn is_audio_extension(extension: &str) -> bool {
    matches!(
        extension,
        "wav"
            | "wave"
            | "aif"
            | "aiff"
            | "mp3"
            | "flac"
            | "m4a"
            | "mp4"
            | "wma"
            | "ogg"
            | "oga"
            | "opus"
            | "aac"
            | "ape"
            | "caf"
            | "mka"
            | "mp2"
            | "amr"
    )
}

fn to_track_record(
    database: &LibraryDatabase,
    id: i64,
    name: String,
    relative_path: String,
    extension: String,
    favorite: bool,
    note: String,
    tags: Vec<String>,
    cached: Option<TrackMetadata>,
) -> Result<TrackRecord, String> {
    let normalized_path = relative_path.replace('\\', "/");
    let folder = normalized_path
        .split('/')
        .rev()
        .nth(1)
        .unwrap_or("全部素材")
        .to_string();
    let display_path =
        path_identity::strip_extended_prefix_text(&normalized_path).replace('/', " / ");
    let source_path = if is_absolute_file_key(&relative_path) {
        Some(
            filesystem_path(&PathBuf::from(relative_path.replace('/', "\\")))
                .to_string_lossy()
                .into_owned(),
        )
    } else {
        database.root_path.as_ref().map(|root| {
            source_path_for(root, &relative_path)
                .to_string_lossy()
                .into_owned()
        })
    };
    let (
        duration,
        seconds,
        waveform,
        waveform_min,
        waveform_max,
        waveform_points,
        metadata_status,
        metadata_error,
    ) = cached
        .map(|metadata| {
            (
                metadata.duration,
                metadata.seconds,
                metadata.waveform,
                metadata.waveform_min,
                metadata.waveform_max,
                metadata.waveform_points,
                metadata.status,
                metadata.error,
            )
        })
        .unwrap_or_else(|| {
            (
                "--:--".to_string(),
                0.0,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                0,
                "pending".to_string(),
                None,
            )
        });
    Ok(TrackRecord {
        id,
        name,
        path: display_path,
        folder,
        file_type: extension.to_uppercase(),
        duration,
        seconds,
        note,
        tags,
        favorite,
        color: color_for(id),
        waveform,
        waveform_min,
        waveform_max,
        waveform_points,
        waveform_ready: false,
        source_path,
        metadata_status,
        metadata_error,
    })
}

fn tags_for_tracks(
    connection: &Connection,
    track_ids: &[i64],
) -> Result<HashMap<i64, Vec<String>>, String> {
    if track_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", track_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT track_id, tag FROM app_tags
         WHERE track_id IN ({placeholders})
         ORDER BY track_id, tag"
    );
    let mut statement = connection.prepare(&sql).map_err(database_error)?;
    let mut rows = statement
        .query(rusqlite::params_from_iter(track_ids.iter()))
        .map_err(database_error)?;
    let mut tags = HashMap::<i64, Vec<String>>::new();
    while let Some(row) = rows.next().map_err(database_error)? {
        let track_id: i64 = row.get(0).map_err(database_error)?;
        let tag: String = row.get(1).map_err(database_error)?;
        tags.entry(track_id).or_default().push(tag);
    }
    Ok(tags)
}

fn validate_source_schema(connection: &Connection) -> Result<(), String> {
    let has_files: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'files')",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !has_files {
        return Err("索引库缺少 files 表，请先使用索引器建立数据库".to_string());
    }
    Ok(())
}

fn ensure_local_state_schema(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS app_library_roots (
             id INTEGER PRIMARY KEY,
             path TEXT NOT NULL UNIQUE,
             added_at INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS app_favorites (
             track_id INTEGER PRIMARY KEY,
             favorite INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS app_excluded_directories (
             path TEXT PRIMARY KEY,
             root_path TEXT NOT NULL,
             excluded_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS app_notes (
             track_id INTEGER PRIMARY KEY,
             note TEXT NOT NULL DEFAULT ''
         );
         CREATE TABLE IF NOT EXISTS app_tags (
             track_id INTEGER NOT NULL,
             tag TEXT NOT NULL,
             PRIMARY KEY(track_id, tag)
         );
         CREATE TABLE IF NOT EXISTS app_audio_metadata (
             track_id INTEGER PRIMARY KEY,
             size_bytes INTEGER NOT NULL,
             mtime_ns INTEGER NOT NULL,
             duration TEXT NOT NULL DEFAULT '--:--',
             seconds REAL NOT NULL DEFAULT 0,
             waveform_json TEXT NOT NULL DEFAULT '[]',
             sample_rate INTEGER,
             channels INTEGER,
             status TEXT NOT NULL DEFAULT 'pending',
             error TEXT NOT NULL DEFAULT '',
             retry_count INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS app_index_runs (
             id INTEGER PRIMARY KEY,
             root_path TEXT NOT NULL,
             started_at INTEGER NOT NULL,
             finished_at INTEGER,
             status TEXT NOT NULL,
             examined INTEGER NOT NULL DEFAULT 0,
             audio_candidates INTEGER NOT NULL DEFAULT 0,
             added INTEGER NOT NULL DEFAULT 0,
             updated INTEGER NOT NULL DEFAULT 0,
             unchanged INTEGER NOT NULL DEFAULT 0,
             missing INTEGER NOT NULL DEFAULT 0,
             directory_errors INTEGER NOT NULL DEFAULT 0,
             file_errors INTEGER NOT NULL DEFAULT 0,
             error_message TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS app_index_runs_status_idx ON app_index_runs(status);
         CREATE TABLE IF NOT EXISTS app_index_errors (
             id INTEGER PRIMARY KEY,
             run_id INTEGER NOT NULL,
             relative_path TEXT NOT NULL,
             kind TEXT NOT NULL,
             message TEXT NOT NULL,
             created_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS app_index_errors_path_idx ON app_index_errors(relative_path);
         CREATE TABLE IF NOT EXISTS app_non_audio_sources (
             source_key TEXT PRIMARY KEY,
             size_bytes INTEGER NOT NULL,
             mtime_ns INTEGER NOT NULL,
             reason TEXT NOT NULL,
             original_id INTEGER NOT NULL,
             stored_path TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS app_decoder_state (name TEXT PRIMARY KEY, revision INTEGER NOT NULL);",
        )
        .map_err(database_error)?;
    ensure_metadata_retry_column(connection)?;
    let revision: Option<i64> = connection
        .query_row(
            "SELECT revision FROM app_decoder_state WHERE name='compatibility'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    if revision != Some(1) {
        let transaction = connection.unchecked_transaction().map_err(database_error)?;
        // Retry old failures once with the newly available decoder. Valid cached
        // metadata/envelopes survive, and new permanent failures remain bounded.
        transaction
            .execute("DELETE FROM app_audio_metadata WHERE status='error'", [])
            .map_err(database_error)?;
        transaction
            .execute(
                "INSERT OR REPLACE INTO app_decoder_state(name,revision) VALUES('compatibility',1)",
                [],
            )
            .map_err(database_error)?;
        transaction.commit().map_err(database_error)?;
    }
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'files')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(database_error)?
    {
        raise_autoincrement_watermark(connection)?;
    }
    Ok(())
}

/// Older databases predate `retry_count`; add it in place when missing.
fn ensure_metadata_retry_column(connection: &Connection) -> Result<(), String> {
    let has_column: bool = connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM pragma_table_info('app_audio_metadata')
               WHERE name = 'retry_count'
             )",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !has_column {
        connection
            .execute(
                "ALTER TABLE app_audio_metadata
                 ADD COLUMN retry_count INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .map_err(database_error)?;
    }
    Ok(())
}

fn count_files(connection: &Connection) -> Result<i64, String> {
    connection
        .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
        .map_err(database_error)
}

fn root_folders(database: &LibraryDatabase) -> Result<Vec<LibraryFolder>, String> {
    let roots = stored_library_roots(&database.connection)?;
    let absolute_keys = uses_absolute_file_keys(&database.connection)?;
    let use_root_prefixes = roots.len() > 1 || absolute_keys;
    roots
        .into_iter()
        .enumerate()
        .map(|(index, root)| {
            let normalized_root = normalized_root_text(&root);
            // An incrementally updated tree keeps its identities even when
            // the last absolute-keyed file is removed. Use the stored root
            // row rather than changing an empty root's key to "".
            let path = database.connection.query_row(
                "SELECT path FROM directories WHERE root_key=?1 COLLATE NOCASE AND parent_id IS NULL",
                params![normalized_root], |row| row.get::<_, String>(0),
            ).optional().map_err(database_error)?.unwrap_or_else(|| {
                if use_root_prefixes { normalized_root.clone() } else { String::new() }
            });
            let (count, has_children) = folder_prefix_stats(&database.connection, &path)?;
            let name = root
                .file_name()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| root.to_string_lossy().into_owned());
            Ok(LibraryFolder {
                id: format!("root:{index}:{normalized_root}"),
                name,
                path,
                source_path: Some(normalized_root),
                count,
                has_children,
                is_root: true,
                available: filesystem_path(&root).is_dir(),
            })
        })
        .collect()
}

fn folder_prefix_stats(connection: &Connection, prefix: &str) -> Result<(i64, bool), String> {
    if let Some(stats) = search_index::directory_stats(connection, prefix)? {
        return Ok(stats);
    }
    if prefix.is_empty() {
        return connection
            .query_row(
                "SELECT COUNT(*), EXISTS(
                   SELECT 1 FROM files
                   WHERE instr(replace(relative_path, '\\', '/'), '/') > 0
                   LIMIT 1
                 )
                 FROM files",
                [],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .map_err(database_error);
    }

    let normalized_prefix = prefix.replace('\\', "/").trim_end_matches('/').to_string();
    let remainder_start = normalized_prefix.chars().count().saturating_add(2) as i64;
    let pattern = format!("{}/%", escape_like_pattern(&normalized_prefix));
    connection
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(
               CASE WHEN instr(substr(replace(relative_path, '\\', '/'), ?1), '/') > 0
                    THEN 1 ELSE 0 END
             ), 0)
             FROM files
             WHERE replace(relative_path, '\\', '/') LIKE ?2 ESCAPE '\\'",
            params![remainder_start, pattern],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .map_err(database_error)
}

fn folder_children(
    connection: &Connection,
    parent_path: &str,
) -> Result<Vec<LibraryFolder>, String> {
    let parent_path = parent_path
        .trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    if search_index::directory_stats(connection, &parent_path)?.is_some() {
        let mut statement = connection
            .prepare(
                "SELECT path, name, descendant_count, has_children
             FROM directories
             WHERE parent_id = (SELECT id FROM directories WHERE path = ?1)
             ORDER BY name COLLATE NOCASE",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map(params![parent_path], |row| {
                let path: String = row.get(0)?;
                Ok(LibraryFolder {
                    id: format!("folder:{path}"),
                    name: row.get(1)?,
                    path,
                    source_path: None,
                    count: row.get(2)?,
                    has_children: row.get::<_, i64>(3)? != 0,
                    is_root: false,
                    available: true,
                })
            })
            .map_err(database_error)?;
        return rows.collect::<Result<Vec<_>, _>>().map_err(database_error);
    }
    let (sql, values) = if parent_path.is_empty() {
        (
            "WITH matches AS (
               SELECT replace(relative_path, '\\', '/') AS remainder FROM files
             )
             SELECT substr(remainder, 1, instr(remainder, '/') - 1) AS child_name,
                    COUNT(*) AS descendant_count,
                    MAX(CASE
                      WHEN instr(substr(remainder, instr(remainder, '/') + 1), '/') > 0
                      THEN 1 ELSE 0 END) AS has_children
             FROM matches
             WHERE instr(remainder, '/') > 0
             GROUP BY child_name
             ORDER BY child_name COLLATE NOCASE"
                .to_string(),
            Vec::<Value>::new(),
        )
    } else {
        let remainder_start = parent_path.chars().count().saturating_add(2) as i64;
        let pattern = format!("{}/%", escape_like_pattern(&parent_path));
        (
            "WITH matches AS (
               SELECT substr(replace(relative_path, '\\', '/'), ?1) AS remainder
               FROM files
               WHERE replace(relative_path, '\\', '/') LIKE ?2 ESCAPE '\\'
             )
             SELECT substr(remainder, 1, instr(remainder, '/') - 1) AS child_name,
                    COUNT(*) AS descendant_count,
                    MAX(CASE
                      WHEN instr(substr(remainder, instr(remainder, '/') + 1), '/') > 0
                      THEN 1 ELSE 0 END) AS has_children
             FROM matches
             WHERE instr(remainder, '/') > 0
             GROUP BY child_name
             ORDER BY child_name COLLATE NOCASE"
                .to_string(),
            vec![Value::Integer(remainder_start), Value::Text(pattern)],
        )
    };

    let mut statement = connection.prepare(&sql).map_err(database_error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            let name: String = row.get(0)?;
            let path = if parent_path.is_empty() {
                name.clone()
            } else {
                format!("{parent_path}/{name}")
            };
            Ok(LibraryFolder {
                id: format!("folder:{path}"),
                name,
                path,
                source_path: None,
                count: row.get(1)?,
                has_children: row.get::<_, i64>(2)? != 0,
                is_root: false,
                available: true,
            })
        })
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

fn search_folder_matches(
    connection: &Connection,
    query: &str,
    limit: Option<u32>,
) -> Result<Vec<LibraryFolder>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }

    let has_directory_index: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM directories LIMIT 1)",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if has_directory_index {
        return search_folder_matches_indexed(connection, query, limit);
    }

    let limit = limit
        .map(|value| i64::from(value.clamp(1, 200)))
        .unwrap_or(-1);
    let mut values = Vec::<Value>::new();
    let mut path_terms = Vec::new();
    for term in query.split_whitespace().filter(|term| !term.is_empty()) {
        path_terms.push("f.relative_path LIKE ? ESCAPE '\\'".to_string());
        values.push(Value::Text(format!("%{}%", escape_like_pattern(term))));
    }
    let file_filter = track_search_filter(query, None, &mut values);
    let mut sql = String::from("SELECT rtrim(rtrim(replace(f.relative_path, '\\', '/'), replace(replace(f.relative_path, '\\', '/'), '/', '')), '/') AS folder_path, COUNT(*) AS match_count FROM files f WHERE (");
    sql.push_str(&path_terms.join(" AND "));
    sql.push_str(&format!(" OR f.id IN ({file_filter})) GROUP BY folder_path HAVING folder_path != '' ORDER BY match_count DESC, folder_path COLLATE NOCASE LIMIT ?"));
    values.push(Value::Integer(limit));

    let mut statement = connection.prepare(&sql).map_err(database_error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            let path: String = row.get(0)?;
            let name = path
                .rsplit('/')
                .next()
                .filter(|value| !value.is_empty())
                .unwrap_or(&path)
                .to_string();
            Ok(LibraryFolder {
                id: format!("search:{path}"),
                name,
                path,
                source_path: None,
                count: row.get(1)?,
                has_children: false,
                is_root: false,
                available: true,
            })
        })
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

#[derive(Clone, Copy)]
struct SearchIdRange {
    first: i64,
    through: i64,
}

impl SearchIdRange {
    fn bind(self, values: &mut Vec<Value>) {
        values.extend([Value::Integer(self.first), Value::Integer(self.through)]);
    }
}

fn search_id_window(
    connection: &Connection,
    query: &str,
    after_id: Option<i64>,
    page_size: i64,
) -> Result<Option<Vec<i64>>, String> {
    let range = SearchIdRange {
        first: after_id.map_or(i64::MIN, |id| id.saturating_add(1)),
        through: after_id.unwrap_or(0).saturating_add((page_size * 4).clamp(256, 2_048)),
    };
    let mut values = Vec::new();
    range.bind(&mut values);
    let filter = track_search_filter(query, Some(range), &mut values);
    values.push(Value::Integer(page_size));
    let mut statement = connection
        .prepare_cached(&format!(
            "SELECT f.id FROM files f WHERE f.id>=? AND f.id<=? AND {filter} ORDER BY f.id LIMIT ?"
        ))
        .map_err(database_error)?;
    let ids: Vec<i64> = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| row.get(0))
        .map_err(database_error)?
        .collect::<Result<_, _>>()
        .map_err(database_error)?;
    // A full prefix of the ordered result is also the exact global page.
    // Sparse matches and gaps in IDs continue through the unrestricted path.
    Ok((ids.len() == page_size as usize).then_some(ids))
}

fn full_root_match_count(connection: &Connection, term: &str) -> Result<Option<i64>, String> {
    let mut values = Vec::new();
    let root_match = gram_name_filter(
        "root.id", "directory_name_grams", "directory_id", "root.name", term, None, &mut values,
    );
    let every_root_matches: bool = connection
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM directories WHERE parent_id IS NULL)
                   AND NOT EXISTS (
                     SELECT 1 FROM directories root WHERE root.parent_id IS NULL AND NOT ({root_match})
                   )"
            ),
            rusqlite::params_from_iter(values.iter()),
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !every_root_matches {
        return Ok(None);
    }
    // Check actual file membership. Cached directory counts alone cannot
    // prove that every file has a reachable directory.
    connection
        .query_row(
            "WITH RECURSIVE covered(id) AS (
                 SELECT id FROM directories WHERE parent_id IS NULL
                 UNION
                 SELECT child.id FROM directories child JOIN covered parent ON child.parent_id=parent.id
             ), total(n) AS MATERIALIZED (SELECT COUNT(*) FROM files)
             SELECT CASE WHEN total.n = (
                 SELECT COUNT(*) FROM files WHERE directory_id IN (SELECT id FROM covered)
             ) THEN total.n END FROM total",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)
}

fn gram_name_filter(
    id_expression: &str,
    gram_table: &str,
    gram_id_column: &str,
    name_expression: &str,
    term: &str,
    range: Option<SearchIdRange>,
    values: &mut Vec<Value>,
) -> String {
    let grams = search_index::query_grams(term);
    let placeholders = vec!["?"; grams.len()].join(", ");
    let gram_count = grams.len() as i64;
    values.extend(grams.into_iter().map(Value::Text));
    let range_predicate = if let Some(range) = range {
        range.bind(values);
        format!(" AND {gram_id_column}>=? AND {gram_id_column}<=?")
    } else {
        String::new()
    };
    let require_all = if gram_count == 1 {
        String::new()
    } else {
        values.push(Value::Integer(gram_count));
        format!(" GROUP BY {gram_id_column} HAVING COUNT(*) = ?")
    };
    values.push(Value::Text(format!("%{}%", escape_like_pattern(term))));
    format!(
        "({id_expression} IN (SELECT {gram_id_column} FROM {gram_table} \
         WHERE gram IN ({placeholders}){range_predicate}{require_all}) \
         AND {name_expression} LIKE ? ESCAPE '\\')"
    )
}

/// Matches each search term against the track name, tags, or any directory
/// containing the track. Directory matches include all descendants, so a
/// folder-name search returns the audio inside that folder as well.
fn track_search_filter(
    query: &str,
    range: Option<SearchIdRange>,
    values: &mut Vec<Value>,
) -> String {
    let terms = query
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return "1".into();
    }

    terms
        .into_iter()
        .map(|term| {
            let file_match = tag_search::file_filter(term, range, values);
            if let Some(range) = range {
                range.bind(values);
            }
            let directory_match = gram_name_filter(
                "matched_directory.id",
                "directory_name_grams",
                "directory_id",
                "matched_directory.name",
                term,
                None,
                values,
            );
            let directories = if range.is_some() {
                // Follow ancestors of the directories in the page window;
                // a matching root must not expand the whole directory tree.
                format!(
                    "WITH RECURSIVE ancestors(origin, id) AS (
                        SELECT DISTINCT scope.directory_id, scope.directory_id
                        FROM files scope
                        WHERE scope.id>=? AND scope.id<=? AND scope.directory_id IS NOT NULL
                        UNION
                        SELECT ancestors.origin, child.parent_id FROM ancestors
                        JOIN directories child ON child.id=ancestors.id WHERE child.parent_id IS NOT NULL
                     )
                     SELECT ancestors.origin FROM ancestors
                     JOIN directories matched_directory ON matched_directory.id=ancestors.id
                     WHERE {directory_match}"
                )
            } else {
                format!(
                    "
                    WITH RECURSIVE matching_directories(id) AS (
                        SELECT matched_directory.id FROM directories matched_directory WHERE {directory_match}
                        UNION
                        SELECT child.id FROM directories child
                        JOIN matching_directories parent ON child.parent_id=parent.id
                    )
                    SELECT id FROM matching_directories"
                )
            };
            format!("(({file_match}) OR f.directory_id IN ({directories}))")
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn search_folder_matches_indexed(
    connection: &Connection,
    query: &str,
    limit: Option<u32>,
) -> Result<Vec<LibraryFolder>, String> {
    let mut sql = String::from(
        "SELECT d.path, d.name, d.descendant_count, d.has_children FROM directories d WHERE ",
    );
    let mut values = Vec::<Value>::new();
    let terms = query
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .collect::<Vec<_>>();
    let use_grams = contains_cjk(query) || build_fts_query(query).is_empty();
    let mut direct = Vec::new();
    for term in &terms {
        if use_grams {
            direct.push(gram_name_filter(
                "d.id",
                "directory_name_grams",
                "directory_id",
                "d.name",
                term,
                None,
                &mut values,
            ));
        } else {
            direct.push("d.name LIKE ? ESCAPE '\\'".to_string());
            values.push(Value::Text(format!("%{}%", escape_like_pattern(term))));
        }
    }
    let file_filter = track_search_filter(query, None, &mut values);
    sql.push_str(&format!(
        "(d.descendant_count > 0 AND ({})) OR d.id IN (
           SELECT f.directory_id FROM files f WHERE {} GROUP BY f.directory_id
         ) ORDER BY d.descendant_count DESC, d.path COLLATE NOCASE LIMIT ?",
        direct.join(" AND "),
        file_filter,
    ));
    values.push(Value::Integer(
        limit
            .map(|value| i64::from(value.clamp(1, 200)))
            .unwrap_or(-1),
    ));
    let mut statement = connection.prepare(&sql).map_err(database_error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            let path: String = row.get(0)?;
            Ok(LibraryFolder {
                id: format!("search:{path}"),
                name: row.get(1)?,
                path,
                source_path: None,
                count: row.get(2)?,
                has_children: row.get::<_, i64>(3)? != 0,
                is_root: false,
                available: true,
            })
        })
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

fn normalized_root_text(path: &Path) -> String {
    let value = filesystem_path(path).to_string_lossy().replace('\\', "/");
    value.trim_end_matches('/').to_string()
}

fn compact_root_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = HashSet::new();
    let mut normalized = paths
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty())
        .filter_map(|path| {
            let text = normalized_root_text(&path);
            let key = if cfg!(windows) {
                text.to_lowercase()
            } else {
                text.clone()
            };
            unique.insert(key).then_some((text, path))
        })
        .collect::<Vec<_>>();
    normalized.sort_by_key(|(text, _)| text.len());

    let mut kept: Vec<(String, PathBuf)> = Vec::new();
    for (text, path) in normalized {
        let candidate = if cfg!(windows) {
            text.to_lowercase()
        } else {
            text.clone()
        };
        let nested = kept.iter().any(|(existing, _)| {
            let existing = if cfg!(windows) {
                existing.to_lowercase()
            } else {
                existing.clone()
            };
            candidate == existing || candidate.starts_with(&(existing + "/"))
        });
        if !nested {
            kept.push((text, path));
        }
    }
    kept.into_iter().map(|(_, path)| path).collect()
}

pub(crate) fn stored_library_roots(connection: &Connection) -> Result<Vec<PathBuf>, String> {
    let mut statement = connection
        .prepare("SELECT path FROM app_library_roots ORDER BY id")
        .map_err(database_error)?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

fn register_library_roots(connection: &Connection, requested: &[PathBuf]) -> Result<(), String> {
    if requested.is_empty() {
        return Ok(());
    }
    let mut combined = stored_library_roots(connection)?;
    combined.extend(requested.iter().cloned());
    let roots = compact_root_paths(combined);
    let transaction = connection.unchecked_transaction().map_err(database_error)?;
    transaction
        .execute("DELETE FROM app_library_roots", [])
        .map_err(database_error)?;
    for root in roots {
        transaction
            .execute(
                "INSERT INTO app_library_roots(path, added_at) VALUES (?1, ?2)",
                params![root.to_string_lossy(), unix_timestamp()],
            )
            .map_err(database_error)?;
    }
    transaction.commit().map_err(database_error)
}

fn remove_library_root_from_database(
    database: &mut LibraryDatabase,
    requested: &Path,
) -> Result<(), String> {
    remove_library_root_index(database, requested)?.run();
    Ok(())
}

fn remove_library_root_index(
    database: &mut LibraryDatabase,
    requested: &Path,
) -> Result<directory_removal::CleanupWork, String> {
    let started = std::time::Instant::now();
    let trace = |phase: &str| {
        if std::env::var_os("SOUND_LIBRARY_DIRECTORY_TRACE").is_some() {
            eprintln!("root removal {phase}: {:?}", started.elapsed());
        }
    };
    let stored_roots = stored_library_roots(&database.connection)?;
    let requested_normalized = normalized_root_text(requested);
    let matching_root = stored_roots
        .iter()
        .find(|root| {
            let candidate = normalized_root_text(root);
            if cfg!(windows) {
                candidate.eq_ignore_ascii_case(&requested_normalized)
            } else {
                candidate == requested_normalized
            }
        })
        .cloned()
        .ok_or_else(|| "该素材目录未在索引库中登记".to_string())?;
    let normalized_root = normalized_root_text(&matching_root);
    let directory_id: i64 = database
        .connection
        .query_row(
            "SELECT id FROM directories WHERE root_key=?1 COLLATE NOCASE AND parent_id IS NULL",
            params![normalized_root],
            |row| row.get(0),
        )
        .map_err(database_error)?;

    let transaction = database
        .connection
        .unchecked_transaction()
        .map_err(database_error)?;
    transaction
        .execute_batch(
            "DROP TABLE IF EXISTS temp.removed_library_tracks;
             CREATE TEMP TABLE removed_library_tracks(track_id INTEGER PRIMARY KEY);",
        )
        .map_err(database_error)?;
    transaction.execute(
        "INSERT INTO removed_library_tracks(track_id) SELECT id FROM files WHERE directory_id IN (
           WITH RECURSIVE subtree(id) AS (SELECT ?1 UNION ALL SELECT d.id FROM directories d JOIN subtree parent ON d.parent_id=parent.id)
           SELECT id FROM subtree)", [directory_id]
    ).map_err(database_error)?;
    let removed_relative_paths = {
        let mut statement = transaction
            .prepare(
                "SELECT relative_path FROM files WHERE id IN (SELECT track_id FROM removed_library_tracks)",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(database_error)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(database_error)?
    };
    trace("collect");
    for table in [
        "app_audio_metadata",
        "app_favorites",
        "app_notes",
        "app_tags",
    ] {
        transaction
            .execute(
                &format!(
                    "DELETE FROM {table} WHERE track_id IN (SELECT track_id FROM removed_library_tracks)"
                ),
                [],
            )
            .map_err(database_error)?;
    }
    transaction.execute("DELETE FROM app_index_errors WHERE relative_path IN (SELECT relative_path FROM files WHERE id IN (SELECT track_id FROM removed_library_tracks))", []).map_err(database_error)?;
    trace("annotations");
    transaction
        .execute(
            "DELETE FROM files_fts
             WHERE rowid IN (SELECT track_id FROM removed_library_tracks)",
            [],
        )
        .map_err(database_error)?;
    search_index::purge_removed_file_grams(&transaction)?;
    trace("search index");
    transaction
        .execute(
            "DELETE FROM files WHERE id IN (SELECT track_id FROM removed_library_tracks)",
            [],
        )
        .map_err(database_error)?;
    transaction
        .execute(
            "DELETE FROM app_library_roots WHERE path = ?1",
            params![matching_root.to_string_lossy().into_owned()],
        )
        .map_err(database_error)?;
    transaction
        .execute(
            "DELETE FROM app_excluded_directories WHERE root_path=?1 COLLATE NOCASE",
            params![normalized_root],
        )
        .map_err(database_error)?;
    search_index::remove_directory_subtree(&transaction, directory_id)?;
    trace("directory tree");
    transaction
        .execute_batch("DROP TABLE removed_library_tracks;")
        .map_err(database_error)?;
    transaction.commit().map_err(database_error)?;
    trace("commit");
    Ok(directory_removal::CleanupWork {
        database_path: database.database_path.clone(),
        roots: vec![matching_root],
        paths: removed_relative_paths,
    })
}

fn with_query_reader<T>(
    state: &LibraryState,
    slot: &Mutex<Option<QueryReader>>,
    lane: Option<(&QueryLane, &QueryToken)>,
    operation: impl FnOnce(&LibraryDatabase, &mut CountCache) -> Result<T, String>,
) -> Result<T, String> {
    if let Some((_, token)) = lane {
        token.check()?;
    }
    let path = state
        .query_path
        .lock()
        .map_err(|_| "查询路径锁已损坏")?
        .as_ref()
        .ok_or("素材库尚未初始化")?
        .clone();
    let mut reader = slot.lock().map_err(|_| "查询连接锁已损坏")?;
    if let Some((_, token)) = lane {
        token.check()?;
    }
    if reader
        .as_ref()
        .is_none_or(|reader| reader.database.database_path != path)
    {
        let connection = Connection::open_with_flags(
            filesystem_path(&path),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(database_error)?;
        connection
            .busy_timeout(Duration::from_secs(3))
            .map_err(database_error)?;
        connection
            .execute_batch(
                "PRAGMA temp_store=MEMORY; PRAGMA cache_size=-65536; PRAGMA mmap_size=268435456;",
            )
            .map_err(database_error)?;
        *reader = Some(QueryReader {
            database: LibraryDatabase {
                connection,
                root_path: None,
                database_path: path,
            },
            counts: CountCache::default(),
        });
    }
    let reader = reader.as_mut().expect("query reader initialized");
    let _active = lane
        .map(|(lane, token)| lane.activate(token, &reader.database.connection))
        .transpose()?;
    reader.database.root_path = stored_library_roots(&reader.database.connection)?
        .into_iter()
        .next();
    let transaction = reader
        .database
        .connection
        .unchecked_transaction()
        .map_err(database_error)?;
    // Pin a WAL snapshot before consulting the per-connection data version.
    transaction
        .query_row("SELECT 1 FROM files LIMIT 1", [], |_| Ok(()))
        .optional()
        .map_err(database_error)?;
    let version = transaction
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .map_err(database_error)?;
    reader.counts.sync_version(version);
    let result = operation(&reader.database, &mut reader.counts);
    if let Some((_, token)) = lane {
        token.check()?;
    }
    transaction.commit().map_err(database_error)?;
    result
}

fn with_database<T>(
    state: &&LibraryState,
    operation: impl FnOnce(&LibraryDatabase) -> Result<T, String>,
) -> Result<T, String> {
    let database = state
        .database
        .lock()
        .map_err(|_| "索引库锁已损坏".to_string())?;
    let database = database
        .as_ref()
        .ok_or_else(|| "素材库尚未初始化".to_string())?;
    operation(database)
}

fn build_fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .filter_map(|term| {
            let clean = term.replace('"', "");
            (!clean.is_empty()).then(|| format!("\"{}\"*", clean))
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn contains_cjk(query: &str) -> bool {
    query.chars().any(|character| {
        matches!(
            character as u32,
            0x2E80..=0x2FFF
                | 0x3040..=0x30FF
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xAC00..=0xD7AF
                | 0xF900..=0xFAFF
        )
    })
}

fn escape_like_pattern(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn color_for(id: i64) -> String {
    ["coral", "violet", "blue", "amber", "teal", "indigo"][id.rem_euclid(6) as usize].to_string()
}

fn database_error(error: rusqlite::Error) -> String {
    format!("索引库操作失败：{error}")
}

/// True when `path` lives under one of the registered library roots.
pub fn path_is_under_library_roots(state: &&LibraryState, path: &Path) -> Result<bool, String> {
    with_database(state, |database| {
        let roots = stored_library_roots(&database.connection)?;
        Ok(path_is_under_roots(path, &roots))
    })
}

pub fn registered_root_paths(state: &&LibraryState) -> Result<Vec<PathBuf>, String> {
    with_database(state, |database| stored_library_roots(&database.connection))
}

/// Offline maintenance mode reuses the normal cancellable cache workers and
/// touches only sources with recorded audio failures, preserving valid caches.
pub(crate) fn repair_index_errors(
    database_path: &Path,
    report_path: &Path,
) -> Result<serde_json::Value, String> {
    let connection = Connection::open(filesystem_path(database_path)).map_err(database_error)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(database_error)?;
    connection
        .execute_batch(
            "PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536; PRAGMA mmap_size=268435456;",
        )
        .map_err(database_error)?;
    ensure_index_schema(&connection)?;
    ensure_local_state_schema(&connection)?;
    let roots = stored_library_roots(&connection)?;
    ensure_search_index_ready(&connection, &roots)?;
    let mut failures = HashSet::new();
    let mut web_candidates = HashSet::new();
    {
        let mut statement = connection.prepare("SELECT relative_path,message FROM app_index_errors WHERE kind IN ('waveform_cache','audio_metadata')").map_err(database_error)?;
        for row in statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(database_error)?
        {
            let (path, message) = row.map_err(database_error)?;
            let key = path_identity::canonical_compare_key(&resolve_source_path(&roots, &path));
            if message.contains("isomp4: invalid ftyp data length") {
                web_candidates.insert(key.clone());
            }
            failures.insert(key);
        }
    }
    for (_, path, _, _) in
        waveform_cache::read_failures(&waveform_cache::cache_path_for(database_path), 10_000)?
    {
        failures.insert(path_identity::canonical_compare_key(&filesystem_path(
            Path::new(&path),
        )));
    }
    let mut sources = Vec::new();
    {
        let mut statement = connection
            .prepare(
                "SELECT id,relative_path,size_bytes,mtime_ns FROM files ORDER BY size_bytes,id",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(database_error)?;
        for row in rows {
            let (track_id, key, size_bytes, mtime_ns) = row.map_err(database_error)?;
            let path = resolve_source_path(&roots, &key);
            if failures.contains(&path_identity::canonical_compare_key(&path)) {
                sources.push(MetadataSource {
                    track_id,
                    path,
                    size_bytes,
                    mtime_ns,
                });
            }
        }
    }
    let excluded_before: i64 = connection
        .query_row("SELECT COUNT(*) FROM app_non_audio_sources", [], |row| {
            row.get(0)
        })
        .map_err(database_error)?;
    let total = sources.len();
    let mut documents = Vec::new();
    for source in &sources {
        if web_candidates.contains(&path_identity::canonical_compare_key(&source.path))
            && crate::audio::check_audio_source(&source.path)
                .err()
                .as_deref()
                == Some(crate::audio::HTML_DOCUMENT)
        {
            documents.push(source.clone());
        }
    }
    if !documents.is_empty() {
        let transaction = connection.unchecked_transaction().map_err(database_error)?;
        for source in &documents {
            exclude_non_audio_source(&transaction, source, crate::audio::HTML_DOCUMENT)?;
        }
        transaction.commit().map_err(database_error)?;
        sources.retain(|source| {
            !web_candidates.contains(&path_identity::canonical_compare_key(&source.path))
                || source_still_current(&connection, source).unwrap_or(true)
        });
    }
    let handle = MetadataWarmupHandle {
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(Mutex::new(MetadataWarmupProgress {
            kind: "repair".into(),
            status: "running".into(),
            total: total as u64,
            processed: (total - sources.len()) as u64,
            ..Default::default()
        })),
    };
    let finished = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !finished.load(Ordering::SeqCst) {
                if let Ok(snapshot) = warmup_progress_snapshot(&handle) {
                    if let Ok(bytes) = serde_json::to_vec_pretty(&snapshot) {
                        let _ = std::fs::write(report_path, bytes);
                    }
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let result = crate::waveform_warmup::repair_sources(database_path, &sources, &handle, 8);
        finished.store(true, Ordering::SeqCst);
        result
    });
    result?;
    let snapshot = warmup_progress_snapshot(&handle)?;
    let excluded_after: i64 = connection
        .query_row("SELECT COUNT(*) FROM app_non_audio_sources", [], |row| {
            row.get(0)
        })
        .map_err(database_error)?;
    let mut remaining = Vec::new();
    let mut statement = connection.prepare("SELECT relative_path,message FROM app_index_errors WHERE kind IN ('waveform_cache','audio_metadata') ORDER BY id").map_err(database_error)?;
    for row in statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(database_error)?
    {
        let (path, message) = row.map_err(database_error)?;
        remaining.push(serde_json::json!({ "path":path_identity::strip_extended_prefix_text(&path), "message":message }));
    }
    Ok(
        serde_json::json!({ "status":"completed", "total":total, "restored":snapshot.ready, "excluded":excluded_after-excluded_before, "remaining":remaining.len(), "elapsedMs":snapshot.elapsed_ms, "errors":remaining }),
    )
}

/// Allow registered library roots in the asset-protocol scope so playback of
/// known files keeps working after the config scope is narrowed away from `**`.

fn path_is_under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    path_identity::is_under_roots(path, roots)
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn mark_interrupted_runs(connection: &Connection) -> Result<(), String> {
    connection
        .execute(
            "UPDATE app_index_runs
             SET status = 'interrupted', finished_at = ?1,
                 error_message = CASE WHEN error_message = '' THEN '索引任务未正常完成，已标记为中断' ELSE error_message END
             WHERE status = 'running'",
            params![unix_timestamp()],
        )
        .map_err(database_error)?;
    Ok(())
}

#[path = "native_api.rs"]
mod native_api;
pub use native_api::NativeLibrary;

#[path = "directory_removal.rs"]
mod directory_removal;

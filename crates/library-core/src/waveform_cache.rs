use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{params, Connection, OptionalExtension};
use std::sync::Mutex;
static SCHEMA_GATE: Mutex<()> = Mutex::new(());

pub const CACHE_FORMAT_VERSION: i64 = 1;
pub const LIST_WAVEFORM_POINTS: usize = 512;
pub const DETAIL_WAVEFORM_POINTS: usize = 2048;

const CACHE_FILE_NAME: &str = "sound-library-waveforms.sqlite3";
const BLOB_MAGIC: &[u8; 4] = b"SLWF";

#[derive(Debug, Clone, Default)]
pub struct WaveformEnvelope {
    pub min: Vec<f32>,
    pub max: Vec<f32>,
}

impl WaveformEnvelope {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn points(&self) -> usize {
        self.min.len().min(self.max.len())
    }
}

#[derive(Debug, Clone)]
pub struct CachedWaveform {
    pub envelope: WaveformEnvelope,
    pub seconds: f64,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
}

pub fn cache_path_for(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(CACHE_FILE_NAME)
}

pub fn source_key(path: &Path) -> String {
    // A stable, case-insensitive path key keeps the sidecar small while still
    // allowing the main SQLite file to be rebuilt without orphaning cache rows.
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let mut first = 0xcbf29ce484222325u64;
    let mut second = 0x84222325cbf29ce4u64;
    for byte in normalized.as_bytes() {
        first ^= u64::from(*byte);
        first = first.wrapping_mul(0x100000001b3);
        second ^= u64::from(*byte).wrapping_add(0x9e);
        second = second.wrapping_mul(0x100000001b3);
        second = second.rotate_left(7);
    }
    format!("{first:016x}{second:016x}")
}

pub fn open(path: &Path) -> Result<Connection, String> {
    let _schema = SCHEMA_GATE.lock().map_err(|_| "波形缓存初始化锁已损坏")?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建波形缓存目录失败：{error}"))?;
    }
    let mut connection = Connection::open(path).map_err(database_error)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(database_error)?;
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS waveform_cache (
               source_key TEXT PRIMARY KEY,
               size_bytes INTEGER NOT NULL,
               mtime_ns INTEGER NOT NULL,
               format_version INTEGER NOT NULL,
               seconds REAL NOT NULL DEFAULT 0,
               sample_rate INTEGER,
               channels INTEGER,
               points INTEGER NOT NULL,
               data BLOB NOT NULL,
               created_at INTEGER NOT NULL,
               last_accessed_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS waveform_cache_access_idx
               ON waveform_cache(last_accessed_at);
             CREATE TABLE IF NOT EXISTS waveform_cache_schema (
               name TEXT PRIMARY KEY, version INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS waveform_cache_errors (
               source_key TEXT PRIMARY KEY,
               source_path TEXT NOT NULL,
               size_bytes INTEGER NOT NULL,
               mtime_ns INTEGER NOT NULL,
               message TEXT NOT NULL,
               created_at INTEGER NOT NULL
             );",
        )
        .map_err(database_error)?;
    ensure_signatures(&mut connection)?;
    Ok(connection)
}

/// One-time migration reads existing envelope headers; subsequent restarts
/// read only this small catalog. Triggers keep it consistent with every writer.
fn ensure_signatures(connection: &mut Connection) -> Result<(), String> {
    let installed: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM waveform_cache_schema WHERE name='signatures' AND version=1)",
        [], |row| row.get(0),
    ).map_err(database_error)?;
    if installed {
        return Ok(());
    }
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(database_error)?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS waveform_signatures (
           source_key TEXT PRIMARY KEY, size_bytes INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
           format_version INTEGER NOT NULL, points INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS waveform_signature_insert AFTER INSERT ON waveform_cache BEGIN
           INSERT OR REPLACE INTO waveform_signatures
           SELECT NEW.source_key,NEW.size_bytes,NEW.mtime_ns,NEW.format_version,NEW.points
           WHERE NEW.points>0 AND length(NEW.data)=12+NEW.points*4 AND substr(NEW.data,1,4)=X'534C5746';
         END;
         CREATE TRIGGER IF NOT EXISTS waveform_signature_update
         AFTER UPDATE OF source_key,size_bytes,mtime_ns,format_version,points,data ON waveform_cache BEGIN
           DELETE FROM waveform_signatures WHERE source_key=OLD.source_key OR source_key=NEW.source_key;
           INSERT OR REPLACE INTO waveform_signatures
           SELECT NEW.source_key,NEW.size_bytes,NEW.mtime_ns,NEW.format_version,NEW.points
           WHERE NEW.points>0 AND length(NEW.data)=12+NEW.points*4 AND substr(NEW.data,1,4)=X'534C5746';
         END;
         CREATE TRIGGER IF NOT EXISTS waveform_signature_delete AFTER DELETE ON waveform_cache BEGIN
           DELETE FROM waveform_signatures WHERE source_key=OLD.source_key;
         END;
         INSERT OR REPLACE INTO waveform_signatures
           SELECT source_key,size_bytes,mtime_ns,format_version,points FROM waveform_cache
           WHERE points>0 AND length(data)=12+points*4 AND substr(data,1,4)=X'534C5746';
         INSERT OR REPLACE INTO waveform_cache_schema(name,version) VALUES('signatures',1);"
    ).map_err(database_error)?;
    transaction.commit().map_err(database_error)
}

/// Lightweight connections for an already initialized cache. Idle background
/// lanes never run schema/journal initialization concurrently with writers.
pub fn open_worker(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open(path).map_err(database_error)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(database_error)?;
    connection
        .execute_batch(
            "PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-2048;",
        )
        .map_err(database_error)?;
    Ok(connection)
}

/// Browsing cached peaks must never acquire SQLite's writer lock or initialize
/// the schema. Keep this connection alive across viewport batches so its page
/// and prepared-statement caches survive scrolling.
#[derive(Default)]
pub struct WaveformReader {
    database: Option<(PathBuf, Connection)>,
}

impl WaveformReader {
    pub fn connection(&mut self, path: &Path) -> Result<Option<&Connection>, String> {
        if self
            .database
            .as_ref()
            .is_some_and(|(current, _)| current != path)
        {
            self.database = None;
        }
        if self.database.is_none() {
            if !path.is_file() {
                return Ok(None);
            }
            let connection =
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(database_error)?;
            connection
                .busy_timeout(std::time::Duration::from_secs(1))
                .map_err(database_error)?;
            connection
                .execute_batch("PRAGMA cache_size=-8192;")
                .map_err(database_error)?;
            self.database = Some((path.to_path_buf(), connection));
        }
        Ok(self.database.as_ref().map(|(_, connection)| connection))
    }
}

pub fn record_failure(
    connection: &Connection,
    path: &Path,
    size_bytes: i64,
    mtime_ns: i64,
    message: &str,
) -> Result<(), String> {
    connection.execute("INSERT INTO waveform_cache_errors(source_key,source_path,size_bytes,mtime_ns,message,created_at)
        VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(source_key) DO UPDATE SET source_path=excluded.source_path,
        size_bytes=excluded.size_bytes,mtime_ns=excluded.mtime_ns,message=excluded.message,created_at=excluded.created_at",
        params![source_key(path),path.to_string_lossy(),size_bytes,mtime_ns,message,unix_timestamp()]).map_err(database_error)?;
    connection
        .execute(
            "DELETE FROM waveform_cache_errors WHERE rowid NOT IN
        (SELECT rowid FROM waveform_cache_errors ORDER BY created_at DESC,rowid DESC LIMIT 10000)",
            [],
        )
        .map_err(database_error)?;
    Ok(())
}

pub fn read_failures(path: &Path, limit: i64) -> Result<Vec<(i64, String, String, i64)>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(database_error)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(database_error)?;
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='waveform_cache_errors')",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare("SELECT -rowid,source_path,message,created_at FROM waveform_cache_errors ORDER BY created_at DESC,rowid DESC LIMIT ?1").map_err(database_error)?;
    let rows = statement
        .query_map(params![limit], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

pub fn clear_failures(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Ok(());
    }
    let connection = open(path)?;
    connection
        .execute("DELETE FROM waveform_cache_errors", [])
        .map_err(database_error)?;
    Ok(())
}

pub fn read(
    connection: &Connection,
    path: &Path,
    size_bytes: i64,
    mtime_ns: i64,
    requested_points: usize,
) -> Result<Option<CachedWaveform>, String> {
    let key = source_key(path);
    let row = connection
        .prepare_cached(
            "SELECT size_bytes, mtime_ns, format_version, seconds, sample_rate,
                    channels, points, data
             FROM waveform_cache
             WHERE source_key = ?1",
        )
        .map_err(database_error)?
        .query_row(params![key], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, f64>(3)?,
                row.get::<_, Option<u32>>(4)?,
                row.get::<_, Option<u16>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Vec<u8>>(7)?,
            ))
        })
        .optional()
        .map_err(database_error)?;
    let Some((cached_size, cached_mtime, version, seconds, sample_rate, channels, points, data)) =
        row
    else {
        return Ok(None);
    };
    if cached_size != size_bytes
        || cached_mtime != mtime_ns
        || version != CACHE_FORMAT_VERSION
        || points < requested_points as i64
    {
        return Ok(None);
    }
    let envelope = decode_envelope(&data)?;
    if envelope.points() < requested_points {
        return Ok(None);
    }
    Ok(Some(CachedWaveform {
        envelope: if envelope.points() > requested_points {
            resample_envelope(&envelope, requested_points)
        } else {
            envelope
        },
        seconds,
        sample_rate,
        channels,
    }))
}

pub fn write(
    connection: &Connection,
    path: &Path,
    size_bytes: i64,
    mtime_ns: i64,
    seconds: f64,
    sample_rate: Option<u32>,
    channels: Option<u16>,
    envelope: &WaveformEnvelope,
) -> Result<(), String> {
    let points = envelope.points();
    if points == 0 {
        return Err("波形缓存不能为空".to_string());
    }
    let key = source_key(path);
    let data = encode_envelope(envelope)?;
    let now = unix_timestamp();
    connection
        .execute(
            "INSERT INTO waveform_cache(
               source_key, size_bytes, mtime_ns, format_version, seconds,
               sample_rate, channels, points, data, created_at, last_accessed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
             ON CONFLICT(source_key) DO UPDATE SET
               size_bytes = excluded.size_bytes,
               mtime_ns = excluded.mtime_ns,
               format_version = excluded.format_version,
               seconds = excluded.seconds,
               sample_rate = excluded.sample_rate,
               channels = excluded.channels,
               points = excluded.points,
               data = excluded.data,
               last_accessed_at = excluded.last_accessed_at",
            params![
                key,
                size_bytes,
                mtime_ns,
                CACHE_FORMAT_VERSION,
                seconds,
                sample_rate,
                channels,
                points as i64,
                data,
                now,
            ],
        )
        .map_err(database_error)?;
    connection
        .execute(
            "DELETE FROM waveform_cache_errors WHERE source_key=?1",
            params![key],
        )
        .map_err(database_error)?;
    Ok(())
}

fn encode_envelope(envelope: &WaveformEnvelope) -> Result<Vec<u8>, String> {
    let points = envelope.points();
    if points > u32::MAX as usize {
        return Err("波形点数超出缓存格式限制".to_string());
    }
    let mut data = Vec::with_capacity(12 + points * 4);
    data.extend_from_slice(BLOB_MAGIC);
    data.extend_from_slice(&(CACHE_FORMAT_VERSION as u16).to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&(points as u32).to_le_bytes());
    for index in 0..points {
        data.extend_from_slice(&quantize(envelope.min[index]).to_le_bytes());
        data.extend_from_slice(&quantize(envelope.max[index]).to_le_bytes());
    }
    Ok(data)
}

fn decode_envelope(data: &[u8]) -> Result<WaveformEnvelope, String> {
    if data.len() < 12 || &data[0..4] != BLOB_MAGIC {
        return Err("波形缓存格式无效".to_string());
    }
    let version = u16::from_le_bytes([data[4], data[5]]) as i64;
    if version != CACHE_FORMAT_VERSION {
        return Err("波形缓存版本不兼容".to_string());
    }
    let points = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let expected = 12usize.saturating_add(points.saturating_mul(4));
    if points == 0 || data.len() < expected {
        return Err("波形缓存数据不完整".to_string());
    }
    let mut min = Vec::with_capacity(points);
    let mut max = Vec::with_capacity(points);
    for index in 0..points {
        let offset = 12 + index * 4;
        let min_value = i16::from_le_bytes([data[offset], data[offset + 1]]);
        let max_value = i16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        min.push(f32::from(min_value) / f32::from(i16::MAX));
        max.push(f32::from(max_value) / f32::from(i16::MAX));
    }
    Ok(WaveformEnvelope { min, max })
}

fn quantize(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

pub fn resample_envelope(envelope: &WaveformEnvelope, target_points: usize) -> WaveformEnvelope {
    if target_points == 0 || envelope.points() == 0 {
        return WaveformEnvelope::empty();
    }
    let source_points = envelope.points();
    let mut min = Vec::with_capacity(target_points);
    let mut max = Vec::with_capacity(target_points);
    for index in 0..target_points {
        let start = index * source_points / target_points;
        let end = ((index + 1) * source_points / target_points)
            .max(start + 1)
            .min(source_points);
        min.push(envelope.min[start..end].iter().copied().fold(1.0, f32::min));
        max.push(
            envelope.max[start..end]
                .iter()
                .copied()
                .fold(-1.0, f32::max),
        );
    }
    WaveformEnvelope { min, max }
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn database_error(error: rusqlite::Error) -> String {
    format!("波形缓存数据库错误：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_reads_binary_cache() {
        let workspace =
            std::env::temp_dir().join(format!("waveform-cache-test-{}", std::process::id()));
        let database = workspace.join("cache.sqlite3");
        std::fs::create_dir_all(&workspace).expect("create cache test directory");
        let connection = open(&database).expect("open cache database");
        let path = workspace.join("sound.wav");
        let envelope = WaveformEnvelope {
            min: vec![-1.0, -0.25, 0.0],
            max: vec![0.5, 0.75, 1.0],
        };
        write(
            &connection,
            &path,
            12,
            34,
            1.5,
            Some(48_000),
            Some(2),
            &envelope,
        )
        .expect("write cache");
        let cached = read(&connection, &path, 12, 34, 2)
            .expect("read cache")
            .expect("cache hit");
        assert_eq!(cached.envelope.points(), 2);
        assert!((cached.seconds - 1.5).abs() < f64::EPSILON);
        assert_eq!(cached.sample_rate, Some(48_000));
        assert!(read(&connection, &path, 13, 34, 2)
            .expect("read stale cache")
            .is_none());
        drop(connection);
        let _ = std::fs::remove_dir_all(workspace);
    }
}

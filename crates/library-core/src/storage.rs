//! Project-local storage for the unified library, waveform cache and WebView.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

use crate::path_identity;

const SETTINGS_FILE: &str = ".sound-library-settings.json";
const DATA_DIRECTORY: &str = ".sound-library-data";
const DATABASE_FILE: &str = "sound-library.sqlite3";
const WAVEFORM_FILE: &str = "sound-library-waveforms.sqlite3";
static SETTINGS_WRITE_GATE: Mutex<()> = Mutex::new(());
fn default_workers() -> usize {
    2
}
fn default_auto_import() -> bool {
    true
}

#[derive(Debug, Clone)]
pub struct StoragePaths {
    pub data_directory: PathBuf,
    pub database_path: PathBuf,
    pub waveform_path: PathBuf,
    pub webview_directory: PathBuf,
    pub temporary_directory: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageSettings {
    pub data_directory: String,
    pub database_path: String,
    pub waveform_path: String,
    pub webview_directory: String,
    pub temporary_directory: String,
    pub restart_required: bool,
    pub waveform_workers: usize,
    pub max_waveform_workers: usize,
    pub auto_cache_on_import: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsFile {
    data_directory: String,
    #[serde(default)]
    precompute_waveforms: bool,
    #[serde(default = "default_workers")]
    waveform_workers: usize,
    #[serde(default = "default_auto_import")]
    auto_cache_on_import: bool,
}

fn read_settings_at(file: &Path) -> Result<SettingsFile, String> {
    if !file.exists() {
        return Ok(SettingsFile {
            data_directory: workspace_root()
                .join(DATA_DIRECTORY)
                .to_string_lossy()
                .into_owned(),
            precompute_waveforms: false,
            waveform_workers: default_workers(),
            auto_cache_on_import: true,
        });
    }
    serde_json::from_slice(&fs::read(file).map_err(|error| format!("读取设置失败：{error}"))?)
        .map_err(|error| format!("设置格式无效：{error}"))
}

fn save_settings_at(file: &Path, settings: &SettingsFile) -> Result<(), String> {
    let parent = file.parent().ok_or("无法确定设置目录")?;
    fs::create_dir_all(parent).map_err(|error| format!("创建设置目录失败：{error}"))?;
    let bytes =
        serde_json::to_vec_pretty(settings).map_err(|error| format!("保存设置失败：{error}"))?;
    let temporary = file.with_extension("json.tmp");
    fs::write(&temporary, bytes).map_err(|error| format!("写入设置失败：{error}"))?;
    fs::rename(&temporary, file).map_err(|error| format!("保存设置失败：{error}"))
}

pub fn max_waveform_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(32)
}

pub fn waveform_preferences() -> Result<(usize, bool), String> {
    let settings = read_settings_at(&settings_path())?;
    Ok((
        settings.waveform_workers.clamp(1, max_waveform_workers()),
        settings.auto_cache_on_import,
    ))
}

pub fn set_waveform_preferences(
    workers: usize,
    auto_cache_on_import: bool,
) -> Result<StorageSettings, String> {
    if workers == 0 || workers > max_waveform_workers() {
        return Err(format!("并发数需在 1–{} 之间", max_waveform_workers()));
    }
    let _write = SETTINGS_WRITE_GATE
        .lock()
        .map_err(|_| "设置写入锁已损坏".to_string())?;
    let file = settings_path();
    let mut settings = read_settings_at(&file)?;
    settings.waveform_workers = workers;
    settings.auto_cache_on_import = auto_cache_on_import;
    save_settings_at(&file, &settings)?;
    crate::waveform_warmup::set_worker_limit(workers);
    Ok(details(&paths()?, false))
}

pub fn workspace_root() -> PathBuf {
    env::var_os("SOUND_LIBRARY_WORKSPACE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn settings_path() -> PathBuf {
    workspace_root().join(SETTINGS_FILE)
}

pub fn paths_for(data_directory: PathBuf) -> Result<StoragePaths, String> {
    if !data_directory.is_absolute() {
        return Err("数据目录必须是绝对路径".to_string());
    }
    Ok(StoragePaths {
        database_path: data_directory.join(DATABASE_FILE),
        waveform_path: data_directory.join(WAVEFORM_FILE),
        webview_directory: data_directory.join("webview2"),
        temporary_directory: data_directory.join("tmp"),
        data_directory,
    })
}

pub fn paths() -> Result<StoragePaths, String> {
    let file = settings_path();
    let data_directory = if file.is_file() {
        let bytes = fs::read(&file).map_err(|error| format!("读取数据目录设置失败：{error}"))?;
        let settings: SettingsFile = serde_json::from_slice(&bytes)
            .map_err(|error| format!("数据目录设置格式无效：{error}"))?;
        PathBuf::from(settings.data_directory)
    } else {
        workspace_root().join(DATA_DIRECTORY)
    };
    paths_for(data_directory)
}

pub fn prepare() -> Result<StoragePaths, String> {
    let paths = paths()?;
    fs::create_dir_all(&paths.temporary_directory)
        .map_err(|error| format!("创建测试临时目录失败：{error}"))?;
    fs::create_dir_all(&paths.webview_directory)
        .map_err(|error| format!("创建 WebView 数据目录失败：{error}"))?;
    if !settings_path().exists() {
        persist_directory(&paths.data_directory)?;
    }
    Ok(paths)
}

pub fn persist_directory(directory: &Path) -> Result<(), String> {
    persist_directory_at(&settings_path(), directory)
}

fn persist_directory_at(file: &Path, directory: &Path) -> Result<(), String> {
    let paths = paths_for(directory.to_path_buf())?;
    let _write = SETTINGS_WRITE_GATE
        .lock()
        .map_err(|_| "设置写入锁已损坏".to_string())?;
    let mut settings = read_settings_at(file)?;
    settings.data_directory = paths.data_directory.to_string_lossy().into_owned();
    save_settings_at(file, &settings)
}

pub fn precompute_enabled() -> Result<bool, String> {
    let file = settings_path();
    if !file.is_file() {
        return Ok(false);
    }
    let settings: SettingsFile = serde_json::from_slice(
        &fs::read(file).map_err(|error| format!("读取波形预生成设置失败：{error}"))?,
    )
    .map_err(|error| format!("波形预生成设置无效：{error}"))?;
    Ok(settings.precompute_waveforms)
}

pub fn set_precompute_enabled(enabled: bool) -> Result<(), String> {
    let _write = SETTINGS_WRITE_GATE
        .lock()
        .map_err(|_| "设置写入锁已损坏".to_string())?;
    let file = settings_path();
    let mut settings = read_settings_at(&file)?;
    settings.precompute_waveforms = enabled;
    save_settings_at(&file, &settings)
}

pub fn validate_destination(directory: &Path, roots: &[PathBuf]) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(directory)
        .map_err(|error| format!("数据目录不存在或无法访问：{error}"))?;
    let target = PathBuf::from(path_identity::strip_extended_prefix_text(
        &canonical.to_string_lossy(),
    ));
    if !target.is_dir() {
        return Err("请选择一个文件夹作为数据目录".to_string());
    }
    let target_key = path_identity::canonical_compare_key(&target);
    for root in roots {
        let root_key = path_identity::canonical_compare_key(root);
        if target_key == root_key
            || target_key.starts_with(&(root_key.clone() + "/"))
            || root_key.starts_with(&(target_key.clone() + "/"))
        {
            return Err("数据目录不能与已登记的素材目录重叠".to_string());
        }
    }
    Ok(target)
}

pub fn details(paths: &StoragePaths, restart_required: bool) -> StorageSettings {
    let (waveform_workers, auto_cache_on_import) = waveform_preferences().unwrap_or((2, true));
    StorageSettings {
        data_directory: paths.data_directory.to_string_lossy().into_owned(),
        database_path: paths.database_path.to_string_lossy().into_owned(),
        waveform_path: paths.waveform_path.to_string_lossy().into_owned(),
        webview_directory: paths.webview_directory.to_string_lossy().into_owned(),
        temporary_directory: paths.temporary_directory.to_string_lossy().into_owned(),
        restart_required,
        waveform_workers,
        max_waveform_workers: max_waveform_workers(),
        auto_cache_on_import,
    }
}

pub fn get_storage_settings() -> Result<StorageSettings, String> {
    let current = paths()?;
    Ok(details(&current, false))
}

/// SQLite creates a consistent snapshot even when its source has a WAL file.
pub fn snapshot_sqlite(source: &Connection, destination: &Path) -> Result<(), String> {
    if destination.exists() {
        return Err(format!("目标数据库已存在：{}", destination.display()));
    }
    source
        .execute(
            "VACUUM INTO ?1",
            params![destination.to_string_lossy().into_owned()],
        )
        .map_err(|error| format!("复制数据库失败：{error}"))?;
    verify_sqlite(destination)
}

pub fn snapshot_sqlite_file(source: &Path, destination: &Path) -> Result<(), String> {
    if !source.is_file() {
        return Ok(());
    }
    let connection = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("读取原有缓存失败：{error}"))?;
    snapshot_sqlite(&connection, destination)
}

pub fn verify_sqlite(path: &Path) -> Result<(), String> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("验证数据库失败：{error}"))?;
    let result: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| format!("检查数据库完整性失败：{error}"))?;
    if result == "ok" {
        Ok(())
    } else {
        Err(format!("数据库完整性检查失败：{result}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture() -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "sound-library-storage-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create storage fixture");
        path
    }

    #[test]
    fn sqlite_snapshot_includes_a_live_wal_transaction() {
        let workspace = fixture();
        let source_path = workspace.join("source.sqlite3");
        let copy_path = workspace.join("copy.sqlite3");
        let source = Connection::open(&source_path).expect("open source");
        source
            .execute_batch(
                "PRAGMA journal_mode=WAL;
            CREATE TABLE entries(value TEXT NOT NULL);
            INSERT INTO entries(value) VALUES ('from-wal');",
            )
            .expect("write source");
        snapshot_sqlite(&source, &copy_path).expect("snapshot live database");
        let copy = Connection::open_with_flags(&copy_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open snapshot");
        let value: String = copy
            .query_row("SELECT value FROM entries", [], |row| row.get(0))
            .expect("read snapshot");
        assert_eq!(value, "from-wal");
        drop(copy);
        drop(source);
        fs::remove_dir_all(workspace).expect("remove own storage fixture");
    }

    #[test]
    fn settings_can_be_replaced_without_losing_the_selected_path() {
        let workspace = fixture();
        let file = workspace.join("settings.json");
        let first = workspace.join("first");
        let second = workspace.join("second");
        persist_directory_at(&file, &first).expect("save first location");
        fs::write(
            &file,
            serde_json::to_vec(&SettingsFile {
                data_directory: first.to_string_lossy().into_owned(),
                precompute_waveforms: true,
                waveform_workers: 1,
                auto_cache_on_import: false,
            })
            .unwrap(),
        )
        .unwrap();
        persist_directory_at(&file, &second).expect("replace location");
        let saved: SettingsFile = serde_json::from_slice(&fs::read(&file).expect("read setting"))
            .expect("decode setting");
        assert_eq!(saved.data_directory, second.to_string_lossy());
        assert_eq!(saved.waveform_workers, 1);
        assert!(!saved.auto_cache_on_import);
        assert!(
            saved.precompute_waveforms,
            "migration must preserve background resume preference"
        );
        fs::remove_dir_all(workspace).expect("remove own storage fixture");
    }

    #[test]
    fn legacy_settings_get_safe_waveform_defaults() {
        let workspace = fixture();
        let file = workspace.join("legacy.json");
        fs::write(
            &file,
            br#"{"dataDirectory":"S:/library","precomputeWaveforms":true}"#,
        )
        .unwrap();
        let settings = read_settings_at(&file).unwrap();
        assert_eq!(settings.waveform_workers, 2);
        assert!(settings.auto_cache_on_import);
        assert!(settings.precompute_waveforms);
        fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn data_directory_cannot_overlap_the_audio_root() {
        let workspace = fixture();
        let audio = workspace.join("audio");
        let nested = audio.join("cache");
        let data = workspace.join("data");
        for path in [&audio, &nested, &data] {
            fs::create_dir_all(path).expect("create test directory");
        }
        let roots = vec![audio.clone()];
        assert!(validate_destination(&audio, &roots).is_err());
        assert!(validate_destination(&nested, &roots).is_err());
        assert!(validate_destination(&workspace, &roots).is_err());
        assert!(validate_destination(&data, &roots).is_ok());
        fs::remove_dir_all(workspace).expect("remove own storage fixture");
    }
}

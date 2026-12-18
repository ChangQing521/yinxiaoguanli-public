use rusqlite::Connection;
use serde::{Deserialize, Serialize};

pub const CURSOR_EXPIRED: &str = "查询结果已更新，请刷新结果";

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Revision {
    pub files: i64,
    pub annotations: i64,
    pub metadata: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PageCursor {
    pub id: i64,
    pub sort: String,
    pub name: Option<String>,
    pub seconds: Option<f64>,
    pub filter: String,
    pub revision: Revision,
}

pub fn revision(
    connection: &Connection,
    annotations: bool,
    metadata: bool,
) -> Result<Revision, String> {
    connection.query_row("SELECT files_revision,annotations_revision,metadata_revision FROM app_paging_revision WHERE id=1",[], |row| {
        Ok(Revision { files:row.get(0)?,annotations:if annotations { row.get(1)? } else { 0 },metadata:if metadata { row.get(2)? } else { 0 } })
    }).map_err(|e|format!("读取分页版本失败：{e}"))
}

/// Native additions are compatible with the original index and annotations.
/// Existing metadata is copied once; subsequent writes maintain sort keys.
pub fn ensure_schema(connection: &Connection) -> Result<(), String> {
    let initialized:bool=connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name='native_paging_files_insert')",[],|r|r.get(0)).map_err(|e|e.to_string())?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|e| e.to_string())?;
    transaction.execute_batch("CREATE TABLE IF NOT EXISTS app_paging_revision(id INTEGER PRIMARY KEY CHECK(id=1),files_revision INTEGER NOT NULL DEFAULT 0,annotations_revision INTEGER NOT NULL DEFAULT 0,metadata_revision INTEGER NOT NULL DEFAULT 0);
      INSERT OR IGNORE INTO app_paging_revision(id) VALUES(1);
      CREATE TABLE IF NOT EXISTS app_sort_values(track_id INTEGER PRIMARY KEY,seconds REAL NOT NULL DEFAULT 0);
      CREATE INDEX IF NOT EXISTS native_files_name_sort ON files(name COLLATE NOCASE,id);
      CREATE INDEX IF NOT EXISTS native_duration_sort ON app_sort_values(seconds,track_id);").map_err(|e|e.to_string())?;
    if !initialized {
        transaction.execute_batch("DELETE FROM app_sort_values; INSERT INTO app_sort_values(track_id,seconds) SELECT f.id,COALESCE(m.seconds,0) FROM files f LEFT JOIN app_audio_metadata m ON m.track_id=f.id;").map_err(|e|e.to_string())?;
    }
    transaction.execute_batch("CREATE TRIGGER IF NOT EXISTS native_paging_files_insert AFTER INSERT ON files BEGIN
      INSERT OR REPLACE INTO app_sort_values(track_id,seconds) VALUES(new.id,COALESCE((SELECT seconds FROM app_audio_metadata WHERE track_id=new.id),0));
      UPDATE app_paging_revision SET files_revision=files_revision+1 WHERE id=1; END;
      CREATE TRIGGER IF NOT EXISTS native_paging_files_update AFTER UPDATE ON files WHEN old.name IS NOT new.name OR old.relative_path IS NOT new.relative_path OR old.extension IS NOT new.extension OR old.size_bytes IS NOT new.size_bytes OR old.mtime_ns IS NOT new.mtime_ns OR old.directory_id IS NOT new.directory_id BEGIN
      UPDATE app_paging_revision SET files_revision=files_revision+1 WHERE id=1; END;
      CREATE TRIGGER IF NOT EXISTS native_paging_files_delete AFTER DELETE ON files BEGIN
      DELETE FROM app_sort_values WHERE track_id=old.id;
      UPDATE app_paging_revision SET files_revision=files_revision+1 WHERE id=1; END;
      CREATE TRIGGER IF NOT EXISTS native_paging_metadata_insert AFTER INSERT ON app_audio_metadata BEGIN
      UPDATE app_sort_values SET seconds=COALESCE(new.seconds,0) WHERE track_id=new.track_id;
      UPDATE app_paging_revision SET metadata_revision=metadata_revision+1 WHERE id=1; END;
      CREATE TRIGGER IF NOT EXISTS native_paging_metadata_update AFTER UPDATE ON app_audio_metadata WHEN old.seconds IS NOT new.seconds OR old.status IS NOT new.status BEGIN
      UPDATE app_sort_values SET seconds=COALESCE(new.seconds,0) WHERE track_id=new.track_id;
      UPDATE app_paging_revision SET metadata_revision=metadata_revision+1 WHERE id=1; END;
      CREATE TRIGGER IF NOT EXISTS native_paging_metadata_delete AFTER DELETE ON app_audio_metadata BEGIN
      UPDATE app_sort_values SET seconds=0 WHERE track_id=old.track_id;
      UPDATE app_paging_revision SET metadata_revision=metadata_revision+1 WHERE id=1; END;").map_err(|e|e.to_string())?;
    for table in ["app_favorites", "app_tags"] {
        for event in ["INSERT", "UPDATE", "DELETE"] {
            transaction.execute_batch(&format!("CREATE TRIGGER IF NOT EXISTS native_paging_{table}_{event} AFTER {event} ON {table} BEGIN UPDATE app_paging_revision SET annotations_revision=annotations_revision+1 WHERE id=1; END;")).map_err(|e|e.to_string())?;
        }
    }
    transaction.commit().map_err(|e| e.to_string())
}

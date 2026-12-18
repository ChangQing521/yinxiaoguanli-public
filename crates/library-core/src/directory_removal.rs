//! Remove an indexed subtree without touching source files. Exclusions keep a
//! later refresh from silently adding a deliberately removed directory again.
use super::*;

pub(super) struct CleanupWork {
    pub(super) database_path: PathBuf,
    pub(super) roots: Vec<PathBuf>,
    pub(super) paths: Vec<String>,
}
impl CleanupWork {
    pub(super) fn run(self) {
        if let Err(error) =
            cleanup_orphan_waveform_cache(&self.database_path, &self.roots, &self.paths)
        {
            eprintln!("目录已移除，但残留波形缓存清理失败：{error}");
        }
    }
    pub(super) fn schedule(self) {
        if self.paths.len() <= 1024 {
            self.run();
        } else if let Err(error) = std::thread::Builder::new()
            .name("directory-cache-cleanup".into())
            .spawn(move || self.run())
        {
            eprintln!("目录已移除，但后台波形缓存清理未能启动：{error}");
        }
    }
}

pub(super) fn excluded_directories(connection: &Connection) -> Result<Vec<PathBuf>, String> {
    let mut statement = connection
        .prepare("SELECT path FROM app_excluded_directories")
        .map_err(database_error)?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))
        .map_err(database_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(database_error)
}

pub(super) fn restore_explicit_directories(
    connection: &Connection,
    requested: &[PathBuf],
) -> Result<(), String> {
    let excluded = excluded_directories(connection)?;
    for path in excluded {
        if requested.iter().any(|root| {
            path_identity::canonical_compare_key(&filesystem_path(root))
                == path_identity::canonical_compare_key(&filesystem_path(&path))
        }) {
            connection
                .execute(
                    "DELETE FROM app_excluded_directories WHERE path=?1",
                    params![path.to_string_lossy()],
                )
                .map_err(database_error)?;
        }
    }
    Ok(())
}

pub(super) fn remove_directory_index(
    database: &mut LibraryDatabase,
    folder_key: &str,
) -> Result<CleanupWork, String> {
    let started = std::time::Instant::now();
    let trace = |phase: &str| {
        if std::env::var_os("SOUND_LIBRARY_DIRECTORY_TRACE").is_some() {
            eprintln!("directory removal {phase}: {:?}", started.elapsed());
        }
    };
    let folder_key = folder_key
        .trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    let folder_key = if path_identity::is_absolute_key(&folder_key) {
        normalized_root_text(Path::new(&folder_key))
    } else {
        folder_key
    };
    let (directory_id, root_key, parent_id): (i64, String, Option<i64>) = database
        .connection
        .query_row(
            "SELECT id,root_key,parent_id FROM directories WHERE path=?1 COLLATE NOCASE",
            params![folder_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(database_error)?
        .ok_or("所选目录已不存在，请刷新目录列表")?;
    let roots = stored_library_roots(&database.connection)?;
    let root = roots
        .iter()
        .find(|root| normalized_root_text(root).eq_ignore_ascii_case(&root_key))
        .cloned()
        .ok_or("所选目录不属于已添加的素材库")?;
    if parent_id.is_none() {
        return remove_library_root_index(database, &root);
    }
    let source = path_identity::resolve_source_uri(&folder_key, std::slice::from_ref(&root));
    if !path_identity::is_under_roots(&source, &roots) {
        return Err("所选目录不属于已添加的素材库".into());
    }
    let transaction = database
        .connection
        .unchecked_transaction()
        .map_err(database_error)?;
    transaction.execute_batch("DROP TABLE IF EXISTS temp.removed_library_tracks; CREATE TEMP TABLE removed_library_tracks(track_id INTEGER PRIMARY KEY);")
        .map_err(database_error)?;
    transaction.execute(
        "INSERT INTO removed_library_tracks(track_id)
         SELECT id FROM files WHERE directory_id IN (
           WITH RECURSIVE subtree(id) AS (SELECT ?1 UNION ALL SELECT d.id FROM directories d JOIN subtree parent ON d.parent_id=parent.id)
           SELECT id FROM subtree)", params![directory_id],
    ).map_err(database_error)?;
    let removed_paths = {
        let mut statement = transaction.prepare("SELECT relative_path FROM files WHERE id IN (SELECT track_id FROM removed_library_tracks)").map_err(database_error)?;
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
        transaction.execute(&format!("DELETE FROM {table} WHERE track_id IN (SELECT track_id FROM removed_library_tracks)"), []).map_err(database_error)?;
    }
    transaction.execute("DELETE FROM app_index_errors WHERE relative_path IN (SELECT relative_path FROM files WHERE id IN (SELECT track_id FROM removed_library_tracks))", []).map_err(database_error)?;
    trace("annotations");
    transaction
        .execute(
            "DELETE FROM files_fts WHERE rowid IN (SELECT track_id FROM removed_library_tracks)",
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
    transaction.execute("INSERT OR REPLACE INTO app_excluded_directories(path,root_path,excluded_at) VALUES (?1,?2,?3)", params![normalized_root_text(&source),normalized_root_text(&root),unix_timestamp()])
        .map_err(database_error)?;
    search_index::remove_directory_subtree(&transaction, directory_id)?;
    trace("directory tree");
    transaction
        .execute_batch("DROP TABLE removed_library_tracks;")
        .map_err(database_error)?;
    transaction.commit().map_err(database_error)?;
    trace("commit");
    Ok(CleanupWork {
        database_path: database.database_path.clone(),
        roots,
        paths: removed_paths,
    })
}

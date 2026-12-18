//! Indexed filename substrings and a materialized directory tree.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use rusqlite::{params, Connection, OptionalExtension};

use crate::path_identity;

fn database_error(error: rusqlite::Error) -> String {
    format!("搜索索引数据库错误：{error}")
}

pub fn ensure_schema(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS directories (
           id INTEGER PRIMARY KEY,
           path TEXT NOT NULL UNIQUE,
           parent_id INTEGER,
           root_key TEXT NOT NULL,
           name TEXT NOT NULL,
           descendant_count INTEGER NOT NULL DEFAULT 0,
           has_children INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS directories_parent_idx ON directories(parent_id);
         CREATE TABLE IF NOT EXISTS file_name_grams (
           gram TEXT NOT NULL,
           file_id INTEGER NOT NULL,
           PRIMARY KEY(gram, file_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS file_name_grams_file_idx ON file_name_grams(file_id);
         CREATE TABLE IF NOT EXISTS directory_name_grams (
           gram TEXT NOT NULL,
           directory_id INTEGER NOT NULL,
           PRIMARY KEY(gram, directory_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS directory_name_grams_directory_idx
           ON directory_name_grams(directory_id);",
        )
        .map_err(database_error)?;
    let has_directory_id: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('files') WHERE name='directory_id')",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !has_directory_id {
        connection
            .execute("ALTER TABLE files ADD COLUMN directory_id INTEGER", [])
            .map_err(database_error)?;
    }
    connection
        .execute_batch("CREATE INDEX IF NOT EXISTS files_directory_idx ON files(directory_id);")
        .map_err(database_error)
}

pub fn is_complete(connection: &Connection) -> Result<bool, String> {
    // The directory-id index finds an unassigned row without counting every
    // indexed file on each application launch. These predicates preserve the
    // same completeness condition, including the empty-library case.
    let (has_files, unassigned, has_grams, has_directories): (bool, bool, bool, bool) = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM files LIMIT 1),
                EXISTS(SELECT 1 FROM files WHERE directory_id IS NULL LIMIT 1),
                (SELECT EXISTS(SELECT 1 FROM file_name_grams LIMIT 1)),
                EXISTS(SELECT 1 FROM directories LIMIT 1)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(database_error)?;
    Ok(!unassigned && (!has_files || (has_grams && has_directories)))
}

/// Distinct Unicode scalar n-grams. The final LIKE predicate still verifies
/// the actual substring, so repeated grams cannot create false matches.
pub(crate) fn all_grams(name: &str) -> Vec<String> {
    let chars = name.to_lowercase().chars().collect::<Vec<_>>();
    let mut grams = HashSet::new();
    for width in 1..=3.min(chars.len()) {
        for window in chars.windows(width) {
            grams.insert(window.iter().collect::<String>());
        }
    }
    grams.into_iter().collect()
}

pub fn query_grams(term: &str) -> Vec<String> {
    let chars = term.to_lowercase().chars().collect::<Vec<_>>();
    if chars.is_empty() {
        return Vec::new();
    }
    let width = chars.len().min(3);
    let mut unique = HashSet::new();
    for window in chars.windows(width) {
        unique.insert(window.iter().collect::<String>());
    }
    unique.into_iter().collect()
}

fn insert_file_grams(connection: &Connection, sql: &str) -> Result<(), String> {
    let mut rows_statement = connection.prepare(sql).map_err(database_error)?;
    let mut rows = rows_statement.query([]).map_err(database_error)?;
    let mut insert = connection
        .prepare_cached("INSERT OR IGNORE INTO file_name_grams(gram, file_id) VALUES (?1, ?2)")
        .map_err(database_error)?;
    while let Some(row) = rows.next().map_err(database_error)? {
        let id: i64 = row.get(0).map_err(database_error)?;
        let name: String = row.get(1).map_err(database_error)?;
        for gram in all_grams(&name) {
            insert.execute(params![gram, id]).map_err(database_error)?;
        }
    }
    Ok(())
}

pub fn rebuild_file_grams(connection: &Connection) -> Result<(), String> {
    connection
        .execute("DELETE FROM file_name_grams", [])
        .map_err(database_error)?;
    insert_file_grams(connection, "SELECT id, name FROM files ORDER BY id")
}

pub fn refresh_changed_file_grams(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "DELETE FROM file_name_grams WHERE file_id IN (
           SELECT f.id FROM files f JOIN scan_changed c ON c.relative_path=f.relative_path
         );",
        )
        .map_err(database_error)?;
    insert_file_grams(
        connection,
        "SELECT f.id, f.name FROM files f JOIN scan_changed c ON c.relative_path=f.relative_path",
    )
}

pub fn purge_missing_file_grams(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "DELETE FROM file_name_grams WHERE file_id IN (
           SELECT id FROM files WHERE relative_path NOT IN (SELECT relative_path FROM scan_seen)
         );",
        )
        .map_err(database_error)
}

pub fn purge_removed_file_grams(connection: &Connection) -> Result<(), String> {
    connection.execute(
        "DELETE FROM file_name_grams WHERE file_id IN (SELECT track_id FROM removed_library_tracks)",
        [],
    ).map_err(database_error)?;
    Ok(())
}

/// Remove only the affected tree, preserving IDs and assignments elsewhere.
/// `removed_library_tracks` still contains the exact set removed by the caller.
pub fn remove_directory_subtree(connection: &Connection, directory_id: i64) -> Result<(), String> {
    let ancestors = {
        let mut statement = connection.prepare(
            "WITH RECURSIVE ancestors(id,parent_id) AS (
               SELECT parent.id,parent.parent_id FROM directories child JOIN directories parent ON parent.id=child.parent_id WHERE child.id=?1
               UNION ALL SELECT d.id,d.parent_id FROM directories d JOIN ancestors a ON d.id=a.parent_id
             ) SELECT id FROM ancestors"
        ).map_err(database_error)?;
        let rows = statement
            .query_map([directory_id], |row| row.get::<_, i64>(0))
            .map_err(database_error)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(database_error)?
    };
    let removed: i64 = connection
        .query_row("SELECT COUNT(*) FROM removed_library_tracks", [], |row| {
            row.get(0)
        })
        .map_err(database_error)?;
    connection.execute_batch("DROP TABLE IF EXISTS temp.removed_library_directories; CREATE TEMP TABLE removed_library_directories(id INTEGER PRIMARY KEY);").map_err(database_error)?;
    connection
        .execute(
            "INSERT INTO removed_library_directories WITH RECURSIVE subtree(id) AS (
           SELECT ?1 UNION ALL SELECT d.id FROM directories d JOIN subtree s ON d.parent_id=s.id
         ) SELECT id FROM subtree",
            [directory_id],
        )
        .map_err(database_error)?;
    connection.execute_batch("DELETE FROM directory_name_grams WHERE directory_id IN (SELECT id FROM removed_library_directories);
        DELETE FROM directories WHERE id IN (SELECT id FROM removed_library_directories);
        DROP TABLE removed_library_directories;").map_err(database_error)?;
    for id in &ancestors {
        connection
            .execute(
                "UPDATE directories SET descendant_count=MAX(0,descendant_count-?1) WHERE id=?2",
                params![removed, id],
            )
            .map_err(database_error)?;
        // Empty non-root ancestors have no remaining indexed files. Root rows
        // stay available so an empty registered library can still be removed.
        connection.execute("DELETE FROM directory_name_grams WHERE directory_id=?1 AND EXISTS(SELECT 1 FROM directories WHERE id=?1 AND parent_id IS NOT NULL AND descendant_count=0)", [id]).map_err(database_error)?;
        connection.execute("DELETE FROM directories WHERE id=?1 AND parent_id IS NOT NULL AND descendant_count=0", [id]).map_err(database_error)?;
    }
    for id in ancestors {
        connection.execute("UPDATE directories SET has_children=EXISTS(SELECT 1 FROM directories child WHERE child.parent_id=?1) WHERE id=?1", [id]).map_err(database_error)?;
    }
    Ok(())
}

fn normalized_root(root: &PathBuf) -> String {
    path_identity::ensure_extended_prefix(root)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

pub fn rebuild_directories(connection: &Connection, roots: &[PathBuf]) -> Result<(), String> {
    connection
        .execute_batch(
            "UPDATE files SET directory_id=NULL;
         DELETE FROM directory_name_grams;
         DELETE FROM directories;",
        )
        .map_err(database_error)?;

    let absolute_keys = roots.len() > 1
        || connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE relative_path LIKE '//?/%'
           OR relative_path LIKE '//%' OR relative_path GLOB '[A-Za-z]:/*' LIMIT 1)",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(database_error)?;
    let mut paths = HashMap::<String, i64>::new();
    let mut parents = HashMap::<i64, Option<i64>>::new();
    let mut children = HashSet::<i64>::new();
    let mut counts = HashMap::<i64, i64>::new();
    let mut roots_info = Vec::<(String, String, i64)>::new();
    let mut insert_directory = connection
        .prepare_cached(
            "INSERT INTO directories(path, parent_id, root_key, name) VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(database_error)?;
    let mut insert_directory_gram = connection
        .prepare_cached(
            "INSERT OR IGNORE INTO directory_name_grams(gram, directory_id) VALUES (?1, ?2)",
        )
        .map_err(database_error)?;
    for root in roots {
        let root_key = normalized_root(root);
        let path = if absolute_keys {
            root_key.clone()
        } else {
            String::new()
        };
        let name = root
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_else(|| root.to_str().unwrap_or("素材库"))
            .to_string();
        insert_directory
            .execute(params![path, Option::<i64>::None, root_key, name])
            .map_err(database_error)?;
        let id = connection.last_insert_rowid();
        for gram in all_grams(&name) {
            insert_directory_gram
                .execute(params![gram, id])
                .map_err(database_error)?;
        }
        paths.insert(path.clone(), id);
        parents.insert(id, None);
        roots_info.push((path, root_key, id));
    }

    let mut files_statement = connection
        .prepare("SELECT id, relative_path FROM files ORDER BY id")
        .map_err(database_error)?;
    let mut files = files_statement.query([]).map_err(database_error)?;
    let mut update_file = connection
        .prepare_cached("UPDATE files SET directory_id=?1 WHERE id=?2")
        .map_err(database_error)?;
    while let Some(row) = files.next().map_err(database_error)? {
        let file_id: i64 = row.get(0).map_err(database_error)?;
        let stored_key: String = row.get(1).map_err(database_error)?;
        let key = if cfg!(windows) && path_identity::is_absolute_key(&stored_key) {
            path_identity::resolve_source_uri(&stored_key, roots)
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            stored_key.replace('\\', "/")
        };
        let parent_path = key.rsplit_once('/').map(|(path, _)| path).unwrap_or("");
        let parent_lower = parent_path.to_lowercase();
        let owner = roots_info
            .iter()
            .filter(|(path, _, _)| {
                path.is_empty()
                    || parent_lower == path.to_lowercase()
                    || parent_lower.starts_with(&(path.to_lowercase() + "/"))
            })
            .max_by_key(|(path, _, _)| path.len())
            .ok_or_else(|| format!("文件不属于已登记目录：{key}"))?;
        let (root_path, root_key, root_id) = owner;
        let mut directory_id = *root_id;
        let suffix = if root_path.is_empty() {
            parent_path
        } else {
            parent_path
                .get(root_path.len()..)
                .unwrap_or("")
                .trim_start_matches('/')
        };
        let mut current_path = root_path.clone();
        for segment in suffix.split('/').filter(|value| !value.is_empty()) {
            current_path = if current_path.is_empty() {
                segment.to_string()
            } else {
                format!("{current_path}/{segment}")
            };
            if let Some(id) = paths.get(&current_path) {
                directory_id = *id;
                continue;
            }
            let name = segment.to_string();
            insert_directory
                .execute(params![current_path, directory_id, root_key, name])
                .map_err(database_error)?;
            let id = connection.last_insert_rowid();
            for gram in all_grams(&name) {
                insert_directory_gram
                    .execute(params![gram, id])
                    .map_err(database_error)?;
            }
            paths.insert(current_path.clone(), id);
            parents.insert(id, Some(directory_id));
            children.insert(directory_id);
            directory_id = id;
        }
        update_file
            .execute(params![directory_id, file_id])
            .map_err(database_error)?;
        let mut ancestor = Some(directory_id);
        while let Some(id) = ancestor {
            *counts.entry(id).or_default() += 1;
            ancestor = parents.get(&id).copied().flatten();
        }
    }
    drop(files);
    drop(files_statement);
    let mut update_directory = connection
        .prepare_cached("UPDATE directories SET descendant_count=?1, has_children=?2 WHERE id=?3")
        .map_err(database_error)?;
    for id in paths.values() {
        update_directory
            .execute(params![
                counts.get(id).copied().unwrap_or(0),
                i64::from(children.contains(id)),
                id
            ])
            .map_err(database_error)?;
    }
    Ok(())
}

pub fn directory_stats(connection: &Connection, path: &str) -> Result<Option<(i64, bool)>, String> {
    connection
        .query_row(
            "SELECT descendant_count, has_children FROM directories WHERE path=?1",
            params![path],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .map_err(database_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_character_chinese_query_has_a_unigram() {
        assert_eq!(query_grams("古"), vec!["古"]);
        assert_eq!(query_grams("古风"), vec!["古风"]);
    }

    #[cfg(windows)]
    #[test]
    fn directory_index_accepts_plain_windows_absolute_keys() {
        let connection = Connection::open_in_memory().expect("open fixture");
        connection
            .execute_batch(
                "CREATE TABLE files(id INTEGER PRIMARY KEY, relative_path TEXT, name TEXT);
             INSERT INTO files VALUES(1, 'F:/lib/古风/a.wav', 'a.wav');",
            )
            .expect("create legacy absolute key");
        ensure_schema(&connection).expect("create accelerator schema");
        rebuild_directories(&connection, &[PathBuf::from(r"F:\lib")])
            .expect("index plain absolute key");
        let path: String = connection
            .query_row(
                "SELECT d.path FROM directories d JOIN files f ON f.directory_id=d.id WHERE f.id=1",
                [],
                |row| row.get(0),
            )
            .expect("read canonical directory");
        assert_eq!(path, "//?/F:/lib/古风");
    }
}

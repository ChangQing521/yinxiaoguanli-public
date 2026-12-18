//! Unicode substring candidates for annotation tags.
use super::*;

pub(super) fn ensure(connection: &Connection) -> Result<(), String> {
    connection.execute_batch("CREATE TABLE IF NOT EXISTS tag_name_grams(gram TEXT NOT NULL,tag TEXT NOT NULL,PRIMARY KEY(gram,tag)) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS tag_name_grams_tag_idx ON tag_name_grams(tag);
        CREATE TABLE IF NOT EXISTS tag_search_catalog(tag TEXT PRIMARY KEY);
        CREATE INDEX IF NOT EXISTS app_tags_tag_track_idx ON app_tags(tag,track_id);").map_err(database_error)?;
    let missing = {
        let mut statement = connection.prepare("SELECT DISTINCT tag FROM app_tags WHERE tag NOT IN(SELECT tag FROM tag_search_catalog)").map_err(database_error)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(database_error)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(database_error)?
    };
    for tag in missing {
        index_tag(connection, &tag)?;
    }
    // Stale gram rows are harmless: candidates are always joined back through
    // app_tags. Keeping them avoids a full index sweep on every single-tag edit.
    Ok(())
}

pub(super) fn index_tag(connection: &Connection, tag: &str) -> Result<(), String> {
    for gram in search_index::all_grams(tag) {
        connection
            .execute(
                "INSERT OR IGNORE INTO tag_name_grams(gram,tag) VALUES(?1,?2)",
                params![gram, tag],
            )
            .map_err(database_error)?;
    }
    connection
        .execute(
            "INSERT OR IGNORE INTO tag_search_catalog(tag) VALUES(?1)",
            params![tag],
        )
        .map_err(database_error)?;
    Ok(())
}

pub(super) fn remove_unused_tag(connection: &Connection, tag: &str) -> Result<(), String> {
    let still_used: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM app_tags WHERE tag=?1)",
            params![tag],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !still_used {
        connection
            .execute("DELETE FROM tag_name_grams WHERE tag=?1", params![tag])
            .map_err(database_error)?;
        connection
            .execute("DELETE FROM tag_search_catalog WHERE tag=?1", params![tag])
            .map_err(database_error)?;
    }
    Ok(())
}

pub(super) fn file_filter(
    query: &str,
    range: Option<SearchIdRange>,
    values: &mut Vec<Value>,
) -> String {
    let grams = contains_cjk(query) || build_fts_query(query).is_empty();
    let mut terms = Vec::new();
    for term in query.split_whitespace().filter(|term| !term.is_empty()) {
        let name = if grams {
            let predicate = gram_name_filter(
                "named_file.id",
                "file_name_grams",
                "file_id",
                "named_file.name",
                term,
                range,
                values,
            );
            format!("SELECT named_file.id FROM files named_file WHERE {predicate}")
        } else {
            values.push(Value::Text(format!("name : ({})", build_fts_query(term))));
            let mut filename = "SELECT rowid FROM files_fts WHERE files_fts MATCH ?".to_string();
            if let Some(range) = range {
                range.bind(values);
                filename.push_str(" AND rowid>=? AND rowid<=?");
            }
            filename
        };
        let tag = gram_name_filter(
            "labels.tag",
            "tag_name_grams",
            "tag",
            "labels.tag",
            term,
            None,
            values,
        );
        let mut tagged = format!("SELECT labels.track_id FROM app_tags labels WHERE {tag}");
        if let Some(range) = range {
            range.bind(values);
            tagged.push_str(" AND labels.track_id>=? AND labels.track_id<=?");
        }
        terms.push(format!("f.id IN ({name} UNION {tagged})"));
    }
    if terms.is_empty() {
        "1".into()
    } else {
        terms.join(" AND ")
    }
}

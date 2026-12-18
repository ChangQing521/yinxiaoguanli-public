use sound_library_core::{library::SearchRequest, NativeLibrary};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};
static PROFILE_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn wav(path: &Path) {
    let rate = 8000u32;
    let frames = 800u32;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + frames * 2).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(frames * 2).to_le_bytes());
    for frame in 0..frames {
        bytes.extend_from_slice(&(if frame % 8 < 4 { 18000i16 } else { -18000i16 }).to_le_bytes());
    }
    fs::write(path, bytes).unwrap();
}
fn request(query: &str, generation: u64) -> SearchRequest {
    SearchRequest {
        generation: Some(generation),
        after_id: None,
        page_cursor: None,
        query: query.into(),
        folder: "all".into(),
        tag: String::new(),
        favorite_only: false,
        type_filter: None,
        min_seconds: None,
        max_seconds: None,
        metadata_status: None,
        limit: Some(50),
        offset: None,
        sort: Some("relevance".into()),
    }
}

#[test]
fn native_core_keeps_filename_search_annotations_and_signed_cache_compatible() {
    let _profile = PROFILE_GATE.lock().unwrap();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temp = sound_library_core::storage::paths()
        .unwrap()
        .temporary_directory
        .join(format!(
            "native-core-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
    let root = temp.join("水声目录");
    fs::create_dir_all(&root).unwrap();
    // Index import also persists cache preferences. Isolate the whole storage
    // profile so this regression test cannot change the user's settings.
    let previous_workspace = std::env::var_os("SOUND_LIBRARY_WORKSPACE_DIR");
    std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", &temp);
    sound_library_core::storage::persist_directory(&temp.join("data")).unwrap();
    wav(&root.join("水滴.wav"));
    wav(&root.join("其他名字.wav"));
    let library = NativeLibrary::open(temp.join("index.sqlite3")).unwrap();
    library.import(vec![root.clone()], false).unwrap();
    assert_eq!(library.info().unwrap().total_files, 2);
    assert!(library.info().unwrap().root_path.is_some());
    assert_eq!(library.folders(None).unwrap().len(), 1);
    let search = library.search(&request("水", 1)).unwrap();
    assert_eq!(
        search.total, 2,
        "matching parent-folder names should return their descendant tracks"
    );
    assert!(search.tracks.iter().any(|track| track.name == "水滴.wav"));
    assert!(search
        .tracks
        .iter()
        .any(|track| track.name == "其他名字.wav"));
    let selected = search
        .tracks
        .iter()
        .find(|track| track.name == "水滴.wav")
        .unwrap();
    let id = selected.id;
    assert!(selected.source_path.as_ref().unwrap().ends_with("水滴.wav"));
    library.favorite(id).unwrap();
    library.note(id, "真实备注".into()).unwrap();
    library.set_tags(id, vec!["自然".into()]).unwrap();
    let mut favorites = request("", 2);
    favorites.favorite_only = true;
    let result = library.search(&favorites).unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(result.tracks[0].note, "真实备注");
    assert_eq!(result.tracks[0].tags, vec!["自然"]);
    let mut sorted = request("", 3);
    sorted.limit = Some(1);
    sorted.sort = Some("name_desc".into());
    let first = library.search(&sorted).unwrap();
    assert!(first.has_more);
    assert_eq!(
        first.next_cursor, None,
        "sorted pages use offsets, not ID cursors"
    );
    sorted.generation = Some(4);
    sorted.offset = Some(1);
    let second = library.search(&sorted).unwrap();
    assert_ne!(first.tracks[0].id, second.tracks[0].id);
    assert!(first.tracks[0].name > second.tracks[0].name);
    assert!(
        library.search(&request("水", 3)).is_err(),
        "late search must not overwrite the newer page"
    );
    library.cancel_waveforms(9);
    let page_request = request("", 5);
    let page = library.search_page(&page_request).unwrap();
    assert_eq!(
        page.total, -1,
        "page delivery must not wait for an exact count"
    );
    assert_eq!(page.tracks.len(), 2);
    assert_eq!(library.search_count(&page_request).unwrap(), 2);
    assert!(library.search_count(&request("", 4)).is_err());
    assert!(library.waveforms(&[id], false, 9).is_err());
    let wave = library.waveforms(&[id], false, 1).unwrap();
    assert_eq!(wave.records.len(), 1);
    assert_eq!(wave.records[0].waveform_points, 512);
    assert!(wave.records[0].waveform_min.iter().any(|s| *s < -0.4));
    assert!(wave.records[0].waveform_max.iter().any(|s| *s > 0.4));
    fs::remove_file(root.join("水滴.wav")).unwrap();
    let cached = library.waveforms(&[id], true, 2).unwrap();
    assert_eq!(
        cached.records.len(),
        1,
        "offline source must still hydrate a valid waveform cache"
    );
    drop(library);
    match previous_workspace {
        Some(path) => std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", path),
        None => std::env::remove_var("SOUND_LIBRARY_WORKSPACE_DIR"),
    }
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn composite_pages_cover_ties_missing_durations_and_reject_stale_order() {
    let _profile = PROFILE_GATE.lock().unwrap();
    let temporary = sound_library_core::storage::paths()
        .unwrap()
        .temporary_directory;
    let fixture = temporary.join(format!("native-pages-{}", std::process::id()));
    fs::create_dir_all(&fixture).unwrap();
    let previous = std::env::var_os("SOUND_LIBRARY_WORKSPACE_DIR");
    std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", &fixture);
    sound_library_core::storage::persist_directory(&fixture.join("data")).unwrap();
    let database = fixture.join("index.sqlite3");
    let library = NativeLibrary::open(database.clone()).unwrap();
    let connection = rusqlite::Connection::open(&database).unwrap();
    let transaction = connection.unchecked_transaction().unwrap();
    let names = [
        "tap.wav",
        "TAP.wav",
        "水声.wav",
        "Äudio.wav",
        "Zed.wav",
        "同名.wav",
    ];
    for i in 0..1300i64 {
        transaction.execute("INSERT INTO files(relative_path,name,extension,size_bytes,mtime_ns) VALUES(?1,?2,'wav',100,1)",rusqlite::params![format!("fixture/{i}.wav"),names[i as usize%names.len()]]).unwrap();
        let id = transaction.last_insert_rowid();
        if i % 3 != 0 {
            transaction.execute("INSERT INTO app_audio_metadata(track_id,size_bytes,mtime_ns,seconds,status) VALUES(?1,100,1,?2,'ready')",rusqlite::params![id,(i%9) as f64/10.]).unwrap();
        }
    }
    transaction.commit().unwrap();
    let mut generation = 0;
    for sort in [
        "relevance",
        "name",
        "name_desc",
        "duration",
        "duration_desc",
    ] {
        let ordering = match sort {
            "name" => "f.name COLLATE NOCASE,f.id",
            "name_desc" => "f.name COLLATE NOCASE DESC,f.id DESC",
            "duration" => "s.seconds,s.track_id",
            "duration_desc" => "s.seconds DESC,s.track_id DESC",
            _ => "f.id",
        };
        let sql=format!("SELECT f.id FROM files f JOIN app_sort_values s ON s.track_id=f.id ORDER BY {ordering}");
        let expected = connection
            .prepare(&sql)
            .unwrap()
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut got = Vec::new();
        let mut cursor = None;
        loop {
            generation += 1;
            let mut query = request("", generation);
            query.limit = Some(73);
            query.sort = Some(sort.into());
            query.page_cursor = cursor;
            query.offset = Some(0);
            let page = library.search_page(&query).unwrap();
            got.extend(page.tracks.iter().map(|r| r.id));
            if !page.has_more {
                break;
            }
            cursor = Some(
                page.next_page_cursor
                    .expect("all five sort orders need a composite cursor"),
            );
        }
        assert_eq!(got, expected, "{sort} lost or repeated rows");
    }
    generation += 1;
    let mut name = request("", generation);
    name.sort = Some("name".into());
    name.limit = Some(10);
    let name_cursor = library
        .search_page(&name)
        .unwrap()
        .next_page_cursor
        .unwrap();
    generation += 1;
    let mut duration = request("", generation);
    duration.sort = Some("duration".into());
    duration.limit = Some(10);
    let duration_cursor = library
        .search_page(&duration)
        .unwrap()
        .next_page_cursor
        .unwrap();
    connection.execute("UPDATE app_audio_metadata SET seconds=99 WHERE track_id=(SELECT track_id FROM app_audio_metadata LIMIT 1)",[]).unwrap();
    generation += 1;
    name.generation = Some(generation);
    name.page_cursor = Some(name_cursor.clone());
    assert!(
        library.search_page(&name).is_ok(),
        "unrelated metadata must not invalidate name order"
    );
    generation += 1;
    duration.generation = Some(generation);
    duration.page_cursor = Some(duration_cursor);
    assert_eq!(
        library.search_page(&duration).unwrap_err(),
        sound_library_core::paging::CURSOR_EXPIRED
    );
    generation += 1;
    name.generation = Some(generation);
    name.tag = "another filter".into();
    assert_eq!(
        library.search_page(&name).unwrap_err(),
        sound_library_core::paging::CURSOR_EXPIRED
    );
    generation += 1;
    name.generation = Some(generation);
    name.tag.clear();
    name.page_cursor = Some(name_cursor);
    connection
        .execute("UPDATE files SET name='renamed.wav' WHERE id=1", [])
        .unwrap();
    assert_eq!(
        library.search_page(&name).unwrap_err(),
        sound_library_core::paging::CURSOR_EXPIRED
    );
    // Both ordered scans should be backed by their corresponding B-trees.
    for (sql, index) in [
        (
            "SELECT id FROM files ORDER BY name COLLATE NOCASE,id LIMIT 10",
            "native_files_name_sort",
        ),
        (
            "SELECT track_id FROM app_sort_values ORDER BY seconds,track_id LIMIT 10",
            "native_duration_sort",
        ),
    ] {
        let plan = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(plan.contains(index), "ordered query missed {index}: {plan}");
    }
    let seek_plan=connection.prepare("EXPLAIN QUERY PLAN SELECT id FROM files WHERE (name,id)>(? COLLATE NOCASE,?) ORDER BY name COLLATE NOCASE,id LIMIT 10").unwrap().query_map(rusqlite::params!["tap.wav",1],|r|r.get::<_,String>(3)).unwrap().collect::<Result<Vec<_>,_>>().unwrap().join(" ");
    assert!(
        seek_plan.contains("SEARCH") && seek_plan.contains("native_files_name_sort"),
        "name cursor fell back to a scan: {seek_plan}"
    );
    drop(connection);
    drop(library);
    match previous {
        Some(value) => std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", value),
        None => std::env::remove_var("SOUND_LIBRARY_WORKSPACE_DIR"),
    }
    let resolved = fixture.canonicalize().unwrap();
    assert!(resolved.starts_with(temporary.canonicalize().unwrap()));
    fs::remove_dir_all(resolved).unwrap();
}

use sound_library_core::{library::SearchRequest, NativeLibrary};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

static PROFILE: Mutex<()> = Mutex::new(());

struct Fixture {
    root: PathBuf,
    previous: Option<std::ffi::OsString>,
}

impl Fixture {
    fn new() -> Self {
        let base = sound_library_core::storage::paths()
            .unwrap()
            .temporary_directory;
        let root = base.join(format!(
            "native-tag-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let previous = std::env::var_os("SOUND_LIBRARY_WORKSPACE_DIR");
        std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", &root);
        sound_library_core::storage::persist_directory(&root.join("data")).unwrap();
        Self { root, previous }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", value),
            None => std::env::remove_var("SOUND_LIBRARY_WORKSPACE_DIR"),
        }
        let base = sound_library_core::storage::paths()
            .unwrap()
            .temporary_directory;
        let target = self.root.canonicalize().unwrap();
        assert!(target.starts_with(base.canonicalize().unwrap()));
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn wav(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let samples = [0i16; 80];
    let mut bytes = Vec::from(b"RIFF".as_slice());
    bytes.extend_from_slice(&196u32.to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8000u32.to_le_bytes());
    bytes.extend_from_slice(&16000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&160u32.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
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
fn mixed_filename_and_tag_search_uses_one_candidate_set_and_refreshes_revisions() {
    let _profile = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.root.join("素材库");
    let files = [
        root.join("双字段/科幻女声-磁带.wav"),
        root.join("两个标签/环境声.wav"),
        root.join("名字匹配/城市科幻女声.wav"),
        root.join("标签和名字/科幻环境.wav"),
        root.join("只有女声/女声.wav"),
        root.join("English/Impact.wav"),
    ];
    for path in &files {
        wav(path);
    }
    let database = fixture.root.join("library.sqlite3");
    let library = NativeLibrary::open(database.clone()).unwrap();
    library.import(vec![root.clone()], false).unwrap();
    let indexed = library.search(&request("", 1)).unwrap();
    let ids = files
        .iter()
        .map(|path| {
            let suffix = path.file_name().unwrap().to_string_lossy();
            indexed
                .tracks
                .iter()
                .find(|track| track.name == suffix)
                .unwrap()
                .id
        })
        .collect::<Vec<_>>();
    library
        .set_tags(ids[0], vec!["科幻".into(), "女声".into()])
        .unwrap();
    library
        .set_tags(ids[1], vec!["科幻".into(), "女声".into()])
        .unwrap();
    library.set_tags(ids[3], vec!["女声".into()]).unwrap();
    library.set_tags(ids[4], vec!["女声".into()]).unwrap();
    library.set_tags(ids[5], vec!["Sci-Fi".into()]).unwrap();

    // Simulate an older database that already has labels but predates the
    // Unicode gram index; opening it must backfill without changing labels.
    drop(library);
    {
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch("DROP TABLE tag_name_grams; DROP TABLE tag_search_catalog;")
            .unwrap();
    }
    let library = NativeLibrary::open(database.clone()).unwrap();

    let mixed = library.search(&request("科幻 女声", 2)).unwrap();
    let matched = mixed
        .tracks
        .iter()
        .map(|track| track.id)
        .collect::<Vec<_>>();
    assert_eq!(mixed.total, 4);
    assert_eq!(
        matched.len(),
        4,
        "a filename and multiple matching tags must not duplicate a file"
    );
    assert!(matched.contains(&ids[0]));
    assert!(
        matched.contains(&ids[1]),
        "different tags can satisfy separate query terms"
    );
    assert!(
        matched.contains(&ids[2]),
        "filename terms still match as before"
    );
    assert!(
        matched.contains(&ids[3]),
        "filename and tag terms can be combined"
    );
    assert!(!matched.contains(&ids[4]));
    assert_eq!(
        library.search(&request("impact sci", 13)).unwrap().tracks[0].id,
        ids[5],
        "English filename prefixes and tag substrings should combine"
    );
    assert_eq!(library.search(&request("女", 14)).unwrap().total, 5);
    assert_eq!(
        library.search_count(&request("科幻 女声", 3)).unwrap(),
        mixed.total
    );
    let queued = library.queue_page(&request("科幻 女声", 4)).unwrap();
    assert_eq!(queued.total, -1);
    assert_eq!(
        queued
            .tracks
            .iter()
            .map(|track| track.id)
            .collect::<Vec<_>>(),
        matched,
        "the queue must use the same deduplicated mixed-search candidates"
    );

    let folders = library.matching_folders("科幻 女声", 5).unwrap();
    for path in &files[..4] {
        let parent = path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        assert!(
            folders.iter().any(|folder| folder.path == parent),
            "missing matched directory {parent}"
        );
    }

    let mut page_request = request("科幻 女声", 15);
    page_request.limit = Some(2);
    let first = library.search_page(&page_request).unwrap();
    assert_eq!(first.tracks.len(), 2);
    assert!(first.has_more);
    let mut cursor_request = request("科幻 女声", 16);
    cursor_request.limit = Some(2);
    cursor_request.page_cursor = first.next_page_cursor.clone();
    let second = library.search_page(&cursor_request).unwrap();
    assert_eq!(second.tracks.len(), 2);
    let paged = first
        .tracks
        .iter()
        .chain(&second.tracks)
        .map(|track| track.id)
        .collect::<Vec<_>>();
    assert_eq!(
        paged, matched,
        "pagination must neither omit nor repeat a match"
    );

    library.set_tags(ids[1], vec!["女声".into()]).unwrap();
    assert_eq!(library.search_count(&request("科幻 女声", 8)).unwrap(), 3);
    cursor_request.generation = Some(17);
    assert!(
        library.search_page(&cursor_request).is_err(),
        "tag changes invalidate old page cursors"
    );

    library.rename_tag("科幻".into(), "未来".into()).unwrap();
    assert_eq!(library.search_count(&request("未来 女声", 10)).unwrap(), 1);
    library.delete_tag("未来".into()).unwrap();
    assert_eq!(library.search_count(&request("未来", 11)).unwrap(), 0);
}

#[test]
fn relevance_pages_include_filename_tag_and_ancestor_matches_across_id_gaps() {
    let _profile = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.root.join("library");
    for path in [
        "风-storm.wav",
        "labelled.wav",
        "大风/ambient/night.wav",
        "大风/ambient/风.wav",
        "unrelated.wav",
    ] {
        wav(&root.join(path));
    }
    let database = fixture.root.join("library.sqlite3");
    let library = NativeLibrary::open(database.clone()).unwrap();
    library.import(vec![root.clone()], false).unwrap();
    let indexed = library.search(&request("", 1)).unwrap();
    for name in ["labelled.wav", "风.wav"] {
        let id = indexed.tracks.iter().find(|track| track.name == name).unwrap().id;
        library.set_tags(id, vec!["强风".into()]).unwrap();
    }
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute("UPDATE sqlite_sequence SET seq = 2048 WHERE name = 'files'", [])
        .unwrap();
    drop(connection);
    wav(&root.join("风-late.wav"));
    library.import(vec![root], false).unwrap();

    for (query, expected) in [("风", 5), ("wav", 6)] {
        let mut page_request = request(query, 2);
        page_request.generation = None;
        let all = library.search(&page_request).unwrap();
        assert_eq!(all.total, expected);
        let full_ids = all.tracks.iter().map(|track| track.id).collect::<Vec<_>>();
        assert!(full_ids.last().copied().unwrap() > 2048);
        assert!(full_ids.windows(2).all(|pair| pair[0] < pair[1]));

        page_request.limit = Some(2);
        let mut paged_ids = Vec::new();
        loop {
            let page = library.search_page(&page_request).unwrap();
            paged_ids.extend(page.tracks.iter().map(|track| track.id));
            if !page.has_more {
                break;
            }
            page_request.page_cursor = Some(page.next_page_cursor.unwrap());
            assert!(paged_ids.len() < full_ids.len());
        }
        assert_eq!(paged_ids, full_ids);
        assert_eq!(library.search_count(&page_request).unwrap(), expected);
    }
}

#[test]
fn a_matching_root_shortcuts_exact_count_only_if_it_covers_the_catalog() {
    let _profile = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.root.join("风素材");
    wav(&root.join("one/ambient.wav"));
    wav(&root.join("two/impact.wav"));
    wav(&root.join("outside.wav"));
    let database = fixture.root.join("library.sqlite3");
    let library = NativeLibrary::open(database.clone()).unwrap();
    library.import(vec![root], false).unwrap();
    let query = request("风", 2);
    assert_eq!(library.search_count(&query).unwrap(), 3);

    // A legacy or damaged membership row must fall back to exact matching.
    let connection = rusqlite::Connection::open(database).unwrap();
    let detached_id: i64 = connection
        .query_row("SELECT id FROM files WHERE name = 'outside.wav'", [], |row| row.get(0))
        .unwrap();
    connection
        .execute("UPDATE files SET directory_id=NULL WHERE id=?1", [detached_id])
        .unwrap();
    drop(connection);
    assert_eq!(library.search_count(&request("风", 3)).unwrap(), 2);
    library.set_tags(detached_id, vec!["风".into()]).unwrap();
    assert_eq!(library.search_count(&request("风", 4)).unwrap(), 3);
}

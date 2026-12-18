use sound_library_core::{library::SearchRequest, path_identity, NativeLibrary};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
static PROFILE: Mutex<()> = Mutex::new(());

struct Fixture {
    directory: PathBuf,
    temporary: PathBuf,
    previous: Option<std::ffi::OsString>,
}
impl Fixture {
    fn new() -> Self {
        let temporary = sound_library_core::storage::paths()
            .unwrap()
            .temporary_directory;
        let directory = temporary.join(format!(
            "directory-regression-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let previous = std::env::var_os("SOUND_LIBRARY_WORKSPACE_DIR");
        std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", &directory);
        sound_library_core::storage::persist_directory(&directory.join("data")).unwrap();
        Self {
            directory,
            temporary,
            previous,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", value),
            None => std::env::remove_var("SOUND_LIBRARY_WORKSPACE_DIR"),
        }
        let target = self.directory.canonicalize().unwrap();
        assert!(target.starts_with(self.temporary.canonicalize().unwrap()));
        fs::remove_dir_all(&self.directory).unwrap();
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
fn request(query: &str) -> SearchRequest {
    SearchRequest {
        generation: None,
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
        limit: Some(500),
        offset: None,
        sort: Some("relevance".into()),
    }
}

#[test]
fn remove_subtree_persists_across_refresh_can_be_readded_and_root_keys_accept_index_slashes() {
    let _gate = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.directory.join("素材库");
    let other = fixture.directory.join("另一个库");
    let child = root.join("女频");
    let original = child.join("one.wav");
    let nested = child.join("深层/two.wav");
    let sibling = root.join("女频-保留/keep.wav");
    let other_file = other.join("keep.wav");
    for path in [&original, &nested, &sibling, &other_file] {
        wav(path);
    }
    let database = fixture.directory.join("index.sqlite3");
    let library = NativeLibrary::open(database.clone()).unwrap();
    library
        .import(vec![root.clone(), other.clone()], false)
        .unwrap();
    let child_key = path_identity::ensure_extended_prefix(&child)
        .to_string_lossy()
        .replace('\\', "/");
    let removed_id = library.search(&request("one")).unwrap().tracks[0].id;
    let connection = rusqlite::Connection::open(&database).unwrap();
    let retained_id = library.search(&request("keep")).unwrap().tracks[0].id;
    let retained_directory: i64 = connection
        .query_row(
            "SELECT directory_id FROM files WHERE id=?1",
            [retained_id],
            |row| row.get(0),
        )
        .unwrap();
    library.favorite(removed_id).unwrap();
    library.note(removed_id, "annotation".into()).unwrap();
    library.set_tags(removed_id, vec!["tag".into()]).unwrap();
    assert_eq!(
        library
            .waveforms(&[removed_id, retained_id], false, 1)
            .unwrap()
            .records
            .len(),
        2
    );
    let cache = rusqlite::Connection::open(sound_library_core::waveform_cache::cache_path_for(
        &database,
    ))
    .unwrap();
    assert_eq!(
        cache
            .query_row("SELECT COUNT(*) FROM waveform_cache", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        library
            .remove_directory(child_key.clone())
            .unwrap()
            .total_files,
        2
    );
    assert!(original.is_file() && nested.is_file() && sibling.is_file() && other_file.is_file());
    assert_eq!(library.roots().unwrap().len(), 2);
    assert_eq!(
        cache
            .query_row("SELECT COUNT(*) FROM waveform_cache", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1,
        "removed cache entries must be deleted without affecting retained files"
    );
    assert_eq!(
        library
            .waveforms(&[retained_id], true, 2)
            .unwrap()
            .records
            .len(),
        1
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT directory_id FROM files WHERE id=?1",
                [retained_id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        retained_directory,
        "unrelated directory identities must stay stable"
    );
    assert_eq!(connection.query_row("SELECT COUNT(*) FROM files f LEFT JOIN directories d ON d.id=f.directory_id WHERE d.id IS NULL", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM app_notes WHERE track_id=?1",
                [removed_id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM file_name_grams WHERE file_id=?1",
                [removed_id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM app_excluded_directories", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        1
    );
    library.refresh().unwrap();
    assert_eq!(library.info().unwrap().total_files, 2);
    library.import(vec![child.clone()], false).unwrap();
    assert_eq!(library.info().unwrap().total_files, 4);
    let root_key = library
        .folders(None)
        .unwrap()
        .into_iter()
        .find(|folder| folder.name == "素材库")
        .unwrap()
        .path;
    assert_eq!(library.remove_directory(root_key).unwrap().total_files, 1);
    assert!(original.is_file() && nested.is_file());
    let final_root_key = library.folders(None).unwrap()[0].path.clone();
    assert_eq!(
        library
            .remove_directory(final_root_key)
            .unwrap()
            .total_files,
        0
    );
    assert!(library.roots().unwrap().is_empty());
    assert!(other_file.is_file());
}

#[test]
fn removing_last_nested_child_prunes_empty_ancestors_and_preserves_empty_root() {
    let _gate = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.directory.join("library");
    let other = fixture.directory.join("other");
    let original = root.join("parent/女频/深层/one.wav");
    wav(&original);
    wav(&other.join("keep.wav"));
    let database = fixture.directory.join("index.sqlite3");
    let library = NativeLibrary::open(database.clone()).unwrap();
    library.import(vec![root, other], false).unwrap();
    let child = library
        .matching_folders("深层", 1)
        .unwrap()
        .into_iter()
        .find(|folder| folder.name == "深层")
        .unwrap();
    library.remove_directory(child.path).unwrap();
    let roots = library.folders(None).unwrap();
    let empty = roots
        .iter()
        .find(|folder| folder.name == "library")
        .unwrap();
    assert_eq!(empty.count, 0);
    assert!(!empty.has_children);
    assert!(library.folders(Some(&empty.path)).unwrap().is_empty());
    let connection = rusqlite::Connection::open(database).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM directories WHERE parent_id IS NOT NULL",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(connection.query_row("SELECT COUNT(*) FROM directory_name_grams g LEFT JOIN directories d ON d.id=g.directory_id WHERE d.id IS NULL", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(
        library
            .remove_directory(empty.path.clone())
            .unwrap()
            .total_files,
        1
    );
    assert_eq!(library.folders(None).unwrap()[0].name, "other");
    assert!(original.is_file());
}

#[test]
fn single_relative_root_removal_and_folder_matches_over_one_hundred_are_complete() {
    let _gate = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.directory.join("library");
    for index in 0..120 {
        wav(&root.join(format!("女频{index}/other.wav")));
    }
    let library = NativeLibrary::open(fixture.directory.join("index.sqlite3")).unwrap();
    library.import(vec![root], false).unwrap();
    assert_eq!(
        library.search(&request("女")).unwrap().total,
        120,
        "a directory-name hit returns all indexed tracks below it"
    );
    let matches = library.matching_folders("女", 1).unwrap();
    assert_eq!(
        matches.len(),
        120,
        "small matching directories must not be truncated at 100"
    );
    let child_key = matches
        .iter()
        .find(|folder| folder.name == "女频0")
        .unwrap()
        .path
        .clone();
    assert_eq!(
        library.remove_directory(child_key).unwrap().total_files,
        119
    );
    library.refresh().unwrap();
    assert_eq!(library.info().unwrap().total_files, 119);
    let root_key = library.folders(None).unwrap()[0].path.clone();
    assert!(root_key.is_empty());
    assert_eq!(library.remove_directory(root_key).unwrap().total_files, 0);
}

#[test]
fn folder_name_search_includes_descendants_once_and_can_mix_with_filename_terms() {
    let _gate = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let root = fixture.directory.join("library");
    wav(&root.join("亲情紧张/深层/clip.wav"));
    wav(&root.join("亲情紧张/clip-two.wav"));
    wav(&root.join("other/亲情/紧张.wav"));
    wav(&root.join("unrelated/ambient.wav"));
    let library = NativeLibrary::open(fixture.directory.join("index.sqlite3")).unwrap();
    library.import(vec![root], false).unwrap();

    let folder_matches = library.search(&request("亲情紧张")).unwrap();
    assert_eq!(folder_matches.total, 2);
    assert_eq!(folder_matches.tracks.len(), 2);

    let mixed_matches = library.search(&request("亲情 紧张")).unwrap();
    assert_eq!(mixed_matches.total, 3);
    assert_eq!(mixed_matches.tracks.len(), 3);
    let matched_folders = library.matching_folders("亲情 紧张", 1).unwrap();
    assert!(matched_folders
        .iter()
        .any(|folder| { folder.path.ends_with("other/亲情") }));
}

#[test]
fn legacy_plain_absolute_file_keys_can_be_removed_by_root_identity() {
    let _gate = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let first = fixture.directory.join("first");
    let second = fixture.directory.join("second");
    wav(&first.join("remove.wav"));
    wav(&second.join("keep.wav"));
    let database = fixture.directory.join("index.sqlite3");
    let library = NativeLibrary::open(database.clone()).unwrap();
    library
        .import(vec![first.clone(), second.clone()], false)
        .unwrap();
    let connection = rusqlite::Connection::open(database).unwrap();
    connection.execute("UPDATE files SET relative_path=substr(relative_path,5) WHERE relative_path LIKE '//?/%'", []).unwrap();
    assert_eq!(
        library
            .remove_root(first.to_string_lossy().into_owned())
            .unwrap()
            .total_files,
        1
    );
    assert_eq!(library.search(&request("keep")).unwrap().total, 1);
    assert_eq!(connection.query_row("SELECT COUNT(*) FROM files f LEFT JOIN directories d ON d.id=f.directory_id WHERE d.id IS NULL", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    assert!(first.join("remove.wav").is_file() && second.join("keep.wav").is_file());
}

#[test]
fn last_empty_absolute_root_keeps_its_ui_key_and_can_be_removed() {
    let _gate = PROFILE.lock().unwrap();
    let fixture = Fixture::new();
    let first = fixture.directory.join("first");
    let last = fixture.directory.join("last");
    wav(&first.join("one.wav"));
    wav(&last.join("child/two.wav"));
    let library = NativeLibrary::open(fixture.directory.join("index.sqlite3")).unwrap();
    library.import(vec![first, last.clone()], false).unwrap();
    let roots = library.folders(None).unwrap();
    let last_key = roots
        .iter()
        .find(|root| root.name == "last")
        .unwrap()
        .path
        .clone();
    let first_key = roots
        .iter()
        .find(|root| root.name == "first")
        .unwrap()
        .path
        .clone();
    library.remove_directory(first_key).unwrap();
    let child = library.folders(Some(&last_key)).unwrap()[0].path.clone();
    library.remove_directory(child).unwrap();
    let empty_root = library.folders(None).unwrap();
    assert_eq!(
        empty_root[0].path, last_key,
        "empty root must keep the identity used by the directory removal callback"
    );
    assert_eq!(empty_root[0].count, 0);
    assert!(!empty_root[0].has_children);
    library
        .remove_directory(empty_root[0].path.clone())
        .unwrap();
    assert!(library.roots().unwrap().is_empty());
    assert!(last.join("child/two.wav").is_file());
}

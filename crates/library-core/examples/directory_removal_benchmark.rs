//! Run removal only against a copied index inside the runtime test directory.
use sound_library_core::{storage, NativeLibrary};
fn main() {
    std::env::set_var("SOUND_LIBRARY_DIRECTORY_TRACE", "1");
    let args = std::env::args().collect::<Vec<_>>();
    let database = std::path::PathBuf::from(&args[1]);
    let temporary = storage::paths()
        .unwrap()
        .temporary_directory
        .canonicalize()
        .unwrap();
    assert!(
        database.canonicalize().unwrap().starts_with(temporary),
        "benchmark requires an isolated copy under the temporary directory"
    );
    eprintln!("opening copied index");
    let library = NativeLibrary::open(database).unwrap();
    eprintln!("index opened");
    let key = if args[2] == "first-root" {
        library.folders(None).unwrap()[0].path.clone()
    } else {
        args[2].clone()
    };
    let before = library.info().unwrap().total_files;
    eprintln!("starting removal: {key}");
    let start = std::time::Instant::now();
    let result = library.remove_directory(key.clone());
    let elapsed = start.elapsed().as_millis();
    let report = serde_json::json!({"directory":key,"before":before,"after":result.as_ref().ok().map(|info|info.total_files),"elapsedMs":elapsed,"error":result.err()});
    std::fs::write(&args[3], serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    println!("{report}");
}

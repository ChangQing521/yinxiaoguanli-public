//! Hidden-window regression fixture for tag editing and mixed search.
use crate::workspace::Workspace;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{App, Entity, Window};
use sound_library_core::{NativeLibrary, library::SearchRequest};
use std::{fs, path::Path, time::SystemTime};

fn wav(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let frames = 8_000u32 * 10;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + frames * 2).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8000u32.to_le_bytes());
    bytes.extend_from_slice(&16000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(frames * 2).to_le_bytes());
    for frame in 0..frames {
        let section = frame / 1_600;
        let sample = if section % 2 == 0 {
            18_000i16
        } else {
            -12_000i16
        };
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    fs::write(path, bytes).unwrap();
}

pub fn prepare_fixture() {
    let directory = sound_library_core::storage::paths()
        .unwrap()
        .temporary_directory
        .join(format!(
            "tag-ui-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    fs::create_dir_all(&directory).unwrap();
    unsafe { std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", &directory) };
    sound_library_core::storage::persist_directory(&directory.join("data")).unwrap();
    sound_library_core::storage::prepare().unwrap();
    let root = directory.join("素材库");
    let target = root.join("女声素材/女声环境.wav");
    wav(&target);
    wav(&root.join("女声素材/深层/女声细节.wav"));
    wav(&root.join("其他/风声.wav"));
    let library = NativeLibrary::open_default().unwrap();
    library.import(vec![root], false).unwrap();
    let query = SearchRequest {
        generation: Some(1),
        after_id: None,
        page_cursor: None,
        query: "女声".into(),
        folder: "all".into(),
        tag: String::new(),
        favorite_only: false,
        type_filter: None,
        min_seconds: None,
        max_seconds: None,
        metadata_status: None,
        limit: Some(10),
        offset: None,
        sort: Some("relevance".into()),
    };
    let id = library.search(&query).unwrap().tracks[0].id;
    library.set_tags(id, vec!["科幻".into()]).unwrap();
}

pub fn act(action: &str, view: &Entity<Workspace>, window: &mut Window, cx: &mut App) {
    match action {
        "tag_tree_expand" | "tag_tree_collapse" => window.click(("folder-chevron", 0usize), cx),
        "tag_focus_workspace" => {
            view.update(cx, |view, cx| view.diagnostic_focus_workspace(window, cx))
        }
        "tag_down" | "tag_down_again" => window.press("down", cx),
        "tag_up" => window.press("up", cx),
        "tag_open" | "tag_edit_again" | "tag_escape_open" => {
            window.click(("tag-editor-trigger", 0usize), cx)
        }
        "tag_input" => window.input("现场标签", cx),
        "tag_add" => window.press("enter", cx),
        "tag_save" => window.click(("tag-edit-save", 0usize), cx),
        "tag_cross_search" => {
            // The filename contributes 女声; the saved annotation contributes 标签.
            view.update(cx, |view, cx| {
                view.diagnostic_query("现场标签 女声", window, cx)
            });
        }
        "tag_outside" => window.click("search-submit", cx),
        "tag_escape" => window.press("escape", cx),
        "tag_play" => view.update(cx, |view, cx| {
            view.diagnostic_action("play_first", window, cx)
        }),
        "tag_pause" => view.update(cx, |view, cx| view.diagnostic_action("pause", window, cx)),
        "tag_context" => {
            if std::env::args().any(|arg| arg == "--grid") {
                window.right_click(("grid-play", 0usize), cx);
            } else {
                window.right_click(("row-play", 0usize), cx);
            }
        }
        _ => {}
    }
}

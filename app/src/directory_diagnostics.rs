//! Application-owned UI regression runner. Uses a separate generated library;
//! never sends desktop input or opens the user's index for mutation.
use crate::workspace::Workspace;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{App, Entity, Window};

pub fn prepare_fixture() {
    let directory = sound_library_core::storage::paths()
        .unwrap()
        .temporary_directory
        .join(format!(
            "directory-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    std::fs::create_dir_all(&directory).unwrap();
    unsafe {
        std::env::set_var("SOUND_LIBRARY_WORKSPACE_DIR", &directory);
    }
    sound_library_core::storage::persist_directory(&directory.join("data")).unwrap();
    sound_library_core::storage::prepare().unwrap();
    let roots = [directory.join("A测试根目录"), directory.join("B测试根目录")];
    for path in [
        roots[0].join("one.wav"),
        roots[1].join("女频/two.wav"),
        roots[1].join("女频/深层/three.wav"),
        roots[1].join("保留/four.wav"),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = b"RIFF".to_vec();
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
        bytes.extend_from_slice(&[0u8; 160]);
        std::fs::write(path, bytes).unwrap();
    }
    sound_library_core::NativeLibrary::open_default()
        .unwrap()
        .import(roots.to_vec(), false)
        .unwrap();
}

pub fn act(action: &str, view: &Entity<Workspace>, window: &mut Window, cx: &mut App) {
    match action {
        "directory_open" => window.click("remove-root", cx),
        "directory_cancel" => window.click("cancel", cx),
        "directory_confirm" => window.click("ok", cx),
        "directory_keyboard_confirm" => window.press("enter", cx),
        _ => view.update(cx, |view, cx| view.diagnostic_action(action, window, cx)),
    }
}

//! Shell-compatible file drag. File checks run in the background; OLE runs
//! on the window's STA from an executor task without any GPUI entity borrow.
use gpui_kit::{BackgroundExecutor, ForegroundExecutor};
use sound_library_core::path_identity;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragOutcome {
    Accepted,
    Cancelled,
}
pub struct DragSession {
    pub receiver: mpsc::Receiver<Result<DragOutcome, String>>,
    cancelled: Arc<AtomicBool>,
}
impl Drop for DragSession {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

pub fn shell_path(path: &Path) -> PathBuf {
    PathBuf::from(
        path_identity::strip_extended_prefix_text(&path.to_string_lossy()).replace('/', "\\"),
    )
}

pub fn prepare_file(path: &Path, roots: &[PathBuf]) -> Result<PathBuf, String> {
    // Index directory keys use //?/S:/...; Windows Path interprets verbatim
    // prefixes only with backslashes. Normalize before any absolutizing.
    let path = shell_path(path);
    let roots = roots
        .iter()
        .map(|root| shell_path(root))
        .collect::<Vec<_>>();
    if !path.is_absolute() || !path_identity::is_under_roots(&path, &roots) {
        return Err("只能拖出素材库中的原始文件".into());
    }
    let filesystem = path_identity::ensure_extended_prefix(&path);
    if !filesystem.is_file() {
        return Err("源文件不存在或源盘当前离线".into());
    }
    let canonical = filesystem
        .canonicalize()
        .map_err(|e| format!("无法读取原始文件：{e}"))?;
    let resolved_roots = roots
        .iter()
        .filter(|root| path_identity::is_under_roots(&path, &[(*root).clone()]))
        .filter_map(|root| {
            path_identity::ensure_extended_prefix(&shell_path(root))
                .canonicalize()
                .ok()
        })
        .collect::<Vec<_>>();
    if !path_identity::is_under_roots(&canonical, &resolved_roots) {
        return Err("原始文件不在已添加的素材目录中".into());
    }
    Ok(shell_path(&canonical))
}

pub fn start(
    path: PathBuf,
    roots: Vec<PathBuf>,
    foreground: &ForegroundExecutor,
    background: &BackgroundExecutor,
) -> DragSession {
    let (sender, receiver) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let prepared = background.spawn(async move { prepare_file(&path, &roots) });
    // This task captures no App, Window, Workspace, or Context. It is polled
    // after the mouse callback has returned, so OLE may reenter the Windows
    // message loop without reentering a borrowed GPUI entity.
    foreground
        .spawn(async move {
            let result = prepared
                .await
                .and_then(|path| windows_impl::run(&path, flag));
            let _ = sender.send(result);
        })
        .detach();
    DragSession {
        receiver,
        cancelled,
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{
            Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, S_OK},
            System::{
                Com::IDataObject,
                Ole::{
                    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DoDragDrop, IDropSource,
                    IDropSource_Impl, OleInitialize, OleUninitialize,
                },
                SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
            },
            UI::{
                Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_LBUTTON},
                Shell::{
                    BHID_DataObject, IShellItem, IShellItemArray, SHCreateItemFromParsingName,
                    SHCreateShellItemArrayFromShellItem,
                },
            },
        },
        core::{BOOL, HRESULT, PCWSTR, implement},
    };
    pub struct Apartment;
    impl Apartment {
        pub fn new() -> windows::core::Result<Self> {
            unsafe {
                OleInitialize(None)?;
            }
            Ok(Self)
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe {
                OleUninitialize();
            }
        }
    }
    #[implement(IDropSource)]
    struct FileDropSource {
        cancelled: Arc<AtomicBool>,
    }
    impl IDropSource_Impl for FileDropSource_Impl {
        fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            if escape.as_bool() || self.cancelled.load(Ordering::Acquire) {
                DRAGDROP_S_CANCEL
            } else if keys & MK_LBUTTON == MODIFIERKEYS_FLAGS(0) {
                DRAGDROP_S_DROP
            } else {
                S_OK
            }
        }
        fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }
    pub fn data_object(path: &Path) -> windows::core::Result<IDataObject> {
        let wide = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        unsafe {
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
            let array: IShellItemArray = SHCreateShellItemArrayFromShellItem(&item)?;
            array.BindToHandler(None, &BHID_DataObject)
        }
    }
    pub fn run(path: &Path, cancelled: Arc<AtomicBool>) -> Result<DragOutcome, String> {
        let _apartment =
            Apartment::new().map_err(|e| format!("无法初始化 Windows 文件拖拽：{e}"))?;
        if cancelled.load(Ordering::Acquire)
            || unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } & (0x8000u16 as i16) == 0
        {
            return Ok(DragOutcome::Cancelled);
        }
        let data = data_object(path).map_err(|e| format!("无法准备原始文件拖拽数据：{e}"))?;
        let source: IDropSource = FileDropSource { cancelled }.into();
        let mut effect = DROPEFFECT::default();
        let result = unsafe {
            // Release GPUI's mouse capture on its owning thread immediately
            // before OLE takes capture for the native drag session.
            let _ = ReleaseCapture();
            DoDragDrop(
                &data,
                &source,
                DROPEFFECT_COPY | DROPEFFECT_LINK,
                &mut effect,
            )
        };
        if result == DRAGDROP_S_DROP && effect.0 != 0 {
            Ok(DragOutcome::Accepted)
        } else if result == DRAGDROP_S_CANCEL || result == DRAGDROP_S_DROP {
            Ok(DragOutcome::Cancelled)
        } else {
            result
                .ok()
                .map(|_| DragOutcome::Cancelled)
                .map_err(|e| format!("Windows 文件拖拽失败：{e}"))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::{
            System::{
                Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
                Ole::{CF_HDROP, ReleaseStgMedium},
            },
            UI::Shell::{DragQueryFileW, HDROP},
        };

        #[test]
        fn shell_object_exports_original_unicode_file_as_hdrop() {
            let fixture = crate::native_drag::tests::Fixture::new();
            let path = prepare_file(&fixture.file, std::slice::from_ref(&fixture.root)).unwrap();
            // Build and consume on the same STA, exactly as an external drop target does.
            let _apartment = Apartment::new().unwrap();
            let data = data_object(&path).unwrap();
            let format = FORMATETC {
                cfFormat: CF_HDROP.0,
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
                ..Default::default()
            };
            unsafe {
                data.QueryGetData(&format).ok().unwrap();
                let mut medium = data.GetData(&format).unwrap();
                let hdrop = HDROP(medium.u.hGlobal.0);
                let count = DragQueryFileW(hdrop, u32::MAX, None);
                let len = DragQueryFileW(hdrop, 0, None);
                let mut wide = vec![0; len as usize + 1];
                DragQueryFileW(hdrop, 0, Some(&mut wide));
                ReleaseStgMedium(&mut medium);
                assert_eq!(count, 1);
                let actual = String::from_utf16(&wide[..len as usize]).unwrap();
                assert_eq!(actual, path.to_string_lossy());
                assert!(!actual.starts_with(r"\\?\"));
            }
        }

        #[test]
        fn drop_source_cancels_on_escape_and_session_exit_and_drops_on_release() {
            let cancelled = Arc::new(AtomicBool::new(false));
            let source: IDropSource = FileDropSource {
                cancelled: cancelled.clone(),
            }
            .into();
            unsafe {
                assert_eq!(source.QueryContinueDrag(false, MK_LBUTTON), S_OK);
                assert_eq!(
                    source.QueryContinueDrag(true, MK_LBUTTON),
                    DRAGDROP_S_CANCEL
                );
                assert_eq!(
                    source.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0)),
                    DRAGDROP_S_DROP
                );
                cancelled.store(true, Ordering::Release);
                assert_eq!(
                    source.QueryContinueDrag(false, MK_LBUTTON),
                    DRAGDROP_S_CANCEL
                );
            }
        }
    }
}

#[cfg(not(windows))]
mod windows_impl {
    use super::*;
    pub fn run(_: &Path, _: Arc<AtomicBool>) -> Result<DragOutcome, String> {
        Err("当前平台不支持 Windows 文件拖出".into())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    pub struct Fixture {
        directory: PathBuf,
        pub root: PathBuf,
        pub file: PathBuf,
        outside: PathBuf,
    }
    impl Fixture {
        pub fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "sound-library-drag-test-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let root = directory.join("素材库 中文");
            std::fs::create_dir_all(&root).unwrap();
            let file = root.join("水声 原始文件.wav");
            let outside = directory.join("outside.wav");
            std::fs::write(&file, b"original source").unwrap();
            std::fs::write(&outside, b"outside source").unwrap();
            Self {
                directory,
                root,
                file,
                outside,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.file);
            let _ = std::fs::remove_file(&self.outside);
            let _ = std::fs::remove_dir(&self.root);
            let _ = std::fs::remove_dir(&self.directory);
        }
    }
    #[test]
    fn accepts_real_source_but_rejects_missing_relative_and_escaping_files() {
        let fixture = Fixture::new();
        let roots = std::slice::from_ref(&fixture.root);
        let actual =
            prepare_file(&path_identity::ensure_extended_prefix(&fixture.file), roots).unwrap();
        assert_eq!(actual, shell_path(&fixture.file.canonicalize().unwrap()));
        assert!(prepare_file(&fixture.root.join("missing.wav"), roots).is_err());
        assert!(prepare_file(Path::new("relative.wav"), roots).is_err());
        assert!(prepare_file(&fixture.outside, roots).is_err());
        assert!(prepare_file(&fixture.root.join("..\\outside.wav"), roots).is_err());
        assert_eq!(std::fs::read(&fixture.file).unwrap(), b"original source");
    }
    #[test]
    fn shell_paths_preserve_unicode_and_unc_without_extended_prefix() {
        assert_eq!(
            shell_path(Path::new(r"\\?\S:\素材\水声 01.wav")),
            Path::new(r"S:\素材\水声 01.wav")
        );
        assert_eq!(
            shell_path(Path::new(r"\\?\UNC\server\share\水.wav")),
            Path::new(r"\\server\share\水.wav")
        );
    }
    #[test]
    fn index_slash_normalized_verbatim_roots_are_validated_as_real_windows_paths() {
        let fixture = Fixture::new();
        let root_key = PathBuf::from(
            path_identity::ensure_extended_prefix(&fixture.root)
                .to_string_lossy()
                .replace('\\', "/"),
        );
        let file_key = PathBuf::from(
            path_identity::ensure_extended_prefix(&fixture.file)
                .to_string_lossy()
                .replace('\\', "/"),
        );
        let expected = shell_path(&fixture.file.canonicalize().unwrap());
        assert_eq!(
            prepare_file(&fixture.file, std::slice::from_ref(&root_key)).unwrap(),
            expected
        );
        assert_eq!(
            prepare_file(&file_key, std::slice::from_ref(&root_key)).unwrap(),
            expected
        );
    }
}

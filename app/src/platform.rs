use std::{path::Path, sync::mpsc};

pub fn reveal(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let path = crate::native_drag::shell_path(path);
        let (send, receive) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("explorer-item-location".into())
            .spawn(move || {
                let _ = send.send(windows_shell::reveal(&path));
            })
            .map_err(|e| format!("无法启动资源管理器操作：{e}"))?;
        receive
            .recv()
            .map_err(|_| "资源管理器操作已中断".to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("当前平台不支持在资源管理器中定位文件".into())
    }
}

#[cfg(windows)]
mod windows_shell {
    use std::{path::Path, ptr};
    use windows::{
        Win32::{
            System::Com::{
                COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            },
            UI::Shell::{
                Common::ITEMIDLIST, ILFindLastID, SHOpenFolderAndSelectItems, SHParseDisplayName,
            },
        },
        core::PCWSTR,
    };

    struct Apartment;
    impl Apartment {
        fn initialize() -> Result<Self, String> {
            let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if result.0 < 0 {
                return Err(format!(
                    "无法初始化资源管理器线程（HRESULT 0x{:08x}）",
                    result.0
                ));
            }
            Ok(Self)
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    struct Pidl(*mut ITEMIDLIST);
    impl Pidl {
        fn parse(path: &Path) -> Result<Self, String> {
            use std::os::windows::ffi::OsStrExt;
            // The Shell parser rejects the Win32 `\\?\` namespace prefix.
            // Strip it for PIDL parsing; callers still use extended paths for
            // file-system checks and pass the full path to the Shell API.
            let shell_path = crate::native_drag::shell_path(path);
            let wide = shell_path
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            let mut pidl = ptr::null_mut();
            unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None) }
                .map_err(|e| format!("无法解析文件系统路径：{e}"))?;
            if pidl.is_null() {
                return Err("资源管理器未返回有效文件路径".into());
            }
            Ok(Self(pidl))
        }
    }
    impl Drop for Pidl {
        fn drop(&mut self) {
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }

    pub fn reveal(path: &Path) -> Result<(), String> {
        let shell_path = crate::native_drag::shell_path(path);
        let file_path = sound_library_core::path_identity::ensure_extended_prefix(&shell_path);
        if !file_path.is_file() {
            return Err("源文件不存在或源盘当前离线".into());
        }
        let parent = file_path.parent().ok_or("无法确定文件所在文件夹")?;
        let _apartment = Apartment::initialize()?;
        let folder = Pidl::parse(parent)?;
        let file = Pidl::parse(&file_path)?;
        let child = unsafe { ILFindLastID(file.0) };
        if child.is_null() {
            return Err("无法解析要定位的文件".into());
        }
        unsafe { SHOpenFolderAndSelectItems(folder.0, Some(&[child.cast()]), 0) }
            .map_err(|e| format!("无法在资源管理器中选中文件：{e}"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use sound_library_core::path_identity::ensure_extended_prefix;
        use std::{fs, os::windows::ffi::OsStrExt, time::SystemTime};

        #[test]
        fn shell_parses_unicode_space_and_long_extended_paths() {
            let root = std::env::temp_dir().join(format!(
                "声库 Shell 路径 {} {}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let mut parent = root.clone();
            for index in 0..12 {
                parent.push(format!("长路径目录_{index}_含有 空格和中文"));
            }
            let file = parent.join("中文 文件 试听.wav");
            let extended_parent = ensure_extended_prefix(&parent);
            let extended_file = ensure_extended_prefix(&file);
            assert!(extended_file.as_os_str().encode_wide().count() > 260);
            fs::create_dir_all(&extended_parent).unwrap();
            fs::write(&extended_file, []).unwrap();

            let shell_parent = extended_parent.clone();
            let shell_file = extended_file.clone();
            std::thread::spawn(move || {
                let _apartment = Apartment::initialize().unwrap();
                let folder = Pidl::parse(&shell_parent).unwrap();
                let item = Pidl::parse(&shell_file).unwrap();
                assert!(!unsafe { ILFindLastID(item.0) }.is_null());
                drop(item);
                drop(folder);
            })
            .join()
            .unwrap();

            fs::remove_dir_all(ensure_extended_prefix(&root)).unwrap();
        }

        #[test]
        fn missing_or_offline_source_fails_without_opening_a_folder() {
            let path = std::env::temp_dir().join(format!(
                "missing-shell-file-{}-{}.wav",
                std::process::id(),
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            assert!(
                reveal(&path)
                    .unwrap_err()
                    .contains("源文件不存在或源盘当前离线")
            );
        }
    }
}

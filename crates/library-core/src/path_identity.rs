//! Centralized path identity for the sound library.
//!
//! Every "is this file under a library root?", "join key back to a path", and
//! "which root owns this relative key?" decision goes through this module so
//! drag-out and library scans cannot drift apart on Windows extended-length
//! (`\\?\` / `\\?\UNC\`) prefixes, slash direction, or case.

use std::path::{Path, PathBuf};

/// Returns `path` in the form Windows filesystem APIs accept: absolute and
/// prefixed with `\\?\` (drive) or `\\?\UNC\` (UNC share). Non-Windows paths
/// are returned unchanged.
pub fn ensure_extended_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        // Index keys use //?/C:/...; Windows verbatim prefixes only accept
        // backslashes. Normalize before Path::is_absolute, preserving UTF-16.
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let normalized = path
            .as_os_str()
            .encode_wide()
            .map(|unit| {
                if unit == b'/' as u16 {
                    b'\\' as u16
                } else {
                    unit
                }
            })
            .collect::<Vec<_>>();
        let path = PathBuf::from(std::ffi::OsString::from_wide(&normalized));
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|current| current.join(&path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        let text = absolute.to_string_lossy();
        if text.starts_with(r"\\?\") {
            return absolute;
        }
        if let Some(unc_path) = text.strip_prefix(r"\\") {
            PathBuf::from(format!(r"\\?\UNC\{unc_path}"))
        } else {
            PathBuf::from(format!(r"\\?\{text}"))
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Strips a Windows extended-length prefix from `text`, accepting both
/// backslash and slash spellings. UNC shares keep their leading `\\` / `//`.
pub fn strip_extended_prefix_text(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    if let Some(rest) = text.strip_prefix("//?/UNC/") {
        return format!("//{rest}");
    }
    if let Some(rest) = text.strip_prefix("//?/") {
        return rest.to_string();
    }
    text.to_string()
}

/// Identity key used for equality and prefix ("under root") comparisons:
/// slash-normalized, extended-prefix-stripped, trailing-slash-trimmed, and
/// lowercased so Windows path compare is case-insensitive.
pub fn canonical_compare_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let stripped = strip_extended_prefix_text(&text);
    let trimmed = stripped.trim_end_matches('/').to_string();
    // Windows paths are case-insensitive; both prior call sites (drag-out and
    // library roots) already compared lowercased keys.
    trimmed.to_lowercase()
}

/// True when `path` is one of `roots` or lives under one of them.
/// Sibling prefixes (`F:\lib2` vs root `F:\lib`) are rejected.
pub fn is_under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return false;
    }
    // Absolutize first so relative paths resolve the same way library scans do
    // (against the process cwd) before the compare key is built.
    let path_key = canonical_compare_key(&ensure_extended_prefix(path));
    roots.iter().any(|root| {
        let root_key = canonical_compare_key(&ensure_extended_prefix(root));
        path_key == root_key || path_key.starts_with(&(root_key.clone() + "/"))
    })
}

/// True when `key` is stored as an absolute file key (extended, UNC, or
/// drive-letter) rather than a root-relative key.
pub fn is_absolute_key(key: &str) -> bool {
    let normalized = key.replace('\\', "/");
    normalized.starts_with("//?/")
        || normalized.starts_with("//")
        || matches!(
            normalized.as_bytes().first(),
            Some(b'A'..=b'Z' | b'a'..=b'z')
        ) && normalized.as_bytes().get(1) == Some(&b':')
}

/// The single resolver from a stored file key back to a filesystem path.
/// Absolute keys become paths directly; relative keys are joined onto the
/// first root that still has the file, else the first root.
pub fn resolve_source_uri(key: &str, roots: &[PathBuf]) -> PathBuf {
    if is_absolute_key(key) {
        return ensure_extended_prefix(&PathBuf::from(key.replace('/', "\\")));
    }
    if roots.len() == 1 {
        return join_key(&roots[0], key);
    }
    for root in roots {
        let candidate = join_key(root, key);
        if candidate.is_file() {
            return candidate;
        }
    }
    roots
        .first()
        .map(|root| join_key(root, key))
        .unwrap_or_else(|| PathBuf::from(key))
}

/// Builds the stored file key for `file` under `root`.
/// Absolute keys keep the full path text (slash-normalized); relative keys are
/// rooted at `root`.
pub fn relative_key_for(root: &Path, file: &Path, absolute_keys: bool) -> String {
    if absolute_keys {
        file.to_string_lossy().replace('\\', "/")
    } else {
        file.strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

fn join_key(root_path: &Path, key: &str) -> PathBuf {
    #[cfg(windows)]
    let key = key.replace('/', "\\");
    #[cfg(not(windows))]
    let key = key.to_string();
    ensure_extended_prefix(&root_path.join(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_drive_path_is_under_plain_root() {
        let roots = vec![PathBuf::from(r"F:\lib")];
        assert!(is_under_roots(Path::new(r"\\?\F:\lib\a.wav"), &roots));
        assert!(is_under_roots(Path::new(r"F:\lib\a.wav"), &roots));
        assert!(is_under_roots(Path::new(r"\\?\F:\lib"), &roots));
        assert!(is_under_roots(Path::new("//?/F:/lib/a.wav"), &roots));
        #[cfg(windows)]
        assert_eq!(
            ensure_extended_prefix(Path::new("//?/F:/lib")),
            PathBuf::from(r"\\?\F:\lib")
        );
    }

    #[test]
    fn unc_forms_are_under_unc_root() {
        let roots = vec![PathBuf::from(r"\\server\share")];
        assert!(is_under_roots(
            Path::new(r"\\?\UNC\server\share\a.wav"),
            &roots
        ));
        assert!(is_under_roots(
            Path::new(r"\\server\share\sub\a.wav"),
            &roots
        ));
        assert!(is_under_roots(Path::new(r"\\?\UNC\server\share"), &roots));
    }

    #[test]
    fn sibling_prefix_is_not_under_root() {
        let roots = vec![PathBuf::from(r"F:\lib")];
        assert!(!is_under_roots(Path::new(r"F:\lib2\a.wav"), &roots));
        assert!(!is_under_roots(Path::new(r"\\?\F:\lib2\a.wav"), &roots));
        assert!(!is_under_roots(Path::new(r"F:\lib2"), &roots));
        assert!(!is_under_roots(Path::new(r"F:\other\a.wav"), &roots));
    }

    #[test]
    fn empty_roots_reject_everything() {
        assert!(!is_under_roots(Path::new(r"F:\lib\a.wav"), &[]));
    }

    #[test]
    fn strip_extended_prefix_accepts_both_slash_styles() {
        assert_eq!(
            strip_extended_prefix_text(r"\\?\F:\lib\a.wav"),
            r"F:\lib\a.wav"
        );
        assert_eq!(
            strip_extended_prefix_text("//?/F:/lib/a.wav"),
            "F:/lib/a.wav"
        );
        assert_eq!(
            strip_extended_prefix_text(r"\\?\UNC\server\share\a.wav"),
            r"\\server\share\a.wav"
        );
        assert_eq!(
            strip_extended_prefix_text("//?/UNC/server/share/a.wav"),
            "//server/share/a.wav"
        );
        assert_eq!(strip_extended_prefix_text(r"F:\lib\a.wav"), r"F:\lib\a.wav");
    }

    #[test]
    fn canonical_compare_key_normalizes_identity() {
        assert_eq!(
            canonical_compare_key(Path::new(r"\\?\F:\Lib\a.wav")),
            canonical_compare_key(Path::new(r"f:\lib\A.wav"))
        );
        assert_eq!(
            canonical_compare_key(Path::new(r"\\?\UNC\Server\Share")),
            canonical_compare_key(Path::new(r"\\server\share\"))
        );
    }

    #[test]
    fn ensure_extended_prefix_adds_windows_prefix() {
        #[cfg(windows)]
        {
            assert_eq!(
                ensure_extended_prefix(Path::new(r"F:\lib")),
                PathBuf::from(r"\\?\F:\lib")
            );
            assert_eq!(
                ensure_extended_prefix(Path::new(r"\\server\share")),
                PathBuf::from(r"\\?\UNC\server\share")
            );
            assert_eq!(
                ensure_extended_prefix(Path::new(r"\\?\F:\lib")),
                PathBuf::from(r"\\?\F:\lib")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                ensure_extended_prefix(Path::new("/lib")),
                PathBuf::from("/lib")
            );
        }
    }

    #[test]
    fn relative_key_for_switches_between_absolute_and_rooted() {
        let root = Path::new(r"F:\lib");
        let file = Path::new(r"F:\lib\mwl\a.wav");
        assert_eq!(
            relative_key_for(root, file, true),
            "F:/lib/mwl/a.wav".to_string()
        );
        assert_eq!(relative_key_for(root, file, false), "mwl/a.wav".to_string());
    }

    #[test]
    fn resolve_source_uri_handles_absolute_and_relative_keys() {
        let roots = vec![PathBuf::from(r"F:\lib")];
        let absolute = resolve_source_uri("F:/lib/a.wav", &roots);
        assert!(absolute
            .to_string_lossy()
            .replace('/', "\\")
            .contains(r"F:\lib\a.wav"));

        let relative = resolve_source_uri("mwl/a.wav", &roots);
        let text = relative.to_string_lossy().replace('/', "\\");
        assert!(text.contains(r"F:\lib\mwl\a.wav"), "got {text}");
    }

    #[test]
    fn absolute_key_detection_matches_stored_shapes() {
        assert!(is_absolute_key(r"\\?\F:\lib\a.wav"));
        assert!(is_absolute_key("//?/F:/lib/a.wav"));
        assert!(is_absolute_key(r"\\server\share\a.wav"));
        assert!(is_absolute_key("F:/lib/a.wav"));
        assert!(is_absolute_key(r"F:\lib\a.wav"));
        assert!(!is_absolute_key("mwl/a.wav"));
        assert!(!is_absolute_key("片段.mp3"));
    }
}

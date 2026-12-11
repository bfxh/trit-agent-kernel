//! 远端产物路径的安全归一化：只接受单段普通组件组成的相对路径。

use std::path::{Component, Path, PathBuf};

/// 拒绝空路径、NUL、反斜杠、绝对路径和 `..`/盘符等非普通组件。
pub(crate) fn safe_relative_path(value: &str) -> Option<PathBuf> {
    if value.is_empty() || value.contains('\0') || value.contains('\\') {
        return None;
    }
    // 盘符判定不能只靠 `Component::Prefix`：Unix 上 `C:/x` 只是两个普通组件，
    // 跨平台收产物时必须显式拒绝，否则同一个路径在 Windows 被拦、在 Linux 放行。
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => clean.push(value),
            _ => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_plain_relative_components() {
        assert_eq!(
            safe_relative_path("notes/a.txt"),
            Some(PathBuf::from("notes/a.txt"))
        );
        for rejected in ["", "/abs", "a/../b", "a\\b", "a\0b", "../x", "C:/x"] {
            assert!(safe_relative_path(rejected).is_none(), "{rejected:?}");
        }
    }
}

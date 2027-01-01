use std::path::{Component, Path, PathBuf};

fn normalize_unicode_spaces(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            _ => ch,
        })
        .collect()
}

pub fn expand_path(file_path: &str) -> String {
    let normalized = normalize_unicode_spaces(file_path);
    let stripped = normalized.strip_prefix('@').unwrap_or(&normalized);
    if stripped == "~" {
        return home_dir().unwrap_or_else(|| "~".to_owned());
    }
    if let Some(rest) = stripped.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return format!("{}/{}", home.trim_end_matches('/'), rest);
    }
    stripped.to_owned()
}

fn home_dir() -> Option<String> {
    #[cfg(not(target_family = "wasm"))]
    {
        ["HOME", "USERPROFILE"]
            .into_iter()
            .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
    }
    #[cfg(target_family = "wasm")]
    {
        None
    }
}

pub fn resolve_to_cwd(file_path: &str, cwd: &Path) -> PathBuf {
    normalize_path(&cwd.join(expand_path(file_path)))
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if out.pop() => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

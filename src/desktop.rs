//! Best-effort `app_id` -> launch command lookup through .desktop files.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::util;

/// Find a launch command for `app_id`.
///
/// `Ok(None)` means no desktop entry exists; the caller may still try `app_id`.
/// `Err` means an entry was found but cannot be used; the caller must diagnose it and
/// must not silently fall back to the bare app id.
pub fn find_exec(app_id: &str) -> Result<Option<Vec<String>>, String> {
    let dirs = application_dirs();

    for dir in &dirs {
        if let Some(path) = find_desktop_id(dir, app_id) {
            let text = fs::read_to_string(&path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            return exec_from_desktop(&text, &path).map(Some);
        }
    }

    // StartupWMClass is only a fallback for a unique entry. Desktop IDs keep XDG
    // precedence: the first entry for an ID masks duplicates in lower-priority dirs.
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut matches: Vec<(PathBuf, String)> = Vec::new();
    for dir in &dirs {
        for path in desktop_files(dir) {
            let Some((id, _)) = desktop_id(dir, &path) else {
                continue;
            };
            if !seen_ids.insert(id) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let wm_class = text.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("StartupWMClass=")
                    .map(|value| value.trim())
            });
            if wm_class.is_some_and(|value| value.eq_ignore_ascii_case(app_id)) {
                matches.push((path, text));
            }
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => exec_from_desktop(&matches[0].1, &matches[0].0).map(Some),
        _ => Err(format!(
            "ambiguous StartupWMClass {app_id}: {} entries",
            matches.len()
        )),
    }
}

fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| util::home_dir().join(".local/share"));
    dirs.push(data_home.join("applications"));

    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for dir in data_dirs.split(':').filter(|dir| !dir.is_empty()) {
        dirs.push(PathBuf::from(dir).join("applications"));
    }

    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs.push(
        util::home_dir().join(".local/share/flatpak/exports/share/applications"),
    );
    dirs
}

fn find_desktop_id(dir: &Path, app_id: &str) -> Option<PathBuf> {
    for path in desktop_files(dir) {
        let Some((id, bare_id)) = desktop_id(dir, &path) else {
            continue;
        };
        if id.eq_ignore_ascii_case(app_id) || bare_id.eq_ignore_ascii_case(app_id) {
            return Some(path);
        }
    }
    None
}

fn desktop_id(dir: &Path, path: &Path) -> Option<(String, String)> {
    let relative = path.strip_prefix(dir).ok()?;
    let id = relative.to_string_lossy().replace('/', "-");
    let bare = id.strip_suffix(".desktop").unwrap_or(&id).to_string();
    Some((id, bare))
}

fn desktop_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_symlink() {
                // Follow only a symlink to a regular file; never recurse into a symlink dir.
                if path.extension().and_then(|ext| ext.to_str()) == Some("desktop")
                    && fs::metadata(&path).map(|meta| meta.is_file()).unwrap_or(false)
                {
                    files.push(path);
                }
                continue;
            }
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file()
                && path.extension().and_then(|ext| ext.to_str()) == Some("desktop")
            {
                files.push(path);
            }
        }
    }
    files
}

fn exec_from_desktop(text: &str, path: &Path) -> Result<Vec<String>, String> {
    let mut in_entry = false;
    let mut name = String::new();
    let mut exec = None;
    let mut hidden = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(value) = line.strip_prefix("Name=") {
            name = value.trim().to_string();
        }
        if line == "Hidden=true" {
            hidden = true;
        }
        if let Some(value) = line.strip_prefix("Exec=") {
            exec = Some(value.trim().to_string());
        }
    }
    if hidden {
        // Hidden means the desktop ID is deleted and must mask lower-priority entries.
        return Err(format!("{} is Hidden", path.display()));
    }
    let Some(exec) = exec else {
        return Err(format!("{} has no Exec", path.display()));
    };
    parse_exec(&exec, &name, path)
}

fn parse_exec(value: &str, name: &str, path: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = value.chars().peekable();

    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), '\\') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => quote = Some(c),
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            (None, ' ' | '\t') => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (None, '%') => {
                let Some(code) = chars.next() else {
                    return Err(format!("{}: trailing Exec field code", path.display()));
                };
                match code {
                    '%' => cur.push('%'),
                    'c' => cur.push_str(name),
                    'k' => cur.push_str(&path.to_string_lossy()),
                    'f' | 'F' | 'u' | 'U' => {}
                    _ => {
                        return Err(format!(
                            "{}: unsupported Exec field code %{code}",
                            path.display()
                        ))
                    }
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if quote.is_some() {
        return Err(format!("{}: unclosed quote in Exec", path.display()));
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        return Err(format!("{}: empty Exec", path.display()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_field_codes_and_spaces() {
        let args = parse_exec(
            "/usr/bin/foo --name=%c --path=%k --literal=%% --arg=\"two words\" %f",
            "My App",
            Path::new("/tmp/foo.desktop"),
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "/usr/bin/foo",
                "--name=My App",
                "--path=/tmp/foo.desktop",
                "--literal=%",
                "--arg=two words",
            ]
        );
    }

    #[test]
    fn rejects_unsupported_field_code() {
        assert!(parse_exec("/usr/bin/foo %z", "Foo", Path::new("/tmp/x.desktop")).is_err());
    }

    #[test]
    fn rejects_trailing_field_code() {
        assert!(parse_exec("/usr/bin/foo %", "Foo", Path::new("/tmp/x.desktop")).is_err());
    }
}

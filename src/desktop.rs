//! Best-effort `app_id` -> launch command lookup through .desktop files.

use std::fs;
use std::path::PathBuf;

use crate::util;

pub fn find_exec(app_id: &str) -> Option<Vec<String>> {
    for dir in application_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if !stem.eq_ignore_ascii_case(app_id) {
                continue;
            }
            if let Some(exec) = exec_from_desktop(&text) {
                return Some(exec);
            }
        }
    }

    // Fallback: match StartupWMClass across all entries.
    for dir in application_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let wm_class = text.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("StartupWMClass=")
                    .map(|v| v.trim().to_string())
            });
            if wm_class
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case(app_id))
            {
                if let Some(exec) = exec_from_desktop(&text) {
                    return Some(exec);
                }
            }
        }
    }

    None
}

fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match std::env::var_os("XDG_DATA_HOME") {
        Some(home) => dirs.push(PathBuf::from(home).join("applications")),
        None => dirs.push(util::home_dir().join(".local/share/applications")),
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for dir in data_dirs.split(':').filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(dir).join("applications"));
    }
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs.push(
        util::home_dir().join(".local/share/flatpak/exports/share/applications"),
    );
    dirs
}

fn exec_from_desktop(text: &str) -> Option<Vec<String>> {
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if line == "NoDisplay=true" {
            return None;
        }
        if let Some(value) = line.strip_prefix("Exec=") {
            let argv = parse_exec(value.trim());
            if !argv.is_empty() {
                return Some(argv);
            }
        }
    }
    None
}

fn parse_exec(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = value.chars().peekable();

    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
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
            (None, c) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }

    out.into_iter()
        .filter(|token| !(token.starts_with('%') && token.len() == 2))
        .collect()
}

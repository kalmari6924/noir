//! XDG user-directory discovery (`user-dirs.dirs` + env vars) and AOSP-style sortable filenames.

use std::path::PathBuf;
use time::OffsetDateTime;
use time::macros::format_description;

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" || raw == "$HOME" {
        return home_dir();
    }
    if let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| raw.strip_prefix("$HOME/"))
    {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn discover_xdg_user_dir(env_var: &str, key: &str, fallback_leaf: &str) -> PathBuf {
    if let Some(val) = std::env::var_os(env_var).filter(|v| !v.is_empty()) {
        return PathBuf::from(val);
    }
    let home = home_dir();
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    if let Ok(contents) = std::fs::read_to_string(config_home.join("user-dirs.dirs")) {
        for line in contents.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix(key) {
                let unquoted = rest.trim().trim_start_matches('=').trim().trim_matches('"');
                if !unquoted.is_empty() {
                    return expand_tilde(unquoted);
                }
            }
        }
    }
    home.join(fallback_leaf)
}

pub fn pictures_dir(override_dir: Option<&str>) -> PathBuf {
    if let Some(raw) = override_dir.filter(|s| !s.trim().is_empty()) {
        return expand_tilde(raw);
    }
    discover_xdg_user_dir("XDG_PICTURES_DIR", "XDG_PICTURES_DIR", "Pictures").join("Screenshots")
}

pub fn videos_dir(override_dir: Option<&str>) -> PathBuf {
    if let Some(raw) = override_dir.filter(|s| !s.trim().is_empty()) {
        return expand_tilde(raw);
    }
    discover_xdg_user_dir("XDG_VIDEOS_DIR", "XDG_VIDEOS_DIR", "Videos")
}

pub fn recordings_dir(override_dir: Option<&str>) -> PathBuf {
    videos_dir(override_dir).join("Recordings")
}

pub fn replays_dir(override_dir: Option<&str>) -> PathBuf {
    videos_dir(override_dir).join("Replays")
}

fn aosp_timestamp() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    now.format(format_description!(
        "[year][month][day]-[hour][minute][second]"
    ))
    .unwrap_or_else(|_| String::from("00000000-000000"))
}

pub fn screenshot_filename(label: Option<&str>) -> String {
    match label.filter(|s| !s.is_empty()) {
        Some(tag) => format!("Screenshot_{}_{}.png", aosp_timestamp(), sanitize_tag(tag)),
        None => format!("Screenshot_{}.png", aosp_timestamp()),
    }
}

pub fn recording_filename() -> String {
    format!("Recording_{}.mp4", aosp_timestamp())
}

pub fn replay_filename() -> String {
    format!("Replay_{}.mp4", aosp_timestamp())
}

fn sanitize_tag(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(32)
        .collect()
}

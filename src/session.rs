//! Persistence for the last tab session and UI preferences.
//!
//! Security notes:
//! * The file lives in the per-user application data directory only.
//! * Reads are size-capped and fully re-validated through `serde`.
//! * Nothing from this file is ever executed. A saved tab only records a
//!   theme *name*, a display title and a starting directory. On restore the
//!   directory must already exist and the shell is always one of the
//!   compiled-in, allow-listed shells.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};

use crate::themes;

/// Hard caps that protect against malformed or hostile session files.
const MAX_TABS: usize = 32;
const MAX_TITLE_CHARS: usize = 64;
const MAX_SSH_PROFILES: usize = 32;
const MAX_SSH_FIELD_CHARS: usize = 128;
pub const MAX_HISTORY: usize = 300;
const MAX_HISTORY_CHARS: usize = 512;
pub const DEFAULT_FONT_SIZE: f32 = 14.0;
pub const MIN_FONT_SIZE: f32 = 8.0;
pub const MAX_FONT_SIZE: f32 = 36.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedTab {
    pub title: String,
    pub theme: String,
    #[serde(default)]
    pub shell: String,
    pub cwd: String,
    #[serde(default)]
    pub ssh_host: String,
    #[serde(default)]
    pub ssh_user: String,
    #[serde(default)]
    pub ssh_port: u16,
    #[serde(default)]
    pub ssh_args: String,
    #[serde(default)]
    pub history: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SshProfile {
    pub name: String,
    pub host: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub extra_args: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedSession {
    pub version: u32,
    pub font_size: f32,
    pub tabs: Vec<SavedTab>,
    #[serde(default)]
    pub ssh_profiles: Vec<SshProfile>,
}

impl Default for SavedSession {
    fn default() -> Self {
        Self {
            version: 1,
            font_size: DEFAULT_FONT_SIZE,
            tabs: Vec::new(),
            ssh_profiles: Vec::new(),
        }
    }
}

/// Location of the session file inside this user's application data folder.
pub fn session_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("io", "multitabconsole", "MultiTabConsole")?;
    Some(dirs.data_dir().join("session.json"))
}

pub fn home_dir() -> PathBuf {
    if let Some(dirs) = UserDirs::new() {
        return dirs.home_dir().to_path_buf();
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(profile);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Load and sanitise the saved session. Returns `None` if the file is missing,
/// unreadable, too large or fails validation.
pub fn load(path: &Path) -> Option<SavedSession> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let raw: SavedSession = serde_json::from_str(&text).ok()?;
    Some(sanitise(raw))
}

/// Write the session atomically so an interrupted write cannot corrupt it.
pub fn save(path: &Path, session: &SavedSession) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(session)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, data)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn sanitise(mut raw: SavedSession) -> SavedSession {
    if raw.version != 1 {
        return SavedSession::default();
    }

    raw.font_size = if raw.font_size.is_finite() {
        raw.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    } else {
        DEFAULT_FONT_SIZE
    };

    raw.tabs.truncate(MAX_TABS);
    raw.ssh_profiles.truncate(MAX_SSH_PROFILES);

    let home = home_dir();
    for tab in &mut raw.tabs {
        tab.title = sanitise_title(&tab.title);
        // Unknown theme names are mapped to the default palette.
        let theme_idx = themes::index_of(&tab.theme);
        tab.theme = themes::THEMES[theme_idx].name.to_string();

        // Unknown or missing shells fall back to the safest default.
        if crate::terminal::ShellKind::from_id(&tab.shell).is_none() {
            tab.shell = crate::terminal::ShellKind::Cmd.id().to_string();
        }

        tab.cwd = match validate_dir(&tab.cwd) {
            Some(p) => p.to_string_lossy().into_owned(),
            None => home.to_string_lossy().into_owned(),
        };

        tab.ssh_host = sanitise_text(&tab.ssh_host, MAX_SSH_FIELD_CHARS);
        tab.ssh_user = sanitise_text(&tab.ssh_user, MAX_SSH_FIELD_CHARS);
        tab.ssh_args = sanitise_text(&tab.ssh_args, MAX_SSH_FIELD_CHARS);
        if tab.ssh_port == 0 {
            tab.ssh_port = 22;
        }
        if tab.ssh_host.is_empty() {
            tab.ssh_user.clear();
            tab.ssh_args.clear();
            tab.ssh_port = 0;
        }

        tab.history = tab
            .history
            .drain(..)
            .filter_map(|s| {
                let t = sanitise_text(&s, MAX_HISTORY_CHARS);
                if t.is_empty() { None } else { Some(t) }
            })
            .collect();
        if tab.history.len() > MAX_HISTORY {
            let start = tab.history.len() - MAX_HISTORY;
            tab.history = tab.history[start..].to_vec();
        }
    }

    raw.ssh_profiles.retain_mut(|p| {
        p.name = sanitise_text(&p.name, MAX_TITLE_CHARS);
        p.host = sanitise_text(&p.host, MAX_SSH_FIELD_CHARS);
        p.user = sanitise_text(&p.user, MAX_SSH_FIELD_CHARS);
        p.extra_args = sanitise_text(&p.extra_args, MAX_SSH_FIELD_CHARS);
        if p.port == 0 {
            p.port = 22;
        }
        !p.host.is_empty()
    });
    for p in &mut raw.ssh_profiles {
        if p.name.is_empty() {
            p.name = if p.user.is_empty() {
                p.host.clone()
            } else {
                format!("{}@{}", p.user, p.host)
            };
        }
    }

    raw
}

/// Keep only printable characters and cap the length.
fn sanitise_title(title: &str) -> String {
    let trimmed = sanitise_text(title, MAX_TITLE_CHARS);
    if trimmed.is_empty() {
        "Terminal".to_string()
    } else {
        trimmed
    }
}

fn sanitise_text(value: &str, max_chars: usize) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    cleaned.trim().to_string()
}

/// A saved working directory is accepted only if it is an absolute, local
/// directory that already exists. This prevents relaunching a shell in an
/// attacker-controlled relative location or initiating a UNC network request.
pub fn validate_dir(dir: &str) -> Option<PathBuf> {
    let path = PathBuf::from(dir);
    if path.is_absolute() && !is_unc(&path) && path.is_dir() {
        Some(path)
    } else {
        None
    }
}

#[cfg(windows)]
fn is_unc(path: &Path) -> bool {
    let text = path.as_os_str().to_string_lossy();
    text.starts_with("\\\\") || text.starts_with("//")
}

#[cfg(not(windows))]
fn is_unc(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_sanitises_control_chars_and_length() {
        assert_eq!(sanitise_title("he\u{0}llo\u{1b}"), "hello");
        assert_eq!(sanitise_title("   "), "Terminal");
        assert_eq!(
            sanitise_title(&"a".repeat(200)).chars().count(),
            MAX_TITLE_CHARS
        );
    }

    #[test]
    fn relative_and_unc_paths_are_rejected() {
        assert!(validate_dir("relative\\path").is_none());
        assert!(validate_dir(r"\\server\share").is_none());
        assert!(validate_dir("//server/share").is_none());
    }

    #[test]
    fn hostile_session_is_neutralised() {
        let raw = SavedSession {
            version: 1,
            font_size: f32::NAN,
            ssh_profiles: vec![],
            tabs: (0..100)
                .map(|i| SavedTab {
                    title: "bad\u{7}title".to_string(),
                    theme: "definitely-not-a-theme".to_string(),
                    shell: "evil.exe".to_string(),
                    cwd: if i % 2 == 0 {
                        "relative".to_string()
                    } else {
                        r"\\server\share".to_string()
                    },
                    ssh_host: String::new(),
                    ssh_user: String::new(),
                    ssh_port: 0,
                    ssh_args: String::new(),
                    history: Vec::new(),
                })
                .collect(),
        };

        let clean = sanitise(raw);

        assert_eq!(clean.tabs.len(), MAX_TABS);
        assert_eq!(clean.font_size, DEFAULT_FONT_SIZE);
        let home = home_dir().to_string_lossy().into_owned();
        for tab in &clean.tabs {
            assert_eq!(tab.theme, themes::THEMES[themes::DEFAULT_THEME].name);
            assert_eq!(tab.shell, "cmd");
            assert_eq!(tab.cwd, home);
            assert!(!tab.title.contains('\u{7}'));
        }
    }

    #[test]
    fn wrong_version_discards_everything() {
        let raw = SavedSession {
            version: 999,
            font_size: 20.0,
            ssh_profiles: vec![],
            tabs: vec![SavedTab {
                title: "x".into(),
                theme: "Default Dark".into(),
                shell: "cmd".into(),
                cwd: home_dir().to_string_lossy().into_owned(),
                ssh_host: String::new(),
                ssh_user: String::new(),
                ssh_port: 0,
                ssh_args: String::new(),
                history: Vec::new(),
            }],
        };
        let clean = sanitise(raw);
        assert!(clean.tabs.is_empty());
        assert_eq!(clean.font_size, DEFAULT_FONT_SIZE);
    }
}

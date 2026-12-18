//! Claude Code accounts: the default `~/.claude` login plus any extra config dirs
//! (`CLAUDE_CONFIG_DIR`) the user has added, each with its own Keychain entry.

use std::path::{Path, PathBuf};

use crate::keychain;

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

/// Normalise a picked config dir to the form Claude Code hashes: an absolute path with
/// no trailing slash. Returns `None` for an empty path.
pub fn normalize_dir(dir: &str) -> Option<String> {
    let trimmed = dir.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// True when `dir` is the default config dir, which Claude Code stores under the
/// un-suffixed Keychain entry rather than a hashed one.
pub fn is_default_dir(dir: &str) -> bool {
    Path::new(dir) == home_dir().join(".claude")
}

/// Extra config dirs persist as one newline-separated string.
pub fn parse_dirs(saved: &str) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    for d in saved.lines().filter_map(normalize_dir) {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

pub fn join_dirs(dirs: &[String]) -> String {
    dirs.join("\n")
}

/// `~`-abbreviated path for display.
pub fn display_path(dir: &str) -> String {
    let home = home_dir();
    match Path::new(dir).strip_prefix(&home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => dir.to_string(),
    }
}

/// The account email Claude Code recorded for a config dir, from its `.claude.json`.
/// The default dir keeps that file in the home directory rather than inside `~/.claude`.
fn account_email(config_dir: Option<&str>) -> Option<String> {
    let path = match config_dir {
        Some(dir) => Path::new(dir).join(".claude.json"),
        None => home_dir().join(".claude.json"),
    };
    let raw = std::fs::read_to_string(path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    email_from_config(&json)
}

fn email_from_config(json: &serde_json::Value) -> Option<String> {
    json.get("oauthAccount")?
        .get("emailAddress")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Identity of one account: where its config lives and how to find its login.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountId {
    /// `None` for the default `~/.claude` dir.
    pub config_dir: Option<String>,
    pub service: String,
    /// Short name for menus, logs and notifications: the account email when known.
    pub label: String,
}

impl AccountId {
    pub fn new(config_dir: Option<String>) -> Self {
        let service = keychain::service_name(config_dir.as_deref());
        let mut id = Self {
            config_dir,
            service,
            label: String::new(),
        };
        id.refresh_label();
        id
    }

    /// Re-read the account email, e.g. after a `claude login` into a folder that was
    /// added before it had a login. Falls back to the folder path.
    pub fn refresh_label(&mut self) {
        self.label =
            account_email(self.config_dir.as_deref()).unwrap_or_else(|| match &self.config_dir {
                Some(dir) => display_path(dir),
                None => "Default".to_string(),
            });
    }

    /// Where the config lives, for the Accounts submenu.
    pub fn location(&self) -> String {
        match &self.config_dir {
            // `~/.claude` added as its own folder is a separate login from the default
            // one, so say how it differs rather than show the same path twice.
            Some(dir) if is_default_dir(dir) => {
                format!("{}, via CLAUDE_CONFIG_DIR", display_path(dir))
            }
            Some(dir) => display_path(dir),
            None => "~/.claude".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_normalize_dir_strips_trailing_slash_and_whitespace() {
        assert_eq!(normalize_dir(" /a/b/ \n").as_deref(), Some("/a/b"));
        assert_eq!(normalize_dir("/a/b").as_deref(), Some("/a/b"));
        assert_eq!(normalize_dir("  "), None);
        assert_eq!(normalize_dir("/"), None);
    }

    #[test]
    fn test_parse_dirs_skips_blanks_and_duplicates() {
        assert_eq!(parse_dirs("/a\n\n/b/\n/a\n"), vec!["/a", "/b"]);
        assert!(parse_dirs("").is_empty());
    }

    #[test]
    fn test_join_then_parse_round_trips() {
        let dirs = vec!["/x/.claude-a".to_string(), "/y/.claude-b".to_string()];
        assert_eq!(parse_dirs(&join_dirs(&dirs)), dirs);
    }

    #[test]
    fn test_is_default_dir() {
        let home = home_dir();
        assert!(is_default_dir(&home.join(".claude").display().to_string()));
        assert!(!is_default_dir(
            &home.join(".claude-work").display().to_string()
        ));
    }

    #[test]
    fn test_display_path_abbreviates_home() {
        let home = home_dir();
        let dir = home.join("work/.claude").display().to_string();
        assert_eq!(display_path(&dir), "~/work/.claude");
        assert_eq!(display_path("/opt/claude"), "/opt/claude");
    }

    #[test]
    fn test_email_from_config() {
        let cfg = json!({ "oauthAccount": { "emailAddress": "me@example.com" } });
        assert_eq!(email_from_config(&cfg).as_deref(), Some("me@example.com"));
        assert_eq!(email_from_config(&json!({})), None);
        assert_eq!(
            email_from_config(&json!({ "oauthAccount": { "emailAddress": "" } })),
            None
        );
    }

    #[test]
    fn test_account_id_uses_hashed_service_for_extra_dir() {
        let a = AccountId::new(Some("/nonexistent/.claude-x".into()));
        assert!(a.service.starts_with("Claude Code-credentials-"));
        assert_eq!(a.label, "/nonexistent/.claude-x");
        let d = AccountId::new(None);
        assert_eq!(d.service, "Claude Code-credentials");
    }

    #[test]
    fn test_refresh_label_picks_up_email_written_after_creation() {
        let dir = std::env::temp_dir().join(format!("claude-meter-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join(".claude.json");
        let _ = std::fs::remove_file(&cfg);
        let dir_str = dir.display().to_string();

        let mut a = AccountId::new(Some(dir_str.clone()));
        assert_eq!(a.label, display_path(&dir_str));

        std::fs::write(
            &cfg,
            r#"{"oauthAccount":{"emailAddress":"late@example.com"}}"#,
        )
        .unwrap();
        a.refresh_label();
        assert_eq!(a.label, "late@example.com");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_location_tells_explicit_default_dir_apart_from_default_login() {
        let default_dir = home_dir().join(".claude").display().to_string();
        let explicit = AccountId::new(Some(default_dir));
        assert_eq!(explicit.location(), "~/.claude, via CLAUDE_CONFIG_DIR");
        assert_eq!(AccountId::new(None).location(), "~/.claude");
    }
}

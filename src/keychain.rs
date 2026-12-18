use sha2::{Digest, Sha256};

/// Keychain service Claude Code uses for the default config dir (`~/.claude`).
const DEFAULT_SERVICE: &str = "Claude Code-credentials";

/// Keychain service name for a Claude Code config dir. The default dir uses the bare
/// name; a `CLAUDE_CONFIG_DIR` gets a suffix of the first 8 hex chars of the SHA-256 of
/// the path exactly as given, so each config dir holds its own login.
pub fn service_name(config_dir: Option<&str>) -> String {
    match config_dir {
        None => DEFAULT_SERVICE.to_string(),
        Some(dir) => {
            let digest = Sha256::digest(dir.as_bytes());
            let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
            format!("{DEFAULT_SERVICE}-{hex}")
        }
    }
}

/// Read Claude Code OAuth credentials from macOS Keychain via the `security` CLI.
///
/// Using the CLI instead of Security.framework's SecItemCopyMatching avoids
/// the per-app Keychain Access authorization prompt.
pub fn read_credentials(service: &str) -> Option<serde_json::Value> {
    let output = std::process::Command::new("security")
        .args(["find-generic-password", "-s", service, "-w"])
        .output()
        .ok()?;

    if !output.status.success() {
        eprintln!(
            "Keychain read for {service} failed (exit {})",
            output.status.code().unwrap_or(-1)
        );
        return None;
    }

    let raw = String::from_utf8(output.stdout).ok()?;
    let raw = raw.trim();

    let mut data: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Keychain JSON parse error: {e}");
            return None;
        }
    };

    if data.get("claudeAiOauth").is_some() {
        data = data["claudeAiOauth"].take();
    }

    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_service_name_default() {
        assert_eq!(service_name(None), "Claude Code-credentials");
    }

    #[test]
    fn test_service_name_custom_dir_matches_claude_code_hash() {
        // Expected value from `printf '%s' <dir> | shasum -a 256 | cut -c1-8`.
        assert_eq!(
            service_name(Some("/Users/someone/.claude-work")),
            "Claude Code-credentials-18cc900a"
        );
    }
}

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub const DEFAULT_REFRESH_SECONDS: u64 = 300;
const MIN_REFRESH_SECONDS: u64 = 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountConfig {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub key_file: PathBuf,
    pub key_name: String,
    pub management_key_file: Option<PathBuf>,
    pub enabled: bool,
    pub refresh_seconds: u64,
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    providers: Vec<AccountFile>,
}

#[derive(Debug, Deserialize)]
struct AccountFile {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    kind: String,
    #[serde(default)]
    key_file: String,
    #[serde(default)]
    management_key_file: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_refresh_seconds")]
    refresh_seconds: u64,
}

fn default_enabled() -> bool {
    true
}

fn default_refresh_seconds() -> u64 {
    DEFAULT_REFRESH_SECONDS
}

pub fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("agent-dbus/providers.toml")
}

pub fn load(path: &Path) -> Result<Vec<AccountConfig>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    parse(&text, path.parent().unwrap_or_else(|| Path::new(".")))
}

pub fn parse(text: &str, base_dir: &Path) -> Result<Vec<AccountConfig>, String> {
    let file: ConfigFile =
        toml::from_str(text).map_err(|error| format!("invalid TOML: {error}"))?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut ids = HashSet::new();
    let mut accounts = Vec::with_capacity(file.providers.len());

    for (index, account) in file.providers.into_iter().enumerate() {
        let key_name = account
            .key_file
            .trim()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let id = if !key_name.is_empty() {
            key_name.clone()
        } else if account.id.trim().is_empty() {
            key_name.clone()
        } else {
            account.id.trim().to_owned()
        };
        if id.is_empty() {
            return Err(format!("provider #{index} has an empty id"));
        }
        if !ids.insert(id.clone()) {
            return Err(format!("duplicate provider id {id:?}"));
        }
        let kind = account.kind.trim().to_owned();
        if kind != "openrouter" {
            return Err(format!("provider {id:?} has unsupported kind {kind:?}"));
        }
        let key_file = account.key_file.trim();
        if account.enabled && key_file.is_empty() {
            return Err(format!("provider {id:?} is enabled without key_file"));
        }
        let key_file = if key_file.is_empty() {
            PathBuf::new()
        } else {
            resolve_key_file(key_file, base_dir, home.as_deref())
        };
        let name = if account.name.trim().is_empty() {
            id.clone()
        } else {
            account.name.trim().to_owned()
        };
        let management_key_file = account.management_key_file.trim();
        let management_key_file = if management_key_file.is_empty() {
            None
        } else {
            Some(resolve_key_file(
                management_key_file,
                base_dir,
                home.as_deref(),
            ))
        };
        accounts.push(AccountConfig {
            id,
            name,
            kind,
            key_file,
            key_name,
            management_key_file,
            enabled: account.enabled,
            refresh_seconds: account.refresh_seconds.max(MIN_REFRESH_SECONDS),
        });
    }

    Ok(accounts)
}

/// Finds the configured key filename for a ProviderId without reading the key.
pub fn key_name_for_provider(id: &str) -> Option<String> {
    load(&config_path()).ok()?.into_iter().find_map(|account| {
        (account.id == id || account.key_name == id).then_some(account.key_name)
    })
}

fn resolve_key_file(value: &str, base_dir: &Path, home: Option<&Path>) -> PathBuf {
    let path = if let Some(rest) = value.strip_prefix("~/") {
        home.map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(value))
    } else {
        PathBuf::from(value)
    };
    if path.is_absolute() {
        path
    } else {
        base_dir.join(path)
    }
}

pub fn read_key(path: &Path) -> Result<String, String> {
    let text =
        std::fs::read_to_string(path).map_err(|_| "cannot read configured key file".to_owned())?;
    let key = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "configured key file is empty".to_owned())?;
    let key = key
        .strip_prefix("Bearer ")
        .or_else(|| key.strip_prefix("bearer "))
        .unwrap_or(key)
        .trim();
    if key.is_empty() {
        return Err("configured key file contains an empty key".to_owned());
    }
    Ok(key.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_one(text: &str) -> Result<AccountConfig, String> {
        parse(text, Path::new("/cfg")).map(|mut accounts| accounts.remove(0))
    }

    #[test]
    fn parses_defaults_and_resolves_relative_keys() {
        let account = parse_one(
            r#"
[[providers]]
id = "personal"
kind = "openrouter"
key_file = "keys/personal"
"#,
        )
        .unwrap();
        assert_eq!(account.id, "personal");
        assert_eq!(account.name, "personal");
        assert_eq!(account.key_file, PathBuf::from("/cfg/keys/personal"));
        assert!(account.enabled);
        assert_eq!(account.refresh_seconds, DEFAULT_REFRESH_SECONDS);
    }

    #[test]
    fn key_filename_is_the_provider_id() {
        let account = parse_one(
            r#"
[[providers]]
id = "ignored-alias"
kind = "openrouter"
key_file = "keys/openrouter-work"
"#,
        )
        .unwrap();
        assert_eq!(account.id, "openrouter-work");
        assert_eq!(account.key_name, "openrouter-work");
    }

    #[test]
    fn rejects_duplicate_ids_and_unsupported_kinds() {
        let duplicate = r#"
[[providers]]
id = "a"
kind = "openrouter"
key_file = "same"
[[providers]]
id = "a"
kind = "openrouter"
key_file = "same"
"#;
        assert!(parse(duplicate, Path::new("/cfg")).is_err());
        assert!(
            parse_one(
                r#"
[[providers]]
id = "a"
kind = "anthropic"
key_file = "a"
"#
            )
            .is_err()
        );
    }

    #[test]
    fn disabled_provider_may_omit_key_file() {
        let account = parse_one(
            r#"
[[providers]]
id = "off"
kind = "openrouter"
enabled = false
"#,
        )
        .unwrap();
        assert!(!account.enabled);
        assert!(account.key_file.as_os_str().is_empty());
    }

    #[test]
    fn read_key_uses_first_non_empty_line_and_trims_bearer() {
        let path = std::env::temp_dir().join(format!(
            "agent-dbus-key-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "\n  \nBearer sk-test\nsk-ignored\n").unwrap();
        assert_eq!(read_key(&path).unwrap(), "sk-test");
        std::fs::remove_file(path).unwrap();
    }
}

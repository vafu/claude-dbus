use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::artifacts::codex_homes;
use crate::provider_usage::key_name_for_provider;

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    model_providers: std::collections::HashMap<String, ModelProvider>,
}

#[derive(Deserialize, Default)]
struct ModelProvider {
    #[serde(default)]
    name: String,
    #[serde(default)]
    auth: Auth,
}

#[derive(Deserialize, Default)]
struct Auth {
    #[serde(default)]
    args: Vec<String>,
}

/// Maps Codex's provider kind to the configured key filename for this
/// session's Codex home. Codex reports only the generic `openrouter` kind, so
/// the rollout location disambiguates which configured account is in use.
pub(crate) fn provider_id_for_session(provider: &str) -> Option<String> {
    if provider == "openrouter" {
        return None;
    }
    resolve_provider_id(provider, &codex_homes(), key_name_for_provider)
}

pub(crate) fn provider_id_for_hook(
    provider: &str,
    codex_home: Option<&str>,
    _session_id: &str,
) -> Option<String> {
    if let Some(home) = codex_home.filter(|home| !home.trim().is_empty()) {
        if let Some(id) =
            resolve_provider_id(provider, &[PathBuf::from(home)], key_name_for_provider)
        {
            return Some(id);
        }
    }
    if provider == "openrouter"
        && let Some(home) = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex"))
        && let Some(id) = resolve_provider_id(provider, &[home], key_name_for_provider)
    {
        return Some(id);
    }
    provider_id_for_session(provider)
}

fn resolve_provider_id(
    provider: &str,
    homes: &[PathBuf],
    configured: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if provider.starts_with("openrouter-") {
        return configured(provider);
    }
    let mut matches: Vec<String> = homes
        .iter()
        .filter_map(|home| {
            let config = std::fs::read_to_string(home.join("config.toml")).ok()?;
            let config: ConfigFile = toml::from_str(&config).ok()?;
            let key = config.model_providers.get(provider)?;
            if key.name != "openrouter" && provider != "openrouter" {
                return None;
            }
            key.auth
                .args
                .iter()
                .filter_map(|arg| key_filename(arg))
                .find(|name| configured(name).is_some())
        })
        .collect();
    matches.sort();
    matches.dedup();
    (matches.len() == 1).then(|| matches.remove(0))
}

fn key_filename(arg: &str) -> Option<String> {
    let path = arg
        .split_whitespace()
        .map(|token| token.trim_matches(|c| c == '"' || c == '\''))
        .find(|token| token.contains("/.secrets/") || token.contains("openrouter-"))?;
    let name = Path::new(path).file_name()?.to_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agent-dbus-codex-provider-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extracts_key_filename_from_auth_commands() {
        assert_eq!(
            key_filename(r#"cat "$HOME/.secrets/openrouter-personal""#),
            Some("openrouter-personal".to_owned())
        );
        assert_eq!(
            key_filename("cat $HOME/.secrets/openrouter-work"),
            Some("openrouter-work".to_owned())
        );
        assert_eq!(key_filename("echo $OPENROUTER_API_KEY"), None);
    }

    #[test]
    fn finds_the_home_whose_auth_command_names_the_account() {
        let dir = home("resolve");
        std::fs::write(
            dir.join("config.toml"),
            r#"
model_provider = "openrouter"
[model_providers.openrouter]
name = "openrouter"
[model_providers.openrouter.auth]
command = "sh"
args = ["-c", "cat \"$HOME/.secrets/openrouter-personal\""]
"#,
        )
        .unwrap();
        let configured = |name: &str| (name == "openrouter-personal").then(|| name.to_owned());
        assert_eq!(
            resolve_provider_id("openrouter", std::slice::from_ref(&dir), configured),
            Some("openrouter-personal".to_owned())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn already_distinct_provider_ids_are_kept_when_configured() {
        let configured = |name: &str| (name == "openrouter-work").then(|| name.to_owned());
        assert_eq!(
            resolve_provider_id("openrouter-work", &[], configured),
            Some("openrouter-work".to_owned())
        );
        assert_eq!(
            resolve_provider_id("openrouter-other", &[], configured),
            None
        );
    }

    #[test]
    fn unconfigured_or_ambiguous_homes_do_not_guess() {
        let configured = |name: &str| (name == "openrouter-work").then(|| name.to_owned());
        let first = home("first");
        let second = home("second");
        for dir in [&first, &second] {
            std::fs::write(
                dir.join("config.toml"),
                r#"
[model_providers.openrouter]
name = "openrouter"
[model_providers.openrouter.auth]
args = ["-c", "cat \"$HOME/.secrets/openrouter-work\""]
"#,
            )
            .unwrap();
        }
        assert_eq!(
            resolve_provider_id("openrouter", &[first.clone(), second.clone()], configured),
            Some("openrouter-work".to_owned())
        );
        std::fs::remove_dir_all(first).unwrap();
        std::fs::remove_dir_all(second).unwrap();
    }

    #[test]
    fn hook_home_selects_the_matching_account() {
        let dir = home("hook");
        std::fs::write(
            dir.join("config.toml"),
            r#"
[model_providers.openrouter]
name = "openrouter"
[model_providers.openrouter.auth]
args = ["-c", "cat \"$HOME/.secrets/openrouter-personal\""]
"#,
        )
        .unwrap();
        let configured = |name: &str| (name == "openrouter-personal").then(|| name.to_owned());
        assert_eq!(
            resolve_provider_id("openrouter", std::slice::from_ref(&dir), configured),
            Some("openrouter-personal".to_owned())
        );
        assert_eq!(resolve_provider_id("openrouter", &[], configured), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_hook_home_can_use_default_codex_profile() {
        let home = home("default");
        std::fs::write(
            home.join("config.toml"),
            r#"
[model_providers.openrouter]
name = "openrouter"
[model_providers.openrouter.auth]
args = ["-c", "cat \"$HOME/.secrets/openrouter-work\""]
"#,
        )
        .unwrap();
        let configured = |name: &str| (name == "openrouter-work").then(|| name.to_owned());
        assert_eq!(
            resolve_provider_id("openrouter", std::slice::from_ref(&home), configured),
            Some("openrouter-work".to_owned())
        );
        std::fs::remove_dir_all(home).unwrap();
    }
}

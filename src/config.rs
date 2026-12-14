use crate::error::{Error, Result};
use serde::Deserialize;
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub max_download_jobs: Option<usize>,
    pub max_parallel_parts_per_job: Option<usize>,
    pub huggingface_token: Option<String>,
    pub civitai_api_key: Option<String>,
}

pub fn default_path() -> Option<PathBuf> {
    non_empty_env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty_env("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|dir| config_path(&dir))
}

fn config_path(dir: &Path) -> PathBuf {
    let current = dir.join("wdl.toml");
    let legacy = dir.join("hfd.toml");
    if matches!(current.try_exists(), Ok(false)) && legacy.exists() {
        legacy
    } else {
        current
    }
}

pub fn resolve_token(cli_or_env_token: Option<&str>, config: &Config) -> Option<String> {
    resolve_token_with(
        cli_or_env_token,
        config.huggingface_token.as_deref(),
        |key| env::var_os(key),
    )
}

pub fn civitai_key(cli: Option<&str>, config: &Config) -> Option<String> {
    cli.and_then(clean_token)
        .or_else(|| {
            env::var("CIVITAI_API_KEY")
                .ok()
                .as_deref()
                .and_then(clean_token)
        })
        .or_else(|| {
            env::var("CIVITAI_TOKEN")
                .ok()
                .as_deref()
                .and_then(clean_token)
        })
        .or_else(|| config.civitai_api_key.as_deref().and_then(clean_token))
}

fn non_empty_env(key: &str) -> Option<OsString> {
    env::var_os(key).filter(|value| !value.is_empty())
}

fn clean_token(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|&c| c != '\r' && c != '\n').collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn expand_tilde(path: PathBuf, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path;
    };
    let Some(text) = path.to_str() else {
        return path;
    };
    if text == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        return home.join(rest);
    }
    path
}

fn hf_token_path_with<F>(get_env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    let non_empty = |key: &str| get_env(key).filter(|value| !value.is_empty());
    let home = non_empty("HOME")
        .or_else(|| non_empty("USERPROFILE"))
        .map(PathBuf::from);

    if let Some(explicit) = non_empty("HF_TOKEN_PATH") {
        return Some(expand_tilde(PathBuf::from(explicit), home.as_deref()));
    }

    let hf_home = if let Some(dir) = non_empty("HF_HOME") {
        Some(expand_tilde(PathBuf::from(dir), home.as_deref()))
    } else if let Some(cache) = non_empty("XDG_CACHE_HOME") {
        Some(expand_tilde(PathBuf::from(cache), home.as_deref()).join("huggingface"))
    } else {
        home.map(|dir| dir.join(".cache").join("huggingface"))
    };

    hf_home.map(|dir| dir.join("token"))
}

fn resolve_token_with<F>(
    cli_or_env_token: Option<&str>,
    config_token: Option<&str>,
    get_env: F,
) -> Option<String>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(token) = cli_or_env_token.and_then(clean_token) {
        return Some(token);
    }
    if let Some(token) = get_env("HUGGING_FACE_HUB_TOKEN")
        .and_then(|value| value.into_string().ok())
        .and_then(|value| clean_token(&value))
    {
        return Some(token);
    }
    if let Some(token) = config_token.and_then(clean_token) {
        return Some(token);
    }
    let path = hf_token_path_with(get_env)?;
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| clean_token(&text))
}

pub fn load(explicit: Option<&PathBuf>) -> Result<Config> {
    let path = explicit.cloned().or_else(default_path);
    let Some(path) = path else {
        return Ok(Config::default());
    };
    match std::fs::read_to_string(&path) {
        // TOML diagnostics can echo the line containing a credential.
        Ok(text) => toml::from_str(&text).map_err(|source| Error::ConfigToml {
            path: path.display().to_string(),
            line: source.span().map_or(1, |span| {
                text.as_bytes()[..span.start]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1
            }),
        }),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            Ok(Config::default())
        }
        Err(source) => Err(Error::ConfigIo {
            path: path.display().to_string(),
            source,
        }),
    }
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if self.max_download_jobs == Some(0) || self.max_parallel_parts_per_job == Some(0) {
            return Err(Error::InvalidConfig("job counts must be positive".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!("wdl-test-{label}-{}-{id}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fake_env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        let map: HashMap<&str, &str> = vars.iter().copied().collect();
        move |key| map.get(key).map(|value| OsString::from(*value))
    }

    #[test]
    fn prefers_wdl_config_and_preserves_legacy_settings() {
        let dir = TempDir::new("config");
        let legacy = dir.0.join("hfd.toml");
        let current = dir.0.join("wdl.toml");
        assert_eq!(config_path(&dir.0), current);
        fs::write(&legacy, "max_download_jobs=2").unwrap();
        assert_eq!(config_path(&dir.0), legacy);
        assert!(load(Some(&current)).is_err());
        fs::write(&current, "max_download_jobs=3").unwrap();
        assert_eq!(config_path(&dir.0), current);
    }

    #[test]
    fn malformed_config_does_not_echo_values() {
        let dir = TempDir::new("malformed");
        let path = dir.0.join("wdl.toml");
        fs::write(&path, "max_download_jobs=1\ncivitai_api_key='placeholder").unwrap();
        let error = load(Some(&path)).unwrap_err().to_string();
        assert!(error.contains("line 2"));
        assert!(!error.contains("placeholder"));
    }

    #[test]
    fn parses_values() {
        let c: Config = toml::from_str(
            "max_download_jobs = 3\nmax_parallel_parts_per_job = 2\nhuggingface_token = 'x'",
        )
        .unwrap();
        assert_eq!(c.max_download_jobs, Some(3));
        assert_eq!(c.max_parallel_parts_per_job, Some(2));
        assert_eq!(c.huggingface_token.as_deref(), Some("x"));
    }

    #[test]
    fn hf_token_path_follows_official_precedence() {
        assert_eq!(
            hf_token_path_with(fake_env(&[("HOME", "/home/alice")])),
            Some(PathBuf::from("/home/alice/.cache/huggingface/token"))
        );
        assert_eq!(
            hf_token_path_with(fake_env(&[
                ("HOME", "/home/alice"),
                ("XDG_CACHE_HOME", "/tmp/xdg-cache"),
            ])),
            Some(PathBuf::from("/tmp/xdg-cache/huggingface/token"))
        );
        assert_eq!(
            hf_token_path_with(fake_env(&[
                ("HOME", "/home/alice"),
                ("XDG_CACHE_HOME", "/tmp/xdg-cache"),
                ("HF_HOME", "~/custom-hf"),
            ])),
            Some(PathBuf::from("/home/alice/custom-hf/token"))
        );
        assert_eq!(
            hf_token_path_with(fake_env(&[
                ("HOME", "/home/alice"),
                ("HF_HOME", "/tmp/hf-home"),
                ("HF_TOKEN_PATH", "~/secrets/hf-token"),
            ])),
            Some(PathBuf::from("/home/alice/secrets/hf-token"))
        );
    }

    #[test]
    fn resolves_token_with_precedence_and_trimming() {
        let tmp = TempDir::new("token");
        let hf_cache = tmp.0.join(".cache").join("huggingface");
        fs::create_dir_all(&hf_cache).unwrap();
        fs::write(hf_cache.join("token"), "  file_placeholder_val\r\n").unwrap();

        let home = tmp.0.to_str().unwrap();

        // Falls back to official HF token file and strips whitespace/newlines.
        assert_eq!(
            resolve_token_with(None, None, fake_env(&[("HOME", home)])).as_deref(),
            Some("file_placeholder_val")
        );

        // Empty CLI/env value does not block fallback to official HF token file.
        assert_eq!(
            resolve_token_with(Some(" \n "), None, fake_env(&[("HOME", home)])).as_deref(),
            Some("file_placeholder_val")
        );

        // wdl.toml overrides the official HF token file.
        assert_eq!(
            resolve_token_with(
                None,
                Some("toml_placeholder_val\n"),
                fake_env(&[("HOME", home)])
            )
            .as_deref(),
            Some("toml_placeholder_val")
        );

        // Legacy HUGGING_FACE_HUB_TOKEN env var overrides wdl.toml and token file.
        assert_eq!(
            resolve_token_with(
                None,
                Some("toml_placeholder_val"),
                fake_env(&[
                    ("HOME", home),
                    ("HUGGING_FACE_HUB_TOKEN", "legacy_env_placeholder"),
                ]),
            )
            .as_deref(),
            Some("legacy_env_placeholder")
        );

        // Explicit --token / HF_TOKEN wins over everything.
        assert_eq!(
            resolve_token_with(
                Some("cli_placeholder_val"),
                Some("toml_placeholder_val"),
                fake_env(&[
                    ("HOME", home),
                    ("HUGGING_FACE_HUB_TOKEN", "legacy_env_placeholder"),
                ]),
            )
            .as_deref(),
            Some("cli_placeholder_val")
        );
    }
}

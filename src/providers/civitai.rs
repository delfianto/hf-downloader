//! Civitai reference parsing, model versions and published file variants.
use super::{Discovery, Provider};
use crate::{
    cli::{Cli, Repo},
    config::{self, Config},
    error::{Error, Result},
    http::Http,
    plan::{Download, RemoteFile, safe_path},
};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use std::time::Duration;

const PRIMARY: &str = "https://civitai.red";
const FALLBACK: &str = "https://civitai.com";
const INVALID: Error = Error::Civitai(
    "expected a positive model ID or a civitai.red/civitai.com model, version or download URL",
);

#[derive(Debug, PartialEq)]
pub(super) enum Reference {
    Model(u64),
    Version(u64, Option<Url>),
}

fn id(value: &str) -> Result<u64> {
    value.parse().ok().filter(|v| *v > 0).ok_or(INVALID)
}

fn official(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("civitai.red" | "civitai.com" | "www.civitai.red" | "www.civitai.com")
    ) && matches!(url.scheme(), "http" | "https")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

pub(super) fn parse(raw: &str) -> Result<Option<Reference>> {
    let raw = raw.trim();
    let prefixed = raw
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("civitai:"));
    let value = if prefixed { &raw[8..] } else { raw };
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Some(Reference::Model(id(value)?)));
    }
    if !prefixed && !value.contains("://") {
        return Ok(None);
    }
    let url = Url::parse(value).map_err(|_| INVALID)?;
    if !official(&url) {
        return if prefixed { Err(INVALID) } else { Ok(None) };
    }
    if has_token(&url) {
        return Err(INVALID);
    }
    let parts: Vec<_> = url.path().trim_matches('/').split('/').collect();
    Ok(Some(match parts.as_slice() {
        ["models", model, ..] | ["api", "v1", "models", model] => {
            let mid = id(model)?;
            match url.query_pairs().find(|(k, _)| k == "modelVersionId") {
                Some((_, v)) => Reference::Version(id(&v)?, None),
                None => Reference::Model(mid),
            }
        }
        ["api", "v1", "model-versions", version] => Reference::Version(id(version)?, None),
        ["api", "download", "models", version] => Reference::Version(id(version)?, Some(url)),
        _ => return Err(INVALID),
    }))
}

fn has_token(url: &Url) -> bool {
    url.query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("token"))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Metadata {
    Model {
        #[serde(rename = "modelVersions")]
        versions: Vec<Version>,
    },
    Version(Version),
}

#[derive(Deserialize)]
struct Version {
    id: u64,
    files: Vec<File>,
    #[serde(rename = "downloadUrl")]
    url: Option<String>,
}

#[derive(Deserialize)]
struct File {
    name: String,
    primary: Option<bool>,
    #[serde(rename = "sizeKB")]
    size_kb: Option<f64>,
    #[serde(rename = "downloadUrl")]
    url: Option<String>,
    hashes: Option<Hashes>,
}

#[derive(Deserialize)]
struct Hashes {
    #[serde(rename = "SHA256")]
    sha256: Option<String>,
}

async fn metadata(base: &Url, path: &str, key: Option<String>) -> Result<(Http, Metadata)> {
    let http = Http::connect(base.as_str(), key, Provider::Civitai)?;
    let url = base.join(path).map_err(|_| INVALID)?;
    for attempt in 0..=2 {
        let response = http
            .get(url.clone())
            .timeout(Duration::from_secs(25))
            .send()
            .await;
        match response {
            Ok(r) if r.status().is_success() => return Ok((http, r.json().await?)),
            Ok(r) => {
                let status = r.status();
                if attempt == 2
                    || !(status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS)
                {
                    return Err(http.status_error(status, path));
                }
            }
            Err(e) if attempt == 2 => return Err(e.into()),
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
    }
    unreachable!()
}

pub(super) fn status_error(status: StatusCode) -> Error {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            Error::Civitai("access denied (401/403), check CIVITAI_API_KEY and model access")
        }
        StatusCode::NOT_FOUND => Error::Civitai("model, version or file not found"),
        StatusCode::TOO_MANY_REQUESTS => Error::RateLimited,
        _ => Error::Http {
            status,
            message: "Civitai request failed".into(),
        },
    }
}

pub(super) fn check_download(response: &reqwest::Response) -> Result<()> {
    if response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/html") || t.starts_with("application/json"))
    {
        return Err(Error::Civitai(
            "expected a model file, check CIVITAI_API_KEY and model access",
        ));
    }
    Ok(())
}

pub(super) async fn discover(
    reference: Reference,
    cli: &Cli,
    config: &Config,
    can_prompt: bool,
) -> Result<Discovery> {
    if cli.revision != "main" {
        return Err(Error::Civitai(
            "use a modelVersionId URL to select a version",
        ));
    }
    let key = config::civitai_key(cli.civitai_api_key.as_deref(), config);
    let variants = cli.all || !cli.include.is_empty() || (can_prompt && cli.interactive);
    let endpoint = cli.endpoint.clone();
    let (path, direct) = match &reference {
        Reference::Model(mid) => (format!("/api/v1/models/{mid}"), None),
        Reference::Version(vid, direct) => {
            (format!("/api/v1/model-versions/{vid}"), direct.as_ref())
        }
    };
    let custom = endpoint.or_else(|| std::env::var("CIVITAI_BASE_URL").ok());
    let mut base = Url::parse(custom.as_deref().unwrap_or(PRIMARY))
        .map_err(|_| Error::InvalidConfig("invalid Civitai endpoint".into()))?;
    if !matches!(base.scheme(), "http" | "https")
        || base.query().is_some()
        || base.fragment().is_some()
        || !matches!(base.path().trim_end_matches('/'), "" | "/api/v1")
    {
        return Err(Error::InvalidConfig(
            "expected a Civitai HTTP(S) origin".into(),
        ));
    }
    let (http, data) = match metadata(&base, &path, key.clone()).await {
        Err(Error::HttpClient(ref e))
            if custom.is_none() && (e.is_connect() || e.is_timeout() || e.is_request()) =>
        {
            base = Url::parse(FALLBACK).unwrap();
            metadata(&base, &path, key).await?
        }
        Err(Error::Http { status, .. }) if custom.is_none() && status.is_server_error() => {
            base = Url::parse(FALLBACK).unwrap();
            metadata(&base, &path, key).await?
        }
        result => result?,
    };
    let version = match data {
        Metadata::Model { versions } => versions
            .into_iter()
            .next()
            .ok_or(Error::Civitai("model has no versions"))?,
        Metadata::Version(v) => v,
    };
    if let Reference::Version(requested, _) = &reference
        && version.id != *requested
    {
        return Err(Error::Civitai("unexpected version ID in API response"));
    }
    let repo = Repo {
        owner: "civitai".into(),
        name: version.id.to_string(),
    };
    let files = version.files_for(&base, direct, variants)?;
    Ok(Discovery { http, repo, files })
}

impl Version {
    fn files_for(
        self,
        base: &Url,
        direct: Option<&Url>,
        variants: bool,
    ) -> Result<Vec<RemoteFile>> {
        if self.files.is_empty() {
            return Err(Error::Civitai("version has no files"));
        }
        let primary = self
            .files
            .iter()
            .position(|f| f.primary == Some(true))
            .unwrap_or(0);
        let path = format!("/api/download/models/{}", self.id);
        let mut files = Vec::new();
        for (i, file) in self.files.into_iter().enumerate() {
            if i != primary && !variants && direct.and_then(Url::query).is_none() {
                continue;
            }
            if !safe_path(&file.name) || file.name.contains('/') || file.name.ends_with(".part") {
                return Err(Error::UnsafePath(file.name));
            }
            let raw = match file.url.as_deref() {
                Some(url) => url,
                None if i == primary => self.url.as_deref().unwrap_or(&path),
                None => continue,
            };
            let published = base.join(raw).map_err(|_| INVALID)?;
            if (!official(&published) && published.origin() != base.origin())
                || published.path().trim_end_matches('/') != path
                || has_token(&published)
            {
                return Err(Error::Civitai("invalid published download URL"));
            }
            let mut url = base.join(&path).map_err(|_| INVALID)?;
            url.set_query(published.query());
            if let Some(request) = direct {
                if request.query().is_none() {
                    if i != primary {
                        continue;
                    }
                } else if !request
                    .query_pairs()
                    .all(|pair| published.query_pairs().any(|p| p == pair))
                {
                    continue;
                }
                // Retain the complete published variant selectors for partial queries.
                if request.query_pairs().count() == published.query_pairs().count() {
                    url.set_query(request.query());
                }
            }
            let sha256 = file.hashes.and_then(|h| h.sha256);
            if let Some(hash) = &sha256
                && (hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(Error::Civitai("invalid published SHA-256"));
            }
            files.push(RemoteFile {
                path: file.name,
                size: (file.size_kb.unwrap_or_default() * 1024.).round() as u64,
                selected_by_default: true,
                download: Download {
                    url,
                    sha256,
                    probe_size: true,
                },
            });
        }
        if direct.is_some() && files.len() != 1 {
            return Err(Error::Civitai(
                "download query must identify one published file",
            ));
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references() {
        assert_eq!(parse("org/model").unwrap(), None);
        assert_eq!(parse("https://example.org/models/123").unwrap(), None);
        for value in ["123", "civitai:123", "https://civitai.red/models/123/slug"] {
            assert_eq!(parse(value).unwrap(), Some(Reference::Model(123)));
        }
        for value in [
            "https://civitai.com/models/123?modelVersionId=45",
            "civitai:https://civitai.red/api/v1/model-versions/45",
        ] {
            assert_eq!(parse(value).unwrap(), Some(Reference::Version(45, None)));
        }
        for bad in [
            "0",
            "civitai:abc",
            "civitai:https://example.org/models/123",
            "https://civitai.com/models/123?modelVersionId=x",
            "https://civitai.com/api/download/models/1?token=",
        ] {
            assert!(parse(bad).is_err());
        }
    }

    fn version() -> Version {
        serde_json::from_str(r#"{"id":45,"files":[
            {"name":"alt.gguf","downloadUrl":"https://civitai.com/api/download/models/45?format=GGUF&type=Model"},
            {"name":"main.safetensors","primary":true,"sizeKB":1.5}
        ]}"#).unwrap()
    }

    #[test]
    fn selects_primary_or_specific_variant() {
        let base = Url::parse(PRIMARY).unwrap();
        let files = version().files_for(&base, None, false).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "main.safetensors");
        assert_eq!(files[0].size, 1536);
        assert_eq!(version().files_for(&base, None, true).unwrap().len(), 2);
        let Some(Reference::Version(45, direct)) =
            parse("https://civitai.com/api/download/models/45?type=Model&format=GGUF").unwrap()
        else {
            panic!()
        };
        let files = version().files_for(&base, direct.as_ref(), false).unwrap();
        assert_eq!(files[0].path, "alt.gguf");
        assert_eq!(
            files[0].download.url.as_str(),
            "https://civitai.red/api/download/models/45?type=Model&format=GGUF"
        );
    }

    #[test]
    fn rejects_untrusted_metadata() {
        let base = Url::parse(PRIMARY).unwrap();
        for name in ["../x", "folder/x", "..\\x", "/x", ""] {
            let mut v = version();
            v.files[1].name = name.into();
            assert!(v.files_for(&base, None, false).is_err());
        }
        let mut v = version();
        v.files[1].url = Some("https://example.org/api/download/models/45".into());
        assert!(v.files_for(&base, None, false).is_err());
    }
}

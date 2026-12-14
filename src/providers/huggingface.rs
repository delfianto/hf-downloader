//! Hugging Face tree discovery and resolve URLs.
use super::{Discovery, Provider};
use crate::{
    cli::{Cli, Repo},
    config::{self, Config},
    error::{Error, Result},
    http::Http,
    plan::{Download, RemoteFile, is_artifact},
};
use reqwest::{StatusCode, Url, header::LINK};
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize)]
struct TreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: Option<u64>,
}

fn api_url(endpoint: &Url, repo: &Repo, revision: &str) -> Result<Url> {
    let mut u = endpoint.join("api/models").map_err(|_| Error::Http {
        status: StatusCode::BAD_REQUEST,
        message: "invalid endpoint URL".into(),
    })?;
    {
        let mut p = u.path_segments_mut().map_err(|_| Error::Http {
            status: StatusCode::BAD_REQUEST,
            message: "endpoint cannot be a base URL".into(),
        })?;
        p.push(&repo.owner);
        p.push(&repo.name);
        p.push("tree");
        p.push(revision);
    }
    u.query_pairs_mut()
        .append_pair("recursive", "true")
        .append_pair("expand", "false")
        .append_pair("limit", "1000");
    Ok(u)
}

pub(super) fn status_error(status: StatusCode, subject: &str) -> Error {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Error::Unauthorized(subject.into()),
        StatusCode::NOT_FOUND => Error::NotFound(subject.into()),
        StatusCode::TOO_MANY_REQUESTS => Error::RateLimited,
        _ => Error::Http {
            status,
            message: subject.to_owned(),
        },
    }
}

pub(super) async fn discover(cli: &Cli, config: &Config) -> Result<Discovery> {
    let repo = cli.repo.validate()?;
    let revision = &cli.revision;
    let token = config::resolve_token(cli.token.as_deref(), config);
    let endpoint = cli.endpoint.as_deref();
    let http = Http::connect(
        endpoint.unwrap_or("https://huggingface.co"),
        token,
        Provider::HuggingFace,
    )?;
    let mut next = api_url(&http.endpoint, &repo, revision)?;
    let mut visited = HashSet::new();
    let mut files = Vec::new();
    loop {
        if next.origin() != http.endpoint.origin() || !visited.insert(next.clone()) {
            return Err(Error::InvalidPagination);
        }
        let response = http.get(next.clone()).send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(http.status_error(status, &repo.full()));
        }
        let link = response
            .headers()
            .get(LINK)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let entries: Vec<TreeEntry> = response.json().await?;
        for entry in entries.into_iter().filter(|e| e.kind == "file") {
            if !crate::plan::safe_path(&entry.path) {
                return Err(Error::UnsafePath(entry.path));
            }
            files.push(RemoteFile {
                download: Download {
                    url: file_url(&http.endpoint, &repo, revision, &entry.path)?,
                    sha256: None,
                    probe_size: entry.size.is_none(),
                },
                selected_by_default: is_artifact(&entry.path),
                path: entry.path,
                size: entry.size.unwrap_or_default(),
            });
        }
        let Some(link) = link.and_then(|l| next_link(&l)) else {
            break;
        };
        next = next.join(&link).map_err(|_| Error::InvalidPagination)?;
    }
    Ok(Discovery { http, repo, files })
}

fn file_url(endpoint: &Url, repo: &Repo, revision: &str, path: &str) -> Result<Url> {
    let mut u = endpoint.clone();
    u.set_path("");
    let mut s = u.path_segments_mut().map_err(|_| Error::Http {
        status: StatusCode::BAD_REQUEST,
        message: "endpoint cannot be a base URL".into(),
    })?;
    s.push(&repo.owner);
    s.push(&repo.name);
    s.push("resolve");
    s.push(revision);
    for part in path.split('/') {
        s.push(part);
    }
    drop(s);
    Ok(u)
}

fn next_link(link: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        if part.contains("rel=\"next\"") || part.contains("rel=next") {
            part.split('<').nth(1)?.split('>').next().map(str::to_owned)
        } else {
            None
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_revision_and_remote_path_segments() {
        let endpoint = Url::parse("https://example.org").unwrap();
        let repo = Repo {
            owner: "a".into(),
            name: "b".into(),
        };
        assert_eq!(
            file_url(&endpoint, &repo, "refs/pr/1", "dir/a #1.gguf")
                .unwrap()
                .as_str(),
            "https://example.org/a/b/resolve/refs%2Fpr%2F1/dir/a%20%231.gguf"
        );
    }

    #[test]
    fn parses_next_link() {
        assert_eq!(
            next_link("<x?cursor=a>; rel=\"next\""),
            Some("x?cursor=a".into())
        );
    }
}

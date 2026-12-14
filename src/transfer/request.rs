//! Retry policy and validation shared by single and parallel transfers.
use crate::{
    error::{Error, Result},
    http::Http,
    plan::PlannedFile,
};
use reqwest::{
    Response, StatusCode, Url,
    header::{CONTENT_RANGE, RANGE},
};
use std::time::Duration;
use tokio::time::sleep;

const MAX_RETRIES: u32 = 4;

#[derive(Default)]
pub(super) struct Retries(u32);

impl Retries {
    async fn wait(&mut self) -> bool {
        if self.0 >= MAX_RETRIES {
            return false;
        }
        sleep(Duration::from_millis(250 << self.0)).await;
        self.0 += 1;
        true
    }

    pub(super) async fn retry_body(&mut self, error: &Error) -> bool {
        let transient = match error {
            Error::HttpClient(e) => retryable(e),
            Error::SizeMismatch {
                expected, actual, ..
            } => actual < expected,
            _ => false,
        };
        transient && self.wait().await
    }

    pub(super) async fn send(
        &mut self,
        http: &Http,
        url: &Url,
        range: Option<String>,
    ) -> Result<Response> {
        loop {
            let mut request = http.get(url.clone());
            if let Some(value) = &range {
                request = request.header(RANGE, value);
            }
            match request.send().await {
                Ok(response) if retryable_status(response.status()) && self.wait().await => {}
                Ok(response) => return Ok(response),
                Err(e) if retryable(&e) && self.wait().await => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn retryable(e: &reqwest::Error) -> bool {
    e.is_timeout() || e.is_connect() || e.is_body() || e.is_request()
}

fn retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn content_range(response: &Response) -> Option<&str> {
    response.headers().get(CONTENT_RANGE)?.to_str().ok()
}

pub(super) async fn probe_size(http: &Http, file: &PlannedFile) -> Result<u64> {
    let response = Retries::default()
        .send(http, &file.download.url, Some("bytes=0-0".into()))
        .await?;
    http.check_download(&response, &file.remote)?;
    match response.status() {
        StatusCode::PARTIAL_CONTENT => content_range(&response)
            .and_then(|s| s.strip_prefix("bytes 0-0/"))
            .and_then(|n| n.parse().ok())
            .filter(|n| *n > 0),
        StatusCode::OK => response.content_length(),
        _ => None,
    }
    .ok_or_else(|| Error::InvalidRange(file.remote.clone()))
}

fn valid_range(value: Option<&str>, start: u64, end: u64, total: u64) -> bool {
    start <= end
        && end < total
        && value.is_some_and(|s| s == format!("bytes {start}-{end}/{total}"))
}

/// Only a fresh whole-file request can accept a server ignoring Range.
pub(super) fn validate(
    http: &Http,
    response: &Response,
    file: &PlannedFile,
    start: u64,
    end: u64,
) -> Result<()> {
    http.check_download(response, &file.remote)?;
    let expected = match response.status() {
        StatusCode::OK if start == 0 && end == file.size.saturating_sub(1) => file.size,
        StatusCode::PARTIAL_CONTENT
            if valid_range(content_range(response), start, end, file.size) =>
        {
            end - start + 1
        }
        _ => return Err(Error::InvalidRange(file.remote.clone())),
    };
    if let Some(actual) = response.content_length()
        && actual != expected
    {
        return Err(Error::SizeMismatch {
            path: file.remote.clone(),
            expected,
            actual,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_entire_range() {
        assert!(valid_range(Some("bytes 5-9/10"), 5, 9, 10));
        for value in [
            None,
            Some("bytes 0-9/10"),
            Some("bytes 5-7/10"),
            Some("bytes 5-9/20"),
            Some("bytes 5-9/*"),
            Some("bytes 5-"),
        ] {
            assert!(!valid_range(value, 5, 9, 10));
        }
    }
}

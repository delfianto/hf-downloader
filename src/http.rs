//! Shared client and origin-scoped authentication for the selected provider.
use crate::{
    error::{Error, Result},
    providers::Provider,
};
use reqwest::{Client, StatusCode, Url};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IDLE_CONNS_PER_HOST: usize = 64;

#[derive(Clone)]
pub struct Http {
    client: Client,
    pub endpoint: Url,
    token: Option<String>,
    provider: Provider,
}
impl Http {
    pub fn connect(base: &str, token: Option<String>, provider: Provider) -> Result<Self> {
        let endpoint = Url::parse(base).map_err(|_| Error::Http {
            status: StatusCode::BAD_REQUEST,
            message: "invalid --endpoint URL".into(),
        })?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.password().is_some()
            || !endpoint.username().is_empty()
        {
            return Err(Error::InvalidConfig(
                "expected an HTTP(S) endpoint without credentials, query or fragment".into(),
            ));
        }
        let client = Client::builder()
            .user_agent(concat!("wdl/", env!("CARGO_PKG_VERSION")))
            .referer(false)
            .http1_only()
            .tcp_nodelay(true)
            .pool_max_idle_per_host(MAX_IDLE_CONNS_PER_HOST)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            endpoint,
            token,
            provider,
        })
    }
    pub fn status_error(&self, status: StatusCode, subject: &str) -> Error {
        self.provider.status_error(status, subject)
    }
    pub fn check_download(&self, response: &reqwest::Response, remote: &str) -> Result<()> {
        if !response.status().is_success() {
            return Err(self.status_error(response.status(), remote));
        }
        self.provider.check_download(response)
    }
    fn is_endpoint_origin(&self, url: &Url) -> bool {
        url.scheme() == self.endpoint.scheme()
            && url.host_str() == self.endpoint.host_str()
            && url.port_or_known_default() == self.endpoint.port_or_known_default()
    }
    pub fn get(&self, url: Url) -> reqwest::RequestBuilder {
        let attach_auth = self.is_endpoint_origin(&url);
        let r = self.client.get(url);
        if attach_auth && let Some(t) = &self.token {
            r.bearer_auth(t)
        } else {
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scopes_auth_to_endpoint_origin() {
        let hub = Http::connect("https://huggingface.co", None, Provider::HuggingFace).unwrap();
        assert!(hub.is_endpoint_origin(
            &Url::parse("https://huggingface.co/o/r/resolve/main/a.gguf").unwrap()
        ));
        assert!(!hub.is_endpoint_origin(
            &Url::parse("https://cas-bridge.xethub.hf.co/xet-bridge-us/blob").unwrap()
        ));
        assert!(!hub.is_endpoint_origin(
            &Url::parse("http://huggingface.co/o/r/resolve/main/a.gguf").unwrap()
        ));
        assert!(!hub.is_endpoint_origin(
            &Url::parse("https://huggingface.co:8443/o/r/resolve/main/a.gguf").unwrap()
        ));
    }
}

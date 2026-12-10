use crate::client::{Client, Config, Limits};
use crate::error::Error;
use crate::transport::{Chunks, Request, Response, Transport};
use crate::wire::{ORG_HEADER, WIRE_HEADER, WIRE_VERSION};

#[derive(Clone, Debug)]
pub struct HttpTransport {
    http: nanocode_http::Client,
    config: Config,
}

pub struct HttpBody(nanocode_http::Response);

fn transport_error(error: &nanocode_http::Error) -> Error {
    Error::Transport {
        detail: nanocode_http::error_detail(error),
        retryable: nanocode_http::retryable(error),
    }
}

impl HttpTransport {
    pub fn new(config: Config) -> Result<Self, Error> {
        let http = nanocode_http::ClientBuilder::new()
            .user_agent("nanocode-floo-sandbox")
            .build()
            .map_err(|error| Error::config(nanocode_http::error_detail(&error)))?;
        Ok(Self { http, config })
    }
}

impl Chunks for HttpBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        self.0
            .chunk()
            .await
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(|error| transport_error(&error))
    }
}

impl Transport for HttpTransport {
    type Body = HttpBody;

    async fn send(&self, request: Request) -> Result<Response<HttpBody>, Error> {
        let url = format!("{}/v1/sandbox/{}", self.config.api_url, request.call);
        let mut builder = self
            .http
            .request(nanocode_http::Method::POST, url.as_str())
            .bearer_auth(&self.config.api_key)
            .header("content-type", "application/octet-stream")
            .header(WIRE_HEADER, WIRE_VERSION.to_string());
        if let Some(org_id) = &self.config.org_id {
            builder = builder.header(ORG_HEADER, org_id.as_str());
        }
        let response = builder
            .body(request.body)
            .send()
            .await
            .map_err(|error| transport_error(&error))?;
        Ok(Response {
            status: response.status().as_u16(),
            body: HttpBody(response),
        })
    }
}

impl Client<HttpTransport> {
    pub fn from_config(config: Config, limits: Limits) -> Result<Self, Error> {
        Ok(Self::new(HttpTransport::new(config)?, limits))
    }

    pub fn from_env(limits: Limits) -> Result<Self, Error> {
        Self::from_config(Config::from_env()?, limits)
    }
}

use std::sync::Arc;

use nanocode_http::{
    layer::{BoxFuture, Error, Layer, Next, Request, Response},
    types::{
        HeaderValue,
        header::{AUTHORIZATION, InvalidHeaderValue},
    },
};
use serde::Deserialize;

const MODEL_FIELD: &[u8] = b"\"model\":\"";
const NAMED_WITHIN: usize = 256;

#[derive(Clone)]
pub struct ModelRoute {
    url: String,
    authorization: HeaderValue,
    models: Arc<[String]>,
}

#[derive(Deserialize)]
struct Body {
    model: Option<String>,
}

fn named(body: &[u8]) -> Option<&str> {
    let head = body.get(..body.len().min(NAMED_WITHIN))?;
    let start = head
        .windows(MODEL_FIELD.len())
        .position(|w| w == MODEL_FIELD)?
        + MODEL_FIELD.len();
    let len = head.get(start..)?.iter().position(|b| *b == b'"')?;
    std::str::from_utf8(head.get(start..start + len)?).ok()
}

impl ModelRoute {
    #[must_use]
    pub fn new(
        models: impl Into<Arc<[String]>>,
        url: impl Into<String>,
        authorization: HeaderValue,
    ) -> Self {
        Self {
            url: url.into(),
            authorization,
            models: models.into(),
        }
    }

    pub fn bearer(
        models: impl Into<Arc<[String]>>,
        url: impl Into<String>,
        key: &str,
    ) -> Result<Self, InvalidHeaderValue> {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))?;
        authorization.set_sensitive(true);
        Ok(Self::new(models, url, authorization))
    }

    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub const fn authorization(&self) -> &HeaderValue {
        &self.authorization
    }

    #[must_use]
    pub fn models(&self) -> &[String] {
        &self.models
    }

    async fn reroute(&self, request: &mut Request) -> Result<(), Error> {
        let model = match request.body.as_bytes() {
            Some(body) => named(body).map(str::to_owned).or_else(|| {
                serde_json::from_slice::<Body>(body)
                    .ok()
                    .and_then(|b| b.model)
            }),
            None => named(&request.body.head(NAMED_WITHIN as u64).await?).map(str::to_owned),
        };
        if !model.is_some_and(|m| self.models.contains(&m)) {
            return Ok(());
        }
        let tail = request.url.rsplit_once('/').map_or("", |(_, t)| t);
        request.url = format!("{}/{tail}", self.url.trim_end_matches('/'));
        request
            .headers
            .insert(AUTHORIZATION, self.authorization.clone());
        Ok(())
    }
}

impl Layer for ModelRoute {
    fn send<'a>(
        &'a self,
        mut request: Request,
        next: Next<'a>,
    ) -> BoxFuture<'a, Result<Response, Error>> {
        Box::pin(async move {
            self.reroute(&mut request).await?;
            next.send(request).await
        })
    }
}

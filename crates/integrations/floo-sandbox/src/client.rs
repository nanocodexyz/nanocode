use serde_json::{Map, Value, json};

use crate::error::Error;
use crate::transport::{Chunks, Request, Response, Transport};
use crate::wire::{API_URL, packed, unpacked};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub api_url: String,
    pub api_key: String,
    pub org_id: Option<String>,
}

impl Config {
    pub fn new(api_key: impl Into<String>) -> Result<Self, Error> {
        Self::checked(API_URL.to_owned(), api_key.into(), None)
    }

    pub fn from_env() -> Result<Self, Error> {
        let api_key = std::env::var("FLOO_KEY")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var("FLOO_API_KEY").ok())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::config("no Floo API key: set FLOO_KEY"))?;
        let api_url = std::env::var("FLOO_API_URL")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| API_URL.to_owned());
        let org_id = std::env::var("FLOO_ORG_ID")
            .ok()
            .filter(|value| !value.is_empty());
        Self::checked(api_url, api_key, org_id)
    }

    pub fn checked(api_url: String, api_key: String, org_id: Option<String>) -> Result<Self, Error> {
        let api_url = api_url.trim_end_matches('/').to_owned();
        let private = api_url.starts_with("https://")
            || api_url.starts_with("http://127.0.0.1")
            || api_url.starts_with("http://localhost")
            || api_url.starts_with("http://[::1]");
        if !private {
            return Err(Error::config(
                "the Floo API is reached over HTTPS, or over HTTP on this machine only",
            ));
        }
        if api_key.is_empty() {
            return Err(Error::config("the Floo API key is empty"));
        }
        Ok(Self {
            api_url,
            api_key,
            org_id,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub response_bytes_max: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub fields: Value,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Create {
    pub app_id: String,
    pub timeout_seconds: u64,
    pub dockerfile: Option<String>,
    pub image_id: Option<String>,
    pub env: Vec<(String, String)>,
    pub name: Option<String>,
    pub command: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    pub workdir: Option<String>,
    pub env: Vec<(String, String)>,
    pub timeout_seconds: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub stream: u8,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub chunks: Vec<Chunk>,
    pub ended: bool,
    pub after: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub process_id: String,
    pub output: Output,
}

#[derive(Clone, Debug)]
pub struct Client<T> {
    transport: T,
    limits: Limits,
}

fn env_object(env: &[(String, String)]) -> Value {
    let mut object = Map::new();
    for (key, value) in env {
        object.insert(key.clone(), Value::String(value.clone()));
    }
    Value::Object(object)
}

fn field_str<'a>(fields: &'a Value, call: &str, key: &str) -> Result<&'a str, Error> {
    fields
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::malformed(format!("{call} answer has no string {key}")))
}

fn field_bool(fields: &Value, call: &str, key: &str) -> Result<bool, Error> {
    fields
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| Error::malformed(format!("{call} answer has no boolean {key}")))
}

fn decode_output(fields: &Value, payload: &[u8], call: &str, asked_after: u64) -> Result<Output, Error> {
    let after = match fields.get("after") {
        Some(value) => value
            .as_u64()
            .filter(|after| *after >= asked_after)
            .ok_or_else(|| Error::malformed(format!("{call} answer has an invalid after")))?,
        None => asked_after,
    };
    let list = fields
        .get("chunks")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::malformed(format!("{call} answer has no chunks list")))?;
    let mut chunks = Vec::with_capacity(list.len());
    let mut start = 0usize;
    for chunk in list {
        let pair = chunk.as_array().filter(|pair| pair.len() == 2);
        let (Some(pair), Some(stream), Some(size)) = (
            pair,
            pair.and_then(|pair| pair[0].as_u64()),
            pair.and_then(|pair| pair[1].as_u64()),
        ) else {
            return Err(Error::malformed(format!("{call} answer has a bad chunk")));
        };
        if !matches!(stream, 1 | 2) {
            return Err(Error::malformed(format!("{call} answer has a bad chunk stream")));
        }
        let size = usize::try_from(size)
            .map_err(|_| Error::malformed(format!("{call} answer has a bad chunk size")))?;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= payload.len())
            .ok_or_else(|| Error::malformed(format!("{call} answer chunks overrun its bytes")))?;
        chunks.push(Chunk {
            stream: u8::try_from(stream).unwrap_or_default(),
            bytes: payload[start..end].to_vec(),
        });
        start = end;
    }
    if start != payload.len() {
        return Err(Error::malformed(format!(
            "{call} answer chunks do not cover its bytes"
        )));
    }
    Ok(Output {
        chunks,
        ended: field_bool(fields, call, "ended")?,
        after,
    })
}

impl<T: Transport> Client<T> {
    pub const fn new(transport: T, limits: Limits) -> Self {
        Self { transport, limits }
    }

    pub const fn transport(&self) -> &T {
        &self.transport
    }

    pub const fn limits(&self) -> Limits {
        self.limits
    }

    pub async fn call(
        &self,
        call: &'static str,
        args: Value,
        payload: Vec<u8>,
    ) -> Result<Answer, Error> {
        let request = Request {
            call,
            body: packed(&args, &payload),
        };
        let Response { status, mut body } = self.transport.send(request).await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = body.chunk().await? {
            if (bytes.len() + chunk.len()) as u64 > self.limits.response_bytes_max {
                return Err(Error::TooLarge {
                    bound: "response_bytes_max",
                    limit: self.limits.response_bytes_max,
                });
            }
            bytes.extend_from_slice(&chunk);
        }
        if status != 200 {
            return Err(Error::Status { code: status });
        }
        let (fields, payload) = unpacked(&bytes)?;
        if let Some(error) = fields.get("error") {
            let raised = error
                .get("raised")
                .and_then(Value::as_str)
                .unwrap_or("Error")
                .to_owned();
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            return Err(Error::Service { raised, message });
        }
        Ok(Answer { fields, payload })
    }

    pub async fn app(&self, name: &str, create_if_missing: bool) -> Result<String, Error> {
        let answer = self
            .call(
                "app",
                json!({"name": name, "create_if_missing": create_if_missing}),
                Vec::new(),
            )
            .await?;
        Ok(field_str(&answer.fields, "app", "app_id")?.to_owned())
    }

    pub async fn create(&self, create: &Create) -> Result<String, Error> {
        let mut args = Map::new();
        args.insert("app_id".to_owned(), Value::String(create.app_id.clone()));
        args.insert("timeout".to_owned(), json!(create.timeout_seconds));
        if let Some(dockerfile) = &create.dockerfile {
            args.insert("dockerfile".to_owned(), Value::String(dockerfile.clone()));
        }
        if let Some(image_id) = &create.image_id {
            args.insert("image_id".to_owned(), Value::String(image_id.clone()));
        }
        if !create.env.is_empty() {
            args.insert("env".to_owned(), env_object(&create.env));
        }
        if let Some(name) = &create.name {
            args.insert("name".to_owned(), Value::String(name.clone()));
        }
        if !create.command.is_empty() {
            args.insert("command".to_owned(), json!(create.command));
        }
        let answer = self.call("create", Value::Object(args), Vec::new()).await?;
        Ok(field_str(&answer.fields, "create", "sandbox_id")?.to_owned())
    }

    pub async fn named(&self, app_id: &str, name: &str) -> Result<String, Error> {
        let answer = self
            .call(
                "named",
                json!({"app_id": app_id, "name": name}),
                Vec::new(),
            )
            .await?;
        Ok(field_str(&answer.fields, "named", "sandbox_id")?.to_owned())
    }

    pub async fn run(
        &self,
        sandbox_id: &str,
        args: &[String],
        run: &Run,
    ) -> Result<Started, Error> {
        let mut call_args = Map::new();
        call_args.insert("sandbox_id".to_owned(), Value::String(sandbox_id.to_owned()));
        call_args.insert("args".to_owned(), json!(args));
        call_args.insert("env".to_owned(), env_object(&run.env));
        if let Some(workdir) = &run.workdir {
            call_args.insert("workdir".to_owned(), Value::String(workdir.clone()));
        }
        if let Some(timeout) = run.timeout_seconds {
            call_args.insert("timeout".to_owned(), json!(timeout));
        }
        let answer = self.call("run", Value::Object(call_args), Vec::new()).await?;
        Ok(Started {
            process_id: field_str(&answer.fields, "run", "process_id")?.to_owned(),
            output: decode_output(&answer.fields, &answer.payload, "run", 0)?,
        })
    }

    pub async fn output(
        &self,
        sandbox_id: &str,
        process_id: &str,
        after: u64,
        seconds: f64,
    ) -> Result<Output, Error> {
        let answer = self
            .call(
                "output",
                json!({
                    "sandbox_id": sandbox_id,
                    "process_id": process_id,
                    "after": after,
                    "seconds": seconds,
                }),
                Vec::new(),
            )
            .await?;
        decode_output(&answer.fields, &answer.payload, "output", after)
    }

    pub async fn wait(&self, sandbox_id: &str, seconds: f64) -> Result<Option<i64>, Error> {
        let answer = self
            .call(
                "wait",
                json!({"sandbox_id": sandbox_id, "seconds": seconds}),
                Vec::new(),
            )
            .await?;
        match answer.fields.get("exit_code") {
            Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_i64()
                .map(Some)
                .ok_or_else(|| Error::malformed("wait answer has a bad exit_code")),
            None => Err(Error::malformed("wait answer has no exit_code")),
        }
    }

    pub async fn terminate(&self, sandbox_id: &str) -> Result<i64, Error> {
        let answer = self
            .call(
                "terminate",
                json!({"sandbox_id": sandbox_id}),
                Vec::new(),
            )
            .await?;
        answer
            .fields
            .get("exit_code")
            .and_then(Value::as_i64)
            .ok_or_else(|| Error::malformed("terminate answer has no exit_code"))
    }

    pub async fn read(&self, sandbox_id: &str, path: &str) -> Result<Vec<u8>, Error> {
        let answer = self
            .call(
                "read",
                json!({"sandbox_id": sandbox_id, "path": path}),
                Vec::new(),
            )
            .await?;
        Ok(answer.payload)
    }

    pub async fn write(
        &self,
        sandbox_id: &str,
        path: &str,
        mode: Option<u32>,
        bytes: Vec<u8>,
    ) -> Result<(), Error> {
        let mut args = Map::new();
        args.insert("sandbox_id".to_owned(), Value::String(sandbox_id.to_owned()));
        args.insert("path".to_owned(), Value::String(path.to_owned()));
        if let Some(mode) = mode {
            args.insert("mode".to_owned(), json!(mode));
        }
        self.call("write", Value::Object(args), bytes).await?;
        Ok(())
    }

    pub async fn mkdir(
        &self,
        sandbox_id: &str,
        path: &str,
        parents: bool,
    ) -> Result<(), Error> {
        self.call(
            "mkdir",
            json!({"sandbox_id": sandbox_id, "path": path, "parents": parents}),
            Vec::new(),
        )
        .await?;
        Ok(())
    }

    pub async fn remove(
        &self,
        sandbox_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<(), Error> {
        self.call(
            "remove",
            json!({"sandbox_id": sandbox_id, "path": path, "recursive": recursive}),
            Vec::new(),
        )
        .await?;
        Ok(())
    }

    pub async fn kill(&self, sandbox_id: &str, process_id: &str) -> Result<(), Error> {
        self.call(
            "kill",
            json!({"sandbox_id": sandbox_id, "process_id": process_id}),
            Vec::new(),
        )
        .await?;
        Ok(())
    }
}

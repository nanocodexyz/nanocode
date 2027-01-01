use nanocode_digest::Sha256;
use nanocode_http::Method;
use nanocode_http::header::{HeaderMap, HeaderName, HeaderValue};
use nanocode_http::layer::{Body, Error as HttpError, Request, Response, Sender};
use nanocode_sync::StreamExt;
use nanocode_sys::base64::URL_SAFE_NO_PAD;
use nanocode_url::Url;
use serde_json::Value;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

pub(crate) fn present(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

pub(crate) fn now() -> u64 {
    nanocode_platform::unix_millis() / 1000
}

pub(crate) fn jstr<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

pub(crate) fn jptr<'a>(v: &'a Value, p: &str) -> Option<&'a str> {
    v.pointer(p).and_then(Value::as_str)
}

pub(crate) fn ju64(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

pub(crate) fn random_bytes<const N: usize>(err: &str) -> Result<[u8; N], String> {
    let mut b = [0; N];
    nanocode_platform::fill_random(&mut b).map_err(|_| err.to_owned())?;
    Ok(b)
}

pub(crate) fn random_secret<const N: usize>(err: &str) -> Result<String, String> {
    random_bytes::<N>(err).map(|b| URL_SAFE_NO_PAD.encode(b))
}

pub(crate) fn pkce_auth_url(
    base: &str,
    verifier: &str,
    pairs: &[(&str, &str)],
) -> Result<String, String> {
    let mut url = Url::parse(base).map_err(|_| "invalid OAuth authorization URL")?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut q = url.query_pairs_mut();
    for &(k, v) in pairs {
        q.append_pair(k, if k == "code_challenge" { &challenge } else { v });
    }
    drop(q);
    Ok(url.into())
}

pub(crate) fn parse_callback(
    callback: &str,
    redirect_uri: &str,
    expected_state: &str,
    strict: bool,
    msgs: [&str; 5],
) -> Result<Result<String, String>, String> {
    let cb = Url::parse(callback).map_err(|_| msgs[0].to_owned())?;
    let rd = Url::parse(redirect_uri).map_err(|_| "invalid redirect URI".to_owned())?;
    if cb.scheme() != rd.scheme()
        || cb.host_str() != rd.host_str()
        || cb.port_or_known_default() != rd.port_or_known_default()
        || cb.path() != rd.path()
        || (strict
            && (!cb.username().is_empty() || cb.password().is_some() || cb.fragment().is_some()))
    {
        return Err(msgs[1].to_owned());
    }
    let (mut state, mut code, mut error) = (None, None, None);
    for (k, v) in cb.query_pairs() {
        let slot = match k.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if slot.replace(v.into_owned()).is_some() {
            return Err(msgs[2].to_owned());
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(msgs[3].to_owned());
    }
    if let Some(e) = error {
        return Ok(Err(e));
    }
    code.filter(|c| !c.trim().is_empty())
        .map(Ok)
        .ok_or_else(|| msgs[4].to_owned())
}

pub(crate) fn bearer_header(token: &str, err: &str) -> Result<HeaderValue, String> {
    let mut hv = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| err.to_owned())?;
    hv.set_sensitive(true);
    Ok(hv)
}

pub(crate) fn form_request(url: &str, pairs: &[(&str, &str)], mut headers: HeaderMap) -> Request {
    let mut body = nanocode_url::form::Serializer::new(String::new());
    body.extend_pairs(pairs.iter().copied());
    headers.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    Request {
        method: Method::POST,
        url: url.to_owned(),
        headers,
        body: body.finish().into_bytes().into(),
    }
}

pub(crate) async fn send_timed(
    sender: &dyn Sender,
    req: Request,
    timeout: Duration,
    on_send: impl FnOnce(HttpError) -> String,
    on_body: impl FnOnce(HttpError) -> String,
    on_timeout: &str,
) -> Result<(Response, Vec<u8>), String> {
    let op = async {
        let mut resp = sender.send(req).await.map_err(on_send)?;
        let body = std::mem::replace(&mut resp.body, Box::pin(nanocode_sync::stream::empty()));
        let bytes = collect_body(body).await.map_err(on_body)?;
        Ok((resp, bytes))
    };
    nanocode_platform::timeout(timeout, op)
        .await
        .map_err(|_| on_timeout.to_owned())?
}

pub(crate) async fn collect_body(mut body: Body) -> Result<Vec<u8>, HttpError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    Ok(bytes)
}

pub(crate) fn redact(text: &str, secrets: &[&str]) -> String {
    secrets
        .iter()
        .filter(|s| !s.is_empty())
        .fold(text.to_owned(), |s, k| s.replace(k, "[REDACTED]"))
}

pub(crate) fn locate_path(
    configured: Option<PathBuf>,
    lookup: &dyn Fn(&str) -> Option<String>,
    file: &str,
) -> Result<PathBuf, String> {
    match configured {
        Some(p) => Ok(p),
        None => Ok(
            nanocode_home::AgentHome::from_vars(|n| lookup(n).map(Into::into))
                .map_err(|e| e.to_string())?
                .nanocode_home()
                .join(file),
        ),
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) struct RefreshLock {
    _file: std::fs::File,
}

#[cfg(target_family = "wasm")]
pub(crate) struct RefreshLock;

#[cfg(not(target_family = "wasm"))]
fn open_private_lock(path: &Path, suffix: &str) -> Result<std::fs::File, String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(suffix);
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(nanocode_sys::libc::O_NOFOLLOW);
    }
    opts.open(PathBuf::from(lock_path))
        .map_err(|e| e.to_string())
}

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn read_private(path: PathBuf) -> Result<Vec<u8>, String> {
    nanocode_platform::spawn_blocking(move || {
        use std::io::Read;
        #[cfg(unix)]
        let mut f = nanocode_home::private::open(&path).map_err(|e| e.to_string())?;
        #[cfg(not(unix))]
        let mut f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
        let mut b = Vec::new();
        f.read_to_end(&mut b).map_err(|e| e.to_string())?;
        Ok(b)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn write_private<T>(
    path: PathBuf,
    bytes: Vec<u8>,
    expected: Option<T>,
) -> Result<bool, String>
where
    T: serde::de::DeserializeOwned + PartialEq + Send + 'static,
{
    nanocode_platform::spawn_blocking(move || {
        use std::io::Write;
        let lock = open_private_lock(&path, ".lock")?;
        lock.lock().map_err(|e| e.to_string())?;
        if let Some(exp) = expected {
            let cur: T = serde_json::from_slice(&std::fs::read(&path).map_err(|e| e.to_string())?)
                .map_err(|_| "saved credentials changed or became invalid")?;
            let prop: T =
                serde_json::from_slice(&bytes).map_err(|_| "invalid proposed credentials")?;
            if cur != exp && cur != prop {
                return Ok(false);
            }
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut staged =
            nanocode_platform::TemporaryFile::new_in(parent).map_err(|e| e.to_string())?;
        staged.write_all(&bytes).map_err(|e| e.to_string())?;
        staged.as_file().sync_all().map_err(|e| e.to_string())?;
        staged.persist(&path).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        std::fs::File::open(parent)
            .and_then(|d| d.sync_all())
            .map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(not(target_family = "wasm"))]
pub(crate) async fn acquire_refresh_lock(path: PathBuf) -> Option<RefreshLock> {
    let mut file =
        nanocode_platform::spawn_blocking(move || open_private_lock(&path, ".refresh.lock").ok())
            .await
            .ok()??;
    for _ in 0..1200 {
        let res = nanocode_platform::spawn_blocking(move || match file.try_lock() {
            Ok(()) => Ok(Ok(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(Err(file)),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        })
        .await
        .ok()?;
        match res {
            Ok(Ok(locked)) => return Some(RefreshLock { _file: locked }),
            Ok(Err(unlocked)) => {
                file = unlocked;
                nanocode_platform::sleep(Duration::from_millis(25)).await;
            }
            Err(_) => return None,
        }
    }
    None
}

#[cfg(target_family = "wasm")]
pub(crate) async fn acquire_refresh_lock(_path: PathBuf) -> Option<RefreshLock> {
    None
}

#[cfg(target_family = "wasm")]
pub(crate) async fn read_private(_path: PathBuf) -> Result<Vec<u8>, String> {
    Err("install a credential storage host to load Google credentials in WASM".into())
}

#[cfg(target_family = "wasm")]
pub(crate) async fn write_private<T>(_: PathBuf, _: Vec<u8>, _: Option<T>) -> Result<bool, String> {
    Err("install a credential storage host to save Google credentials in WASM".into())
}

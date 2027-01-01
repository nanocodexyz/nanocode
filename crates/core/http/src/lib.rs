pub mod layer;
pub mod parse;
pub mod provider;
pub mod sim;
pub mod types;

#[cfg(not(target_family = "wasm"))]
pub mod client;
#[cfg(not(target_family = "wasm"))]
mod coding;
#[cfg(not(target_family = "wasm"))]
pub mod connect;
#[cfg(not(target_family = "wasm"))]
mod sender;
#[cfg(not(target_family = "wasm"))]
pub mod server;
#[cfg(not(target_family = "wasm"))]
pub mod wire;

#[cfg(not(target_family = "wasm"))]
pub use client::{
    Body, Client, ClientBuilder, Connect, Connecting, Error, IntoUrl, Pending, Request,
    RequestBuilder, Response, ResponseStream, Result, blocking, redirect,
};
#[cfg(not(target_family = "wasm"))]
pub use coding::*;
#[cfg(not(target_family = "wasm"))]
pub use nanocode_url::Url;
#[cfg(not(target_family = "wasm"))]
pub use sender::{
    BoundedError, ClientSender, bounded_text, client_error, error_detail, execute, retryable,
};
pub use types::{Method, StatusCode, Version, header};

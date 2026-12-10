#![forbid(unsafe_code)]

mod client;
mod error;
mod transport;
mod wire;

#[cfg(not(target_family = "wasm"))]
mod http;

pub use client::{Answer, Chunk, Client, Config, Create, Limits, Output, Run, Started};
pub use error::Error;
#[cfg(not(target_family = "wasm"))]
pub use http::{HttpBody, HttpTransport};
pub use transport::{Request, Response, Transport};
pub use wire::{API_URL, ORG_HEADER, WIRE_HEADER, WIRE_VERSION, packed, unpacked};

use std::future::Future;

use crate::error::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub call: &'static str,
    pub body: Vec<u8>,
}

pub struct Response<B> {
    pub status: u16,
    pub body: B,
}

pub trait Chunks {
    fn chunk(&mut self) -> impl Future<Output = Result<Option<Vec<u8>>, Error>>;
}

pub trait Transport {
    type Body: Chunks;

    fn send(&self, request: Request) -> impl Future<Output = Result<Response<Self::Body>, Error>>;
}

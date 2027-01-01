use std::{convert::Infallible, error, fmt};

use super::{
    header::{HeaderMap, HeaderName, HeaderValue, InvalidHeaderName, InvalidHeaderValue},
    method::{InvalidMethod, Method},
    status::{InvalidStatusCode, StatusCode},
    uri::{InvalidUri, Uri},
};

#[derive(PartialEq, PartialOrd, Copy, Clone, Eq, Ord, Hash)]
pub struct Version(u8);

impl Version {
    pub const HTTP_09: Self = Self(0);
    pub const HTTP_10: Self = Self(1);
    pub const HTTP_11: Self = Self(2);
    pub const HTTP_2: Self = Self(3);
    pub const HTTP_3: Self = Self(4);
}

impl Default for Version {
    fn default() -> Self {
        Self::HTTP_11
    }
}

impl fmt::Debug for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            0 => "HTTP/0.9",
            1 => "HTTP/1.0",
            2 => "HTTP/1.1",
            3 => "HTTP/2.0",
            _ => "HTTP/3.0",
        })
    }
}

pub struct Error {
    inner: Box<dyn error::Error + Send + Sync>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn is<T: error::Error + 'static>(&self) -> bool {
        self.get_ref().is::<T>()
    }

    pub fn get_ref(&self) -> &(dyn error::Error + 'static) {
        &*self.inner
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("http::Error").field(&self.get_ref()).finish()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.get_ref(), f)
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        self.get_ref().source()
    }
}

macro_rules! error_from {
    ($($source:ty),* $(,)?) => {
        $(impl From<$source> for Error {
            fn from(error: $source) -> Self {
                Self { inner: Box::new(error) }
            }
        })*
    };
}

error_from!(
    InvalidStatusCode,
    InvalidMethod,
    InvalidUri,
    InvalidHeaderName,
    InvalidHeaderValue
);

impl From<Infallible> for Error {
    fn from(never: Infallible) -> Self {
        match never {}
    }
}

fn append_header<K, V>(headers: &mut HeaderMap, key: K, value: V) -> Result<()>
where
    HeaderName: TryFrom<K>,
    <HeaderName as TryFrom<K>>::Error: Into<Error>,
    HeaderValue: TryFrom<V>,
    <HeaderValue as TryFrom<V>>::Error: Into<Error>,
{
    headers.append(
        HeaderName::try_from(key).map_err(Into::into)?,
        HeaderValue::try_from(value).map_err(Into::into)?,
    );
    Ok(())
}

macro_rules! impl_builder_common {
    ($msg:ident) => {
        #[derive(Debug)]
        pub struct Builder {
            inner: Result<Parts>,
        }

        impl Default for Builder {
            fn default() -> Self {
                Self {
                    inner: Ok(Parts::default()),
                }
            }
        }

        impl Builder {
            pub fn new() -> Self {
                Self::default()
            }

            fn and_then(self, change: impl FnOnce(Parts) -> Result<Parts>) -> Self {
                Self {
                    inner: self.inner.and_then(change),
                }
            }

            #[must_use]
            pub fn version(self, version: Version) -> Self {
                self.and_then(|mut parts| {
                    parts.version = version;
                    Ok(parts)
                })
            }

            #[must_use]
            pub fn header<K, V>(self, key: K, value: V) -> Self
            where
                HeaderName: TryFrom<K>,
                <HeaderName as TryFrom<K>>::Error: Into<Error>,
                HeaderValue: TryFrom<V>,
                <HeaderValue as TryFrom<V>>::Error: Into<Error>,
            {
                self.and_then(|mut parts| {
                    super::append_header(&mut parts.headers, key, value)?;
                    Ok(parts)
                })
            }

            pub fn body<T>(self, body: T) -> Result<super::$msg<T>> {
                self.inner.map(|head| super::$msg { head, body })
            }
        }
    };
}

pub mod request {
    use super::{Error, HeaderMap, HeaderName, HeaderValue, Method, Result, Uri, Version};

    #[derive(Clone, Debug, Default)]
    pub struct Parts {
        pub method: Method,
        pub uri: Uri,
        pub version: Version,
        pub headers: HeaderMap,
    }

    impl_builder_common!(Request);

    impl Builder {
        #[must_use]
        pub fn method<T>(self, method: T) -> Self
        where
            Method: TryFrom<T>,
            <Method as TryFrom<T>>::Error: Into<Error>,
        {
            self.and_then(|mut parts| {
                parts.method = Method::try_from(method).map_err(Into::into)?;
                Ok(parts)
            })
        }

        #[must_use]
        pub fn uri<T>(self, uri: T) -> Self
        where
            Uri: TryFrom<T>,
            <Uri as TryFrom<T>>::Error: Into<Error>,
        {
            self.and_then(|mut parts| {
                parts.uri = Uri::try_from(uri).map_err(Into::into)?;
                Ok(parts)
            })
        }
    }
}

pub mod response {
    use super::{Error, HeaderMap, HeaderName, HeaderValue, Result, StatusCode, Version};

    #[derive(Clone, Debug, Default)]
    pub struct Parts {
        pub status: StatusCode,
        pub version: Version,
        pub headers: HeaderMap,
    }

    impl_builder_common!(Response);

    impl Builder {
        #[must_use]
        pub fn status<T>(self, status: T) -> Self
        where
            StatusCode: TryFrom<T>,
            <StatusCode as TryFrom<T>>::Error: Into<Error>,
        {
            self.and_then(|mut parts| {
                parts.status = StatusCode::try_from(status).map_err(Into::into)?;
                Ok(parts)
            })
        }
    }
}

macro_rules! impl_message {
    ($name:ident, $mod:ident) => {
        #[derive(Clone, Default)]
        pub struct $name<T> {
            head: $mod::Parts,
            body: T,
        }

        impl $name<()> {
            pub fn builder() -> $mod::Builder {
                $mod::Builder::new()
            }
        }

        impl<T> $name<T> {
            pub fn new(body: T) -> Self {
                Self {
                    head: $mod::Parts::default(),
                    body,
                }
            }

            pub const fn from_parts(head: $mod::Parts, body: T) -> Self {
                Self { head, body }
            }

            pub const fn version(&self) -> Version {
                self.head.version
            }

            pub const fn version_mut(&mut self) -> &mut Version {
                &mut self.head.version
            }

            pub const fn headers(&self) -> &HeaderMap {
                &self.head.headers
            }

            pub const fn headers_mut(&mut self) -> &mut HeaderMap {
                &mut self.head.headers
            }

            pub const fn body(&self) -> &T {
                &self.body
            }

            pub const fn body_mut(&mut self) -> &mut T {
                &mut self.body
            }

            pub fn into_body(self) -> T {
                self.body
            }

            pub fn into_parts(self) -> ($mod::Parts, T) {
                (self.head, self.body)
            }

            pub fn map<U>(self, change: impl FnOnce(T) -> U) -> $name<U> {
                $name {
                    head: self.head,
                    body: change(self.body),
                }
            }
        }
    };
}

impl_message!(Request, request);
impl_message!(Response, response);

impl<T> Request<T> {
    pub const fn method(&self) -> &Method {
        &self.head.method
    }

    pub const fn method_mut(&mut self) -> &mut Method {
        &mut self.head.method
    }

    pub const fn uri(&self) -> &Uri {
        &self.head.uri
    }

    pub const fn uri_mut(&mut self) -> &mut Uri {
        &mut self.head.uri
    }
}

impl<T: fmt::Debug> fmt::Debug for Request<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", self.method())
            .field("uri", self.uri())
            .field("version", &self.version())
            .field("headers", self.headers())
            .field("body", self.body())
            .finish()
    }
}

impl<T> Response<T> {
    pub const fn status(&self) -> StatusCode {
        self.head.status
    }

    pub const fn status_mut(&mut self) -> &mut StatusCode {
        &mut self.head.status
    }
}

impl<T: fmt::Debug> fmt::Debug for Response<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status())
            .field("version", &self.version())
            .field("headers", self.headers())
            .field("body", self.body())
            .finish()
    }
}

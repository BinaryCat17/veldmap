use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    task::Waker,
    time::Duration,
};

use bytes::Bytes;
use thiserror::Error;
use url::Url;

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum HttpError {
    #[error("invalid HTTP URL")]
    InvalidUrl,
    #[error("invalid HTTP header")]
    InvalidHeader,
    #[error("HTTP redirect rejected")]
    RedirectRejected,
    #[error("HTTP operation timed out")]
    Timeout,
    #[error("HTTP operation cancelled")]
    Cancelled,
    #[error("HTTP response streaming is unavailable")]
    StreamingUnsupported,
    #[error("HTTP transport failed: {0}")]
    Transport(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub len: u64,
}

impl ByteRange {
    pub fn new(start: u64, len: u64) -> Result<Self, HttpError> {
        if len == 0 || start.checked_add(len - 1).is_none() {
            return Err(HttpError::InvalidHeader);
        }
        Ok(Self { start, len })
    }

    pub fn end_inclusive(self) -> u64 {
        self.start + self.len - 1
    }
}

#[derive(Clone, Debug)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

impl HttpHeader {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Result<Self, HttpError> {
        let name = name.into();
        let value = value.into();
        let valid_name = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte));
        let valid_value = !value.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0));
        if !valid_name || !valid_value {
            return Err(HttpError::InvalidHeader);
        }
        Ok(Self { name, value })
    }
}

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub url: Url,
    pub headers: Vec<HttpHeader>,
    pub range: Option<ByteRange>,
    pub timeout: Duration,
}

impl HttpRequest {
    pub fn get(url: Url) -> Result<Self, HttpError> {
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(HttpError::InvalidUrl);
        }
        Ok(Self {
            url,
            headers: Vec::new(),
            range: None,
            timeout: Duration::from_secs(30),
        })
    }

    pub fn with_header(mut self, header: HttpHeader) -> Self {
        self.headers.push(header);
        self
    }

    pub fn with_range(mut self, range: ByteRange) -> Self {
        self.range = Some(range);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[derive(Clone, Debug)]
pub struct HttpResponseHead {
    pub status: u16,
    pub content_range: Option<String>,
}

#[derive(Clone, Debug)]
pub enum HttpEvent {
    Started(HttpResponseHead),
    Chunk(Bytes),
    Complete,
    Failed(HttpError),
}

pub trait HttpOperation {
    fn cancel(&self);
}

pub trait HttpClient {
    fn execute(&self, request: HttpRequest, events: Sender<HttpEvent>) -> Box<dyn HttpOperation>;
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    state: Arc<CancellationState>,
}

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: AtomicBool,
    waiters: Mutex<Vec<Waker>>,
}

impl CancellationToken {
    pub fn cancel(&self) {
        if self.state.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        let waiters = std::mem::take(
            &mut *self
                .state
                .waiters
                .lock()
                .expect("cancellation waiters lock"),
        );
        for waiter in waiters {
            waiter.wake();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        std::future::poll_fn(|context| {
            if self.is_cancelled() {
                return std::task::Poll::Ready(());
            }
            let mut waiters = self
                .state
                .waiters
                .lock()
                .expect("cancellation waiters lock");
            if self.is_cancelled() {
                return std::task::Poll::Ready(());
            }
            if !waiters
                .iter()
                .any(|waiter| waiter.will_wake(context.waker()))
            {
                waiters.push(context.waker().clone());
            }
            std::task::Poll::Pending
        })
        .await
    }
}

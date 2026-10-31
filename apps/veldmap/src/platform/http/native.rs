use std::{sync::Arc, sync::mpsc::Sender};

use futures::StreamExt as _;
use tokio::runtime::{Builder, Runtime};
use veldmap_core::http::{
    CancellationToken, HttpClient, HttpError, HttpEvent, HttpOperation, HttpRequest,
    HttpResponseHead,
};

pub struct NativeHttpClient {
    runtime: Arc<Runtime>,
    client: reqwest::Client,
}

impl NativeHttpClient {
    pub fn new() -> Result<Self, HttpError> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|error| HttpError::Transport(format!("native runtime: {error}")))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(transport_error)?;
        Ok(Self {
            runtime: Arc::new(runtime),
            client,
        })
    }
}

impl HttpClient for NativeHttpClient {
    fn execute(&self, request: HttpRequest, events: Sender<HttpEvent>) -> Box<dyn HttpOperation> {
        let cancellation = CancellationToken::default();
        let task_cancellation = cancellation.clone();
        let client = self.client.clone();
        self.runtime.spawn(async move {
            let mut builder = client.get(request.url).timeout(request.timeout);
            for header in request.headers {
                builder = builder.header(header.name, header.value);
            }
            if let Some(range) = request.range {
                builder = builder.header(
                    reqwest::header::RANGE,
                    format!("bytes={}-{}", range.start, range.end_inclusive()),
                );
            }
            let response = tokio::select! {
                () = task_cancellation.cancelled() => {
                    let _ = events.send(HttpEvent::Failed(HttpError::Cancelled));
                    return;
                }
                response = builder.send() => response,
            };
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    let _ = events.send(HttpEvent::Failed(transport_error(error)));
                    return;
                }
            };
            if response.status().is_redirection() {
                let _ = events.send(HttpEvent::Failed(HttpError::RedirectRejected));
                return;
            }
            let content_range = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            if events
                .send(HttpEvent::Started(HttpResponseHead {
                    status: response.status().as_u16(),
                    content_range,
                }))
                .is_err()
            {
                return;
            }
            let mut body = response.bytes_stream();
            loop {
                let next = tokio::select! {
                    () = task_cancellation.cancelled() => {
                        let _ = events.send(HttpEvent::Failed(HttpError::Cancelled));
                        return;
                    }
                    next = body.next() => next,
                };
                match next {
                    Some(Ok(chunk)) => {
                        if events.send(HttpEvent::Chunk(chunk)).is_err() {
                            return;
                        }
                    }
                    Some(Err(error)) => {
                        let _ = events.send(HttpEvent::Failed(transport_error(error)));
                        return;
                    }
                    None => {
                        let _ = events.send(HttpEvent::Complete);
                        return;
                    }
                }
            }
        });
        Box::new(NativeHttpOperation { cancellation })
    }
}

struct NativeHttpOperation {
    cancellation: CancellationToken,
}

impl HttpOperation for NativeHttpOperation {
    fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for NativeHttpOperation {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

fn transport_error(error: reqwest::Error) -> HttpError {
    if error.is_timeout() {
        HttpError::Timeout
    } else {
        HttpError::Transport(error.without_url().to_string())
    }
}

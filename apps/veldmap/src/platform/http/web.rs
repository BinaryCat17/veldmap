use std::sync::mpsc::Sender;

use js_sys::{Array, Uint8Array};
use veldmap_core::http::{
    HttpClient, HttpError, HttpEvent, HttpOperation, HttpRequest, HttpResponseHead,
};
use wasm_bindgen::{JsCast as _, JsValue, closure::Closure, prelude::wasm_bindgen};
use web_sys::AbortController;

#[wasm_bindgen(module = "/web/fetch.js")]
extern "C" {
    #[wasm_bindgen(js_name = startFetch)]
    fn start_fetch(
        url: &str,
        headers: Array,
        range: Option<String>,
        timeout_ms: f64,
        on_head: &Closure<dyn FnMut(JsValue)>,
        on_chunk: &Closure<dyn FnMut(JsValue)>,
        on_complete: &Closure<dyn FnMut()>,
        on_error: &Closure<dyn FnMut(String)>,
    ) -> AbortController;
}

pub struct FetchHttpClient;

impl FetchHttpClient {
    pub fn new() -> Self {
        Self
    }
}

impl HttpClient for FetchHttpClient {
    fn execute(&self, request: HttpRequest, events: Sender<HttpEvent>) -> Box<dyn HttpOperation> {
        let headers = Array::new();
        for header in request.headers {
            headers.push(&Array::of2(
                &JsValue::from_str(&header.name),
                &JsValue::from_str(&header.value),
            ));
        }
        let range = request
            .range
            .map(|range| format!("bytes={}-{}", range.start, range.end_inclusive()));
        let head_events = events.clone();
        let on_head = Closure::new(move |value: JsValue| {
            let status = js_sys::Reflect::get(&value, &JsValue::from_str("status"))
                .ok()
                .and_then(|status| status.as_f64())
                .unwrap_or_default() as u16;
            let content_range = js_sys::Reflect::get(&value, &JsValue::from_str("contentRange"))
                .ok()
                .and_then(|range| range.as_string());
            let _ = head_events.send(HttpEvent::Started(HttpResponseHead {
                status,
                content_range,
            }));
        });
        let chunk_events = events.clone();
        let on_chunk = Closure::new(move |value: JsValue| {
            if let Ok(chunk) = value.dyn_into::<Uint8Array>() {
                let _ = chunk_events.send(HttpEvent::Chunk(bytes::Bytes::from(chunk.to_vec())));
            }
        });
        let complete_events = events.clone();
        let on_complete = Closure::new(move || {
            let _ = complete_events.send(HttpEvent::Complete);
        });
        let on_error = Closure::new(move |kind: String| {
            let error = match kind.as_str() {
                "timeout" => HttpError::Timeout,
                "cancelled" => HttpError::Cancelled,
                "redirect" => HttpError::RedirectRejected,
                "streaming" => HttpError::StreamingUnsupported,
                _ => HttpError::Transport("browser Fetch failed".to_owned()),
            };
            let _ = events.send(HttpEvent::Failed(error));
        });
        let controller = start_fetch(
            request.url.as_str(),
            headers,
            range,
            request.timeout.as_secs_f64() * 1000.0,
            &on_head,
            &on_chunk,
            &on_complete,
            &on_error,
        );
        Box::new(FetchHttpOperation {
            controller,
            _on_head: on_head,
            _on_chunk: on_chunk,
            _on_complete: on_complete,
            _on_error: on_error,
        })
    }
}

struct FetchHttpOperation {
    controller: AbortController,
    _on_head: Closure<dyn FnMut(JsValue)>,
    _on_chunk: Closure<dyn FnMut(JsValue)>,
    _on_complete: Closure<dyn FnMut()>,
    _on_error: Closure<dyn FnMut(String)>,
}

impl HttpOperation for FetchHttpOperation {
    fn cancel(&self) {
        self.controller.abort();
    }
}

impl Drop for FetchHttpOperation {
    fn drop(&mut self) {
        self.controller.abort();
    }
}

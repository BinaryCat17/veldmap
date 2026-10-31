use std::{
    rc::Rc,
    sync::mpsc::{Receiver, channel},
    time::Duration,
};

use bytes::Bytes;
use url::Url;
use veldmap_core::http::{
    ByteRange, HttpClient, HttpError, HttpEvent, HttpHeader, HttpOperation, HttpRequest,
};

const STEPS: usize = 6;

pub struct NetworkScenario {
    client: Rc<dyn HttpClient>,
    base: Option<Url>,
    active: Option<ActiveRequest>,
    step: usize,
    phase: usize,
    continuation: Option<String>,
    report: NetworkReport,
}

struct ActiveRequest {
    operation: Box<dyn HttpOperation>,
    events: Receiver<HttpEvent>,
    started_ms: f64,
    cancel_requested_ms: Option<f64>,
    status: Option<u16>,
    body: Vec<u8>,
}

#[derive(Default)]
struct NetworkReport {
    state: &'static str,
    error: Option<String>,
    completed_steps: usize,
    range_bytes: usize,
    refreshed: bool,
    continuation_entries: usize,
    timeout_observed: bool,
    redirect_rejected: bool,
    cancel_ms: f64,
    max_buffered_bytes: usize,
}

impl NetworkScenario {
    pub fn new(client: Rc<dyn HttpClient>) -> Self {
        Self {
            client,
            base: fixture_base_url(),
            active: None,
            step: 0,
            phase: 0,
            continuation: None,
            report: NetworkReport {
                state: "idle",
                ..Default::default()
            },
        }
    }

    pub fn poll(&mut self) {
        if self.base.is_none() || matches!(self.report.state, "passed" | "failed") {
            return;
        }
        self.report.state = "running";
        if self.active.is_none() {
            self.start_step();
        }
        let events = self
            .active
            .as_mut()
            .map(|active| active.events.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for event in events {
            if matches!(self.report.state, "failed") {
                break;
            }
            self.handle_event(event);
        }
        if self.report.state == "running"
            && self.step < STEPS
            && self
                .active
                .as_ref()
                .is_some_and(|active| now_ms() - active.started_ms > 10_000.0)
        {
            self.fail("HTTP scenario step exceeded 10 seconds");
        }
    }

    pub fn running(&self) -> bool {
        self.report.state == "running"
    }

    pub fn label(&self) -> String {
        match self.report.state {
            "idle" => "HTTP checks are not configured".to_owned(),
            "running" => format!("HTTP checks: step {} of {STEPS}", self.step + 1),
            "passed" => "HTTP checks passed".to_owned(),
            "failed" => format!(
                "HTTP checks failed: {}",
                self.report.error.as_deref().unwrap_or("unknown error")
            ),
            _ => unreachable!(),
        }
    }

    pub fn json(&self) -> String {
        let error = self
            .report
            .error
            .as_deref()
            .map(crate::smoke::json_string)
            .unwrap_or_else(|| "null".to_owned());
        format!(
            "{{\"state\":{},\"error\":{},\"completed_steps\":{},\"range_bytes\":{},\"refreshed\":{},\"continuation_entries\":{},\"timeout_observed\":{},\"redirect_rejected\":{},\"cancel_ms\":{},\"max_buffered_bytes\":{}}}",
            crate::smoke::json_string(self.report.state),
            error,
            self.report.completed_steps,
            self.report.range_bytes,
            self.report.refreshed,
            self.report.continuation_entries,
            self.report.timeout_observed,
            self.report.redirect_rejected,
            self.report.cancel_ms,
            self.report.max_buffered_bytes,
        )
    }

    fn start_step(&mut self) {
        if self.step >= STEPS {
            self.report.state = "passed";
            return;
        }
        let base = self.base.as_ref().expect("fixture base checked");
        let result = match self.step {
            0 => self.start_request(
                base.join("/cdse/range"),
                Some(ByteRange::new(64, 4096).expect("valid range")),
                None,
                Duration::from_secs(2),
            ),
            1 => {
                let signature = if self.phase == 0 {
                    "expired"
                } else {
                    "current"
                };
                self.start_request(
                    base.join("/cdse/expiring"),
                    Some(ByteRange::new(0, 1024).expect("valid range")),
                    Some(format!("Bearer fixture-{signature}")),
                    Duration::from_secs(2),
                )
            }
            2 => {
                let path = match &self.continuation {
                    Some(token) => format!("/s3/list?list-type=2&continuation-token={token}"),
                    None => "/s3/list?list-type=2".to_owned(),
                };
                self.start_request(base.join(&path), None, None, Duration::from_secs(2))
            }
            3 => self.start_request(
                base.join("/timeout"),
                None,
                None,
                Duration::from_millis(200),
            ),
            4 => self.start_request(
                base.join("/signed-redirect"),
                None,
                Some("Bearer fixture-current".to_owned()),
                Duration::from_secs(2),
            ),
            5 => self.start_request(
                base.join("/slow-stream"),
                Some(ByteRange::new(0, 1024 * 1024).expect("valid range")),
                None,
                Duration::from_secs(8),
            ),
            _ => unreachable!(),
        };
        if let Err(error) = result {
            self.fail(&error.to_string());
        }
    }

    fn start_request(
        &mut self,
        url: Result<Url, url::ParseError>,
        range: Option<ByteRange>,
        authorization: Option<String>,
        timeout: Duration,
    ) -> Result<(), HttpError> {
        let url = url.map_err(|_| HttpError::InvalidUrl)?;
        let mut request = HttpRequest::get(url)?.with_timeout(timeout);
        if let Some(range) = range {
            request = request.with_range(range);
        }
        if let Some(authorization) = authorization {
            request = request.with_header(HttpHeader::new("authorization", authorization)?);
        }
        let (sender, events) = channel();
        let operation = self.client.execute(request, sender);
        self.active = Some(ActiveRequest {
            operation,
            events,
            started_ms: now_ms(),
            cancel_requested_ms: None,
            status: None,
            body: Vec::new(),
        });
        Ok(())
    }

    fn handle_event(&mut self, event: HttpEvent) {
        match event {
            HttpEvent::Started(head) => {
                if let Some(active) = &mut self.active {
                    active.status = Some(head.status);
                }
            }
            HttpEvent::Chunk(chunk) => {
                if self.step == 5 {
                    self.cancel_stream();
                } else if let Err(error) = self.append_chunk(chunk) {
                    self.fail(&error);
                }
            }
            HttpEvent::Complete => self.complete_request(),
            HttpEvent::Failed(HttpError::Timeout) if self.step == 3 => {
                self.report.timeout_observed = true;
                self.finish_step();
            }
            HttpEvent::Failed(HttpError::RedirectRejected) if self.step == 4 => {
                self.report.redirect_rejected = true;
                self.finish_step();
            }
            HttpEvent::Failed(HttpError::Cancelled) if self.step == 5 => {
                let elapsed = self
                    .active
                    .as_ref()
                    .and_then(|active| active.cancel_requested_ms)
                    .map(|started| now_ms() - started)
                    .unwrap_or_default();
                self.report.cancel_ms = elapsed.round();
                self.finish_step();
            }
            HttpEvent::Failed(error) => self.fail(&error.to_string()),
        }
    }

    fn append_chunk(&mut self, chunk: Bytes) -> Result<(), String> {
        let limit = match self.step {
            0 => 4096,
            1 => 1024,
            2 => 64 * 1024,
            _ => 1024,
        };
        let active = self.active.as_mut().ok_or("chunk without active request")?;
        if active.body.len() + chunk.len() > limit {
            return Err(format!("response exceeded {limit}-byte bound"));
        }
        active.body.extend_from_slice(&chunk);
        self.report.max_buffered_bytes = self.report.max_buffered_bytes.max(active.body.len());
        Ok(())
    }

    fn complete_request(&mut self) {
        let Some(active) = &self.active else {
            return;
        };
        let status = active.status.unwrap_or_default();
        let body = active.body.clone();
        match (self.step, self.phase, status) {
            (0, 0, 206) => {
                if let Err(error) = validate_fixture(&body, 64) {
                    self.fail(&error);
                    return;
                }
                self.report.range_bytes = body.len();
                self.finish_step();
            }
            (1, 0, 403) => {
                self.phase = 1;
                self.active = None;
            }
            (1, 1, 206) => {
                if let Err(error) = validate_fixture(&body, 0) {
                    self.fail(&error);
                    return;
                }
                self.report.refreshed = true;
                self.finish_step();
            }
            (2, 0, 200) => {
                let text = String::from_utf8_lossy(&body);
                let Some(token) = xml_value(&text, "NextContinuationToken") else {
                    self.fail("first S3 fixture page has no continuation token");
                    return;
                };
                self.report.continuation_entries += text.matches("<Key>").count();
                self.continuation = Some(token.to_owned());
                self.phase = 1;
                self.active = None;
            }
            (2, 1, 200) => {
                let text = String::from_utf8_lossy(&body);
                if xml_value(&text, "NextContinuationToken").is_some() {
                    self.fail("S3 fixture continuation did not terminate");
                    return;
                }
                self.report.continuation_entries += text.matches("<Key>").count();
                self.finish_step();
            }
            (5, 1, _) => {}
            _ => self.fail(&format!(
                "unexpected HTTP status {status} at step {}",
                self.step + 1
            )),
        }
    }

    fn cancel_stream(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        if active.cancel_requested_ms.is_none() {
            active.cancel_requested_ms = Some(now_ms());
            active.operation.cancel();
            self.phase = 1;
        }
    }

    fn finish_step(&mut self) {
        self.active = None;
        self.phase = 0;
        self.step += 1;
        self.report.completed_steps = self.step;
        if self.step == STEPS {
            self.report.state = "passed";
        }
    }

    fn fail(&mut self, error: &str) {
        if let Some(active) = &self.active {
            active.operation.cancel();
        }
        self.active = None;
        self.report.state = "failed";
        self.report.error = Some(error.to_owned());
    }
}

fn validate_fixture(body: &[u8], offset: usize) -> Result<(), String> {
    let valid = body
        .iter()
        .enumerate()
        .all(|(index, byte)| *byte == fixture_byte(offset + index));
    if valid {
        Ok(())
    } else {
        Err("CDSE fixture payload diverged".to_owned())
    }
}

fn fixture_byte(index: usize) -> u8 {
    ((index * 31 + 17) % 251) as u8
}

fn xml_value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let start = text.find(&format!("<{name}>"))? + name.len() + 2;
    let end = text[start..].find(&format!("</{name}>"))? + start;
    Some(&text[start..end])
}

#[cfg(not(target_arch = "wasm32"))]
fn fixture_base_url() -> Option<Url> {
    std::env::var("VELDMAP_FIXTURE_BASE_URL")
        .ok()
        .and_then(|url| Url::parse(&url).ok())
}

#[cfg(target_arch = "wasm32")]
fn fixture_base_url() -> Option<Url> {
    let location = web_sys::window()?.location();
    let url = Url::parse(&location.href().ok()?).ok()?;
    url.query_pairs()
        .find(|(name, _)| name == "fixture")
        .and_then(|(_, value)| Url::parse(&value).ok())
}

#[cfg(not(target_arch = "wasm32"))]
fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

#[cfg(target_arch = "wasm32")]
fn now_ms() -> f64 {
    js_sys::Date::now()
}

//! Push to the Timeless metrics, logs, and traces planes.
//!
//! This is the sink the canvas reads from: the planes own their databases,
//! and everything else reaches them over HTTP.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

use crate::encode::{ndjson, otlp_json, prometheus_text};

use super::{Sink, Tick};

#[derive(Clone)]
pub struct HttpOptions {
    pub metrics_url: String,
    pub logs_url: String,
    pub traces_url: String,
    /// Bearer token, for planes started with authentication required.
    pub token: Option<String>,
    pub timeout: Duration,
    /// Ticks kept while a plane is unreachable. At a ten-second interval
    /// the default holds an hour.
    pub backlog: usize,
}

impl std::fmt::Debug for HttpOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpOptions")
            .field("metrics_url", &self.metrics_url)
            .field("logs_url", &self.logs_url)
            .field("traces_url", &self.traces_url)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("timeout", &self.timeout)
            .field("backlog", &self.backlog)
            .finish()
    }
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            metrics_url: "http://127.0.0.1:8428".into(),
            logs_url: "http://127.0.0.1:9428".into(),
            traces_url: "http://127.0.0.1:10428".into(),
            token: None,
            timeout: Duration::from_secs(5),
            backlog: 360,
        }
    }
}

/// Whether what is sent to `url` can be read on the way: plain HTTP to
/// anywhere but this host.
fn in_the_clear(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    !(host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()))
}

/// The bodies waiting for one plane, and how it has been answering.
struct Queue {
    name: &'static str,
    endpoint: String,
    content_type: &'static str,
    pending: VecDeque<String>,
    bytes: usize,
    /// Failures in a row, and when it is next asked.
    failures: u32,
    retry_at: Option<Instant>,
    dropped: u64,
    refused: u64,
}

/// Bytes a plane's waiting bodies may take, whatever the count: a busy
/// host's tick of samples is half a megabyte.
const QUEUE_BYTES: usize = 64 << 20;
/// The longest wait before an unanswering plane is asked again.
const BACKOFF_MAX: Duration = Duration::from_secs(300);

impl Queue {
    fn new(name: &'static str, endpoint: String, content_type: &'static str) -> Self {
        Self {
            name,
            endpoint,
            content_type,
            pending: VecDeque::new(),
            bytes: 0,
            failures: 0,
            retry_at: None,
            dropped: 0,
            refused: 0,
        }
    }

    fn push(&mut self, body: String, capacity: usize) {
        self.bytes += body.len();
        self.pending.push_back(body);
        while self.pending.len() > capacity || (self.bytes > QUEUE_BYTES && self.pending.len() > 1)
        {
            if let Some(old) = self.pending.pop_front() {
                self.bytes -= old.len();
                self.dropped += 1;
            }
        }
    }
}

/// What became of one post.
enum Posted {
    Taken,
    /// Refused for what it is, not for the plane's state: sending it
    /// again would be refused again.
    Refused(anyhow::Error),
    Failed(anyhow::Error),
}

pub struct HttpSink {
    agent: ureq::Agent,
    token: Option<String>,
    queues: [Queue; 3],
    capacity: usize,
    /// Bytes of each plane's bodies encoded so far.
    encoded: [u64; 3],
}

impl HttpSink {
    pub fn new(options: HttpOptions) -> Self {
        let agent = ureq::AgentBuilder::new().timeout(options.timeout).build();
        if options.token.is_some() {
            for base in [&options.metrics_url, &options.logs_url, &options.traces_url] {
                if in_the_clear(base) {
                    eprintln!(
                        "timeless-acct: the token is sent to {base} in the clear; \
                         anyone on the way can read it (https:// is not)"
                    );
                }
            }
        }
        let url = |base: &str, path: &str| format!("{}{path}", base.trim_end_matches('/'));
        Self {
            agent,
            encoded: [0; 3],
            token: options.token,
            queues: [
                Queue::new(
                    "metrics",
                    url(&options.metrics_url, "/api/v1/import/prometheus"),
                    "text/plain",
                ),
                Queue::new(
                    "logs",
                    url(&options.logs_url, "/insert/jsonline"),
                    "application/x-ndjson",
                ),
                Queue::new(
                    "traces",
                    url(&options.traces_url, "/insert/opentelemetry/v1/traces"),
                    "application/json",
                ),
            ],
            capacity: options.backlog.max(1),
        }
    }

    fn post(agent: &ureq::Agent, token: Option<&str>, queue: &Queue, body: &str) -> Posted {
        let url = &queue.endpoint;
        let mut request = agent.post(url).set("Content-Type", queue.content_type);
        if let Some(token) = token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.send_string(body) {
            Ok(_) => Posted::Taken,
            Err(ureq::Error::Status(code, response)) => {
                let detail = response.into_string().unwrap_or_default();
                // A compromised plane could answer with gigabytes; what is
                // logged is the head of it.
                let detail: String = detail.chars().take(500).collect();
                let error = anyhow!("{url} answered {code}: {}", detail.trim());
                // A request the plane will not take as it is: malformed,
                // too large, or not allowed. A timeout, too many at once,
                // and the plane's own failures are worth asking again.
                if (400..500).contains(&code) && code != 408 && code != 429 {
                    Posted::Refused(error)
                } else {
                    Posted::Failed(error)
                }
            }
            Err(error) => Posted::Failed(anyhow!("{url}: {error}")),
        }
    }

    /// Send what is waiting, oldest first, each plane on its own: one that
    /// is down keeps none of the others waiting. A plane that fails is
    /// asked again after a wait that doubles, to five minutes; a body it
    /// refuses for what it is is dropped, and the rest are sent.
    fn drain(&mut self) -> Result<()> {
        let now = Instant::now();
        let mut errors = Vec::new();
        for queue in &mut self.queues {
            if queue.retry_at.is_some_and(|at| now < at) {
                continue;
            }
            while let Some(body) = queue.pending.front() {
                match Self::post(&self.agent, self.token.as_deref(), queue, body) {
                    Posted::Taken => {
                        queue.failures = 0;
                        queue.retry_at = None;
                    }
                    Posted::Refused(error) => {
                        queue.refused += 1;
                        errors.push(format!("{error} (dropped)"));
                    }
                    Posted::Failed(error) => {
                        queue.failures += 1;
                        let wait = Duration::from_secs(5)
                            .saturating_mul(1 << queue.failures.min(6))
                            .min(BACKOFF_MAX);
                        queue.retry_at = Some(now + wait);
                        errors.push(format!(
                            "{error} ({} waiting for {}, {} dropped so far; again in {}s)",
                            queue.pending.len(),
                            queue.name,
                            queue.dropped,
                            wait.as_secs()
                        ));
                        break;
                    }
                }
                if let Some(sent) = queue.pending.pop_front() {
                    queue.bytes -= sent.len();
                }
            }
        }
        match errors.len() {
            0 => Ok(()),
            _ => Err(anyhow!(errors.join("; "))),
        }
    }
}

impl Sink for HttpSink {
    fn write(&mut self, host: &str, tick: &Tick) -> Result<()> {
        // Every sample, record, and span carries its own time, so one that
        // waits in the backlog is stored at the time it was taken.
        let capacity = self.capacity;
        let [metrics, logs, traces] = &mut self.queues;
        if !tick.metrics.samples.is_empty() {
            let body = prometheus_text(host, tick.metrics);
            self.encoded[0] += body.len() as u64;
            metrics.push(body, capacity);
        }
        if !tick.events.is_empty() {
            let body = ndjson(host, tick.events);
            self.encoded[1] += body.len() as u64;
            logs.push(body, capacity);
        }
        if !tick.spans.is_empty() {
            let body = otlp_json(host, tick.spans);
            self.encoded[2] += body.len() as u64;
            traces.push(body, capacity);
        }
        self.drain()
    }

    fn encoded(&self) -> [Option<u64>; 3] {
        self.encoded.map(Some)
    }

    fn flush(&mut self) -> Result<()> {
        self.drain()
    }

    fn describe(&self) -> String {
        let [metrics, logs, traces] = &self.queues;
        format!(
            "http: {}, {}, and {}",
            metrics.endpoint, logs.endpoint, traces.endpoint
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{labels, Event, Level, MetricBatch, Span};
    use serde_json::Map;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// A plane that answers every post with `status`, and keeps the
    /// bodies it took.
    fn plane(status: u16) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let taken = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&taken);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                if status < 300 {
                    kept.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&body).into());
                }
                let _ = reader.get_mut().write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
            }
        });
        (url, taken)
    }

    /// Where nothing answers.
    fn nowhere() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        url
    }

    fn tick_bodies() -> (MetricBatch, Vec<Event>) {
        let mut metrics = MetricBatch::new(1_753_000_000);
        metrics.push("sys_load1", &labels(vec![]), 1.0);
        let events = vec![Event {
            ts_us: 1_753_000_000_000_000,
            level: Level::Info,
            message: "exit".into(),
            fields: Map::new(),
        }];
        (metrics, events)
    }

    #[test]
    fn a_plane_that_is_down_keeps_none_of_the_others_waiting() {
        let (metrics_url, metrics_taken) = plane(200);
        let (logs_url, logs_taken) = plane(200);
        let mut sink = HttpSink::new(HttpOptions {
            metrics_url,
            logs_url,
            traces_url: nowhere(),
            timeout: Duration::from_secs(2),
            ..HttpOptions::default()
        });
        let (metrics, events) = tick_bodies();
        let span = Span {
            trace_id: [1; 16],
            span_id: [1; 8],
            parent_span_id: None,
            name: "make".into(),
            unit: "build.service".into(),
            ok: Some(true),
            ending: String::new(),
            start_ns: 1_753_000_000_000_000_000,
            duration_ns: 1_000_000_000,
            attributes: Map::new(),
        };
        for round in 0..3 {
            let error = sink
                .write(
                    "host-a",
                    &Tick {
                        metrics: &metrics,
                        events: &events,
                        spans: std::slice::from_ref(&span),
                    },
                )
                .err();
            // Traces is down, and said to be; then not asked again, nor
            // said to be down again, until its wait is over.
            assert_eq!(error.is_some(), round == 0, "{error:?}");
        }
        assert_eq!(metrics_taken.lock().unwrap().len(), 3);
        assert_eq!(logs_taken.lock().unwrap().len(), 3);
        let [_, _, traces] = &sink.queues;
        assert_eq!(traces.pending.len(), 3);
        assert_eq!(traces.failures, 1, "asked again before its wait was over");
    }

    #[test]
    fn a_body_refused_for_what_it_is_is_dropped_and_the_rest_sent() {
        let (metrics_url, _) = plane(400);
        let mut sink = HttpSink::new(HttpOptions {
            metrics_url,
            logs_url: nowhere(),
            traces_url: nowhere(),
            timeout: Duration::from_secs(2),
            ..HttpOptions::default()
        });
        let (metrics, _) = tick_bodies();
        let error = sink
            .write(
                "host-a",
                &Tick {
                    metrics: &metrics,
                    events: &[],
                    spans: &[],
                },
            )
            .unwrap_err();
        assert!(format!("{error}").contains("400"), "{error}");
        let [queue, _, _] = &sink.queues;
        assert!(queue.pending.is_empty());
        assert_eq!(queue.refused, 1);
        assert_eq!(queue.retry_at, None);
    }

    #[test]
    fn a_token_in_the_clear_is_one_sent_by_plain_http_off_this_host() {
        assert!(in_the_clear("http://planes.example:8428"));
        assert!(in_the_clear("http://10.0.0.5"));
        assert!(!in_the_clear("http://127.0.0.1:8428"));
        assert!(!in_the_clear("http://localhost:9428/"));
        assert!(!in_the_clear("http://[::1]:10428"));
        assert!(!in_the_clear("https://planes.example"));
    }

    #[test]
    fn what_waits_is_bounded_by_count_and_by_bytes() {
        let mut queue = Queue::new("logs", String::new(), "");
        for n in 0..10 {
            queue.push(format!("{n}"), 4);
        }
        assert_eq!(queue.pending, ["6", "7", "8", "9"]);
        assert_eq!(queue.dropped, 6);
        queue.push("x".repeat(QUEUE_BYTES), 100);
        // The newest is kept, whatever its size.
        assert_eq!(queue.pending.len(), 1);
        assert_eq!(queue.bytes, QUEUE_BYTES);
    }
}

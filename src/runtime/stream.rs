//! Streamed responses: a request with the `stream` modifier returns once its headers are in,
//! and a thread reads the body as it arrives. `r.events` (for `text/event-stream`) or
//! `r.lines` (anything else) is a handle to what has arrived so far.
//!
//! The thread only reads and parses; everything that touches Rhai values happens on the test's
//! thread, when the test reads from the handle. Closing the handle (`close()`, or dropping the
//! last copy of it) sets a flag that ends the thread's read within 100 ms (see `early::CANCEL`),
//! so an endless stream doesn't keep its connection open.

use super::value::{self, map_of};
use super::{Exchange, Failure, Shared};
use rhai::{Array, Dynamic, Engine, EvalAltResult, FnPtr, Map, NativeCallContext};
use std::cell::Cell;
use std::io::Read;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

type R<T> = Result<T, Box<EvalAltResult>>;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// `text/event-stream`: events separated by blank lines.
    Events,
    /// Anything else: one item per line (NDJSON, plain chunked output).
    Lines,
}

impl Kind {
    pub fn field(self) -> &'static str {
        match self {
            Kind::Events => "events",
            Kind::Lines => "lines",
        }
    }
    fn item(self) -> &'static str {
        match self {
            Kind::Events => "event",
            Kind::Lines => "line",
        }
    }
}

/// An event or a line, as the reader thread parsed it.
#[derive(Clone)]
struct Item {
    /// Milliseconds since the request was sent.
    at: u64,
    event: Option<String>,
    id: Option<String>,
    data: String,
}

/// One server-sent event block: `(event, data, id)`; `None` for a block without data
/// (a comment, a lone `id:`).
pub fn sse_block(block: &str) -> Option<(String, String, Option<String>)> {
    let mut event = String::from("message");
    let mut data: Vec<&str> = Vec::new();
    let mut id = None;
    for line in block.lines() {
        if line.starts_with(':') {
            continue;
        }
        let (field, val) = line.split_once(':').unwrap_or((line, ""));
        let val = val.strip_prefix(' ').unwrap_or(val);
        match field {
            "event" => event = val.to_string(),
            "data" => data.push(val),
            "id" => id = Some(val.to_string()),
            _ => {}
        }
    }
    (!data.is_empty()).then(|| (event, data.join("\n"), id))
}

enum End {
    /// The server finished the response.
    Done,
    /// The test closed the stream.
    Closed,
    /// Reading failed: the connection broke off.
    Failed(String),
}

#[derive(Default)]
struct State {
    items: Vec<Item>,
    end: Option<End>,
    /// The body so far, for `text()` and reports.
    bytes: Vec<u8>,
}

struct Inner {
    state: Mutex<State>,
    arrived: Condvar,
    cancel: Arc<AtomicBool>,
}

/// The test's handle. Copies share the read position; when the last one goes, the stream
/// closes.
#[derive(Clone)]
pub struct Stream(Rc<Handle>);

struct Handle {
    inner: Arc<Inner>,
    kind: Kind,
    /// Items `next` and `wait_for` have read so far.
    read: Cell<usize>,
    /// The request and response headers, for failure reports.
    exchange: Exchange,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
    }
}

/// Start reading `body` on a thread. `started` is when the request was sent.
pub fn start(body: ureq::Body, kind: Kind, started: Instant, exchange: Exchange) -> Stream {
    let inner = Arc::new(Inner {
        state: Mutex::new(State::default()),
        arrived: Condvar::new(),
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let thread_inner = inner.clone();
    std::thread::spawn(move || read(body, kind, started, &thread_inner));
    Stream(Rc::new(Handle {
        inner,
        kind,
        read: Cell::new(0),
        exchange,
    }))
}

fn read(body: ureq::Body, kind: Kind, started: Instant, inner: &Inner) {
    super::early::CANCEL.with(|c| *c.borrow_mut() = Some(inner.cancel.clone()));
    let mut reader = body.into_with_config().limit(u64::MAX).reader();
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    let end = loop {
        match reader.read(&mut buf) {
            Ok(0) => break End::Done,
            Ok(n) => {
                let at = started.elapsed().as_millis() as u64;
                pending.extend_from_slice(&buf[..n]);
                let items = split(kind, &mut pending, at, false);
                let mut state = inner.state.lock().unwrap();
                state.bytes.extend_from_slice(&buf[..n]);
                state.items.extend(items);
                drop(state);
                inner.arrived.notify_all();
            }
            Err(_) if inner.cancel.load(Ordering::SeqCst) => break End::Closed,
            Err(e) => break End::Failed(e.to_string()),
        }
    };
    let at = started.elapsed().as_millis() as u64;
    let rest = split(kind, &mut pending, at, true);
    let mut state = inner.state.lock().unwrap();
    state.items.extend(rest);
    state.end = Some(end);
    drop(state);
    inner.arrived.notify_all();
}

/// Take the complete items off the front of `pending`; at the end of the stream, the rest too.
fn split(kind: Kind, pending: &mut Vec<u8>, at: u64, last: bool) -> Vec<Item> {
    // CRLF and a lone CR end a line, as LF does (the SSE format allows all three). A CR at the
    // very end may be half of a CRLF, so it waits for the next read.
    let n = pending.len();
    let mut normal: Vec<u8> = Vec::with_capacity(n);
    for (i, &b) in pending.iter().enumerate() {
        match b {
            b'\r' if pending.get(i + 1) == Some(&b'\n') => {}
            b'\r' if i + 1 == n && !last => normal.push(b'\r'),
            b'\r' => normal.push(b'\n'),
            _ => normal.push(b),
        }
    }
    *pending = normal;
    let separator: &[u8] = match kind {
        Kind::Events => b"\n\n",
        Kind::Lines => b"\n",
    };
    let mut items = Vec::new();
    let mut push = |chunk: &[u8]| {
        let text = String::from_utf8_lossy(chunk);
        match kind {
            Kind::Events => {
                if let Some((event, data, id)) = sse_block(&text) {
                    items.push(Item {
                        at,
                        event: Some(event),
                        id,
                        data,
                    });
                }
            }
            Kind::Lines => items.push(Item {
                at,
                event: None,
                id: None,
                data: text.into_owned(),
            }),
        }
    };
    while let Some(p) = pending
        .windows(separator.len())
        .position(|w| w == separator)
    {
        let chunk: Vec<u8> = pending.drain(..p + separator.len()).take(p).collect();
        push(&chunk);
    }
    if last && !pending.iter().all(u8::is_ascii_whitespace) {
        let chunk = std::mem::take(pending);
        push(&chunk);
    }
    items
}

impl Item {
    fn to_dynamic(&self) -> Dynamic {
        let data = match serde_json::from_str::<serde_json::Value>(&self.data) {
            Ok(json) => value::from_json(&json),
            Err(_) => self.data.clone().into(),
        };
        let mut map = map_of([("data", data), ("at", (self.at as i64).into())]);
        match &self.event {
            Some(event) => {
                map.insert("event".into(), event.clone().into());
                map.insert(
                    "id".into(),
                    self.id.clone().map_or(Dynamic::UNIT, Dynamic::from),
                );
            }
            None => {
                map.insert("text".into(), self.data.clone().into());
            }
        }
        map.into()
    }

    /// For reports: `[  12 ms] chat {"token":"Hi"}`.
    fn line(&self) -> String {
        match &self.event {
            Some(event) => format!("[{:>6} ms] {event}: {}", self.at, self.data),
            None => format!("[{:>6} ms] {}", self.at, self.data),
        }
    }
}

impl Stream {
    pub fn close(&self) {
        self.0.inner.cancel.store(true, Ordering::SeqCst);
    }

    fn ended(&self) -> bool {
        self.0.inner.state.lock().unwrap().end.is_some()
    }

    fn seen(&self) -> Array {
        let state = self.0.inner.state.lock().unwrap();
        state.items.iter().map(Item::to_dynamic).collect()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.inner.state.lock().unwrap().bytes).into_owned()
    }

    /// A failure with the exchange, its response body being what arrived so far.
    fn failure(&self, message: String) -> Box<EvalAltResult> {
        let state = self.0.inner.state.lock().unwrap();
        let mut exchange = self.0.exchange.clone();
        let mut body: Vec<String> = state.items.iter().map(Item::line).collect();
        body.push(match &state.end {
            None => "(still open)".into(),
            Some(End::Done) => "(the stream ended)".into(),
            Some(End::Closed) => "(closed)".into(),
            Some(End::Failed(e)) => format!("(reading failed: {e})"),
        });
        exchange.response_body = Some(body.join("\n"));
        let mut f = Failure::new(message);
        f.exchange = Some(Box::new(exchange));
        f.into_err()
    }

    /// Wait until item `index` has arrived or the stream ended; `Ok(None)` at its end.
    fn wait(&self, shared: &Shared, index: usize, within: Duration, what: &str) -> R<Option<Item>> {
        let deadline = Instant::now() + within;
        let mut state = self.0.inner.state.lock().unwrap();
        loop {
            if let Some(item) = state.items.get(index) {
                return Ok(Some(item.clone()));
            }
            match &state.end {
                Some(End::Failed(e)) => {
                    let e = e.clone();
                    drop(state);
                    return Err(self.failure(format!("reading the stream failed: {e}")));
                }
                Some(_) => return Ok(None),
                None => {}
            }
            let now = Instant::now();
            let stop = super::request::stop_reason(shared)
                .map(str::to_string)
                .or_else(|| {
                    (now >= deadline)
                        .then(|| format!("no {what} within {}", crate::testing::humantime(within)))
                });
            if let Some(why) = stop {
                drop(state);
                return Err(self.failure(why));
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            state = self.0.inner.arrived.wait_timeout(state, slice).unwrap().0;
        }
    }

    fn next(&self, shared: &Shared, within: Duration) -> R<Dynamic> {
        let i = self.0.read.get();
        let what = format!(
            "{} after {i} {}",
            self.0.kind.item(),
            plural(i, self.0.kind)
        );
        let what = if i == 0 {
            self.0.kind.item().to_string()
        } else {
            what
        };
        match self.wait(shared, i, within, &what)? {
            Some(item) => {
                self.0.read.set(i + 1);
                Ok(item.to_dynamic())
            }
            None => Ok(Dynamic::UNIT),
        }
    }

    fn wait_for(
        &self,
        shared: &Shared,
        ncx: &NativeCallContext,
        f: &FnPtr,
        within: Duration,
    ) -> R<Dynamic> {
        let started = Instant::now();
        let what = format!("{} that matches", self.0.kind.item());
        loop {
            let left = within.saturating_sub(started.elapsed());
            let i = self.0.read.get();
            let Some(item) = (match self.wait(shared, i, left, &what) {
                Err(_) if started.elapsed() >= within => {
                    let n = self.0.inner.state.lock().unwrap().items.len();
                    return Err(self.failure(format!(
                        "no {what} within {} ({n} {} arrived)",
                        crate::testing::humantime(within),
                        plural(n, self.0.kind)
                    )));
                }
                other => other?,
            }) else {
                let article = match self.0.kind {
                    Kind::Events => "an",
                    Kind::Lines => "a",
                };
                return Err(self.failure(format!("the stream ended without {article} {what}")));
            };
            self.0.read.set(i + 1);
            let v = item.to_dynamic();
            let hit = f.call_within_context::<Dynamic>(ncx, (v.clone(),))?;
            match hit.as_bool() {
                Ok(true) => return Ok(v),
                Ok(false) => {}
                Err(_) => {
                    return Err(Failure::new(format!(
                        "`wait_for`'s function must give true or false, got {}",
                        value::display(&hit)
                    ))
                    .into_err());
                }
            }
        }
    }

    fn read_all(&self, shared: &Shared, within: Duration) -> R<Array> {
        let started = Instant::now();
        loop {
            if self.ended() {
                self.0
                    .read
                    .set(self.0.inner.state.lock().unwrap().items.len());
                return Ok(self.seen());
            }
            let left = within.saturating_sub(started.elapsed());
            let i = self.0.inner.state.lock().unwrap().items.len();
            match self.wait(shared, i, left, "end of the stream") {
                Ok(_) => {}
                Err(_) if started.elapsed() >= within => {
                    return Err(self.failure(format!(
                        "the stream didn't end within {}",
                        crate::testing::humantime(within)
                    )));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn plural(n: usize, kind: Kind) -> String {
    match (n, kind) {
        (1, _) => kind.item().to_string(),
        (_, Kind::Events) => "events".into(),
        (_, Kind::Lines) => "lines".into(),
    }
}

/// `within:` from named options, defaulting to the request timeout.
fn within(shared: &Shared, opts: &mut Map, call: &str) -> R<Duration> {
    let w = match opts.remove("within") {
        Some(v) => crate::testing::parse_duration(&v)?,
        None => shared.config.request_timeout,
    };
    if let Some(k) = opts.keys().find(|k| !k.starts_with('_')) {
        return Err(Failure::new(format!("`{call}` takes `within`, not `{k}`")).into_err());
    }
    Ok(w)
}

pub fn register(engine: &mut Engine, shared: &Rc<Shared>) {
    engine.register_type_with_name::<Stream>("stream");
    engine.register_fn("to_string", |s: &mut Stream| {
        let state = s.0.inner.state.lock().unwrap();
        let n = state.items.len();
        format!(
            "stream({n} {}{})",
            plural(n, s.0.kind),
            if state.end.is_some() { "" } else { " so far" }
        )
    });
    engine.register_fn("to_debug", |s: &mut Stream| {
        let state = s.0.inner.state.lock().unwrap();
        format!(
            "stream({} {})",
            state.items.len(),
            plural(state.items.len(), s.0.kind)
        )
    });
    engine.register_fn("seen", |s: &mut Stream| s.seen());
    engine.register_fn("text", |s: &mut Stream| s.text());
    engine.register_get("ended", |s: &mut Stream| s.ended());
    engine.register_fn("close", |s: &mut Stream| s.close());
    // `r.close()` on the response closes its stream.
    engine.register_fn("close", |m: &mut Map| -> R<()> {
        let stream = ["events", "lines"]
            .iter()
            .find_map(|k| m.get(*k).and_then(|v| v.clone().try_cast::<Stream>()));
        match stream {
            Some(s) => {
                s.close();
                Ok(())
            }
            None => Err(Failure::new(
                "`close` is for streamed responses: requests with the `stream` modifier",
            )
            .into_err()),
        }
    });

    let s = shared.clone();
    engine.register_fn("next", move |st: &mut Stream| {
        st.next(&s, s.config.request_timeout)
    });
    let s = shared.clone();
    engine.register_fn("next__kw", move |st: &mut Stream, mut opts: Map| {
        let w = within(&s, &mut opts, "next")?;
        st.next(&s, w)
    });
    let s = shared.clone();
    engine.register_fn(
        "wait_for",
        move |ncx: NativeCallContext, st: &mut Stream, f: FnPtr| {
            st.wait_for(&s, &ncx, &f, s.config.request_timeout)
        },
    );
    let s = shared.clone();
    engine.register_fn(
        "wait_for__kw",
        move |ncx: NativeCallContext, st: &mut Stream, mut opts: Map| {
            let f = opts
                .remove("_0")
                .and_then(|f| f.try_cast::<FnPtr>())
                .ok_or_else(|| {
                    Failure::new("`wait_for` needs a function: `wait_for(|e| e.event == \"done\")`")
                        .into_err()
                })?;
            let w = within(&s, &mut opts, "wait_for")?;
            st.wait_for(&s, &ncx, &f, w)
        },
    );
    let s = shared.clone();
    engine.register_fn("read_all", move |st: &mut Stream| {
        st.read_all(&s, s.config.request_timeout)
    });
    let s = shared.clone();
    engine.register_fn("read_all__kw", move |st: &mut Stream, mut opts: Map| {
        let w = within(&s, &mut opts, "read_all")?;
        st.read_all(&s, w)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(kind: Kind, chunks: &[&str]) -> Vec<String> {
        let mut pending = Vec::new();
        let mut out = Vec::new();
        for (i, c) in chunks.iter().enumerate() {
            pending.extend_from_slice(c.as_bytes());
            let last = i + 1 == chunks.len();
            out.extend(split(kind, &mut pending, 0, false));
            if last {
                out.extend(split(kind, &mut pending, 0, true));
            }
        }
        out.into_iter()
            .map(|i| format!("{}{}", i.event.map(|e| e + "=").unwrap_or_default(), i.data))
            .collect()
    }

    #[test]
    fn events_across_reads() {
        assert_eq!(
            texts(
                Kind::Events,
                &[
                    "event: a\ndata: 1\n",
                    "\ndata: 2\r",
                    "\n\r\n: ping\n\nda",
                    "ta: 3"
                ]
            ),
            ["a=1", "message=2", "message=3"]
        );
    }

    #[test]
    fn lines_across_reads() {
        assert_eq!(
            texts(Kind::Lines, &["{\"a\":1}\n{\"a\"", ":2}\r\n", "tail"]),
            ["{\"a\":1}", "{\"a\":2}", "tail"]
        );
    }
}

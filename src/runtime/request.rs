//! Request blocks at runtime: binding arguments, rendering, sending, expectations, captures.

use super::builtins::{FileRef, Form, Multipart, parse_sse};
use super::http::{self, Prepared, Received};
use super::undo::UndoAction;
use super::value::{self, RawText, map_of, to_json, to_text};
use super::{Exchange, Failure, ScriptFn, Shared};
use crate::source::Span;
use crate::style;
use crate::syntax::InterpMode;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rhai::{Blob, Dynamic, Engine, EvalAltResult, Map, Scope};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Characters left alone in URL components: RFC 3986 "unreserved".
pub const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub struct ParamRt {
    pub name: String,
    pub default: Option<usize>,
}

pub enum TPart {
    Lit(String),
    Expr {
        unit: usize,
        mode: InterpMode,
        span: Span,
    },
}

pub struct TemplateRt {
    pub parts: Vec<TPart>,
    pub span: Span,
}

pub enum SendRt {
    Json(TemplateRt),
    Raw(TemplateRt),
    Expr(usize),
}

#[derive(Clone)]
pub enum UndoRt {
    Request(Rc<BodyRt>),
    Call(usize),
    /// `undo(|| ...)` in a script, with the unit that defined the closure (none for the library).
    Script(rhai::FnPtr, Option<usize>),
    /// Cleanup a built-in registered, e.g. `write_file(…, undo: true)` restoring a file.
    Native(Rc<dyn Fn() -> Result<(), String>>),
}

pub struct BodyRt {
    /// The method as written; `{{method}}` when templated.
    pub method: String,
    pub method_template: Option<TemplateRt>,
    pub url: TemplateRt,
    pub headers: Vec<(String, TemplateRt)>,
    pub send: Option<SendRt>,
    /// `expect` units (each compiled as an `expect <expr>` statement).
    pub expect: Vec<usize>,
    pub captures: Vec<(String, usize)>,
    pub undo: Option<(UndoRt, Span)>,
    pub span: Span,
    /// `timeout(...)` modifier: a unit evaluating to a duration.
    pub timeout: Option<usize>,
    /// `poll(...)` modifier: repeat the request until a condition holds.
    pub poll: Option<PollRt>,
    /// `stream` modifier: return once the headers are in, and read the body as it arrives.
    pub stream: bool,
}

pub struct PollRt {
    /// An expression evaluated with the response in scope, or a closure called with the response.
    pub cond: usize,
    /// `until`: repeat until `cond` holds. `while`: repeat for `limit`, failing when it doesn't.
    pub mode: PollMode,
    pub every: Option<usize>,
    /// `within` for `until`, `for` for `while`.
    pub limit: Option<usize>,
    /// `stable_for` (with `until`): how long the condition must keep holding.
    pub stable: Option<usize>,
    pub span: Span,
}

#[derive(Clone, Copy, PartialEq)]
pub enum PollMode {
    Until,
    While,
}

impl PollMode {
    pub fn name(self) -> &'static str {
        match self {
            PollMode::Until => "until",
            PollMode::While => "while",
        }
    }
}

pub struct RequestRt {
    pub name: String,
    pub span: Span,
    pub params: Vec<ParamRt>,
    pub body: Rc<BodyRt>,
    /// Source text of the protocol line, for listings.
    pub summary: String,
}

impl RequestRt {
    pub fn required(&self) -> usize {
        self.params
            .iter()
            .take_while(|p| p.default.is_none())
            .count()
    }
}

pub enum Args {
    Positional(Vec<Dynamic>),
    Named(Map),
}

type R<T> = Result<T, Box<EvalAltResult>>;

/// Call a request: the native function behind `@name`.
pub fn call(shared: &Rc<Shared>, engine: &Engine, req: &RequestRt, args: Args) -> R<Dynamic> {
    let mut scope = bind(shared, engine, req, args)?;
    let (mut result, exchange) = match &req.body.poll {
        Some(poll) if poll.mode == PollMode::While => {
            poll_while(shared, engine, req, poll, &mut scope)?
        }
        Some(poll) => poll_until(shared, engine, req, poll, &mut scope)?,
        None => {
            reset_http_flags(shared);
            match perform(shared, engine, &req.body, &mut scope) {
                Ok(ok) => ok,
                Err(e) if shared.state.borrow().last_http_timed_out => {
                    return Err(timed_out(shared, req, &scope, e));
                }
                Err(e) => return Err(e),
            }
        }
    };
    check(shared, engine, &req.body.expect, &mut scope, &exchange)?;
    for (name, unit) in &req.body.captures {
        let v = shared
            .eval(engine, *unit, &mut scope)
            .map_err(|e| with_exchange(shared, e, &exchange))?;
        scope.push_dynamic(name.clone(), v.clone());
        result.insert(name.as_str().into(), v);
    }
    if let Some((undo, span)) = &req.body.undo {
        register_undo(shared, req, undo, *span, &scope, &exchange, &result);
    }
    Ok(result.into())
}

fn reset_http_flags(shared: &Shared) {
    let mut state = shared.state.borrow_mut();
    state.last_http_timed_out = false;
    state.last_http_failed = false;
}

/// A request timed out: the server may still complete it, so register its undo anyway. Undo
/// actions treat "already gone" as success, and one that needs captures from the response
/// will fail and show up in the dirty report.
fn timed_out(
    shared: &Rc<Shared>,
    req: &RequestRt,
    scope: &Scope,
    e: Box<EvalAltResult>,
) -> Box<EvalAltResult> {
    let Some((undo, span)) = &req.body.undo else {
        return e;
    };
    let mut f = shared.to_failure(&e, None);
    let exchange = f.exchange.as_deref().cloned().unwrap_or_default();
    if register_undo(shared, req, undo, *span, scope, &exchange, &Map::new()) {
        f.detail((
            "note".into(),
            "the request timed out, so its outcome is unknown; its undo was registered anyway"
                .into(),
        ));
    }
    f.into_err()
}

/// A `-v` trace line: on stderr, or in the case's log for tests on worker threads.
fn trace(shared: &Shared, line: String) {
    if !shared.config.trace {
        return;
    }
    match shared.current_case().filter(|_| shared.config.trace_in_log) {
        Some(case) => case
            .ctx
            .0
            .borrow_mut()
            .logs
            .push(line.trim_start().to_string()),
        None => eprintln!("{line}"),
    }
}

const POLL_EVERY: Duration = Duration::from_secs(1);
const POLL_WITHIN: Duration = Duration::from_secs(60);

/// `poll(...)`: send the request until `until` holds. Failed connections and timeouts count
/// as "not yet". Returns the response that satisfied the condition, with its scope.
fn poll_until(
    shared: &Rc<Shared>,
    engine: &Engine,
    req: &RequestRt,
    poll: &PollRt,
    scope: &mut Scope<'static>,
) -> R<(Map, Exchange)> {
    let base = scope.clone();
    let mut duration = |unit: Option<usize>, default: Duration| -> R<Duration> {
        let Some(unit) = unit else { return Ok(default) };
        crate::testing::parse_duration(&shared.eval(engine, unit, scope)?)
            .map_err(|e| shared.to_failure(&e, Some(unit)).into_err())
    };
    let every = duration(poll.every, POLL_EVERY)?;
    let within = duration(poll.limit, POLL_WITHIN)?;
    let stable = match poll.stable {
        Some(unit) => Some(duration(Some(unit), Duration::ZERO)?),
        None => None,
    };
    let started = Instant::now();
    let mut attempts = 0;
    let mut any_timed_out = false;
    // `stable_for`: when the condition started to hold without a break, and the longest it did.
    let mut holding_since: Option<Instant> = None;
    let mut longest = Duration::ZERO;
    let mut ever_held = false;
    loop {
        attempts += 1;
        let mut s = base.clone();
        reset_http_flags(shared);
        let last = match perform(shared, engine, &req.body, &mut s) {
            Ok((result, exchange)) => {
                let held = cond_holds(shared, engine, poll, &mut s, &result)
                    .map_err(|e| with_exchange(shared, e, &exchange))?;
                ever_held |= held;
                let settled = match (held, stable) {
                    (false, _) => false,
                    (true, None) => true,
                    (true, Some(stable)) => match holding_since {
                        // The first success of a streak: it has held for no time yet.
                        None => {
                            holding_since = Some(Instant::now());
                            stable.is_zero()
                        }
                        Some(since) => {
                            longest = longest.max(since.elapsed());
                            since.elapsed() >= stable
                        }
                    },
                };
                if settled {
                    *scope = s;
                    return Ok((result, exchange));
                }
                if !held {
                    holding_since = None;
                }
                Err(exchange)
            }
            Err(e) if shared.state.borrow().last_http_failed => {
                any_timed_out |= shared.state.borrow().last_http_timed_out;
                holding_since = None;
                Ok(e)
            }
            Err(e) => return Err(e),
        };
        let elapsed = started.elapsed();
        let gave_up = if elapsed + every > within {
            let times = if attempts == 1 { "time" } else { "times" };
            let what = match stable {
                Some(stable) if ever_held => {
                    let at_most = if longest > Duration::ZERO {
                        format!(" (at most {})", crate::testing::humantime(longest))
                    } else {
                        String::new()
                    };
                    format!(
                        "and `until` held, but never for {} in a row{at_most}",
                        crate::testing::humantime(stable)
                    )
                }
                _ => "but `until` never held".to_string(),
            };
            Some(format!(
                "`{}` polled {attempts} {times} over {}, {what}",
                req.name,
                crate::testing::humantime(elapsed)
            ))
        } else {
            wait(shared, every).err().map(|why| {
                format!(
                    "`{}` was still polling after {attempts} attempts when {why}",
                    req.name
                )
            })
        };
        let Some(message) = gave_up else { continue };
        let mut f = match last {
            Err(exchange) => {
                let mut f = Failure::new(message);
                f.exchange = Some(Box::new(exchange));
                f
            }
            Ok(e) => {
                let mut f = shared.to_failure(&e, None);
                let last = std::mem::replace(&mut f.message, message);
                f.detail(("last attempt".into(), last));
                f
            }
        };
        f.span = Some(poll.span);
        let e = f.into_err();
        return Err(if any_timed_out {
            timed_out(shared, req, &base, e)
        } else {
            e
        });
    }
}

/// `poll(while: ..., for: ...)`: send the request for the whole duration, failing on the first
/// response where `while` doesn't hold. Unlike `until`, a failed connection fails the request:
/// it proves nothing about the condition. Returns the last response.
fn poll_while(
    shared: &Rc<Shared>,
    engine: &Engine,
    req: &RequestRt,
    poll: &PollRt,
    scope: &mut Scope<'static>,
) -> R<(Map, Exchange)> {
    let base = scope.clone();
    let lasting = match poll.limit {
        Some(unit) => crate::testing::parse_duration(&shared.eval(engine, unit, scope)?)
            .map_err(|e| shared.to_failure(&e, Some(unit)).into_err())?,
        None => unreachable!("`while` is checked to come with `for`"),
    };
    let every = match poll.every {
        Some(unit) => crate::testing::parse_duration(&shared.eval(engine, unit, scope)?)
            .map_err(|e| shared.to_failure(&e, Some(unit)).into_err())?,
        None => POLL_EVERY,
    };
    let started = Instant::now();
    let mut attempts = 0;
    loop {
        attempts += 1;
        let mut s = base.clone();
        let (result, exchange) = perform(shared, engine, &req.body, &mut s)?;
        let held = cond_holds(shared, engine, poll, &mut s, &result)
            .map_err(|e| with_exchange(shared, e, &exchange))?;
        let elapsed = started.elapsed();
        if !held {
            let mut f = Failure::new(format!(
                "`while` stopped holding for `{}` after {} ({} {})",
                req.name,
                crate::testing::humantime(elapsed),
                attempts,
                if attempts == 1 { "poll" } else { "polls" },
            ));
            f.exchange = Some(Box::new(exchange));
            f.span = Some(poll.span);
            return Err(f.into_err());
        }
        if elapsed >= lasting {
            *scope = s;
            return Ok((result, exchange));
        }
        if let Err(why) = wait(shared, every.min(lasting - elapsed)) {
            let mut f = Failure::new(format!(
                "`{}` was still polling after {attempts} attempts when {why}",
                req.name
            ));
            f.span = Some(poll.span);
            return Err(f.into_err());
        }
    }
}

/// The `poll(|| …, until: …)` built-in: call a function until a condition holds, for anything
/// that settles over time (a request that doesn't poll by itself, a browser read, a file). Its
/// options are the `poll` modifier's. Without `until` or `while`, it calls until the call
/// doesn't fail.
pub fn poll_fn(
    shared: &Rc<Shared>,
    ncx: &rhai::NativeCallContext,
    f: rhai::FnPtr,
    mut opts: Map,
) -> R<Dynamic> {
    let fail = |m: String| Failure::new(m).into_err();
    for k in opts.keys() {
        if !["until", "while", "every", "within", "for", "stable_for"].contains(&k.as_str()) {
            return Err(fail(format!(
                "`poll` takes `until`, `while`, `every`, `within`, `for` and `stable_for`, not `{k}`"
            )));
        }
    }
    let closure = |name: &str, opts: &mut Map| -> R<Option<rhai::FnPtr>> {
        match opts.remove(name) {
            None => Ok(None),
            Some(v) => v.try_cast::<rhai::FnPtr>().map(Some).ok_or_else(|| {
                fail(format!(
                    "`poll`'s `{name}` takes a closure that gets the value, like `|r| r.status == 200`"
                ))
            }),
        }
    };
    let until = closure("until", &mut opts)?;
    let while_ = closure("while", &mut opts)?;
    let duration = |name: &str, opts: &mut Map| -> R<Option<Duration>> {
        opts.remove(name)
            .map(|v| crate::testing::parse_duration(&v))
            .transpose()
    };
    let every = duration("every", &mut opts)?.unwrap_or(POLL_EVERY);
    let within = duration("within", &mut opts)?;
    let lasting = duration("for", &mut opts)?;
    let stable = duration("stable_for", &mut opts)?;
    let check = |cond: &rhai::FnPtr, name: &str, v: &Dynamic| -> R<bool> {
        let held = cond.call_within_context::<Dynamic>(ncx, (v.clone(),))?;
        held.as_bool().map_err(|_| {
            fail(format!(
                "`poll`'s `{name}` must give true or false, got {}",
                value::display(&held)
            ))
        })
    };
    let started = Instant::now();
    let mut attempts = 0;

    if let Some(cond) = while_ {
        let Some(lasting) = lasting else {
            return Err(fail(
                "`poll(…, while: …)` needs `for`: how long it must keep holding".into(),
            ));
        };
        if until.is_some() || within.is_some() || stable.is_some() {
            return Err(fail(
                "`poll` takes `while` with `for`, or `until` with `within` and `stable_for`".into(),
            ));
        }
        loop {
            attempts += 1;
            let v = f.call_within_context::<Dynamic>(ncx, ())?;
            let elapsed = started.elapsed();
            if !check(&cond, "while", &v)? {
                let mut e = Failure::new(format!(
                    "`while` stopped holding after {} ({attempts} {})",
                    crate::testing::humantime(elapsed),
                    if attempts == 1 { "poll" } else { "polls" },
                ));
                e.detail(("value".into(), shown(&v)));
                return Err(e.into_err());
            }
            if elapsed >= lasting {
                return Ok(v);
            }
            if let Err(why) = wait(shared, every.min(lasting - elapsed)) {
                return Err(fail(format!(
                    "`poll` was still polling after {attempts} attempts when {why}"
                )));
            }
        }
    }

    if lasting.is_some() {
        return Err(fail(
            "`poll`'s `for` goes with `while`; `until` takes `within`".into(),
        ));
    }
    let within = within.unwrap_or(POLL_WITHIN);
    let mut holding_since: Option<Instant> = None;
    let mut longest = Duration::ZERO;
    let mut ever_held = false;
    loop {
        attempts += 1;
        let last = match f.call_within_context::<Dynamic>(ncx, ()) {
            Ok(v) => {
                let held = match &until {
                    Some(cond) => check(cond, "until", &v)?,
                    None => true,
                };
                ever_held |= held;
                let settled = match (held, stable) {
                    (false, _) => false,
                    (true, None) => true,
                    (true, Some(stable)) => match holding_since {
                        None => {
                            holding_since = Some(Instant::now());
                            stable.is_zero()
                        }
                        Some(since) => {
                            longest = longest.max(since.elapsed());
                            since.elapsed() >= stable
                        }
                    },
                };
                if settled {
                    return Ok(v);
                }
                if !held {
                    holding_since = None;
                }
                Ok(v)
            }
            // A failing call is "not yet": a request's own `expect`, a page that isn't there.
            Err(e) => {
                holding_since = None;
                Err(e)
            }
        };
        let elapsed = started.elapsed();
        let gave_up = if elapsed + every > within {
            let times = if attempts == 1 { "time" } else { "times" };
            let what = match (stable, &until, &last) {
                (Some(stable), _, _) if ever_held => format!(
                    "and it held, but never for {} in a row{}",
                    crate::testing::humantime(stable),
                    if longest > Duration::ZERO {
                        format!(" (at most {})", crate::testing::humantime(longest))
                    } else {
                        String::new()
                    }
                ),
                (_, None, _) => "but the call kept failing".to_string(),
                (_, Some(_), Err(_)) => "but `until` never held; the last call failed".to_string(),
                (_, Some(_), Ok(_)) => "but `until` never held".to_string(),
            };
            format!(
                "`poll` called {attempts} {times} over {}, {what}",
                crate::testing::humantime(elapsed)
            )
        } else {
            match wait(shared, every) {
                Ok(()) => continue,
                Err(why) => {
                    format!("`poll` was still polling after {attempts} attempts when {why}")
                }
            }
        };
        return Err(match last {
            Ok(v) => {
                let mut e = Failure::new(gave_up);
                e.detail(("last value".into(), shown(&v)));
                e.into_err()
            }
            Err(err) => {
                // Keep what the last attempt's failure carries (its exchange, its page).
                let mut e = shared.to_failure(&err, None);
                let last = std::mem::replace(&mut e.message, gave_up);
                e.detail(("last attempt".into(), last));
                e.into_err()
            }
        });
    }
}

/// A polled value for a report: a response as its status and body, anything else shortened.
fn shown(v: &Dynamic) -> String {
    let text = match v.read_lock::<Map>() {
        Some(m) if m.contains_key("status") && m.contains_key("request") => format!(
            "status {}, body {}",
            m["status"],
            value::display(m.get("body").unwrap_or(&Dynamic::UNIT))
        ),
        _ => value::display(v),
    };
    match text.char_indices().nth(300) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text,
    }
}

/// Evaluate the condition against a response: a boolean expression, or a closure taking the
/// response.
fn cond_holds(
    shared: &Rc<Shared>,
    engine: &Engine,
    poll: &PollRt,
    scope: &mut Scope,
    response: &Map,
) -> R<bool> {
    let unit = poll.cond;
    let mut v = shared.eval(engine, unit, scope)?;
    if let Some(f) = v.clone().try_cast::<rhai::FnPtr>() {
        let u = shared.unit(unit);
        v = f
            .call::<Dynamic>(engine, &u.ast, (Dynamic::from(response.clone()),))
            .map_err(|e| shared.to_failure(&e, Some(unit)).into_err())?;
    }
    v.as_bool().map_err(|_| {
        let mut f = Failure::new(format!(
            "`{}` must be true or false, got {}",
            poll.mode.name(),
            value::display(&v)
        ));
        f.span = Some(poll.span);
        f.into_err()
    })
}

/// Sleep between attempts, waking up for interrupts and the test's timeout.
pub fn wait(shared: &Shared, d: Duration) -> Result<(), &'static str> {
    let until = Instant::now() + d;
    loop {
        if let Some(why) = stop_reason(shared) {
            return Err(why);
        }
        let now = Instant::now();
        if now >= until {
            return Ok(());
        }
        std::thread::sleep((until - now).min(Duration::from_millis(50)));
    }
}

/// Why a wait must end now: the run was interrupted or the test timed out.
pub fn stop_reason(shared: &Shared) -> Option<&'static str> {
    if shared.flags.interrupted() {
        return Some("it was interrupted");
    }
    if let Some(deadline) = shared.flags.deadline.get()
        && shared.flags.unwinding.get() == 0
        && Instant::now() >= deadline
    {
        return Some("the test timed out");
    }
    None
}

fn bind(shared: &Rc<Shared>, engine: &Engine, req: &RequestRt, args: Args) -> R<Scope<'static>> {
    let mut scope = Scope::new();
    let (mut positional, mut named) = match args {
        Args::Positional(v) => (v.into_iter().map(Some).collect::<Vec<_>>(), Map::new()),
        Args::Named(m) => (Vec::new(), m),
    };
    if let Some(extra) = named.keys().find(|k| {
        !req.params
            .iter()
            .enumerate()
            .any(|(i, p)| p.name == k.as_str() || format!("_{i}") == k.as_str())
    }) {
        let names: Vec<&str> = req.params.iter().map(|p| p.name.as_str()).collect();
        let mut msg = format!("`{}` has no parameter `{extra}`", req.name);
        if let Some(s) = crate::diag::suggest(extra, names.iter().copied()) {
            msg.push_str(&format!(" (did you mean `{s}`?)"));
        }
        return Err(Failure::new(msg).into_err());
    }
    for (i, p) in req.params.iter().enumerate() {
        let from_named = named.remove(p.name.as_str());
        let from_index = named.remove(format!("_{i}").as_str());
        if from_named.is_some() && from_index.is_some() {
            return Err(Failure::new(format!(
                "argument `{}` of `{}` given twice",
                p.name, req.name
            ))
            .into_err());
        }
        let value = match positional
            .get_mut(i)
            .and_then(Option::take)
            .or(from_named)
            .or(from_index)
        {
            Some(v) => v,
            None => match p.default {
                Some(unit) => shared.eval(engine, unit, &mut scope)?,
                None => {
                    return Err(Failure::new(format!(
                        "missing argument `{}` for `{}`",
                        p.name, req.name
                    ))
                    .into_err());
                }
            },
        };
        scope.push_dynamic(p.name.clone(), value);
    }
    Ok(scope)
}

/// Render and send a request, then put the response into the scope.
pub fn perform(
    shared: &Rc<Shared>,
    engine: &Engine,
    body: &BodyRt,
    scope: &mut Scope,
) -> R<(Map, Exchange)> {
    let mut prepared = build(shared, engine, body, scope)?;
    apply_middleware(shared, engine, &mut prepared)?;
    super::cookies::attach(shared, &mut prepared);
    let mut exchange = Exchange {
        method: prepared.method.clone(),
        url: prepared.url.clone(),
        request_headers: prepared.headers.clone(),
        request_body: prepared
            .body
            .as_ref()
            .map(|b| String::from_utf8_lossy(b).into_owned()),
        ..Default::default()
    };
    let own_timeout = match body.timeout {
        Some(unit) => Some(
            crate::testing::parse_duration(&shared.eval(engine, unit, scope)?)
                .map_err(|e| shared.to_failure(&e, Some(unit)).into_err())?,
        ),
        None => None,
    };
    let timeout =
        check_limits(shared, own_timeout).map_err(|f| fail_with(f, &exchange, body.span))?;
    trace(
        shared,
        format!(
            "  {} {} {}",
            style::dim("→"),
            style::bold(&prepared.method),
            prepared.url
        ),
    );
    let started = Instant::now();
    shared.requests_sent.set(shared.requests_sent.get() + 1);
    if body.stream {
        return open_stream(shared, body, &prepared, exchange, timeout, started, scope);
    }
    let received = match http::send(&shared.agent, &prepared, timeout) {
        Ok(r) => r,
        Err(e) => {
            {
                let mut state = shared.state.borrow_mut();
                state.last_http_transient = e.transient;
                state.last_http_timed_out = e.timed_out;
                state.last_http_failed = true;
            }
            exchange.error = Some(e.message.clone());
            exchange.duration = Some(started.elapsed());
            trace(
                shared,
                format!("  {} {}", style::red("✗"), style::red(&e.message)),
            );
            let message = if e.timed_out {
                format!("timed out after {}", crate::testing::humantime(timeout))
            } else {
                e.message.clone()
            };
            let f = Failure::new(format!(
                "{} {} failed: {message}",
                prepared.method, prepared.url
            ));
            return Err(fail_with(f, &exchange, body.span));
        }
    };
    shared.state.borrow_mut().last_http_transient = http::is_transient_status(received.status);
    super::cookies::store(shared, &prepared.url, &received.headers);
    exchange.status = Some(received.status);
    exchange.response_headers = received.headers.clone();
    exchange.response_body = Some(String::from_utf8_lossy(&received.body).into_owned());
    exchange.duration = Some(received.duration);
    if shared.config.trace {
        let status = format!("{} {}", received.status, reason(received.status));
        let status = if received.status < 400 {
            style::green(status)
        } else {
            style::red(status)
        };
        trace(
            shared,
            format!(
                "  {} {status} {}",
                style::dim("←"),
                style::dim(format!("({} ms)", received.duration.as_millis()))
            ),
        );
    }
    let result = response_map(&prepared, &received);
    for (k, v) in &result {
        if k != "request" {
            scope.push_dynamic(k.to_string(), v.clone());
        }
    }
    Ok((result, exchange))
}

/// `stream`: send the request and return once the headers are in; `events` or `lines` read
/// the body as it arrives.
fn open_stream(
    shared: &Rc<Shared>,
    body: &BodyRt,
    prepared: &Prepared,
    mut exchange: Exchange,
    timeout: Duration,
    started: Instant,
    scope: &mut Scope,
) -> R<(Map, Exchange)> {
    let opened = match http::open(&shared.agent, prepared, timeout) {
        Ok(o) => o,
        Err(e) => {
            {
                let mut state = shared.state.borrow_mut();
                state.last_http_transient = e.transient;
                state.last_http_timed_out = e.timed_out;
                state.last_http_failed = true;
            }
            exchange.error = Some(e.message.clone());
            exchange.duration = Some(started.elapsed());
            trace(
                shared,
                format!("  {} {}", style::red("✗"), style::red(&e.message)),
            );
            let message = if e.timed_out {
                format!(
                    "no response headers within {}",
                    crate::testing::humantime(timeout)
                )
            } else {
                e.message.clone()
            };
            let f = Failure::new(format!(
                "{} {} failed: {message}",
                prepared.method, prepared.url
            ));
            return Err(fail_with(f, &exchange, body.span));
        }
    };
    shared.state.borrow_mut().last_http_transient = http::is_transient_status(opened.status);
    super::cookies::store(shared, &prepared.url, &opened.headers);
    exchange.status = Some(opened.status);
    exchange.response_headers = opened.headers.clone();
    exchange.duration = Some(started.elapsed());
    trace(
        shared,
        format!(
            "  {} {} {} {}",
            style::dim("←"),
            opened.status,
            reason(opened.status),
            style::dim(format!("({} ms, streaming)", started.elapsed().as_millis()))
        ),
    );
    let received = Received {
        status: opened.status,
        headers: opened.headers,
        body: Vec::new(),
        duration: started.elapsed(),
    };
    let mut result = response_map(prepared, &received);
    result.remove("events");
    result.remove("body");
    result.remove("raw");
    let is_sse = result["headers"]
        .read_lock::<Map>()
        .and_then(|h| h.get("content-type").map(|v| v.to_string()))
        .is_some_and(|ct| ct.starts_with("text/event-stream"));
    let kind = if is_sse {
        super::stream::Kind::Events
    } else {
        super::stream::Kind::Lines
    };
    let stream = super::stream::start(opened.body, kind, started, exchange.clone());
    result.insert(kind.field().into(), Dynamic::from(stream));
    for (k, v) in &result {
        if k != "request" {
            scope.push_dynamic(k.to_string(), v.clone());
        }
    }
    exchange.response_body = Some(format!("(streamed: read it with `{}`)", kind.field()));
    Ok((result, exchange))
}

pub fn reason(status: u16) -> &'static str {
    ureq::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("")
}

/// Before sending: honour interrupts and test timeouts. Returns the request timeout to use.
fn check_limits(
    shared: &Shared,
    own: Option<std::time::Duration>,
) -> Result<std::time::Duration, Failure> {
    let mut timeout = own.unwrap_or(shared.config.request_timeout);
    if shared.flags.unwinding.get() > 0 {
        return Ok(timeout);
    }
    if shared.flags.interrupted() {
        return Err(Failure::new("interrupted"));
    }
    if let Some(deadline) = shared.flags.deadline.get() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::new("timed out"));
        }
        timeout = timeout.min(left);
    }
    Ok(timeout)
}

fn fail_with(mut f: Failure, exchange: &Exchange, span: Span) -> Box<EvalAltResult> {
    f.exchange = Some(Box::new(exchange.clone()));
    if f.span.is_none() {
        f.span = Some(span);
    }
    f.into_err()
}

/// Attach the exchange to a failure raised while checking a response.
pub fn with_exchange(
    shared: &Shared,
    err: Box<EvalAltResult>,
    exchange: &Exchange,
) -> Box<EvalAltResult> {
    let mut f = shared.to_failure(&err, None);
    if f.exchange.is_none() {
        f.exchange = Some(Box::new(exchange.clone()));
    }
    // A templated method is sent as given; `put` is not `PUT` to most servers.
    let upper = exchange.method.to_ascii_uppercase();
    if upper != exchange.method && http::STANDARD_METHODS.contains(&upper.as_str()) {
        f.detail((
            "note".into(),
            format!(
                "the method was sent as `{}`; methods are case-sensitive, did you mean `{upper}`?",
                exchange.method
            ),
        ));
    }
    f.into_err()
}

/// Run `expect` units against the response in `scope`.
pub fn check(
    shared: &Rc<Shared>,
    engine: &Engine,
    expects: &[usize],
    scope: &mut Scope,
    exchange: &Exchange,
) -> R<()> {
    for unit in expects {
        let _ = shared
            .eval(engine, *unit, scope)
            .map_err(|e| with_exchange(shared, e, exchange))?;
    }
    Ok(())
}

fn response_map(prepared: &Prepared, received: &Received) -> Map {
    let mut headers = Map::new();
    for (k, v) in &received.headers {
        let k = k.to_ascii_lowercase();
        match headers.get_mut(k.as_str()) {
            Some(existing) => *existing = format!("{existing}, {v}").into(),
            None => {
                headers.insert(k.into(), v.clone().into());
            }
        }
    }
    let text = std::str::from_utf8(&received.body).ok();
    let is_sse = headers
        .get("content-type")
        .is_some_and(|ct| ct.to_string().starts_with("text/event-stream"));
    let events = match text {
        Some(t) if is_sse => Dynamic::from_array(parse_sse(t)),
        _ => Dynamic::UNIT,
    };
    let body = match text {
        _ if received.body.is_empty() => Dynamic::UNIT,
        Some(t) => match serde_json::from_str::<serde_json::Value>(t) {
            Ok(json) => value::from_json(&json),
            Err(_) => t.into(),
        },
        None => Dynamic::from_blob(received.body.clone()),
    };
    let request = map_of([
        ("method", prepared.method.clone().into()),
        ("url", prepared.url.clone().into()),
        ("headers", header_map(&prepared.headers).into()),
        (
            "body",
            prepared.body.as_ref().map_or(Dynamic::UNIT, |b| {
                String::from_utf8_lossy(b).into_owned().into()
            }),
        ),
    ]);
    let mut result = map_of([
        ("status", (received.status as i64).into()),
        ("headers", headers.into()),
        ("body", body),
        ("raw", Dynamic::from_blob(received.body.clone() as Blob)),
        ("duration", (received.duration.as_millis() as i64).into()),
        ("request", request.into()),
    ]);
    if !events.is_unit() {
        result.insert("events".into(), events);
    }
    result
}

fn header_map(headers: &[(String, String)]) -> Map {
    headers
        .iter()
        .map(|(k, v)| (k.as_str().into(), v.clone().into()))
        .collect()
}

fn render(shared: &Rc<Shared>, engine: &Engine, t: &TemplateRt, scope: &mut Scope) -> R<String> {
    render_with(shared, engine, t, scope, &mut false)
}

/// Render a template; `saw_null` is set if any interpolation evaluated to `()`.
fn render_with(
    shared: &Rc<Shared>,
    engine: &Engine,
    t: &TemplateRt,
    scope: &mut Scope,
    saw_null: &mut bool,
) -> R<String> {
    let mut out = String::new();
    for part in &t.parts {
        match part {
            TPart::Lit(s) => out.push_str(s),
            TPart::Expr { unit, mode, span } => {
                let v = shared.eval(engine, *unit, scope)?;
                *saw_null |= v.is_unit();
                let is_raw = v.is::<RawText>();
                match mode {
                    InterpMode::Text | InterpMode::UrlRaw => out.push_str(&to_text(&v)),
                    InterpMode::UrlEncoded if is_raw => out.push_str(&to_text(&v)),
                    InterpMode::UrlEncoded => {
                        out.extend(utf8_percent_encode(&to_text(&v), COMPONENT))
                    }
                    InterpMode::JsonValue if is_raw => out.push_str(&to_text(&v)),
                    InterpMode::JsonValue => {
                        let json = to_json(&v).map_err(|m| Failure::new(m).at(*span).into_err())?;
                        out.push_str(&json.to_string());
                    }
                    InterpMode::JsonString => {
                        let s = serde_json::Value::String(to_text(&v)).to_string();
                        out.push_str(&s[1..s.len() - 1]);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Render a URL. In the query string, a `name=value` pair with a null interpolation is left
/// out, as headers are: `?parent={{parent}}&limit=10` with `parent = ()` sends `?limit=10`.
/// In the path a null is an error, since an empty segment silently changes the resource.
fn render_url(
    shared: &Rc<Shared>,
    engine: &Engine,
    t: &TemplateRt,
    scope: &mut Scope,
) -> R<String> {
    #[derive(PartialEq)]
    enum At {
        Path,
        Query,
        Fragment,
    }
    struct Url {
        out: String,
        at: At,
        pair: String,
        pair_null: bool,
    }
    impl Url {
        fn flush(&mut self) {
            let pair = std::mem::take(&mut self.pair);
            if !std::mem::take(&mut self.pair_null) && !pair.is_empty() {
                if !self.out.ends_with('?') {
                    self.out.push('&');
                }
                self.out.push_str(&pair);
            }
        }
        /// Text that may hold `?`, `&` and `#` with their URL meaning.
        fn structural(&mut self, text: &str) {
            for c in text.chars() {
                match (&self.at, c) {
                    (At::Path, '?') => {
                        self.out.push('?');
                        self.at = At::Query;
                    }
                    (At::Query, '&') => self.flush(),
                    (At::Path | At::Query, '#') => {
                        self.end_query();
                        self.out.push('#');
                        self.at = At::Fragment;
                    }
                    (At::Query, c) => self.pair.push(c),
                    (_, c) => self.out.push(c),
                }
            }
        }
        fn end_query(&mut self) {
            if self.at == At::Query {
                self.flush();
                if self.out.ends_with('?') {
                    self.out.pop();
                }
            }
        }
    }
    let mut url = Url {
        out: String::new(),
        at: At::Path,
        pair: String::new(),
        pair_null: false,
    };
    for part in &t.parts {
        match part {
            TPart::Lit(s) => url.structural(s),
            TPart::Expr { unit, mode, span } => {
                let v = shared.eval(engine, *unit, scope)?;
                if v.is_unit() {
                    match url.at {
                        At::Query => url.pair_null = true,
                        At::Fragment => {}
                        At::Path => {
                            let f = Failure::new(
                                "this is null in the URL's path; a null is only left out in \
                                 the query string, as the whole `name={{x}}` pair",
                            );
                            return Err(f.at(*span).into_err());
                        }
                    }
                    continue;
                }
                let text = to_text(&v);
                let verbatim = *mode == InterpMode::UrlRaw || v.is::<RawText>();
                if verbatim {
                    url.structural(&text);
                } else {
                    let encoded: String = utf8_percent_encode(&text, COMPONENT).collect();
                    match url.at {
                        At::Query => url.pair.push_str(&encoded),
                        _ => url.out.push_str(&encoded),
                    }
                }
            }
        }
    }
    url.end_query();
    Ok(url.out)
}

/// Render a header value; `None` if any interpolation is null.
fn render_header(
    shared: &Rc<Shared>,
    engine: &Engine,
    t: &TemplateRt,
    scope: &mut Scope,
) -> R<Option<String>> {
    let mut saw_null = false;
    let value = render_with(shared, engine, t, scope, &mut saw_null)?;
    Ok((!saw_null).then_some(value))
}

/// A templated method must render to an HTTP token: `PUT`, `PATCH`, or a custom method.
fn render_method(
    shared: &Rc<Shared>,
    engine: &Engine,
    t: &TemplateRt,
    written: &str,
    scope: &mut Scope,
) -> R<String> {
    let mut saw_null = false;
    let method = render_with(shared, engine, t, scope, &mut saw_null)?;
    let valid = !saw_null
        && !method.is_empty()
        && method
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c));
    if valid {
        return Ok(method);
    }
    let got = if saw_null {
        "null".to_string()
    } else {
        format!("{method:?}")
    };
    Err(Failure::new(format!(
        "`{written}` must be an HTTP method like \"PUT\", got {got}"
    ))
    .at(t.span)
    .into_err())
}

fn build(shared: &Rc<Shared>, engine: &Engine, body: &BodyRt, scope: &mut Scope) -> R<Prepared> {
    let method = match &body.method_template {
        Some(t) => render_method(shared, engine, t, &body.method, scope)?,
        None => body.method.clone(),
    };
    let url = render_url(shared, engine, &body.url, scope)?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        let f = Failure::new(format!(
            "URL `{url}` doesn't start with http:// or https://"
        ))
        .at(body.url.span);
        return Err(f.into_err());
    }
    let mut headers = Vec::new();
    for (name, t) in &body.headers {
        // A header with a null interpolation is left out: `Authorization: Bearer {{jwt}}`
        // with `jwt = ()` sends no Authorization at all.
        if let Some(value) = render_header(shared, engine, t, scope)? {
            headers.push((name.clone(), value));
        }
    }
    let has = |headers: &[(String, String)], name: &str| {
        headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
    };
    if let Some(case) = shared.current_case() {
        for (k, v) in case.ctx.0.borrow().headers.iter() {
            if !has(&headers, k) {
                headers.push((k.to_string(), to_text(v)));
            }
        }
    }
    let mut content_type: Option<String> = None;
    let body_bytes = match &body.send {
        None => None,
        Some(SendRt::Json(t)) => {
            let text = render(shared, engine, t, scope)?;
            if let Err(e) = serde_json::from_str::<serde_json::Value>(&text) {
                let f = Failure::new(format!(
                    "the body isn't valid JSON after interpolation: {e}"
                ))
                .at(t.span);
                let mut f = f;
                f.detail(("body".into(), value::truncate(&text, 500)));
                return Err(f.into_err());
            }
            content_type = Some("application/json".into());
            Some(text.into_bytes())
        }
        Some(SendRt::Raw(t)) => Some(render(shared, engine, t, scope)?.into_bytes()),
        Some(SendRt::Expr(unit)) => {
            let v = shared.eval(engine, *unit, scope)?;
            if v.is_unit() {
                None
            } else if let Some(m) = v.read_lock::<Multipart>() {
                let boundary = format!(
                    "klausur-{}",
                    crate::testing::generators::uuid(&shared.rng())
                );
                let (bytes, ct) = m.encode(&boundary);
                content_type = Some(ct);
                Some(bytes)
            } else if let Some(f) = v.read_lock::<Form>() {
                content_type = Some("application/x-www-form-urlencoded".into());
                Some(f.encode().into_bytes())
            } else if let Some(f) = v.read_lock::<FileRef>() {
                content_type = Some(f.content_type.clone());
                Some(f.bytes.clone())
            } else if v.is_blob() {
                Some(v.cast::<Blob>())
            } else if v.is_map() || v.is_array() {
                content_type = Some("application/json".into());
                let json = to_json(&v).map_err(|m| Failure::new(m).into_err())?;
                Some(json.to_string().into_bytes())
            } else {
                Some(to_text(&v).into_bytes())
            }
        }
    };
    if let Some(ct) = content_type
        && !has(&headers, "content-type")
    {
        headers.push(("Content-Type".into(), ct));
    }
    Ok(Prepared {
        method,
        url,
        headers,
        body: body_bytes,
    })
}

/// Run the case's `on_request` hooks, which may return a modified request map.
fn apply_middleware(shared: &Rc<Shared>, engine: &Engine, req: &mut Prepared) -> R<()> {
    let Some(case) = shared.current_case() else {
        return Ok(());
    };
    for hook in &case.on_request {
        let map = map_of([
            ("method", req.method.clone().into()),
            ("url", req.url.clone().into()),
            ("headers", header_map(&req.headers).into()),
            (
                "body",
                req.body.as_ref().map_or(Dynamic::UNIT, |b| {
                    String::from_utf8_lossy(b).into_owned().into()
                }),
            ),
        ]);
        let out = call_script_fn(shared, engine, hook, (map,))?;
        let Some(out) = out.try_cast::<Map>() else {
            continue;
        };
        if let Some(m) = out.get("method") {
            req.method = m.to_string();
        }
        if let Some(u) = out.get("url") {
            req.url = u.to_string();
        }
        if let Some(h) = out.get("headers").and_then(|h| h.clone().try_cast::<Map>()) {
            req.headers = h.iter().map(|(k, v)| (k.to_string(), to_text(v))).collect();
        }
        if let Some(b) = out.get("body") {
            req.body = if b.is_unit() {
                None
            } else {
                Some(to_text(b).into_bytes())
            };
        }
    }
    Ok(())
}

pub fn call_script_fn(
    shared: &Rc<Shared>,
    engine: &Engine,
    f: &ScriptFn,
    args: impl rhai::FuncArgs,
) -> R<Dynamic> {
    let unit = shared.unit(f.unit);
    f.fn_ptr
        .call::<Dynamic>(engine, &unit.ast, args)
        .map_err(|e| shared.to_failure(&e, Some(f.unit)).into_err())
}

/// Returns whether the undo was registered (a scope was open).
fn register_undo(
    shared: &Rc<Shared>,
    req: &RequestRt,
    undo: &UndoRt,
    span: Span,
    scope: &Scope,
    exchange: &Exchange,
    result: &Map,
) -> bool {
    if shared.flags.unwinding.get() > 0 {
        return false;
    }
    let mut state = shared.state.borrow_mut();
    let Some(top) = state.scopes.last_mut() else {
        state.skipped_undos.push(req.name.clone());
        return false;
    };
    let env = scope
        .iter()
        .map(|(name, _, v)| (name.to_string(), v))
        .collect();
    let captures = req
        .body
        .captures
        .iter()
        .filter_map(|(name, _)| {
            result
                .get(name.as_str())
                .map(|v| (name.clone(), value::display(v)))
        })
        .collect();
    top.actions.push(UndoAction {
        label: req.name.clone(),
        origin: match exchange.status {
            Some(status) => format!("{} {} → {status}", exchange.method, exchange.url),
            None => format!(
                "{} {} → timed out (outcome unknown)",
                exchange.method, exchange.url
            ),
        },
        captures,
        kind: undo.clone(),
        env,
        span,
        dir: shared.cur_dir.borrow().clone(),
    });
    true
}

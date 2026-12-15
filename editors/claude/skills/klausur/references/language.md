# klausur language reference

Everything needed to write correct `.kl` code. The full spec is
https://raw.githubusercontent.com/arseeeeN/klausur/main/SPEC.md.

Contents: [Files](#files) · [Request blocks](#request-blocks) · [Calling requests](#calling-requests)
· [`expect`](#expect) · [Rhai essentials](#rhai-essentials) · [Tests](#tests) ·
[Modifiers](#modifiers) · [Undo and scopes](#undo-and-scopes) · [Built-ins](#built-ins) ·
[CLI](#cli) · [Pitfalls](#pitfalls)

## Files

A file is a sequence of top-level items, in any order:

```
import "api.kl"                         // relative to this file; each file loads once
import "orders.kl" as orders            // `orders::create(…)` checks the name is defined there
let base = env("API_URL", "http://localhost:8080")   // lazy: evaluated on first use
const ADMIN = "admin"
fn helper(x, y = 2) { x + y }           // Rhai function, defaults and named args allowed
@createUser(name, role = "user") { … }  // request block
test "a user can be created" rollback { … }
setup mail_off()                        // 0.5+: once before the file's tests (see Undo and scopes)
setup let admin = createUser(role: "admin").body
teardown restore_config()
```

All loaded files share **one namespace**: a name defined in two files is a load error. Put
shared helpers in one file (usually `lib.kl`) that the others import.

Semicolons are optional: a newline ends a statement unless the line obviously continues (ends
with an operator or `,`, or the next line starts with `.`, `&&`, `||`, `else`, `catch` or a
closing bracket). `//` and `/* */` comments. `null` is Rhai's `()` and JSON's `null`.

## Request blocks

```
@createUser(name, role = "user", jwt = ()) timeout("10s") {
    connection {
        POST {{base}}/users?notify={{notify}}
        Authorization: Bearer {{jwt}}
        X-Request-Id: {{uuid()}}
    }
    send { "name": {{name}}, "role": {{role}}, "tags": ["new"] }
    expect {
        status == 201
        body.id is int
        headers["content-type"].contains("json")
    }
    let id = body.id
    undo {
        DELETE {{base}}/users/{{id}}
        Authorization: Bearer {{jwt}}
    }
}
```

Sections appear at most once, in any order; they always run in this order: connection → send →
response → `expect` → `let` captures → register `undo` (only if `expect` passed).

**`connection`**: the method and URL, then `Name: value` headers. The method can be
interpolated as the whole first word: `{{method}} {{base}}/x`. Redirects aren't followed.

**Interpolation `{{expr}}`** (any expression; parameters and top-level `let`s are in scope):
- URL: the first interpolation is inserted verbatim (`{{base}}/users`); later ones are
  percent-encoded as one URL component, so a `/` becomes `%2F`. For a value that is itself a
  path, use `url_path(x)` (0.3+): segments encoded, slashes kept,
  `{{base}}/nodes{{url_path("/my site/news")}}` → `/nodes/my%20site/news`. `raw(x)` inserts
  verbatim (on 0.2, `raw` is the way to keep slashes). `url_path` encodes a `?` too, so the
  query goes separately: `{{url_path(path)}}?a={{a}}`, not `url_path("/x?a=1")`.
- Query string (0.9+): **a `name={{x}}` pair whose value is null is left out**, so optional
  filters need no helper: `?parent={{parent}}&limit={{limit}}` with `parent = ()` sends
  `?limit=…`. A null in the path is an error. (Before 0.9, a null was sent empty: `parent=`.)
- Headers: as text. **A header whose interpolation is null isn't sent**, so `jwt = ()` means
  "no Authorization header".
- JSON body: as JSON (`{{name}}` → `"alice"`, `{{tags}}` → `["a"]`, maps → objects). Inside a JSON
  string, `"id-{{x}}"` inserts escaped text. A null value is sent as `null`; the field isn't left
  out. To leave optional fields out (and so test the service's defaults), build the body in a
  function and use `send = …`:

  ```
  fn user_body(name, role) {
      let b = #{ name: name }
      if role != () { b.role = role }
      b
  }
  @createUser(name, role = ()) {
      connection { POST {{base}}/users }
      send = user_body(name, role)
      …
  }
  ```

**`send`** forms:
- `send { … }` / `send [ … ]`: JSON with interpolation (`Content-Type: application/json` unless set).
- ```` send ``` … ``` ````: raw text with `{{…}}` as text, dedented to the closing fence.
- `send = expr`: computed. Map/array → JSON; string → as is; blob → bytes;
  `multipart(#{ field: "x", doc: file("a.pdf") })` → `multipart/form-data`;
  `form(#{ user: "x", tags: ["a", "b"] })` (0.6+) → `application/x-www-form-urlencoded`, like an
  HTML form (arrays repeat the field, `()` leaves it out); `file(path)` → raw
  bytes with a guessed content type. `send = if a == () { #{…} } else { #{…} }` works.

**`expect`**: one expression, or a block with one per line. In scope: `status`, `headers`
(lowercase names), `body` (parsed JSON, or a string), `raw` (blob), `duration` (ms), `events`
(parsed SSE for `text/event-stream`), and the parameters.

**Streamed responses** (0.9+): with the `stream` modifier, `@chat(msg) stream { … }`, the call
returns once the headers are in (`expect` sees `status`/`headers`), and instead of `body` the
response has `events` (`text/event-stream`) or `lines` (anything else, e.g. NDJSON): a stream
filled as the body arrives. `r.events.next(within: "5s")` (`()` at the end),
`r.events.wait_for(|e| e.event == "complete", within: "60s")`, `read_all()` (waits for the end),
`seen()` (all so far), `text()`, `ended`, `r.close()`. Items: `#{event, data, id, at}` or
`#{text, data, at}`; `data` is parsed JSON if it is JSON; `at` is ms since the request was sent.
`timeout` covers only the headers, so endless feeds work: open the feed, make the change, then
`wait_for` its event. The stream closes when nothing refers to it any more. `SSE` isn't a verb.


**`let name = expr`**: captures, same scope as `expect`; they become fields of the result.

**`undo`**: how to reverse the request; captured values and parameters are frozen when it's
registered. Three forms:
- `undo { DELETE {{base}}/users/{{id}} }`: an inline connection,
- `undo { connection { … } expect … }`: a full request,
- `undo deleteUser(jwt, id)`: a call to a request or function.

An undo succeeds on 2xx, 404 or 410 unless it has its own `expect`. So a test may delete what
it created (to test deletion) and the registered undo still succeeds afterwards. Transient failures (connection
errors, 429, 5xx) are retried 3 times.

**Request modifiers** (between parameters and `{`, evaluated per call; only on the declaration,
not at a call: to poll at a call, use the `poll(|| …)` built-in below):
- `timeout("90s")`: per-request timeout (default 30 s, or `--timeout`).
- `stream` (0.9+): return after the headers and read the body as it arrives (see above).
- `poll(until: body.state == "done", every: "1s", within: "60s")`: repeat until the condition
  holds (`until` sees the response like `expect`; can be a closure `|r| r.status == 200`). No
  response counts as "not yet". `expect`/`let`/`undo` run on the final response.
- `poll(until: status == 200, every: "250ms", within: "20s", stable_for: "1s")` (0.5.1+): keep
  polling until the condition has held for 1 s without a break, for a service that settles in a
  burst (reloading its config several times for one change). Instead of `poll` + `sleep` + `poll`.
- `poll(while: body.total == 0, every: "1s", for: "15s")`: check something *keeps* holding for
  the whole time; fails on the first response where it doesn't.

**`poll(|| …)` built-in** (0.9+), the same options for any call, returning the last value:
`poll(|| page(site, "/x"), until: |r| r.status == 200, within: "5s")`,
`poll(|| file_exists(p), until: |ok| ok)`, `poll(|| count(), while: |n| n == 0, for: "10s")`.
Without `until`/`while` it repeats until the call doesn't fail (its own `expect` passes). With
`until`, a failing call counts as "not yet". Every attempt runs in full, `undo`s included: poll
reads, not creates.

## Calling requests

Requests are called like functions, positionally or with named arguments:

```
let u = createUser("bob")
let u = createUser(name: "bob", role: "admin")
let u = createUser("bob", jwt: token)          // positional then named
```

The result has `status`, `headers`, `body`, `raw`, `duration`, `request` (what was sent), and
every capture (`u.id`). If `expect` fails, the call raises an error that fails the test. To
handle it: `try { createUser("x") } catch (e) { log(e) }` (`try` is a statement, not an
expression).

## `expect`

`expect expr` (alias `assert`) works anywhere: in request blocks, tests, functions, hooks. The
expression must be `true`. Failures explain themselves:
- comparisons show both sides: `expectation failed: 404 == 200`,
- other expressions list their parts' values under `where:`, and `xs.all(|x| …)` /
  `xs.some(|x| …)` list the elements that broke it,
- each part is evaluated once (a request inside an `expect` is sent once).

`x is <type>` checks a type: `string`, `int`, `float`, `number`, `bool`, `array`, `map`, `blob`,
`null`.

## Rhai essentials

```
let x = 1;  x += 1                      // variables; `const` for constants
let s = "plain"; let t = `x is ${x}`    // only backticks interpolate
let m = #{ a: 1, "b-c": 2 }; m.a; m["b-c"]; m.d = 3; m.keys(); "a" in m
let a = [1, 2, 3]; a[0]; a.len(); a.push(4); 2 in a
if x > 1 { "big" } else { "small" }     // if is an expression
switch x { 1 => "one", 2 | 3 => "few", _ => "many" }
for item in a { … }   for i in 0..10 { … }   while c { … }   loop { break; }
let f = |x| x * 2;  f.call(3)           // closures capture by value
fn name(a, b = 2) { a + b }             // last expression is the return value
```

- Arrays, returning a new value: `map`, `filter` (both also `|x, i|` with the index), `find`
  (element or `()`), `find_map`, `index_of`/`last_index_of` (a value or `|x| …`; -1 if none),
  `some`, `all`, `reduce(|acc, x| …, init)`, `reduce_rev`, `zip(other, |a, b| …)`, `contains`,
  `x in a`, `len`, `is_empty`, `get(i)`, `a[-1]` (from the end), `extract(start)` /
  `extract(start, len)` (a slice; `a[1..3]` doesn't work), `a + b`, `sorted()`,
  `sorted(|a, b| …)`, `reversed()`.
- Arrays, changed in place (they return `()` or the removed part, not the array): `push`,
  `append`, `insert(i, x)`, `pop`, `shift`, `remove(i)`, `clear`, `truncate(n)`, `chop(n)` (keeps
  the *last* n), `pad(n, x)`, `splice(start, len, items)`, `retain(|x| …)`, `drain(|x| …)`
  (returns the removed elements), `split(i)` (returns the tail), `dedup()` (adjacent only),
  `sort()`, `sort(|a, b| …)`, `sort_desc()`, `reverse()`. No `sum`: `reduce(|s, x| s + x, 0)`.
- Strings: `contains`, `starts_with`, `ends_with`, `to_lower`, `to_upper`, `sub_string(start)`,
  `sub_string(start, len)`, `s[1..3]`, `s[i]` (a char), `split(sep)`, `split(sep, n)`,
  `split_rev(sep)`, `index_of(x)`, `index_of(x, from)`, `last_index_of(x)`, `len` (characters;
  `bytes` for UTF-8 bytes), `to_chars()`, `trimmed()`, `parse_int(s)`, `parse_int(s, radix)`,
  `parse_float(s)`, `x.to_string()`. Positions count characters, not bytes.
- Strings changed in place (return `()`): `trim`, `replace(a, b)`, `remove(x)`, `crop(start,
  len)`, `truncate(n)`, `pad(n, s)`, `make_upper`/`make_lower`. `let t = s.trim()` gives `()`;
  use `trimmed()`, or call it on its own line and use `s`.
- Numbers: `abs`, `round()` (no decimal places argument), `floor`, `ceiling`, `to_int()` on
  floats, `to_float()`, `**` for powers, `min(a, b)`, `max(a, b)`.
- Maps: `keys`, `values`, `contains(k)`, `k in m`, `get(k)`, `len`, `is_empty`, `m + other`,
  `filter(|k, v| …)`, `to_json()`; in place: `remove(k)` (returns the value), `mixin(other)`
  (overwrites), `fill_with(other)` (only adds missing keys), `retain(|k, v| …)`,
  `drain(|k, v| …)`. `parse_json(s)` parses JSON text.
- A missing map key is `()`, not an error. Integer division truncates (`7 / 2 == 3`).
- `${map}` and `print`/`log` show maps and arrays as JSON.

## Tests

```
test "name, as a behaviour" (params) modifiers { body }
```

Parameter sources, one case per value or row:
- `(role in ["user", "admin"])`; several `in` parameters → every combination; ranges work (`n in 1..5`).
- `(user, pass, ok) cases [ #{ user: "a", pass: "x", ok: false }, … ]`; also
  `cases csv("rows.csv")`, `cases json("rows.json")`. Rows may hold closures
  (`check: |path| …`) for values that depend on something only the case knows.
- Sources can call requests and functions: `(call in protected_calls())` builds one case per
  entry of a live API answer. They run once, when the run is planned (before any case, also
  before `setup`, so a `setup let` value can't be a source), and parallel workers get the
  planned cases. If a source fails, only its test
  is reported as an error; the rest of the run goes on.
- Generators: `(name in gen::string(1..64))`, 25 samples per combination unless `runs(n)`.
  `gen::int(range)`, `float(range)`, `string(len)`, `email()`, `uuid()`, `one_of(a, b, …)`,
  `array(gen, len)`, `map(#{ k: gen })`, `gen::custom(|rng| …)`. A failure prints the seed;
  `--seed N` replays it.

In the body, `ctx` is the case context: `ctx.args`, `ctx.test`, and anything hooks stored
(`ctx.jwt`). `ctx.headers["X"] = "y"` adds a header to every request of the case.

## Modifiers

Between the parameters and `{`, applied outside-in (the first wraps the others):

| Built-in | |
|---|---|
| `rollback` | Run the case in an undo scope: everything it registered is undone at the end |
| `timeout("30s")` | Whole case, hooks included |
| `retries(n)` | Up to n extra attempts |
| `runs(n)` | Samples for generator parameters; without generators (0.8+), runs each case n times and reports "k of n runs failed" |
| `seed(n)` | Fixed seed for this test |
| `tags(["slow", "ui"])` | An **array**; `--tag ui` runs only tagged tests |
| `skip("reason")` | Report as skipped. 0.8+: also a function, `skip("why")` in a body, a hook or a file's `setup`, for skipping at run time (e.g. the server runs in another mode); `try` can't catch it |
| `only` | Run only `only` tests |
| `label(expr)` | Case name in the report, e.g. `label(name)` or ``label(`${role} on ${path}`)`` |
| `parallel` | May overlap with other `parallel` cases (`-j N`, default 4) |
| `parallel("llm", 1)` (0.4+) | Parallel, but at most 1 case of the group `llm` at a time (for a slow or rate-limited resource) |
| `cookies` (0.5+) | A cookie jar per case: requests (hooks and undos too) keep `Set-Cookie` and send the cookies back. Read with `ctx.cookies.sid`, add with `set_cookie(url, "sid=…; Path=/")`. A request's own `Cookie:` header wins |

A user modifier is a function called on the test definition (`this`):

```
fn logged_in(user = "admin") {
    this.before(|ctx| { ctx.jwt = login(user).token })   // per case, before the body
}
fn log_answer() {
    this.after(|ctx, result| { if !result.passed { ctx.log(`answer: ${ctx.answer}`) } })
}
```

Hooks: `this.before(|ctx| …)`, `this.after(|ctx, result| …)` (`result.passed`, `result.error`),
`this.around(|ctx, run| { …; run.call() })`, `this.on_request(|req| { req.headers["X"] = "y"; req })`,
`this.on_dirty(|ctx, report| …)`. Use them as `test "…" rollback logged_in() { … }`: put
`rollback` first so state created by later modifiers is undone too.

## Undo and scopes

- `rollback` (test modifier) = run the case inside `scoped`.
- `scoped(|| …)`: undo everything registered inside when it ends, success or failure.
- `transaction(|| …)`: undo on failure, keep (hand to the outer scope) on success.
- `undo(|| …)` / `undo("label", || …)`: register cleanup for state no request created. Returns
  whether a scope was open to take it. **For files use `write_file(path, content, undo: true)`**,
  not `undo(|| remove_file(path))`: it restores a file that existed and removes the directories
  it created; the hand-written undo does neither. Relative
  paths in it resolve as where it was registered (0.5+; before 0.5 they resolved against the
  working directory, so pass the absolute path `write_file` returns).
- Outside any scope (e.g. `klausur run`), undo actions aren't registered; klausur says so.
- A failed undo marks the case **dirty**; the run stops (unless `--on-dirty=continue`), lists
  what's left behind, and exits with 3.
- **Per file (0.5+):** `setup <expr>`, `setup { … }` and `setup let x = <expr>` run once before
  the file's first case; undos registered in them, and `teardown <expr>` / `teardown { … }`,
  run once after its last case, in reverse order of declaration. Use it for slow fixtures
  every test shares (a config change the server must pick up, an admin user). A failed setup
  skips the file's tests; a failed teardown is dirty. No `ctx` or cookies in setup; `setup let`
  values must be data (parallel cases get a copy) and only the file's own tests see them.
  Prefer per-case fixtures (`rollback` + a modifier) when tests change the fixture.

## Built-ins

| | |
|---|---|
| `env(name)`, `env(name, default)` | Process env, then `.env.<name>` (`--env name`), then `.env` |
| `log(x)`, `print(x)` | Into the case log (shown on failure, or always with `-v`) |
| `fail(msg)` | Fail now |
| `unique("alice")`, `unique()` (0.4+) | `alice-3f9c2a1b` / `3f9c2a1b`: data no other test uses. A suite's own `fn unique` replaces it |
| `uuid()`, `sleep(ms)` | `sleep` is for pacing only; wait for conditions with `poll` |
| `json(path)`, `csv(path)`, `read_file(path)`, `read_blob(path)` | Relative to the file the call is written in, so a helper reads its own fixtures; the same for every built-in that takes a path. `read_file` is exact (CRLF stays CRLF) and UTF-8 only; `read_blob` for bytes |
| `file(path)`, `file_from(name, content[, type])`, `multipart(#{…})`, `form(#{…})` (0.6+) | Upload and form bodies |
| `write_file(path, content)`, `remove_file(path)`, `file_exists(path)` | `write_file` returns the absolute path |
| `write_file(path, content, undo: true)` (0.3+) | Also registers an undo that restores the earlier content, or removes a new file (0.5+: and the directories it created): the way to write fixture files |
| `symlink(target, link, undo: true)`, `is_symlink(path)` (0.8+) | A symlink at `link` to `target` as written (relative to the link's folder); the undo removes only the link. Windows needs Developer Mode or admin rights |
| `watch_file(path)` (0.3+) | `.lines()` (0.5+: complete lines only) / `.text()`: what was appended since, e.g. `expect !log.lines().some(\|l\| l.contains("ERROR"))` |
| `now()`, `now("%d.%m.%Y")`, `today()` (0.3+) | Local time: ISO 8601, a strftime pattern, `2026-11-05` |
| `raw(x)`, `url_path(x)` (0.3+) | Insert verbatim; insert a path into a URL |
| `url_encode(x)` (0.6+) | Percent-encode one component, for text built by hand. Not inside `{{…}}` in a URL: that's encoded already |
| `html_select(html, css)`, `xml_select(xml, css)` | `[#{tag, text, attrs, html}]` (`xml` for XML); `html` is the **outer** markup. 0.3+ adds `inner_html`/`outer_html` (`inner_xml`/`outer_xml`) |
| `json_ld(html)` (0.3+) | Every JSON-LD script of a page, parsed (arrays flattened) |
| `html_text(html)` | Visible text of a page |
| `json_path(value, "$..url")` | Every value a JSONPath selects, as an array |
| `regex_match`, `regex_find`, `regex_find_all`, `regex_captures`, `regex_replace` | `(text, pattern, …)` |
| `base64_encode`, `base64url_encode`, `base64_decode`, `base64_decode_blob`, `jwt_decode(token)` | `jwt_decode` → `#{header, claims, signature}`, unverified |
| `sse_parse(text)` | `[#{event, data, id}]` |
| `ctx()` | The running case's context (in functions; `ctx` in test bodies) |
| `browser()` | Browser tests, see `browser.md` |

## CLI

```
klausur test [paths…] ["name filter"…] [--tag T] [--case k=v|label] [--seed N]
             [-j N] [-v] [--timeout SECS] [--env NAME] [--on-dirty=abort|continue] [--headed]
             [--fail-fast] [--junit FILE] [--watch]   # 0.4+: stop early; JUnit XML; rerun on change
             [--skip-tag T]                           # 0.5+: leave out tests with a tag
             [--runs N]                               # 0.8+: every case N times, "k of N failed"
klausur run file.kl[#name] [-a k=v …] [-q] [--env NAME] [--headed]
klausur run -e '<expr>' [-n N] [paths]   # 0.8+: evaluate with the suite's requests; -n counts results
klausur list [paths…]
klausur update                           # 0.4+: replace klausur with the latest release
klausur init [dir] [--auth basic|bearer] # 0.4+: a suite to start from (src/test/klausur)
```

Arguments that are existing paths select files or directories (searched for `*.kl`); others
filter test names by substring. Without paths, `test` uses the current directory. `run` prints
the trace and headers on stderr and the body on stdout (`| jq` works); argument values are parsed
as JSON when they can be. Exit codes: 0 ok, 1 failed, 2 load error, 3 dirty.

## Pitfalls

- **Reserved words** can't be variable or parameter names: `call`, `eval`, `goto`, `match`,
  `case`, `default`, `new`, `with`, `async`, `await`, `spawn`, `this`, `var`, `static`,
  `shared`. Pick `kind` for `match`, `entry` for `case`, `fallback` for `default`. As keys
  they're fine from 0.5: `body.default`, `#{ call: 1 }`; before 0.5 write `body["default"]`
  and `#{ "call": 1 }`.
- **In-place methods return `()`**: `s.trim()`, `s.replace(a, b)`, `a.sort()`, `a.reverse()`
  change the value and return nothing. Use `trimmed()`, `sorted()`, `reversed()`, or call the
  in-place method on its own line and use the variable afterwards.
- **`"…"` doesn't interpolate**; use backticks: `` `user-${id}` ``.
- **One namespace**: the same `fn` in two test files is a load error ("first defined here").
- **Missing keys are `()`**: `body.typo` silently is null. Assert shapes with `is`.
- **Raw request variants have no undo**: if the service wrongly accepts what a test expects it to
  reject, that state stays. Register cleanup when it matters:
  `if r.status == 201 { undo(|| deleteUser(r.body.id)) }`.
- **Named arguments** work on calls to functions and requests (`f(a: 1)`) and on built-in
  methods that take options (`page.wait(sel, state: "hidden")`). On your own functions called
  as methods (`x.f(a: 1)`, or `x.f()` leaving out a default) they lost `x` before 0.7: write
  `f(x, a: 1)` there. A map's function property (`obj.save()` with `save: Fn("…")`) can't take
  named arguments.
- **No named arguments inside `${…}`**: `` `${f(a: 1)}` `` is a load error. Assign first:
  `let v = f(a: 1)`, then `` `${v}` ``.
- **Slashes in URL values become `%2F`**: a path parameter needs `url_path(x)` (0.3+) or
  `raw(x)`.
- **Closures capture by value** at creation; hooks get fresh values through `ctx`.
- **Integer division** truncates; use a float (`7.0 / 2`) for 3.5.

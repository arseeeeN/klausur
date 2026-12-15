# klausur — language & tool spec (draft)

Status: **draft**. Sections marked *(post-v1)* are designed but not implemented yet. §11 lists
what the current implementation covers.

klausur is an API client and testing tool. It scales from "send this one request,
but nicer than curl" up to integration test suites with parameterized and fuzzed
tests and automatic rollback of created state.

Files use the `.kl` extension.

---

## 1. Design principles

1. **Requests are declarations, everything else is code.** A request block
   describes exactly one exchange declaratively. Sequencing, loops and logic live in
   functions and tests.
2. **Expressions everywhere.** Values, assertions, captures and arguments are all
   expressions, so there is no special predicate vocabulary.
3. **Extensible by the user.** Modifiers, generators and helpers are functions
   written in the language itself. Built-ins use the same mechanisms.
4. **Never leave a mess silently.** When cleanup fails, the user is told loudly
   and precisely what is left behind and how to recover.

Scripting is done in [Rhai](https://rhai.rs). klausur's own parser handles the file
structure (request blocks, tests, modifiers, named arguments). Rhai evaluates the
expressions and the bodies of `fn`s and tests.

---

## 2. Lexical basics

- `//` line comments and `/* */` block comments, the same as Rhai. In a `connection` block, `//` only starts a comment at the start of a
  line or after whitespace, so `https://…` is safe. `send` bodies are never
  scanned for comments; their content is literal. In code bodies, Rhai handles comments natively.
- `{{ expr }}` interpolates an expression into request text (see §4.3).
- Identifiers follow Rhai rules. Rhai reserves some words (`default`, `new`, `case`, `call`,
  `with`, …) that JSON uses as keys; as a property or a map key they're written as strings
  for you: `body.default` is `body["default"]`, `#{ call: 1 }` is `#{ "call": 1 }`. They still
  can't name a variable or a parameter.
- **Semicolons are optional.** In code bodies, a newline ends a statement unless the line
  obviously continues: it ends with an operator or `,`, or the next line starts with `.`,
  `&&`, `||`, `else`, `catch`, or a closing bracket. klausur inserts the `;` that Rhai needs.
- `null` is accepted as a value. It's Rhai's `()`, and JSON `null` converts to and from it.

---

## 3. Top-level items

A file is a sequence of top-level items. Their order doesn't matter, except for
`let`s that depend on each other.

| Item | Form |
|---|---|
| Variable | `let name = expr` |
| Function | `fn name(params) { … }` (plain Rhai function) |
| Request | `@name(params) modifiers { … }` |
| Test | `test "name" (params) modifiers { … }` |
| Import | `import "path.kl"` / `import "path.kl" as ns` |
| Setup | `setup expr`, `setup { … }`, `setup let name = expr` (§8.7) |
| Teardown | `teardown expr`, `teardown { … }` (§8.7) |

Imports are resolved relative to the importing file, and each file is loaded once. In this
version, all requests and functions share **one namespace** across files. An alias
(`ns::create(...)`) checks that the name is defined in that file and makes the call site
clearer, but two files can't define the same name. Real per-file namespaces are post-v1.

```
let base  = "https://api.example.com"
let token = env("API_TOKEN")
```

---

## 4. Request blocks

```
@createUser(name = "alice", role = "user") {
    connection {
        POST {{base}}/users
        Authorization: Bearer {{token}}
    }

    send { "name": {{name}}, "role": {{role}} }

    expect {
        status == 201
        body.id is string
    }
    let id = body.id

    undo {
        DELETE {{base}}/users/{{id}}
    }
}
```

`@name` binds a callable request value to `name`. Parameters can have default
values.

### 4.1 Sections

| Section | Required | Count | Meaning |
|---|---|---|---|
| `connection { … }` | yes | 1 | Protocol line plus headers / metadata |
| `send …` | no | ≤1 | Request payload |
| `expect …` | no | ≤1 | Assertions on the response |
| `let x = expr` | no | any (unique names) | Captures, exposed on the result |
| `undo …` | no | ≤1 | Compensating action (see §7) |

A request block is **declarative**. Sections appear at most once, and their source
order is irrelevant. A duplicate section is a parse error that points at both
occurrences. The runtime always runs a block in this order:

1. resolve `connection`
2. send `send`
3. receive the response
4. evaluate `expect`
5. bind the `let`s
6. register `undo`, but only if `expect` passed

`klausur fmt` rewrites the sections into the canonical order above.

### 4.2 Connection & protocols

The first line of `connection` selects the protocol by its verb:

| Verb | Protocol | v1 |
|---|---|---|
| `GET POST PUT PATCH DELETE HEAD OPTIONS` | HTTP | ✓ |
| `WS` | WebSocket | *(post-v1)* |
| `GRPC host Service/Method` | gRPC | *(post-v1)* |
| `WT` | WebTransport | *(post-v1)* |

Server-sent events run over HTTP, so they have no verb of their own: a `text/event-stream`
response gets them as `events`, and the `stream` modifier reads them as they arrive (§4.6).
`SSE` as a verb is a load error that says so.

The lines after the protocol line are headers, `Name: value`, with interpolation.

The HTTP method can be a variable, written as one interpolation in place of the verb:

```
@indexFile(jwt, url, file, method = "POST") {
    connection {
        {{method}} {{base}}/api/indexing/file
        Authorization: Bearer {{jwt}}
    }
    send = multipart(#{ url: url, file: file })
    expect body.status == if method == "PUT" { "updated" } else { "indexed" }
}
```

- The interpolation must be the whole first word: `P{{x}}T` is a load error.
- The value is checked on every call. It must be a string of HTTP token characters, so
  custom methods such as `PURGE` work, and `()` or `"P T"` fail the call.
- It is sent as given. Methods are case-sensitive, so `"put"` isn't uppercased. If an
  expectation fails after a lowercase standard method was sent, the failure says so.
- Literal methods are still checked when the file loads.
- `undo` doesn't know which method was sent. If that matters, undo with a function that
  branches on the parameter: `undo cleanup(method, jwt, url)`, with
  `fn cleanup(method, jwt, url) { if method == "POST" { deleteByUrl(jwt, url) } }`.

### 4.3 `send` and interpolation

- `send { … }` / `send [ … ]`: a **JSON body**. Inside it, `{{expr}}` inserts the
  value *as JSON*: `{{name}}` becomes `"alice"`, `{{tags}}` becomes `["a","b"]`, and
  quotes and escaping are handled for you. If no `Content-Type` is set,
  `application/json` is used.
- ```` send ``` … ``` ````: a **raw text body**. `{{expr}}` inserts the value as
  plain text.
- `send = expr`: a body computed by script.
  - A map or array is serialized to JSON.
  - A string is sent as-is, and a blob as bytes.
  - `multipart(#{ … })` becomes a `multipart/form-data` body. Plain values become fields,
    `file(...)` values become file parts, and arrays become repeated parts.
  - `form(#{ … })` becomes an `application/x-www-form-urlencoded` body, the way an HTML form
    posts it: names and values encoded, spaces as `+`, arrays as repeated fields, `()` left
    out. A file or blob value is an error; files need `multipart`.
  - A `file(...)` is sent as raw bytes, with its content type.
- In header values, `{{expr}}` inserts the value as plain text. **A header with a null
  interpolation is left out**, so `Authorization: Bearer {{jwt}}` with `jwt = ()` sends no
  `Authorization` header.
- In the URL, an interpolation at the very start is inserted verbatim, so `{{base}}/users`
  works. Every later interpolation is percent-encoded as a URL component: everything except
  `A–Z a–z 0–9 - . _ ~`.
- **In the query string, a `name=value` pair with a null interpolation is left out**, like a
  header: `?parent={{parent}}&limit={{limit}}` with `parent = ()` sends `?limit=10`, and `?`
  goes too when no pair is left. An empty string is still sent (`parent=`). In the path a null
  is an error, since an empty segment would quietly ask for another resource.
- `raw(x)` inserts `x` verbatim everywhere: no URL encoding, and raw JSON in JSON bodies.
- `url_path(x)` inserts a path into a URL: each segment percent-encoded, the slashes kept, so
  `{{base}}/.rest/nodes/v1/website{{url_path(page)}}` works for `page = "/my site/news"`. A `?`
  in it is encoded too (`/x?a=1` → `/x%3Fa%3D1`): the query goes separately, as its own
  `?a={{a}}` in the URL.
- `url_encode(x)` returns `x` percent-encoded as one component, for text built by hand (a query
  string in a variable, a raw body). Interpolations in URLs are encoded already, so
  `{{url_encode(x)}}` there encodes twice.
- Inside a JSON string literal, `"id-{{x}}"` inserts the value escaped, without quotes.
- After interpolation, a JSON body must be valid JSON; otherwise the request fails before
  it is sent.

### 4.4 `expect`

`expect` takes a single expression, or a block of them (one per line). Every
expression must evaluate to `true`. The following are in scope:

- `status` (int)
- `headers` (map, case-insensitive)
- `body` (parsed JSON if possible, otherwise a string)
- `raw` (blob)
- `duration` (ms)
- the request's parameters

A failure report shows the expression, the values of its sub-expressions, and the
request and response.

`x is <type>` is sugar for a type check: `string`, `int`, `float`, `number`, `bool`,
`array`, `map`, `blob`, `null`.

For a failed comparison, the report shows both values, e.g. `expectation failed: 404 == 200`.
In `a && b` chains, it reports the part that failed.

Any other failed expectation lists the values of its parts under `where:`:

```
  x expectation failed: the expression is false
   ,-[rbac.test.kl:42:12]
42 |     expect !r.urls.contains(SALARIES_URL)
  where:
    r.urls = ["klausur://otterbrook/office","klausur://otterbrook/hr/salaries"]
    SALARIES_URL = "klausur://otterbrook/hr/salaries"
```

- It shows variables, property chains and function arguments, but not literals.
- For a chain it shows the receiver of the last call, and for `expect hit.ready` it shows `hit`.
- `xs.all(|x| …)` lists the elements it fails for, and `xs.some(|x| …)` the ones it holds for.
  That's useful under `!`: `expect !values.some(|v| v.contains(SECRET))`.
- Every part is evaluated once, so a request inside an expectation is sent once.

### 4.5 Calling requests

```
let u = createUser(name: "bob")        // named arguments
let u = createUser("bob", "admin")     // positional arguments
```

A call runs the request and returns a **result** with these fields:
- `status`, `headers` (lowercase names), `body`, `raw`, `duration` (ms)
- `request`: the method, URL, headers and body that were sent
- every capture as a field (`u.id`)

Redirects are not followed, so a `302` is reported as a `302`. A response that arrives before
the body is completely sent (a `413` for a too large upload) is reported as that response, like
curl does; the rest of the body isn't sent. The default request timeout
is 30 s; change it with `--timeout`, or per request with the `timeout` modifier (§7.3).

If `expect` fails, the call raises an error, which fails the enclosing test or
function. For now, catch the error with Rhai's `try { … } catch (e) { … }`, which is a
statement. A dedicated non-raising form, like `try_createUser(...)` or `createUser(...)?`,
is still open.

Requests and functions are called **the same way**, with no syntax that marks a
call as a request. That way a request can be turned into a wrapping `fn` without
changing any call site, and both can be passed around as values. Requests and
functions share a namespace, so defining a name twice is a load-time error.
Editors and the reporter can tell the two apart, because every name is resolved
when the file loads. If it turns out in practice that callers need to see which
calls do I/O, a distinction can be added later.

**Implementation note.** A request block is parsed into a **Rust struct**, which
is the single source of truth. Each expression inside it (interpolations, `expect`
lines, captures) is compiled once into a Rhai AST. The request is registered in
the Rhai engine as a **native function**. When it's called, Rust evaluates those
expressions with the bound parameters and runs the steps in the order from §4.1.
To scripts, a request is an ordinary function value. Tooling (`run`, the TUI,
`fmt`, the journal) works on the struct. Named arguments and defaults use the same
mechanism for requests and `fn`s. See §13 for how the parsing is split between
klausur and Rhai.

### 4.6 Streamed responses

Normally a request returns once the whole response is in. With the `stream` modifier it returns
as soon as the status and headers are there, and the body is read as it arrives: for server-sent
events from an LLM chat, a change feed that never ends, NDJSON or other chunked output.

```
@chatStream(message, jwt = ()) stream timeout("10s") {
    connection {
        POST {{base}}/api/chat/stream
        Authorization: Bearer {{jwt}}
        Accept: text/event-stream
    }
    send { "message": {{message}} }
    expect status == 200                      // runs as soon as the headers are in
}

test "the answer streams" {
    let r = chatStream("What is the vault code?")
    let first = r.events.next(within: "5s")
    expect first.event == "config"
    let done = r.events.wait_for(|e| e.event == "complete", within: "90s")
    expect r.events.seen().filter(|e| e.event == "chat").len() > 1
    expect done.at - first.at > 0             // ms since the request was sent
}

test "saving a page announces the change" {
    let feed = events(ctx.token)              // a feed that never ends
    savePage(ctx.token, "/x", "new text")
    let e = feed.events.wait_for(|e| e.event == "changed", within: "5s")
    expect e.data.path == "/x"
    feed.close()
}
```

- The response has `status`, `headers`, `duration` (until the headers) and `request` as usual,
  and instead of `body` a stream: `events` for `text/event-stream`, `lines` for anything else.
  `expect`, `let` and `undo` in the block see the headers.
- Items: an event is `#{event, data, id, at}`, a line `#{text, data, at}`. `data` is parsed
  JSON when it is JSON, otherwise text. `at` is the time since the request was sent, in ms, so
  the time to the first event or between two can be checked.
- Reading:

  | On a stream | Does |
  |---|---|
  | `next()` | The next item not read yet; `()` once the stream has ended and everything was read |
  | `wait_for(\|e\| …)` | Read items until one matches, and return it |
  | `read_all()` | Wait for the end, and return every item |
  | `seen()` | Every item that arrived so far, right away (read or not) |
  | `text()` | The body so far, as text |
  | `ended` | Whether the stream has ended |
  | `close()` | Close it; `r.close()` on the response does the same |

- `next`, `wait_for` and `read_all` take `within:` (default: the request timeout). When it runs
  out, the call fails, and the report shows every item with its time.
- `timeout` covers connecting, sending and waiting for the headers, not the body: a stream may
  never end. The test's `timeout` and Ctrl-C still end any wait.
- The connection closes with `close()`, or once nothing refers to the stream any more (at the
  latest when the test is done), so an endless feed doesn't stay open.
- `stream` doesn't go with `poll`; to wait for a stream to start, use the `poll(|| …)` built-in.

#### WebSocket *(post-v1)*

For conversational protocols, a call returns an **open handle**. The conversation
takes place in imperative code:

```
@chat(room) {
    connection { WS wss://chat.example.com/rooms/{{room}} }
}

test "chat greets" {
    let ws = chat("lobby")
    ws.send(#{ type: "hello" })
    expect ws.receive().type == "welcome"
}
```

The handle closes when its scope ends.

---

## 5. Functions

Functions are ordinary Rhai functions, plus default parameter values and named
arguments, which work exactly as they do for requests (§4.5). They can call
requests and other functions, and order matters as usual. `expect expr` can be used as a statement
anywhere. `assert` is an alias for it.

```
fn onboard(name) {
    let u = createUser(name: name)
    getUser(u.id)
    u
}
```

### 5.1 Built-in functions

| Function | |
|---|---|
| `env(name)`, `env(name, default)` | Environment variable (§9); fails if unset and no default |
| `raw(x)` | Insert verbatim into templates (§4.3) |
| `json(path)`, `csv(path)`, `read_file(path)` | Read files relative to the file the call is written in: a helper in `lib.kl` reads its own fixtures, whichever test calls it. The same goes for every built-in that takes a path (`file`, `read_blob`, `write_file`, `remove_file`, `file_exists`, `watch_file`, and in browser tests `upload`, `screenshot` and a route's `path`). CSV rows become maps, with numbers and booleans converted. `json` and `csv` skip a UTF-8 byte order mark; `read_file` returns the text exactly (line endings included) and must be UTF-8 |
| `scoped(\|\| …)`, `transaction(\|\| …)` | Undo scopes (§8.2) |
| `ctx()` | The running case's context (§7.1). Lets hooks hand values to the test body |
| `log(x)`, `print(x)` | Add to the case log, shown on failure or with `-v`. Maps and arrays are shown as JSON, here and in `${…}` |
| `fail(msg)` | Fail with a message |
| `uuid()` | |
| `unique()`, `unique(prefix)` | 8 random hex characters, or `prefix-` and them: data no other test or earlier run uses. From the case's generator, so `--seed` reproduces it. A suite's own `fn unique` replaces it |
| `sleep(ms)` | Wakes up early for Ctrl-C and the test's `timeout`. To wait for a condition, use `poll` (§7.3) |
| `gen::…` | Generators (§6.2) |
| `file(path)`, `file_from(name, content[, type])`, `read_blob(path)` | Files to upload; the content type is guessed from the name |
| `write_file(path, content)`, `remove_file(path)`, `file_exists(path)` | `content` is a string or a blob, and missing folders are created. `write_file` returns the absolute path. `remove_file` returns whether the file existed |
| `write_file(path, content, undo: true)` | Also registers an undo that puts back what was there: the earlier content, or no file (and none of the directories it created) |
| `symlink(target, link)`, `symlink(target, link, undo: true)`, `is_symlink(path)` | A symbolic link at `link`, pointing to `target` as written (a relative target is relative to the link's folder; on Windows, `/` becomes `\`). Fails if something is at `link` already. The undo removes the link, never the target, and the folders it created. On Windows it makes a file or folder link depending on the target, and needs Developer Mode or admin rights. `file_exists` follows links; `remove_file` removes the link |
| `skip()`, `skip(reason)` | End the case as skipped, e.g. when the server runs in a mode the test doesn't apply to. `try`/`catch` can't intercept it; undo runs as usual, `retries` doesn't repeat it, `after` hooks see `result.skipped`, and `--fail-fast` ignores it. In a file's `setup`, it skips all of the file's tests with that reason |
| `watch_file(path)` | Remembers how long a file is; `.text()` returns what was appended since (from the start if the file was rotated), `.lines()` its complete, non-empty lines (not a line still being written). For "no new errors in the service's log" |
| `now()`, `now(format)`, `today()` | Local time: ISO 8601 with the offset, a strftime pattern (`"%d.%m.%Y"`), or `2026-11-05` |
| `undo(\|\| …)`, `undo(label, \|\| …)` | Register a cleanup that isn't tied to a request (§8.1) |
| `multipart(#{ … })` | A `multipart/form-data` body (§4.3) |
| `form(#{ … })` | An `application/x-www-form-urlencoded` body (§4.3) |
| `url_encode(x)` | `x` percent-encoded as one URL component (§4.3) |
| `sse_parse(text)` | Server-sent events as `[#{event, data, id}]`. Responses with `text/event-stream` get them as `events` automatically |
| `base64_encode`, `base64url_encode`, `base64_decode`, `base64_decode_blob` | |
| `jwt_decode(token)` | `#{header, claims, signature}`, without verifying the signature |
| `regex_match`, `regex_find`, `regex_find_all`, `regex_captures`, `regex_replace` | `(text, pattern, …)`; named groups in `regex_captures` become a map |
| `html_select(html, css)`, `xml_select(xml, css)` | Elements matching a CSS selector, as `[#{tag, text, attrs, inner_html, outer_html}]` (`inner_xml`, `outer_xml` for XML; `html`/`xml` are the outer markup too). `text` has its whitespace collapsed. XML namespaces are ignored: `entry > title` matches Atom's `<entry>` |
| `json_ld(html)` | The page's JSON-LD: every `<script type="application/ld+json">`, parsed; a script holding an array contributes its items |
| `html_text(html)` | The visible text of a page, without `<head>`, scripts and styles |
| `json_path(value, path)` | Every value a JSONPath (RFC 9535) selects, as an array: `json_path(body, "$..url")`. The leading `$` is optional |
| `s.trimmed()`, `a.sorted()`, `a.sorted(\|x, y\| …)`, `a.reversed()` | Changed copies. Rhai's own `trim`, `sort` and `reverse` change the value in place and return `()`, so `let t = s.trim()` is `()`. For case, Rhai's `to_lower()` and `to_upper()` already return copies |
| `s.last_index_of(x)`, `a.last_index_of(x)`, `a.last_index_of(\|x\| …)` | The last position of a substring (in characters), a value or an element the closure accepts; -1 if there's none. The counterpart of Rhai's `index_of` |

Top-level `let`s are evaluated **lazily** on first use. So their order doesn't matter, and
an unused `env("X")` doesn't fail when `X` isn't set.

---

## 6. Tests

```
test "name" (params) modifiers { body }
```

Code never calls a test. The **runner** invokes it once per case, using the
parameter sources the test declares.

### 6.1 Parameter sources

- **Values:** `(role in ["user", "admin"])`. Any iterable works, including arrays and
  ranges. When a test has several `in` parameters, it runs every combination of
  their values (the cartesian product).
- **Tables:** `(user, pass, ok) cases [ #{…}, #{…} ]`. Each row is one case.
  `cases csv("file.csv")` and `cases json("file.json")` load rows from a file. Each row must
  have exactly the parameters that have no `in` source. Rows may hold closures
  (`rule: |path| …`), for values that depend on something only the case knows.
- **Generators:** `(name in gen::string(1..64))`. The test samples `runs(n)`
  times. When combined with lists, it takes n samples per combination.
- **When sources run:** `in` sources and `cases` tables are evaluated once, when the run is
  planned, before any case and before `setup` (§8.7), so they may call requests
  (`(call in protected_calls())`) but can't use `setup let` values. Parallel workers run the
  planned cases rather than evaluating the sources again. If a source fails, only its test is
  reported as an error.

```
test "login" (user, pass, ok) cases [
    #{ user: "alice", pass: "secret", ok: true  },
    #{ user: "alice", pass: "wrong",  ok: false },
] {
    expect login(user: user, pass: pass).status == if ok { 200 } else { 401 }
}
```

Each case is reported on its own, with its arguments:
`✓ login [user="alice", pass="wrong", ok=false]`.

### 6.2 Generators & seeds

The built-in generators live in `gen::`:
- `int(range)`
- `float(range)`
- `string(len_range)`
- `email()`
- `uuid()`
- `one_of(...)`
- `array(gen, len_range)`
- `map(#{ k: gen })`

`gen::from_schema(openapi(file), "Type")` *(post-v1)* derives a generator from an
OpenAPI schema.

Users write their own generators with `gen::custom(|rng| …)`, as plain functions:
`fn even() { gen::custom(|rng| rng.int(0, 50) * 2) }`. `rng` has the methods `int(lo, hi)`,
`float()`, `bool()`, `pick(array)` and `string(len)`. `gen::rng()` returns the running case's
generator, for randomness inside test bodies. Generator values passed to `gen::map` and
`gen::array` can be nested generators or plain values.

A test with generator parameters runs **25 samples per combination** unless it sets
`runs(n)`.

Every run has a seed, shown in the summary when generated cases ran. Each case's seed is
derived from the run seed, the file, the test name and the case's index. So
`klausur test --seed N` reproduces the same values even when other tests are filtered
out, and the failure report prints the exact rerun command. Shrinking failing inputs is
*(post-v1)*.

### 6.3 Case labels

The report names each case after its arguments: `rules [role="admin", n=3]`. Maps and lists
shrink to `{…}` and `[…]`. The `label` modifier names the case instead. Its argument is an
expression evaluated per case, with the case's arguments in scope:

```
test "read rules" (name, acl, visible) cases [
    #{ name: "deny subtree", acl: #{…}, visible: false },
] label(name) { … }

test "role matrix" (endpoint in ["stats", "health"], role in ["none", "admin"]) label(`${role} → ${endpoint}`) { … }
```

No key is reserved: `name` above is an ordinary parameter. A failing case lists its full
arguments under the label.

### 6.4 Pinning cases from the CLI

`klausur test "login" --case user=alice` runs only the matching cases. `--case "deny subtree"`
matches a label exactly.

---

## 7. Modifiers

Modifiers sit between a test's parameter list and its `{`. They're written as a
bare name or as a call: `rollback runs(200) as_user("admin")`.

### 7.1 Semantics

A modifier is a Rhai function called **method-style on the test definition**, so
`rollback runs(200)` desugars to `t.rollback(); t.runs(200);`. Inside it, `this`
is the test definition, which exposes:

| API | Purpose |
|---|---|
| `this.before(\|ctx\| …)` | Runs before each case |
| `this.after(\|ctx, result\| …)` | Runs after each case |
| `this.around(\|ctx, run\| …)` | Wraps each case; `run.call()` runs the inner part |
| `this.on_request(\|req\| …)` | Middleware for every request in the case. Receives `#{method, url, headers, body}` and returns the (modified) map |
| `this.on_dirty(\|ctx, report\| …)` | Called if rollback fails (see §8.4) |
| `this.meta(key, value)` | Settings read by the runner (tags, run count, …) |

`ctx` is the context of one running case:
- `ctx.headers`: default headers for every request
- `ctx.test`, `ctx.args`: the test's name and arguments
- `ctx.cookies`: the case's cookies, name → value, for tests marked `cookies` (§7.2)
- `ctx.log(x)`
- in test bodies, `ctx` is also a variable, so `ctx.answer = …` works
- any other property, e.g. `ctx.user = …`, as free-form storage that the body can read
  through `ctx()`

Hook semantics:
- **`before`:** if a `before` hook fails, the case fails and the inner layers don't run.
  The `after` hooks of that layer still run.
- **`after`:** receives `#{passed, error}`.
- **`around`:** gets `run`, and `run.call()` returns `#{passed, error}`. If the hook returns
  that map, it decides the case's outcome; it can even turn a failure into a pass. If it
  returns anything else, the outcome of the last `run.call()` counts. If it never calls
  `run`, the inner part is skipped and the case passes.

Modifiers are applied **outside-in**, so the first one listed wraps all the others.
That makes the order meaningful: in `rollback as_user("admin")`, the user that
`as_user` creates is inside the scope and gets cleaned up.

```
fn as_user(role) {
    this.before(|ctx| {
        let u = createUser(role: role)
        let s = login(user: u.name, pass: u.password)
        ctx.headers["Authorization"] = `Bearer ${s.body.token}`
    })
}
```

An unknown modifier is a load-time error with a suggestion ("did you mean
`rollback`?").

### 7.2 Built-ins

These are implemented in Rust on top of the same API:
- `rollback`: runs each case inside `scoped` (§8.2)
- `timeout("5s")`: also `"500ms"`, `"2m"` or an integer in ms. It applies to the whole case,
  hooks included. In-flight requests are cut off when time runs out; the cleanup that
  follows isn't.
- `retries(n)`: up to `n` extra attempts
- `runs(n)`: samples for generator parameters; without generators, runs each case `n` times
  and reports it once, with how many runs failed (like `--runs`, §10)
- `seed(n)`
- `tags(…)`
- `skip("reason")`. As a function, `skip()` / `skip("reason")` also skips at run time, from a
  body, a hook or a file's `setup` (§7.2)
- `only`
- `label(expr)`: names each case in the report (§6.3)
- `parallel`: the test's cases may run at the same time as other `parallel` cases (§7.4)
- `parallel("llm")`, `parallel("db", 2)`: parallel, but at most 1 (or 2) cases of the group at
  once, e.g. for an LLM or a rate-limited service, while other `parallel` tests still overlap
- `cookies`: each case gets a cookie jar, like a browser's. Every request of the case,
  hooks and undos included, stores the cookies the response sets (`Set-Cookie`) and sends the
  ones that apply to its URL (by domain, path, `Secure` and expiry). A request that sets its
  own `Cookie` header sends only that one. Parallel cases each have their own jar.
  `ctx.cookies` reads the jar (name → value; `()` without the modifier), and
  `set_cookie(url, "name=value; Path=/")` adds a cookie as if `url` had set it.

### 7.3 Modifiers on requests and functions

Requests take modifiers between their parameters and `{`: `timeout`, `poll`, and `stream`
(§4.6).

```
@chat(message) timeout("120s") {
    connection { POST {{base}}/api/chat }
    send { "message": {{message}} }
}
```

The argument is evaluated on every call, with the parameters in scope:
``timeout(`${ms * 3}ms`)`` works. It overrides `--timeout` for that request and is still cut
short by a test's `timeout`.

`poll` repeats a request until a condition holds, for work a service does in the background:

```
@jobStatus(id) poll(until: body.state == "done", every: "1s", within: "2m") {
    connection { GET {{base}}/jobs/{{id}} }
    expect body.result.errors == []
}
```

- `until` is evaluated after every response, with the response in scope the way `expect`
  sees it. It can also be a closure, which gets the response: `until: |r| r.status == 200`.
  It must give `true` or `false`.
- `every` is the pause between attempts (default `"1s"`). `within` bounds the whole wait
  (default `"60s"`), and a test's `timeout` still cuts it short.
- An attempt that gets no response (connection refused, `timeout` hit) counts as "not yet",
  so `poll` also waits for a service to come up.
- `stable_for: "1s"` waits until the condition has held for that long without a break: polling
  goes on after the first success, and any attempt where it doesn't hold starts over. For a
  service that settles in a burst, e.g. one that reloads its configuration several times for
  one change.
- `expect`, `let` and `undo` run once, on the response that satisfied `until` (with
  `stable_for`, the last one).
- When `within` runs out, the call fails with the number of attempts and the last response,
  or the last error; with `stable_for`, also whether the condition held at all.

`poll(while: …, for: …)` checks the opposite: that something keeps holding, for instance that
a file the service should ignore never gets indexed.

```
@stillUnindexed(name) poll(while: body.total == 0, every: "1s", for: "15s") {
    connection { GET {{base}}/search?q={{name}} }
}
```

- The request repeats for the whole of `for`, and the call fails on the first response
  where `while` doesn't hold, showing that response.
- `for` is required. `within` and `stable_for` go with `until`, `for` with `while`.
- Unlike `until`, an attempt that gets no response fails the call: it proves nothing about the
  condition.
- `expect`, `let` and `undo` run once, on the last response.

A polling call blocks the test that makes it, like any other request. Polling needs no
`async` in the scripting language.

The built-in `poll(f, …)` does the same for any call: a request that doesn't poll by itself, a
browser read, a file, a helper. It calls `f` until the condition holds and returns the last value.

```
let r = poll(|| page(site, "/news"), until: |r| r.status == 200, within: "5s")
poll(|| file_exists("out/report.pdf"), until: |done| done, every: "200ms")
poll(|| publish(id))                       // until the call succeeds: its own `expect` passes
poll(|| count(), while: |n| n == 0, for: "10s")
```

- It takes the modifier's options. `until` and `while` are closures that get the value.
- Without `until` or `while`, it calls `f` until the call doesn't fail.
- With `until`, a call that fails counts as "not yet", like an attempt without a response;
  when it gives up, the report shows the last value, or the last failure with its exchange.
  With `while`, a failing call fails at once.
- Every attempt runs `f` in full, `undo`s included: poll reads, not requests that create
  things.

*(post-v1)* Modifiers on `fn`s.

### 7.4 Parallel tests

Tests run one at a time unless they're marked `parallel`. A test that checks global state
("exactly one document exists", "the count went up by one") would break if another test
changed that state meanwhile. Tests don't run in parallel by default, so a test that works
on its own can't fail only because of another one.

```
test "indexing needs the write role" (role in ["none", "reader", "admin"]) parallel { … }
```

- Up to `-j N` (default 4) `parallel` cases run at once, including cases of the same test.
- Tests keep their order. A test without `parallel` waits until every running case has
  finished and runs alone, and nothing after it starts until it's done. Only neighbouring
  `parallel` cases overlap each other.
- So a final check like `"bulk rollback left nothing behind"` can stay serial and still see
  every earlier `parallel` test finished and cleaned up.
- Results are printed in declaration order, whatever order they finish in.
- `-j 1` runs everything serially.
- A group (`parallel("llm", 1)`) caps how many of its cases run at once, on top of `-j`. Tests
  name the group they share; each case is held back while its group is at the limit the test
  gives.

Each worker thread loads its own copy of the files. Top-level `let`s are evaluated once per
worker, and `cases` sources are read once per worker. `setup` runs once, on the main thread;
workers get the values of `setup let` as data (§8.7). With `-v`, the request trace of a
`parallel` case goes into its log rather than straight to stderr, so it isn't interleaved.

---

## 8. Undo, rollback & failure handling

### 8.1 Undo actions

`undo` holds a compensating action. It can be written in three ways:

- An inline request, `undo { DELETE {{base}}/users/{{id}} }`. This is shorthand for
  a `connection` block.
- A full form with its own sections: `undo { connection {…} expect … }`.
- A call: `undo deleteUser(id)`.

Code that changes state without a request registers its cleanup with the `undo` function:

```
fn maintenance_on() {
    set_mode("maintenance")              // a helper that changes state some other way
    undo("end maintenance", || set_mode("normal"))
}
```

For files, `write_file(path, content, undo: true)` is the better way: its undo puts back a file
that was there before and removes the directories the write created. A hand-written
`undo(|| remove_file(path))` does neither, so it can destroy an existing file and leaves empty
directories behind.

The closure goes onto the same stack as request undos, so it runs with `rollback`, `scoped` and
`transaction`, and a failure shows up in the dirty report. `undo` returns whether it was
registered: with no scope open, it isn't.

Undo actions run with relative paths resolved as where they were registered, so
`undo(|| read_file("out/a.txt"))` reads the same file as `read_file("out/a.txt")` next to it.

An undo action is **registered only after its request's `expect` passed**. At
registration it captures the request's parameters and captures by value.

The exception is a request that **timed out**: the server may still complete it. Its undo is
registered anyway, with the parameters only. If the undo needs a capture from the missing
response, it fails, and the case is reported as dirty with "outcome unknown".

The default success criterion for an undo is `status` 2xx, **or 404/410**. "Already
gone" counts as success, so undo is idempotent. An explicit `expect` in the undo
overrides this.

### 8.2 Scopes

There is one undo stack, divided into scopes. Two built-in functions open a
scope. They differ only in what happens when the scope exits:

| | On success | On failure (uncaught error) |
|---|---|---|
| `scoped(\|\| …)` | unwind | unwind, rethrow |
| `transaction(\|\| …)` | **commit** | unwind, rethrow |

- **Unwind** runs the scope's undo actions in reverse order (LIFO). An interrupt
  counts as a failure.
- **Commit** hands the scope's undo actions to the enclosing scope. Nothing is
  undone yet, but nothing is forgotten either:
  - A committed transaction inside a `scoped` or `rollback` test is still cleaned
    up when that outer scope unwinds.
  - A committed inner transaction is undone if an outer transaction fails later.
  - With no enclosing scope, the state persists and its journal entries are
    removed.
- Both functions return the closure's value.
- The `rollback` test modifier is sugar for running the whole case inside
  `scoped`.
- Requests called outside any scope don't register their undo. The CLI shows a
  hint that a cleanup action was skipped. Error handling outside scopes is
  manual.

```
fn provision_customer(name) {
    transaction(|| {
        let org = createOrg(name: name)
        createUser(org: org.id, role: "admin")
        createBilling(org: org.id)   // fails: user deleted, then org deleted, error rethrown
        org
    })                               // succeeds: everything stays
}
```

Despite the name, `transaction` gives no atomicity or isolation. Other clients
can see the intermediate state, and undo is a best-effort compensation (the saga
pattern).

### 8.7 Setup and teardown per file

A fixture that every test of a file needs, and that is slow to make (a config change the
server has to pick up, a user with a role), can be made once for the file:

```
setup mail_off()                                  // any expression
setup {                                           // or a block
    write_file("out/marker.txt", "x", undo: true)
    log("marker written")
}
setup let admin = createUser(role: "admin").body  // a value the tests use
teardown log("all done")                          // custom cleanup
```

- The `setup` items of a file run in order, once, before the file's first case that runs (not
  at all if none of its tests run). Cases of earlier files that are still running (`parallel`)
  finish first, so their fixtures can't clash with this one. They run outside any test: `ctx` and the hooks of
  modifiers aren't there, and requests don't keep cookies.
- Setup runs in an undo scope of its own that stays open until after the file's last case.
  Undo actions registered during setup (request `undo`s, `undo(|| …)`, `write_file(…, undo:
  true)`) run then. A `teardown` is registered on the same scope where it stands, so cleanup
  runs in reverse order of declaration: in the example, the log comes first, then the marker
  is removed, then `mail_off()`'s undos run.
- A failing teardown or undo is reported as dirty, like a failed undo in a test (§8.3).
- If setup fails, it's reported as a failure, the cleanup registered so far runs, and the
  file's tests are reported as skipped.
- `setup let name = expr` declares a top-level variable that setup sets. It can't be used where
  the setup didn't run (`klausur run`, or the tests of another file). Its value must be data
  (numbers, strings, arrays, maps): parallel cases run in workers (§7.4) and get a copy.
- A run that stops early (`--fail-fast`, a dirty case, Ctrl-C) still runs the teardown of
  every file whose setup ran.
- `setup` and `teardown` only make sense next to tests: a file with them but no tests is a load
  error.
- The report shows `· setup` and `· teardown` lines with their durations.

### 8.3 When an undo action fails

1. **Retry transient failures.** Connection errors, timeouts, `429` and `5xx`
   responses are retried with backoff (250 ms, then 500 ms), 3 attempts in total. Any
   other failure is final immediately. For the call form (`undo deleteUser(id)`),
   whether a failure is transient is judged by its last HTTP response.
2. **Keep unwinding.** The remaining undo actions still run (best effort), so as
   little as possible is left behind. Undo actions that fail after an earlier
   failure are marked as possibly *consequent* failures. For example, a user
   delete fails because the order delete before it failed.
3. **Mark the case `DIRTY`.** Each case gets two independent statuses:
   - result: `passed` / `failed`
   - cleanup: `clean` / `dirty`

   "Test failed, cleanup succeeded" is an ordinary failure. **Any dirty case**
   makes the run dirty.
4. **Stop the run (by default).** Results after a dirty case can't be trusted, so
   klausur stops scheduling new tests. Tests already running are allowed to finish
   and unwind. `--on-dirty=continue` overrides this.
5. **Exit with a dedicated exit code.**

   | Exit code | Meaning |
   |---|---|
   | `0` | everything passed |
   | `1` | test failures |
   | `2` | usage / parse error |
   | `3` | **dirty**: the environment may contain leftover state |

   Code 3 takes precedence over 1, so CI can tell "the tests failed" apart from
   "the environment is polluted".

### 8.4 Dirty report

A dirty run ends with a prominent report. For each undo action that didn't
complete, it lists:

- the test, the case arguments and the seed
- the **original request** that created the state: method, URL, status and captures
  such as `id`
- the undo action that was attempted, its resolved request, and the response or
  error from every attempt
- whether the failure may be a consequence of an earlier failed undo
- every undo action that still hasn't run

`on_dirty` hooks run after the report is printed, e.g. to notify a channel.

### 8.5 Recovery journal *(post-v1)*

Undo actions are written to a **write-ahead journal** at the moment they're
registered, in `.klausur/journal/<run-id>.jsonl`. Entries are removed once they
complete. That way a crash, a `kill`, or a second Ctrl-C still leaves a precise
record of what is left over.

- The journal stores **unresolved** templates plus the captured values, never
  resolved secrets. Environment values such as tokens are resolved again at
  recovery time.
- `klausur recover` lists the pending undo actions from earlier runs and retries
  them interactively or all at once (`--all`).
- `klausur recover --discard <run-id>` drops a journal once it has been cleaned up
  by hand.
- At startup, klausur warns if pending journals exist for the environment it's
  about to use.

### 8.6 Interrupts

- First Ctrl-C: stop scheduling, let the in-flight request finish, fail the running case,
  and **unwind all open scopes**. Undo actions keep running during the interrupt.
- Second Ctrl-C: exit immediately. The journal keeps whatever was left behind.

---

## 9. Environments

`env("NAME")` looks the name up in this order; the first match wins:
1. the process environment
2. `.env.<name>`, when `--env <name>` is given
3. `.env`

Both files are read from the current directory, in dotenv format.

Reports redact secret headers: `Authorization` keeps only its scheme (`Bearer ***`). Other
secret headers are hidden entirely: `Cookie`, `Set-Cookie`, API-key headers, and any header
whose name contains `token`, `secret` or `password`. *(Open: whether the env-file format
should grow beyond dotenv, e.g. with per-environment base URLs.)*

---

## 10. CLI

```
klausur run  <file>[#name] [-a k=v ...] [--env NAME] [--timeout SECS] [-q] [--headed]
klausur run  -e <expr> [-n N] [paths] [--env NAME] [--timeout SECS] [-q] [--headed]
klausur test [paths/filters] [--seed N] [--case k=v|label] [--tag T] [--on-dirty=abort|continue] [--env NAME] [--timeout SECS] [-j N] [-v] [--headed]
             [--fail-fast] [--junit FILE] [--watch] [--skip-tag T] [--runs N]
klausur list [paths]
klausur update
klausur init [DIR] [--auth basic|bearer]
klausur recover [--all | --discard <run-id>]   # post-v1
klausur fmt  [paths]                           # post-v1
```

- **`run`** calls a request or a function. Argument values are parsed as JSON if possible,
  then as a Rhai map literal (`#{…}`), and are otherwise used as strings. When run in a
  terminal, it prompts for missing required arguments.
  - The trace (`→ POST …` / `← 201`), the status and the headers go to **stderr**.
  - The response body or return value goes to **stdout**, so
    `klausur run api.kl#getUser -a id=1 | jq` works.
  - Without `#name`, it runs the file's only request, or lists the choices.
  - **`run -e <expr>`** evaluates an expression or statements with the requests and functions
    of the given files or folder (default: the current folder), compiled like a test body as
    the source `<-e>`: `klausur run -e 'search(q: "x").body.total' src/test/klausur`. Relative
    paths resolve against the working directory. Each evaluation runs in an undo scope of its
    own, so `undo: true` and request `undo`s clean up after it.
  - **`-n N`** evaluates it N times and counts identical results, most frequent first, with
    errors counted too (`27× ["a","b"]`, `3× ["b","a"]`). For finding out how often a flaky
    behaviour happens, without throwaway test files.
- **`test`** treats arguments that are existing paths as files or directories (searched
  recursively for `*.kl`), and every other argument as a test-name filter (substring). It
  defaults to the current directory. Only tests from the given files run; tests in
  imported files don't. `only` on any test narrows the run to the `only` tests.
- **`test` options for CI and writing tests**: `--skip-tag T` leaves out tests with that tag
  (the opposite of `--tag`); `--fail-fast` stops scheduling after the first failure;
  `--junit FILE` also writes a JUnit XML report (one `<testsuite>` per file, failures with
  the same text as the terminal, dirty cases as failures); `--watch` runs again whenever
  something in the test folders changes (not `klausur-results/`, hidden or editor swap files),
  until Ctrl-C; `--runs N` runs every selected case N times (overriding `runs(n)`) and reports
  each case once: `✗ "ordering is stable" — 3 of 30 runs failed`, with the first failing run in
  full under Failures. JUnit gets one test case per case.
- **`list`** shows the requests (with signatures and protocol lines), functions and tests.
- **`init`** creates a suite to start from in `DIR` (default `src/test/klausur`): `api.kl` with
  a placeholder `BASE_URL` and an example request, `lib.kl`, an example test, a README and a
  `.gitignore`. `--auth basic` or `--auth bearer` adds a working `logged_in()` modifier; without
  it, `lib.kl` holds a commented example. Existing files are kept.
- **`update`** replaces the binary with the latest release, after checking it against the
  release's `SHA256SUMS`. After `test` and `run`, a line on stderr says when a newer release is
  out; the check asks GitHub at most once a day, in the background, and never delays a run. It's
  off when `CI` or `KLAUSUR_NO_UPDATE_CHECK` is set.

Output: human-readable. `--reporter junit|tap|json` for CI is *(post-v1)*.

*(post-v1)* An interactive TUI to browse requests and tests, fill in arguments,
inspect responses and drive recovery.

---

## 11. Implementation status

Implemented:
- Parser with span-based diagnostics, error recovery and suggestions.
- Top-level `let` (lazy) / `fn` / `@request` / `test` / `import` / `setup` / `teardown`.
- Named and positional arguments and defaults for requests and functions.
- HTTP requests:
  - `connection`, `send` (JSON, fenced raw, `= expr`), `expect`, `let`, `undo` (all three
    forms)
  - `{{}}` interpolation that understands JSON and URLs
- Tests with `in` (lists, ranges, generators) and `cases` (inline, CSV, JSON), plus
  `--case` filters.
- Generators and reproducible seeds.
- Modifiers:
  - user-defined, with `before` / `after` / `around` / `on_request` / `on_dirty` / `meta`
  - built-ins `rollback`, `timeout`, `retries`, `runs`, `seed`, `tags`, `skip`, `only`
- Undo: `scoped`, `transaction`, retries for transient failures, the dirty report,
  `--on-dirty` and exit code 3.
- Ctrl-C handling.
- `klausur run`, `klausur test`, `klausur list`, and a human reporter.

Also implemented:
- the request modifiers `timeout` and `poll`
- multipart and file bodies, and writing files
- `undo(|| …)` for cleanup in scripts
- SSE parsing, and base64, JWT and regex helpers
- CSS selectors over HTML and XML, and JSONPath
- `where:` explanations of failed expectations
- a tree-sitter grammar with highlight, fold and indent queries, usable as a Neovim plugin
  (`editors/tree-sitter-klausur`)
- `parallel` tests and `-j N`
- browser pages driven over the Chrome DevTools Protocol, *experimental* (§14)

Not yet: the recovery journal and `recover`, `fmt`, non-HTTP protocols, modifiers on
functions, shrinking, OpenAPI generators, CI reporters, real per-file
namespaces, the TUI.

## 12. Open questions

- Syntax for test parameter sources: the inline `in` / `cases` form is accepted for
  now, but not loved.
- How non-raising calls look (`try_x(...)` vs `x(...)?`).
- Whether imports should get real per-file namespaces (currently one shared namespace).
- Environment file format.
- Final name.

## 13. Implementation: what parses what

| Layer | Handled by | Why |
|---|---|---|
| File structure: top-level items, `@` blocks, `test` headers, modifier lists, `connection` / `send` text | klausur's own parser | Rhai's tokenizer can't read this text: `//` in URLs starts a Rhai comment, header lines aren't Rhai, and raw bodies aren't Rhai. Custom syntax also can't declare top-level functions. |
| Code bodies (`fn`, `test`, closures) and embedded expressions | Rhai, compiled from the user's original text | Error positions point at the real file. Each fragment is compiled with its line/column offset. |
| `expect` / `assert` statements, `is` type checks | Rhai custom syntax / custom operator | They work inside any Rhai code with Rhai's own spans. |
| Top-level variables in `fn`s and requests | `Engine::on_var` resolver | Rhai script functions can't see variables from the top level of the file. |
| Named arguments `f(a: 1)` | klausur pre-pass (rewrite to `f__kw(#{a: 1})`; positional arguments mixed in become `"_0"`, `"_1"`, …) | Rhai can't parse this. Every request and function also gets a `name__kw` variant that unpacks the map and fills in defaults. |
| Optional semicolons | klausur pre-pass | Rhai requires `;` between statements. |
| Functions | One generated library, registered as a global Rhai module | Every unit can call every function, and errors keep their source. Default parameters become extra overloads. |

All rewrites only insert text. The generated code carries a source map, so every Rhai
error, failed expectation and call trace points at the original file.

---

## 14. Browser pages *(experimental)*

A test can drive a real Chrome, so it can set up data with requests, check the result in the UI,
and still have `rollback` clean up after it. The API follows Playwright's; where it differs,
this section says why.

```
test "a search shows the page that was just indexed" rollback writer() {
    indexContent(ctx.writer, `klausur://${word}`, `The ${word} nests here.`, `/klausur/${word}`)
    let page = browser(expect_timeout: "30s").open("http://localhost:5173")
    page.fill("textarea", word)
    page.press("textarea", "Enter")
    expect page.texts(".results-list__url").contains(word)
}
```

### 14.1 Browsers and pages

- `browser()` is the case's browser context, like an incognito window: cases share no cookies
  or storage. Its pages close when the case ends, after its undo actions. One Chrome serves the
  whole run, and `parallel` cases each get their own context in it.
- `browser(timeout: "10s", expect_timeout: "30s")` sets how long actions wait (default 30 s)
  and how long page expectations retry (default 5 s). `ignore_requests: ["**/login*"]` keeps
  expected failures (a login page answered with 401, say) out of failure reports. Playwright's actions have no timeout of
  their own and end with the test's; klausur tests have no timeout by default, hence the 30 s.
- `browser().open(url)` opens a page and waits until it has loaded and its network has been
  quiet for 300 ms (at most 3 s). Playwright waits for `load` only, but frameworks such as
  SvelteKit attach their event handlers after it, so a click right after `load` can do nothing.
  Requests the previous document left open (a long poll, say) don't count after `navigate` and
  `reload`: Chrome doesn't always report their end once the document is gone.
- `open`, `navigate` and `reload` take `wait_until:`, as Playwright's do: `"networkidle"` is
  the default above, `"load"` waits for the `load` event only. Use it for an app that always
  keeps a request open (Vaadin's push, a long poll), which would wait the full 3 s every time,
  and wait for the app's own ready signal instead: `browser().open(url, wait_until: "load")`.
- `browser().add_cookies([#{ name, value, url }])` adds cookies to the context, like
  Playwright's `context.addCookies`: each needs a `url`, or a `domain` (and `path`, `/` by
  default); `expires` (Unix seconds), `http_only`, `secure` and `same_site` (`"Strict"`,
  `"Lax"`, `"None"`) are optional. `browser().cookies()` returns the context's cookies as maps
  with the same keys (`expires` is `()` for a session cookie). A session from an API login
  saves logging in through the UI in every test:
  `browser().add_cookies([#{ name: "JSESSIONID", value: sid, url: base }])`.
- Dialogs (`alert`, `confirm`, …) are dismissed, as in Playwright, unless the page called
  `accept_dialogs()`. Either way they show up in `console()`.

### 14.2 Locators

`page.locator(sel)` is a locator: a description of elements, resolved again each time it's used.
`locator.locator(sel)` narrows it down, `first()`, `last()` and `nth(i)` pick one (negative
counts from the end), and `filter(has_text: "…", has_not_text: "…", visible: true)` filters,
matching text case-insensitively.

Selectors are CSS. As in Playwright, they reach into open shadow roots: in `my-widget input`,
the input can be inside `<my-widget>`'s shadow DOM.

Every element method exists on locators, and on pages with a selector first: `page.click(sel)`
is `page.locator(sel).click()`.

| Method | Does | Waits for |
|---|---|---|
| `click()` | Click its centre with the mouse, after scrolling it into view | visible, enabled, still, not covered |
| `hover()` | Move the mouse over it | visible, still, not covered |
| `fill(text)` | Replace the text of an input, textarea or editable element, as typing would. Date, time, `datetime-local`, month, week, colour and range inputs get the value set directly, in their fixed format (`"2026-12-24"`, `"13:30"`, `"#ff0000"`), with `input` and `change` events | visible, enabled, editable |
| `press(key)` | Focus it and press a key: `"Enter"`, `"a"`, `"Shift+Tab"`, `"Control+a"`; `"ControlOrMeta+b"` is Meta on macOS and Control elsewhere | attached |
| `check()`, `uncheck()` | Click a checkbox or radio button unless it already is in that state | visible, enabled, still, not covered |
| `select(v)` | Select options of a `<select>` by value or label (a string or an array); returns the values | visible, enabled, the options |
| `upload(path)` | Set the files of an `<input type="file">` (a path or an array, relative to the file the call is written in) | attached |
| `wait()` | Wait for `state:` `"visible"` (default), `"hidden"`, `"attached"` or `"detached"` | the state |
| `text()` | Its rendered text (`innerText`), trimmed | attached |
| `value()` | The value of an input, textarea or select | attached |
| `checked()` | Whether a checkbox or radio button is checked | attached |
| `get_attribute(name)` | An attribute's value, `()` if it has none | attached |
| `evaluate(js)`, `evaluate(js, arg)` | Call a JavaScript function with the element (and `arg`), and return its result: `evaluate("e => e.disabled")`. Promises are awaited. Locators only, as in Playwright | attached |
| `texts()` | The texts of all matches | nothing |
| `count()` | How many elements match | nothing |
| `visible()` | Whether it's visible; false when nothing matches | nothing |

- Methods that target one element are **strict**, as in Playwright: when the locator matches
  several elements they fail at once, list the matches, and suggest `first()`, `last()` or
  `nth(i)`.
- "Still" means its box didn't change between two checks 25 ms apart, so a click doesn't land
  where a sliding or growing element was a moment ago. Playwright compares two animation frames;
  those stop in background tabs, which `--headed` runs with several pages have.
- Some mistakes fail at once rather than wait, as in Playwright: filling a checkbox, a date that
  isn't in the input's format (`"24.12.2026"`), text in a number input, `select` on something
  that isn't a `<select>`, checking something that isn't a checkbox.
- `page.press(key)` presses a key wherever the focus is.

### 14.3 Pages

| On a page | Does |
|---|---|
| `navigate(url)` | Load another URL in the same page. When only the `#fragment` changes, it returns right away: the document stays, and no load follows. `wait_until: "load"` skips waiting for the network (§14.1) |
| `reload()` | Reload the page and wait as `navigate` does; takes `wait_until:` too |
| `url`, `title`, `html()` | The page's URL, title and HTML; `html_select(page.html(), sel)` works |
| `evaluate(js)` | Run JavaScript in the page and return its result (promises are awaited) |
| `console()` | Console errors and warnings, uncaught exceptions and dialogs so far |
| `requests()`, `requests(glob)` | What the page requested so far: `#{method, url, headers, body, status, error}` (header names in lowercase) |
| `route(glob, response)` | Answer matching requests (see below); also on `browser()`, for all its pages |
| `unroute(glob)` | Remove the routes for a glob |
| `accept_dialogs()` | Accept dialogs from now on |
| `screenshot(path)` | Save a PNG, relative to the file the call is written in |
| `close()` | Close the page early |

`goto` and `eval`, Playwright's names, are reserved words in Rhai, hence `navigate` and
`evaluate`.

### 14.4 Expectations

`expect` retries an expectation that read a page while it's false, until the expect timeout:
pages change on their own, so `expect page.texts(".result").len() == 3` waits for the results.
It isn't retried when it sent a request, which would be sent again. The report says how long it
retried. This replaces Playwright's assertion functions (`toHaveText`, `toHaveCount`, …):
klausur's `expect` takes any expression. `requests(glob)` with a retrying `expect` replaces
`waitForRequest`.

### 14.5 Network mocking

`page.route(glob, response)` answers requests whose URL matches `glob` without letting them
reach the network. Globs are Playwright's: matched against the whole URL, `*` within a path
segment, `**` across segments, `{a,b}` for either, everything else literal.

```
page.route("**/api/chat*", #{ status: 500, json: #{ error: "boom" } })
page.route("**/*.png", "abort")
browser().route("http://app.test/**", #{ path: "fixtures/site/index.html" })
```

- A response is `#{ status, headers, content_type, json | body | path }`: `status` defaults to
  200, `json` sets `application/json`, `path` reads a file (relative to the file the `route` call is written in) and
  guesses its type. `"abort"` makes the request fail as a network error.
- The route added last wins, and a page's routes come before its browser's, as in Playwright.
- Playwright's route handlers are callbacks; klausur's are fixed responses. Chrome holds a
  request until it's answered, and a callback would have to run on the test thread, which may
  be waiting on Chrome itself (during navigation, for example) and would deadlock.

### 14.6 Failure reports and options

- A failed case with an open page adds the page's URL and title, a screenshot in
  `klausur-results/<file>-<test>.png` (taken before undo runs), console errors, and requests
  that failed or got a 4xx/5xx status. Like Playwright's `test-results/`, `klausur-results/` is
  emptied when `klausur test` starts.
- `--headed` shows the window. Chrome is found in the usual install locations or on the `PATH`;
  `CHROME` overrides that.

Open: frames, file downloads, Playwright-style traces, and other browsers through WebDriver
BiDi. The API is opaque, so the Chrome-specific backend can be replaced without changing tests.

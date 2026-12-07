//! Pre-pass over Rhai code: named arguments and namespace qualification.
//!
//! - `f(a: 1, b: 2)` becomes `f__kw(#{a: 1, b: 2})`, and `x.m(a: 1)` becomes `x.m__kw(#{a: 1})`;
//!   positional arguments mixed in are passed as `_0`, `_1`, …. The `__kw` variant of every
//!   callable unpacks the map.
//! - `ns::f(…)` becomes `f(…)` when `ns` is an import alias of the file.
//!
//! - In statement blocks, a newline that ends a statement gets a `;`, so semicolons are optional.
//!
//! Everything else is copied verbatim, so the source map stays exact.

use crate::diag::{Diag, PResult, suggest};
use crate::source::{CodeBuilder, FileId, Span};
use crate::syntax::parser::split_top_level;
use crate::syntax::scan::{self, ScanError, ident_at, is_ident_char, skip_trivia};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Statements: newlines that end a statement get a `;`.
    Block,
    Paren,
    Map,
    Switch,
}

/// Words Rhai reserves or uses as keywords, which can't name a property or a map key as they
/// are (`body.default`), but often do in JSON.
///
/// COPIED FROM RHAI 1.26.1, `src/tokenizer.rs`: every word of `RESERVED_LIST` and of
/// `KEYWORDS_LIST` (symbols left out). Rhai doesn't export the check itself
/// (`is_reserved_keyword_or_symbol` is private), hence the copy. When updating Rhai, compare
/// both tables in the new version's `src/tokenizer.rs` with this list and add or remove words.
/// `rhai_still_rejects_every_reserved_word` (below) fails for a word Rhai no longer reserves; a
/// newly reserved word isn't caught by any test.
const RESERVED: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "call",
    "case",
    "catch",
    "const",
    "continue",
    "curry",
    "debug",
    "default",
    "do",
    "else",
    "eval",
    "export",
    "false",
    "fn",
    "Fn",
    "for",
    "go",
    "goto",
    "if",
    "import",
    "in",
    "is",
    "is_def_var",
    "let",
    "loop",
    "match",
    "module",
    "new",
    "nil",
    "null",
    "package",
    "print",
    "private",
    "protected",
    "public",
    "return",
    "shared",
    "spawn",
    "static",
    "super",
    "switch",
    "sync",
    "this",
    "thread",
    "throw",
    "true",
    "try",
    "type_of",
    "until",
    "use",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

pub struct Rewriter<'a> {
    pub src: &'a str,
    pub file: FileId,
    /// Import aliases of this file.
    pub aliases: &'a HashMap<String, FileId>,
    /// Names defined (fns and requests) per file.
    pub defs: &'a HashMap<FileId, HashSet<String>>,
}

impl Rewriter<'_> {
    fn scan<T>(&self, r: Result<T, ScanError>) -> PResult<T> {
        r.map_err(|e| Diag::at(Span::new(self.file, e.pos, e.pos + 1), e.message))
    }

    /// Rewrite an expression in `src[start..end]` into `out`.
    pub fn rewrite(&self, start: usize, end: usize, out: &mut CodeBuilder) -> PResult<()> {
        self.rewrite_in(start, end, out, Kind::Paren)
    }

    /// Rewrite statements (a function or test body) in `src[start..end]` into `out`.
    pub fn rewrite_block(&self, start: usize, end: usize, out: &mut CodeBuilder) -> PResult<()> {
        self.rewrite_in(start, end, out, Kind::Block)
    }

    fn rewrite_in(
        &self,
        start: usize,
        end: usize,
        out: &mut CodeBuilder,
        top: Kind,
    ) -> PResult<()> {
        let bytes = self.src.as_bytes();
        let mut pos = start;
        let mut copied = start;
        let mut stack = vec![top];
        // The last significant character of the current statement and the position after it.
        let mut last: Option<u8> = None;
        let mut last_end = start;
        let mut pending_switch = false;
        while pos < end {
            let c = bytes[pos];
            match c {
                b'/' if bytes.get(pos + 1) == Some(&b'/') => {
                    pos = self.src[pos..end].find('\n').map_or(end, |i| pos + i);
                    continue;
                }
                b'/' if bytes.get(pos + 1) == Some(&b'*') => {
                    pos = self.scan(skip_trivia(self.src, pos))?.min(end);
                    continue;
                }
                b'`' => {
                    // `${…}` in a template string is code: rewrite it like any other.
                    let close = self.scan(scan::skip_string(self.src, pos))? - 1;
                    let mut i = pos + 1;
                    while i < close {
                        match bytes[i] {
                            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                                let inner_end = self.scan(scan::match_close(self.src, i + 1))?;
                                out.push_orig(self.file, copied, &self.src[copied..i + 2]);
                                self.rewrite_in(i + 2, inner_end, out, Kind::Paren)?;
                                copied = inner_end;
                                i = inner_end + 1;
                            }
                            _ => i += 1,
                        }
                    }
                    pos = close + 1;
                    last = Some(b'"');
                    last_end = pos;
                    continue;
                }
                b'"' | b'\'' => {
                    pos = self.scan(scan::skip_string(self.src, pos))?;
                    last = Some(b'"');
                    last_end = pos;
                    continue;
                }
                b'#' if bytes.get(pos + 1) == Some(&b'{') => {
                    stack.push(Kind::Map);
                    pos += 2;
                    last = Some(b'{');
                    continue;
                }
                b'{' => {
                    stack.push(if std::mem::take(&mut pending_switch) {
                        Kind::Switch
                    } else {
                        Kind::Block
                    });
                }
                b'(' | b'[' => stack.push(Kind::Paren),
                b')' | b']' | b'}' => {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                }
                b'\n' => {
                    let ends_statement = stack.last() == Some(&Kind::Block)
                        && last.is_some_and(|l| !b";{,([=+-*/%&|^<>!.:?".contains(&l))
                        && !self.continues(pos + 1, end);
                    if ends_statement {
                        out.push_orig(self.file, copied, &self.src[copied..last_end]);
                        out.push_gen(";");
                        copied = last_end;
                        last = Some(b';');
                    }
                    pos += 1;
                    continue;
                }
                // Methods too: `page.wait(sel, state: "hidden")` calls `wait__kw` on `page`.
                c if scan::is_ident_start(c) && (pos == 0 || !is_ident_char(bytes[pos - 1])) => {
                    let (path_end, segments) = self.path(pos);
                    last = Some(b'a');
                    last_end = path_end;
                    // `body.default` and `#{ default: 1 }`: JSON keys Rhai reserves become strings,
                    // `body["default"]` and `#{ "default": 1 }`.
                    if segments.len() == 1 && RESERVED.contains(&&self.src[pos..path_end]) {
                        let word = &self.src[pos..path_end];
                        let next = skip_trivia(self.src, path_end).unwrap_or(path_end);
                        let after_dot =
                            bytes[..pos].ends_with(b".") && !bytes[..pos].ends_with(b"..");
                        if after_dot && bytes.get(next) != Some(&b'(') {
                            out.push_orig(self.file, copied, &self.src[copied..pos - 1]);
                            out.push_gen(&format!("[\"{word}\"]"));
                            copied = path_end;
                            pos = path_end;
                            last = Some(b']');
                            continue;
                        }
                        let before = self.src[..pos].trim_end().as_bytes().last().copied();
                        let is_key = stack.last() == Some(&Kind::Map)
                            && matches!(before, Some(b'{' | b','))
                            && bytes.get(next) == Some(&b':')
                            && bytes.get(next + 1) != Some(&b':');
                        if is_key {
                            out.push_orig(self.file, copied, &self.src[copied..pos]);
                            out.push_gen(&format!("\"{word}\""));
                            copied = path_end;
                            pos = path_end;
                            continue;
                        }
                    }
                    if &self.src[pos..path_end] == "switch" {
                        pending_switch = true;
                    }
                    if bytes.get(path_end) != Some(&b'(') {
                        pos = path_end;
                        continue;
                    }
                    // Resolve `alias::name`.
                    let (name_start, name_end) = *segments.last().unwrap();
                    let mut strip = false;
                    if segments.len() == 2 {
                        let alias = &self.src[segments[0].0..segments[0].1];
                        if let Some(target) = self.aliases.get(alias) {
                            let name = &self.src[name_start..name_end];
                            let defined = self.defs.get(target).is_some_and(|d| d.contains(name));
                            if !defined {
                                let mut d = Diag::at(
                                    Span::new(self.file, pos, name_end),
                                    format!("`{alias}` has no `{name}`"),
                                );
                                if let Some(s) = self
                                    .defs
                                    .get(target)
                                    .and_then(|d| suggest(name, d.iter().map(String::as_str)))
                                {
                                    d = d.help(format!("did you mean `{alias}::{s}`?"));
                                }
                                return Err(d);
                            }
                            strip = true;
                        }
                    }
                    let open = path_end;
                    let close = self.scan(scan::match_close(self.src, open))?;
                    let args = self.scan(split_top_level(self.src, open + 1, close))?;
                    let named = args.iter().any(|&(s, e)| self.is_named_arg(s, e));
                    if !named {
                        if strip {
                            out.push_orig(self.file, copied, &self.src[copied..pos]);
                            copied = name_start;
                        }
                        pos = name_end;
                        continue;
                    }
                    out.push_orig(self.file, copied, &self.src[copied..pos]);
                    out.push_orig(self.file, name_start, &self.src[name_start..name_end]);
                    out.push_gen("__kw(#{");
                    for (i, &(s, e)) in args.iter().enumerate() {
                        let (s, e) = scan::trim_range(self.src, s, e);
                        if s == e {
                            continue;
                        }
                        if i > 0 {
                            out.push_gen(", ");
                        }
                        if !self.is_named_arg(s, e) {
                            out.push_gen(&format!("\"_{i}\": "));
                            self.rewrite(s, e, out)?;
                            continue;
                        }
                        // A reserved name (`poll(…, until: …)`) is a map key only in quotes.
                        let (ns, ne) = ident_at(self.src, s).expect("checked by is_named_arg");
                        let name = &self.src[ns..ne];
                        if RESERVED.contains(&name) {
                            out.push_gen(&format!("\"{name}\""));
                            self.rewrite(ne, e, out)?;
                        } else {
                            self.rewrite(s, e, out)?;
                        }
                    }
                    out.push_gen("})");
                    pos = close + 1;
                    copied = pos;
                    last = Some(b')');
                    last_end = pos;
                    continue;
                }
                c if c.is_ascii_whitespace() => {
                    pos += 1;
                    continue;
                }
                _ => {}
            }
            last = Some(c);
            pos += 1;
            last_end = pos;
        }
        out.push_orig(self.file, copied, &self.src[copied..end.max(copied)]);
        Ok(())
    }

    /// Does the code after a newline continue the current statement?
    fn continues(&self, pos: usize, end: usize) -> bool {
        let Ok(p) = skip_trivia(self.src, pos) else {
            return false;
        };
        if p >= end {
            return true; // end of the block: keep its value
        }
        let rest = &self.src[p..end];
        let word = ident_at(self.src, p).map(|(s, e)| &self.src[s..e]);
        (rest.starts_with('.') && !rest.starts_with(".."))
            || [
                "&&", "||", "?", "|>", "{", "}", ")", "]", ",", "==", "!=", "+", "*",
            ]
            .iter()
            .any(|t| rest.starts_with(t))
            || matches!(word, Some("else" | "catch"))
    }

    /// `a::b::c` starting at `pos`: returns the end and the segments.
    fn path(&self, pos: usize) -> (usize, Vec<(usize, usize)>) {
        let mut segments = Vec::new();
        let mut p = pos;
        while let Some((s, e)) = ident_at(self.src, p) {
            segments.push((s, e));
            if self.src[e..].starts_with("::") && ident_at(self.src, e + 2).is_some() {
                p = e + 2;
            } else {
                return (e, segments);
            }
        }
        (p, segments)
    }

    /// `name: value` (but not `name::x`).
    fn is_named_arg(&self, s: usize, e: usize) -> bool {
        let Ok(s) = skip_trivia(self.src, s) else {
            return false;
        };
        let Some((_, ie)) = ident_at(self.src, s) else {
            return false;
        };
        let Ok(after) = skip_trivia(self.src, ie) else {
            return false;
        };
        after < e
            && self.src.as_bytes()[after] == b':'
            && self.src.as_bytes().get(after + 1) != Some(&b':')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite(src: &str) -> String {
        let aliases = HashMap::from([("orders".to_string(), 1)]);
        let defs = HashMap::from([(1, HashSet::from(["create".to_string()]))]);
        let r = Rewriter {
            src,
            file: 0,
            aliases: &aliases,
            defs: &defs,
        };
        let mut out = CodeBuilder::new(Span::new(0, 0, 0));
        r.rewrite(0, src.len(), &mut out).unwrap();
        out.text
    }

    #[test]
    fn named_arguments_become_maps() {
        assert_eq!(
            rewrite(r#"createUser(name: "bob")"#),
            r#"createUser__kw(#{name: "bob"})"#
        );
        assert_eq!(
            rewrite(r#"f("x", role: g(a: 1))"#),
            r#"f__kw(#{"_0": "x", role: g__kw(#{a: 1})})"#
        );
        assert_eq!(rewrite("f(#{a: 1}, 2)"), "f(#{a: 1}, 2)");
        assert_eq!(rewrite(r#"x.method(a: 1)"#), r#"x.method__kw(#{a: 1})"#);
        assert_eq!(
            rewrite(r#"page.wait(".x", state: "hidden")"#),
            r#"page.wait__kw(#{"_0": ".x", state: "hidden"})"#
        );
        assert_eq!(rewrite("x.method(a)"), "x.method(a)");
    }

    /// Guards the copy of Rhai's tables in `RESERVED`: each word must still be rejected by
    /// plain Rhai as a property name, or the rewrite would be pointless (see `RESERVED`).
    #[test]
    fn rhai_still_rejects_every_reserved_word() {
        let engine = rhai::Engine::new_raw();
        for word in RESERVED {
            assert!(
                engine.compile_expression(format!("x.{word}")).is_err(),
                "Rhai accepts `x.{word}` now; remove `{word}` from RESERVED"
            );
        }
    }

    #[test]
    fn reserved_words_as_keys_become_strings() {
        assert_eq!(rewrite("body.default"), r#"body["default"]"#);
        assert_eq!(rewrite("body?.new.id"), r#"body?["new"].id"#);
        assert_eq!(rewrite("f.call(1)"), "f.call(1)");
        assert_eq!(
            rewrite("#{ call: 1, with: [2], name: 3 }"),
            r#"#{ "call": 1, "with": [2], name: 3 }"#
        );
        assert_eq!(
            rewrite("poll(f, until: |v| v, for: 1)"),
            r#"poll__kw(#{"_0": f, "until": |v| v, "for": 1})"#
        );
        assert_eq!(rewrite("0..default"), "0..default");
        assert_eq!(rewrite("#{ a: is_ok }"), "#{ a: is_ok }");
        assert_eq!(rewrite(r#""f(a: 1)""#), r#""f(a: 1)""#);
    }

    #[test]
    fn semicolons_are_inserted_between_statements() {
        let aliases = HashMap::new();
        let defs = HashMap::new();
        let src = "let a = 1 // one\nlet b = a +\n  2\nif a == 1 {\n  b\n}\nelse { 3 }\nlet m = #{\n x: 1\n}\nfoo()\n  .bar()\nswitch a {\n 1 => 2,\n _ => 3\n}\nb";
        let r = Rewriter {
            src,
            file: 0,
            aliases: &aliases,
            defs: &defs,
        };
        let mut out = CodeBuilder::new(Span::new(0, 0, 0));
        r.rewrite_block(0, src.len(), &mut out).unwrap();
        assert_eq!(
            out.text,
            "let a = 1; // one\nlet b = a +\n  2;\nif a == 1 {\n  b\n}\nelse { 3 };\nlet m = #{\n x: 1\n};\nfoo()\n  .bar();\nswitch a {\n 1 => 2,\n _ => 3\n};\nb"
        );
    }

    #[test]
    fn aliases_are_stripped() {
        assert_eq!(rewrite("orders::create(1)"), "create(1)");
        assert_eq!(rewrite("orders::create(user: 1)"), "create__kw(#{user: 1})");
        assert_eq!(rewrite("gen::int(1..5)"), "gen::int(1..5)");
    }

    #[test]
    fn source_map_points_back() {
        let src = r#"let u = createUser(name: "bob");"#;
        let aliases = HashMap::new();
        let defs = HashMap::new();
        let r = Rewriter {
            src,
            file: 0,
            aliases: &aliases,
            defs: &defs,
        };
        let mut out = CodeBuilder::new(Span::new(0, 0, 0));
        r.rewrite(0, src.len(), &mut out).unwrap();
        let gen_bob = out.text.find("\"bob\"").unwrap();
        assert_eq!(
            out.map_offset(gen_bob).unwrap().start,
            src.find("\"bob\"").unwrap()
        );
    }
}

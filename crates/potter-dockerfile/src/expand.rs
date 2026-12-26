//! Word expansion for Dockerfile instruction arguments, following BuildKit's
//! `frontend/dockerfile/shell/lex.go` (`ProcessWord` / `ProcessWords`) for the default syntax.
//!
//! Supported: `$NAME`, `${NAME}`, `${NAME:-w}`, `${NAME-w}`, `${NAME:+w}`, `${NAME+w}`, `${NAME?w}`,
//! `${NAME:?w}`, `${NAME#p}`, `${NAME##p}`, `${NAME%p}`, `${NAME%%p}`, `${NAME/p/r}`, `${NAME//p/r}` (words
//! nest), single quotes, double quotes and the escape character. Every other `${NAME<modifier>...}` form is an
//! error, as in lex.go. Variable names follow lex.go's `processName`: a digit run, one special parameter
//! (`@ * # ? - $ !`), or letters, digits and `_` (ASCII digits only; lex.go also accepts other Unicode digits).

use std::collections::BTreeMap;

/// How deep `${A:-${B:-…}}` may nest: each level is a call.
const MAX_NESTING: usize = 100;

/// Variable scope used while expanding: ARG and ENV values by name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Vars {
    map: BTreeMap<String, String>,
}

impl Vars {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            map: pairs.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.map.get(name).map(String::as_str)
    }

    /// Set or overwrite a variable.
    #[cfg(test)]
    pub(crate) fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.map.insert(name.into(), value.into());
    }
}

/// Expand one word (quotes removed, variables substituted, no splitting).
pub(crate) fn expand(word: &str, vars: &Vars, escape: char) -> Result<String, String> {
    let mut s = Scanner::new(word, vars, escape);
    let mut out = Out::new(false);
    s.run(None, false, false, &mut out)?;
    Ok(out.cur)
}

/// Expand a `COPY <<EOF` heredoc body, as BuildKit's `ExpandRaw` does: quotes are ordinary characters,
/// the escape character is always `\\`, and variables are substituted.
pub(crate) fn expand_heredoc(text: &str, vars: &Vars) -> Result<String, String> {
    let mut s = Scanner::new(text, vars, '\\');
    s.skip_quotes = true;
    let mut out = Out::new(false);
    s.run(None, false, false, &mut out)?;
    Ok(out.cur)
}

/// Split `text` on unquoted whitespace and expand every word. Unquoted variable values are split too, and
/// words that expand to nothing are dropped.
pub(crate) fn expand_words(text: &str, vars: &Vars, escape: char) -> Result<Vec<String>, String> {
    let mut s = Scanner::new(text, vars, escape);
    let mut out = Out::new(true);
    s.run(None, false, false, &mut out)?;
    out.flush();
    Ok(out.words)
}

/// The words of an instruction's line, for its heredocs (BuildKit's `heredocsFromLine`): split outside
/// quotes, with quotes, escapes and variables left as written.
pub(crate) fn raw_words(line: &str) -> Result<Vec<String>, String> {
    unset_words(line, true, true)
}

/// A heredoc's delimiter split into words, quotes removed, then kept (BuildKit's `heredocFromMatch`).
pub(crate) fn heredoc_words(text: &str) -> Result<(Vec<String>, Vec<String>), String> {
    Ok((unset_words(text, false, false)?, unset_words(text, true, false)?))
}

/// `text` split with the escape character `\` and every variable left as written.
fn unset_words(text: &str, raw_quotes: bool, raw_escapes: bool) -> Result<Vec<String>, String> {
    let vars = Vars::default();
    let mut s = Scanner::new(text, &vars, '\\');
    s.keep_unset = true;
    s.raw_quotes = raw_quotes;
    let mut out = Out::new(true);
    s.run(None, raw_escapes, false, &mut out)?;
    out.flush();
    Ok(out.words)
}

/// The predefined platform ARGs for a `os/arch[/variant]` platform string. Potter builds natively, so the
/// target and build platforms are the same.
pub(crate) fn predefined(platform: &str) -> BTreeMap<String, String> {
    let mut parts = platform.splitn(3, '/');
    let os = parts.next().unwrap_or("");
    let arch = parts.next().unwrap_or("");
    let variant = parts.next().unwrap_or("");
    let mut m = BTreeMap::new();
    for prefix in ["TARGET", "BUILD"] {
        m.insert(format!("{prefix}PLATFORM"), platform.to_string());
        m.insert(format!("{prefix}OS"), os.to_string());
        m.insert(format!("{prefix}ARCH"), arch.to_string());
        m.insert(format!("{prefix}VARIANT"), variant.to_string());
    }
    m
}

/// Accumulates output: one string, or a list of words when splitting (lex.go's `wordsStruct`).
struct Out {
    split: bool,
    words: Vec<String>,
    cur: String,
}

impl Out {
    fn new(split: bool) -> Self {
        Self {
            split,
            words: Vec::new(),
            cur: String::new(),
        }
    }

    /// An ordinary character: whitespace ends the word when splitting.
    fn ch(&mut self, c: char) {
        if self.split && c.is_whitespace() {
            self.flush();
        } else {
            self.cur.push(c);
        }
    }

    /// Text from an unquoted expansion: split on whitespace when splitting.
    fn expanded(&mut self, s: &str) {
        for c in s.chars() {
            self.ch(c);
        }
    }

    /// Only non-empty words are emitted.
    fn flush(&mut self) {
        if !self.cur.is_empty() {
            self.words.push(std::mem::take(&mut self.cur));
        }
    }
}

struct Scanner<'a> {
    chars: Vec<char>,
    pos: usize,
    vars: &'a Vars,
    escape: char,
    /// lex.go `SkipProcessQuotes`: quotes are ordinary characters.
    skip_quotes: bool,
    /// lex.go `RawQuotes`: quotes stay in the result.
    raw_quotes: bool,
    /// lex.go `SkipUnsetEnv`: an unset variable stays as written.
    keep_unset: bool,
    /// The `$`s being expanded.
    nesting: usize,
}

fn is_special_param(c: char) -> bool {
    matches!(c, '@' | '*' | '#' | '?' | '-' | '$' | '!' | '0')
}

fn unsupported(op: &str) -> String {
    format!("unsupported modifier ({op}) in substitution")
}

impl<'a> Scanner<'a> {
    fn new(text: &str, vars: &'a Vars, escape: char) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
            vars,
            escape,
            skip_quotes: false,
            raw_quotes: false,
            keep_unset: false,
            nesting: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    /// lex.go `processStopOn`. Scan into `out` until `stop` (consumed) or the end of input. `raw` keeps escape
    /// syntax in the result; `preserve` doubles escapes inside quoted patterns.
    fn run(&mut self, stop: Option<char>, raw: bool, preserve: bool, out: &mut Out) -> Result<(), String> {
        while let Some(c) = self.peek() {
            if Some(c) == stop {
                self.pos += 1;
                return Ok(());
            }
            match c {
                '$' => {
                    let v = self.dollar()?;
                    out.expanded(&v);
                }
                '<' => {
                    self.pos += 1;
                    out.cur.push('<');
                    if self.peek() == Some('<') {
                        self.pos += 1;
                        out.cur.push('<');
                        while let Some(w @ ('\t' | '\r' | ' ')) = self.peek() {
                            out.cur.push(w);
                            self.pos += 1;
                        }
                    }
                }
                '\'' if !self.skip_quotes => {
                    let v = self.single_quoted(preserve)?;
                    out.cur.push_str(&v);
                }
                '"' if !self.skip_quotes => {
                    let v = self.double_quoted(raw, preserve)?;
                    out.cur.push_str(&v);
                }
                _ => {
                    self.pos += 1;
                    if c == self.escape {
                        if raw {
                            out.cur.push(c);
                        }
                        // A trailing escape char is dropped.
                        match self.next() {
                            Some(n) => out.cur.push(n),
                            None => break,
                        }
                    } else {
                        out.ch(c);
                    }
                }
            }
        }
        match stop {
            Some(s) => Err(format!("unexpected end of statement while looking for matching {s}")),
            None => Ok(()),
        }
    }

    /// Run a nested scan to `stop` into a fresh string; an error at the end of input reports `eof_msg`.
    fn sub(&mut self, stop: char, raw: bool, preserve: bool, eof_msg: &str) -> Result<String, String> {
        let mut o = Out::new(false);
        match self.run(Some(stop), raw, preserve, &mut o) {
            Ok(()) => Ok(o.cur),
            Err(_) if self.peek().is_none() => Err(eof_msg.to_string()),
            Err(e) => Err(e),
        }
    }

    fn single_quoted(&mut self, preserve: bool) -> Result<String, String> {
        self.pos += 1;
        let mut r = String::new();
        if self.raw_quotes {
            r.push('\'');
        }
        loop {
            match self.next() {
                None => return Err("unexpected end of statement while looking for matching single-quote".into()),
                Some('\'') => {
                    if self.raw_quotes {
                        r.push('\'');
                    }
                    return Ok(r);
                }
                Some(c) => {
                    if preserve && c == self.escape {
                        r.push(c);
                    }
                    r.push(c);
                }
            }
        }
    }

    fn double_quoted(&mut self, raw: bool, preserve: bool) -> Result<String, String> {
        self.pos += 1;
        let mut r = String::new();
        if self.raw_quotes {
            r.push('"');
        }
        loop {
            match self.peek() {
                None => return Err("unexpected end of statement while looking for matching double-quote".into()),
                Some('"') => {
                    self.pos += 1;
                    if self.raw_quotes {
                        r.push('"');
                    }
                    return Ok(r);
                }
                Some('$') => r.push_str(&self.dollar()?),
                Some(_) => {
                    let Some(mut c) = self.next() else { continue };
                    if c == self.escape {
                        match self.peek() {
                            None => continue,
                            Some(n) if n == '"' || n == '$' || n == self.escape => {
                                if raw {
                                    r.push(c);
                                }
                                c = n;
                                self.pos += 1;
                            }
                            // Other escapes stay as-is; patterns need the escape doubled.
                            Some(_) if raw && (!self.raw_quotes || preserve) => r.push(c),
                            Some(_) => {}
                        }
                    }
                    r.push(c);
                }
            }
        }
    }

    /// lex.go `processName`.
    fn name(&mut self) -> String {
        let mut name = String::new();
        if let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                while let Some(d) = self.peek().filter(char::is_ascii_digit) {
                    name.push(d);
                    self.pos += 1;
                }
                return name;
            }
            if is_special_param(c) {
                self.pos += 1;
                return c.to_string();
            }
        }
        while let Some(c) = self
            .peek()
            .filter(|c| c.is_alphabetic() || c.is_ascii_digit() || *c == '_')
        {
            name.push(c);
            self.pos += 1;
        }
        name
    }

    fn var(&self, name: &str) -> Option<&'a str> {
        self.vars.get(name)
    }

    /// Whether `name` stays as written.
    fn unset(&self, name: &str) -> bool {
        self.keep_unset && self.var(name).is_none()
    }

    /// lex.go `processDollar`; the scanner is at the `$`.
    fn dollar(&mut self) -> Result<String, String> {
        if self.nesting == MAX_NESTING {
            return Err(format!("a substitution nests more than {MAX_NESTING} deep"));
        }
        self.nesting += 1;
        let v = self.substitution();
        self.nesting -= 1;
        v
    }

    fn substitution(&mut self) -> Result<String, String> {
        self.pos += 1;
        if self.peek() != Some('{') {
            let name = self.name();
            if name.is_empty() {
                return Ok("$".into());
            }
            if self.unset(&name) {
                return Ok(format!("${name}"));
            }
            return Ok(self.var(&name).unwrap_or("").to_string());
        }
        self.pos += 1;
        match self.peek() {
            None => return Err("syntax error: missing '}'".into()),
            Some('{' | '}' | ':') => return Err("syntax error: bad substitution".into()),
            _ => {}
        }
        let name = self.name();
        let mut ch = self.next();
        let mut chs = ch.map(String::from).unwrap_or_default();
        let mut null_is_unset = false;
        if ch == Some('}') {
            if self.unset(&name) {
                return Ok(format!("${{{name}}}"));
            }
            return Ok(self.var(&name).unwrap_or("").to_string());
        }
        if ch == Some(':') {
            null_is_unset = true;
            ch = self.next();
            if let Some(c) = ch {
                chs.push(c);
            }
        }
        match ch {
            Some(c @ ('+' | '-' | '?' | '#' | '%')) => {
                let raw = c == '#' || c == '%';
                if null_is_unset && raw {
                    return Err(unsupported(&chs));
                }
                let mut word = self.sub('}', raw, raw, "syntax error: missing '}'")?;
                if self.unset(&name) {
                    return Ok(format!("${{{name}{chs}{word}}}"));
                }
                let value = self.var(&name);
                let unset = value.is_none() || (null_is_unset && value == Some(""));
                match c {
                    '-' => Ok(if unset { word } else { value.unwrap_or("").to_string() }),
                    '+' => Ok(if unset { String::new() } else { word }),
                    '?' => {
                        if unset {
                            let what = if value.is_none() { "unset" } else { "empty" };
                            if word.is_empty() {
                                word = format!("is not allowed to be {what}");
                            }
                            Err(format!("{name}: {word}"))
                        } else {
                            Ok(value.unwrap_or("").to_string())
                        }
                    }
                    _ => {
                        // # and % trim the shortest match; ## and %% the longest.
                        let greedy = word.starts_with(c);
                        if greedy {
                            word.remove(0);
                        }
                        let value = value.unwrap_or("");
                        if c == '%' {
                            trim_suffix(&word, value, greedy)
                        } else {
                            trim_prefix(&word, value, greedy)
                        }
                    }
                }
            }
            Some('/') if !null_is_unset => {
                let replace_all = self.peek() == Some('/');
                if replace_all {
                    self.pos += 1;
                }
                let pattern = self.sub('/', true, true, "syntax error: missing '/' in ${}")?;
                let replacement = self.sub('}', true, false, "syntax error: missing '}'")?;
                if self.unset(&name) {
                    return Ok(format!("${{{name}/{pattern}/{replacement}}}"));
                }
                let value = self.var(&name).unwrap_or("");
                let pat =
                    parse_pattern(&pattern).map_err(|e| format!("invalid pattern ({pattern}) in substitution: {e}"))?;
                Ok(replace(&pat, value, &replacement, replace_all))
            }
            _ => Err(unsupported(&chs)),
        }
    }
}

/// One element of a shell pattern (no bracket expressions).
enum Pat {
    Star,
    Any,
    Lit(char),
}

/// lex.go `convertShellPatternToRegex`, as a token list.
fn parse_pattern(pattern: &str) -> Result<Vec<Pat>, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => out.push(Pat::Star),
            '?' => out.push(Pat::Any),
            '\\' => {
                // `\}` and `\/` only protect the delimiter; the escape is not part of the pattern.
                if matches!(chars.get(i), Some('}' | '/')) {
                    continue;
                }
                match chars.get(i) {
                    Some(&t @ ('*' | '?' | '\\')) => {
                        out.push(Pat::Lit(t));
                        i += 1;
                    }
                    Some(t) => return Err(format!("invalid escape '\\{t}'")),
                    None => return Err("invalid escape '\\'".into()),
                }
            }
            c => out.push(Pat::Lit(c)),
        }
    }
    Ok(out)
}

/// The leftmost match of `pat` in `text` at or after `from` (only at `from` when `anchored`), with
/// Perl-style preference: lazy or greedy stars, as lex.go's regexes. `?` and `*` do not match a newline
/// (Go's `.`). Returns the match's start and end.
///
/// Every state of the pattern advances together, as in Go's `regexp`, so the time is bounded by the
/// pattern's length times the text's whatever the stars.
fn find(pat: &[Pat], text: &[char], from: usize, anchored: bool, greedy: bool) -> Option<(usize, usize)> {
    /// The states to try at one position, best first: a place in the pattern and where its match started.
    struct States {
        list: Vec<(usize, usize)>,
        seen: Vec<bool>,
    }
    impl States {
        /// Adds `at` and, past each star there, the states a star that matches nothing leads to.
        fn add(&mut self, pat: &[Pat], mut at: usize, start: usize, greedy: bool) {
            let mut lazy = Vec::new();
            while !std::mem::replace(&mut self.seen[at], true) {
                match pat.get(at) {
                    Some(Pat::Star) if greedy => self.list.push((at, start)),
                    Some(Pat::Star) => lazy.push((at, start)),
                    _ => {
                        self.list.push((at, start));
                        break;
                    }
                }
                at += 1;
            }
            self.list.extend(lazy.into_iter().rev());
        }
    }
    let empty = || States {
        list: Vec::new(),
        seen: vec![false; pat.len() + 1],
    };
    let mut now = empty();
    let mut best = None;
    for i in from..=text.len() {
        if best.is_none() && (i == from || !anchored) {
            now.add(pat, 0, i, greedy);
        }
        if now.list.is_empty() {
            break;
        }
        let mut next = empty();
        for &(at, start) in &now.list {
            let Some(p) = pat.get(at) else {
                best = Some((start, i));
                break;
            };
            let Some(&c) = text.get(i) else { continue };
            match p {
                Pat::Lit(l) if *l == c => next.add(pat, at + 1, start, greedy),
                Pat::Any if c != '\n' => next.add(pat, at + 1, start, greedy),
                Pat::Star if c != '\n' => next.add(pat, at, start, greedy),
                _ => {}
            }
        }
        now = next;
    }
    best
}

fn trim_prefix(word: &str, value: &str, greedy: bool) -> Result<String, String> {
    let pat = parse_pattern(word).map_err(|e| format!("invalid pattern ({word}) in substitution: {e}"))?;
    let text: Vec<char> = value.chars().collect();
    Ok(match find(&pat, &text, 0, true, greedy) {
        Some((_, end)) => text[end..].iter().collect(),
        None => value.to_string(),
    })
}

/// Reverse a pattern without reversing its escape pairs (`a\*c` becomes `c\*a`).
fn reverse_pattern(pattern: &str) -> String {
    let p: Vec<char> = pattern.chars().collect();
    let mut out = vec!['\0'; p.len()];
    let mut i = 0;
    while i < p.len() {
        let out_idx = p.len() - 1 - i;
        if p[i] == '\\' && i != p.len() - 1 {
            out[out_idx - 1] = p[i];
            out[out_idx] = p[i + 1];
            i += 2;
        } else {
            out[out_idx] = p[i];
            i += 1;
        }
    }
    out.into_iter().collect()
}

fn trim_suffix(pattern: &str, value: &str, greedy: bool) -> Result<String, String> {
    // Search the reversed value with the reversed pattern, as lex.go does, to find the rightmost match.
    let reversed: String = value.chars().rev().collect();
    let trimmed = trim_prefix(&reverse_pattern(pattern), &reversed, greedy)?;
    Ok(trimmed.chars().rev().collect())
}

/// Go's `regexp.Expand` on a template with no capture groups: `$$` is `$`, a valid `$name` or `${name}` is
/// empty, anything else is literal.
fn expand_template(t: &str) -> String {
    let c: Vec<char> = t.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] != '$' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let is_name = |ch: char| ch.is_alphanumeric() || ch == '_';
        match c.get(i + 1) {
            Some('$') => {
                out.push('$');
                i += 2;
            }
            Some('{') => {
                let end = c[i + 2..].iter().position(|&ch| ch == '}').map(|e| i + 2 + e);
                match end {
                    Some(e) if e > i + 2 && c[i + 2..e].iter().all(|&ch| is_name(ch)) => i = e + 1,
                    _ => {
                        out.push('$');
                        i += 1;
                    }
                }
            }
            Some(&ch) if is_name(ch) => {
                i += 1;
                while i < c.len() && is_name(c[i]) {
                    i += 1;
                }
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

/// `regexp.ReplaceAllString` / first-match replacement of a greedy, unanchored shell pattern.
fn replace(pat: &[Pat], value: &str, replacement: &str, all: bool) -> String {
    let text: Vec<char> = value.chars().collect();
    let find = |from: usize| find(pat, &text, from, false, true);
    // lex.go uses the replacement literally for `/`; only `//` (ReplaceAllString) expands `$` templates.
    let repl = if all {
        expand_template(replacement)
    } else {
        replacement.to_string()
    };
    let mut out = String::new();
    if !all {
        return match find(0) {
            Some((s, e)) => {
                out.extend(&text[..s]);
                out.push_str(&repl);
                out.extend(&text[e..]);
                out
            }
            None => value.to_string(),
        };
    }
    let (mut last_end, mut search) = (0, 0);
    while search <= text.len() {
        let Some((s, e)) = find(search) else { break };
        out.extend(&text[last_end..s]);
        if e > last_end || s == 0 {
            out.push_str(&repl);
        }
        last_end = e;
        let width = usize::from(search < text.len());
        if search + width > e {
            search += width;
        } else if search + 1 > e {
            search += 1;
        } else {
            search = e;
        }
    }
    out.extend(&text[last_end..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    type Env<'a> = &'a [(&'a str, &'a str)];

    fn v(pairs: &[(&str, &str)]) -> Vars {
        Vars::from_pairs(pairs.iter().copied())
    }

    fn ex(w: &str, vars: &Vars) -> String {
        expand(w, vars, '\\').unwrap()
    }

    fn lex_env() -> Vars {
        v(&[("PWD", "/home"), ("SHELL", "bash"), ("KOREAN", "한국어"), ("NULL", "")])
    }

    #[test]
    fn simple_and_braced() {
        let vars = v(&[("A", "1")]);
        assert_eq!(ex("$A", &vars), "1");
        assert_eq!(ex("${A}", &vars), "1");
        assert_eq!(ex("x${A}y", &vars), "x1y");
        assert_eq!(ex("$B", &vars), "");
        assert_eq!(ex("$", &vars), "$");
    }

    #[test]
    fn modifiers() {
        let vars = v(&[("A", "1"), ("E", "")]);
        assert_eq!(ex("${A:-d}", &vars), "1");
        assert_eq!(ex("${E:-d}", &vars), "d");
        assert_eq!(ex("${U:-d}", &vars), "d");
        assert_eq!(ex("${E-d}", &vars), "");
        assert_eq!(ex("${U-d}", &vars), "d");
        assert_eq!(ex("${A:+r}", &vars), "r");
        assert_eq!(ex("${E:+r}", &vars), "");
        assert_eq!(ex("${E+r}", &vars), "r");
        assert_eq!(ex("${U+r}", &vars), "");
        assert_eq!(ex("${U:-${A}}", &vars), "1");
        assert_eq!(ex("${U:-a b}", &vars), "a b");
        assert_eq!(ex("${U:-'}'}", &vars), "}");
    }

    #[test]
    fn heredoc_bodies_keep_quotes() {
        let vars = v(&[("A", "1")]);
        assert_eq!(expand_heredoc("a='$A' \"$A\"\n", &vars).unwrap(), "a='1' \"1\"\n");
        assert_eq!(expand_heredoc("\\$A ${A:-x}", &vars).unwrap(), "$A 1");
    }

    #[test]
    fn quotes_and_escapes() {
        let vars = v(&[("A", "1")]);
        assert_eq!(ex("'$A'", &vars), "$A");
        assert_eq!(ex("\"$A\"", &vars), "1");
        assert_eq!(ex("\\$A", &vars), "$A");
        assert_eq!(expand("`$A", &vars, '`').unwrap(), "$A");
        assert_eq!(ex("\"a\\\"b\\$c\\d\"", &vars), "a\"b$c\\d");
    }

    /// `'` inside `${..}` nested in double quotes is a single quote, as in lex.go.
    #[test]
    fn single_quote_inside_nested_braces_is_a_quote() {
        let vars = Vars::new();
        assert!(expand("\"${U:-it's}\"", &vars, '\\').is_err());
        assert_eq!(ex("\"${U:-'a b'}\"", &vars), "a b");
    }

    /// lex.go's own `envVarTest` vectors (env PWD, SHELL, KOREAN, NULL); `None` expects an error.
    #[test]
    fn lex_go_env_var_vectors() {
        let cases: &[(&str, Option<&str>)] = &[
            ("hello", Some("hello")),
            ("he'll'o", Some("hello")),
            ("he'llo", None),
            (r"he\'llo", Some("he'llo")),
            (r"he\\'llo", None),
            (r"abc\tdef", Some("abctdef")),
            (r#""abc\tdef""#, Some(r"abc\tdef")),
            (r#""abc\\tdef""#, Some(r"abc\tdef")),
            (r"'abc\tdef'", Some(r"abc\tdef")),
            (r"hello\", Some("hello")),
            (r"hello\\", Some(r"hello\")),
            (r#""hello"#, None),
            (r#""hello\""#, None),
            (r#""hel'lo""#, Some("hel'lo")),
            ("'hello", None),
            (r"'hello\'", Some(r"hello\")),
            (r"'hello\\there'", Some(r"hello\\there")),
            (r#""''""#, Some("''")),
            ("$.", Some("$.")),
            ("he$1x", Some("hex")),
            ("he$.x", Some("he$.x")),
            ("he$pwd.", Some("he.")),
            ("he$PWD", Some("he/home")),
            (r"he\$PWD", Some("he$PWD")),
            (r"he\\$PWD", Some(r"he\/home")),
            (r#""he\$PWD""#, Some("he$PWD")),
            (r#""he\\$PWD""#, Some(r"he\/home")),
            (r"\${}", Some("${}")),
            (r"he\${}xx", Some("he${}xx")),
            ("${}", None),
            ("he${}xx", None),
            ("he${hi}xx", Some("hexx")),
            ("he${.}", None),
            ("he${XXX:-000}xx", Some("he000xx")),
            ("he${PWD:-000}xx", Some("he/homexx")),
            ("he${XXX:-${PWD:-yyy}}xx", Some("he/homexx")),
            ("he${XXX:-${YYY:-yyy}}xx", Some("heyyyxx")),
            ("he${XXX:YYY}", None),
            ("he${XXX?}", None),
            ("he${XXX:?}", None),
            ("he${PWD?}", Some("he/home")),
            ("he${PWD:?}", Some("he/home")),
            ("he${NULL?}", Some("he")),
            ("he${NULL:?}", None),
            ("he${XXX:+${PWD}}xx", Some("hexx")),
            ("he${PWD:+${SHELL}}xx", Some("hebashxx")),
            ("'he${XX}'", Some("he${XX}")),
            (r#""he'$PWD'""#, Some("he'/home'")),
            (r#"'\$PWD'"#, Some(r"\$PWD")),
            ("he${PWD", None),
            ("he${PWD:=000}xx", None),
            ("he${PWD:+${PWD}:}xx", Some("he/home:xx")),
            (r"he${XXX:-\$PWD:}xx", Some("he$PWD:xx")),
            (r"he${XXX:-\${PWD}z}xx", Some("he${PWDz}xx")),
            ("안'녕'하세요", Some("안녕하세요")),
            ("안녕$1x", Some("안녕x")),
            ("안녕${XXX:-\\${PWD}z}xx", Some("안녕${PWDz}xx")),
            ("안녕$KOREAN", Some("안녕한국어")),
            ("$KOREAN", Some("한국어")),
            ("${{aaa}", None),
            ("${aaa}}", Some("}")),
            ("${aaa", None),
            ("${aaa:-bbb}}", Some("bbb}")),
            ("${aaa:-bbb", None),
            ("${aaa:-${bbb:-ccc}}", Some("ccc")),
            ("${aaa:-bbb ${foo}", None),
            ("${aaa:-bbb {foo}", Some("bbb {foo")),
            ("${:}", None),
            ("${:-bbb}", None),
            ("${:+bbb}", None),
            ("$1", Some("")),
            ("${1:+bbb}", Some("")),
            ("${1:-bbb}", Some("bbb")),
            ("$999aaa", Some("aaa")),
            ("${999:-bbb}aaa", Some("bbbaaa")),
            ("$001", Some("")),
            ("$001aaa", Some("aaa")),
            ("${001:-bbb}aaa", Some("bbbaaa")),
            ("$@", Some("")),
            ("${@:-bbb}", Some("bbb")),
            ("$@@@", Some("@@")),
            ("$@aaa", Some("aaa")),
            ("${@}aaa", Some("aaa")),
            ("$*", Some("")),
            ("$#", Some("")),
            ("${#:-bbb}", Some("bbb")),
            ("$?", Some("")),
            ("$-", Some("")),
            ("a$-b", Some("ab")),
            ("$$", Some("")),
            ("${$:-bbb}", Some("bbb")),
            ("$!", Some("")),
            ("${!:+bbb}", Some("")),
            ("$0", Some("")),
            ("${0:-bbb}", Some("bbb")),
        ];
        let vars = lex_env();
        for (input, want) in cases {
            let got = expand(input, &vars, '\\');
            match want {
                Some(w) => assert_eq!(got.as_deref(), Ok(*w), "input {input:?}"),
                None => assert!(got.is_err(), "input {input:?} gave {got:?}"),
            }
        }
    }

    #[test]
    fn mandatory_forms_carry_their_message() {
        let msg = "${VAR:?message here$ARG}";
        let nomsg = "${VAR?message here$ARG}";
        let set = v(&[("VAR", "plain"), ("ARG", "x")]);
        let empty = v(&[("VAR", ""), ("ARG", "x")]);
        let unset = v(&[("ARG", "x")]);
        assert_eq!(ex(msg, &set), "plain");
        assert!(expand(msg, &empty, '\\').unwrap_err().contains("message herex"));
        assert!(expand(msg, &unset, '\\').unwrap_err().contains("message herex"));
        assert_eq!(ex(nomsg, &set), "plain");
        assert_eq!(ex(nomsg, &empty), "");
        assert!(expand(nomsg, &unset, '\\').unwrap_err().contains("message herex"));
        let e = expand("${X?}", &unset, '\\').unwrap_err();
        assert!(e.contains("X: is not allowed to be unset"), "{e}");
        let e = expand("${VAR:?}", &empty, '\\').unwrap_err();
        assert!(e.contains("VAR: is not allowed to be empty"), "{e}");
    }

    #[test]
    fn trim_and_replace_vectors() {
        let cases: &[(&str, Env, Option<&str>)] = &[
            (r"${FOO#()[]{\}^$.\*\?|\\}", &[("FOO", r"()[]{}^$.*?|\x")], Some("x")),
            (r"${FOO%%\**}", &[("FOO", "xx**")], Some("xx")),
            ("${FOO#*x*y}", &[("FOO", "xxyy")], Some("y")),
            ("${FOO#*}", &[("FOO", "xxyy")], Some("xxyy")),
            ("${FOO#$BAR}", &[("FOO", "xxyy"), ("BAR", "x")], Some("xyy")),
            ("${FOO#$BAR}", &[("FOO", "xxyy"), ("BAR", "")], Some("xxyy")),
            ("${FOO#}", &[("FOO", "xxyy")], Some("xxyy")),
            ("${FOO##*x}", &[("FOO", "xxyy")], Some("yy")),
            ("${FOO##}", &[("FOO", "xxyy")], Some("xxyy")),
            (r"${FOO#?\?}", &[("FOO", "???y")], Some("?y")),
            (r#"${FOO#"a\b"}"#, &[("FOO", r"a\bc")], Some("c")),
            (r"${FOO#'a\b'}", &[("FOO", r"a\bc")], Some("c")),
            ("${ABC:-.}${FOO%x}${ABC:-.}", &[("FOO", "xxyy")], Some(".xxyy.")),
            (r"${FOO%%\**\*}", &[("FOO", "a***yy*")], Some("a")),
            ("${FOO%y}", &[("FOO", "xxyy")], Some("xxy")),
            ("${FOO%}", &[("FOO", "xxyy")], Some("xxyy")),
            ("${FOO%%$BAR}", &[("FOO", "xxyy"), ("BAR", "")], Some("xxyy")),
            ("${FOO:#}", &[], None),
            ("${FOO:##}", &[], None),
            ("${FOO:%}", &[], None),
            ("${FOO:%%}", &[], None),
            ("${FOO=:aaa}", &[("FOO", "")], None),
            ("${FOO=}", &[], None),
            (
                "${FOO/$NEEDLE/.} - ${FOO//$NEEDLE/.}",
                &[("FOO", "/foo*/*/*.txt"), ("NEEDLE", r"\*/")],
                Some("/foo.*/*.txt - /foo..*.txt"),
            ),
            (
                "${FOO/$NEEDLE/} - ${FOO//$NEEDLE/}",
                &[("FOO", "/tmp/tmp/bar.txt"), ("NEEDLE", "/tmp")],
                Some("/tmp/bar.txt - /bar.txt"),
            ),
            (
                "${FOO/$NEEDLE/$REPLACEMENT} - ${FOO//$NEEDLE/$REPLACEMENT}",
                &[("FOO", "/a/foo/b/c.txt"), ("NEEDLE", "/?/"), ("REPLACEMENT", "/")],
                Some("/foo/b/c.txt - /foo/c.txt"),
            ),
            (
                "${FOO/$NEEDLE/$REPLACEMENT}",
                &[
                    ("FOO", "http://google.de"),
                    ("NEEDLE", "http://"),
                    ("REPLACEMENT", "https://"),
                ],
                Some("https://google.de"),
            ),
            (r"${FOO//\//\/}", &[("FOO", "/tmp/foo.txt")], Some(r"\/tmp\/foo.txt")),
            ("${FOO/$BAR/ww}", &[("FOO", "xxyy"), ("BAR", "")], Some("wwxxyy")),
            ("${FOO//ww}", &[("FOO", "xxyy")], None),
            ("${FOO//}", &[("FOO", "xxyy")], None),
            ("${FOO///}", &[("FOO", "xxyy")], Some("xxyy")),
            ("${FOO///}", &[], Some("")),
            ("${FOO/b*r/X}", &[("FOO", "foobarbaz")], Some("fooXbaz")),
            ("${FOO//o/0}", &[("FOO", "foo")], Some("f00")),
            (r"${FOO/a/\$x}", &[("FOO", "bab")], Some(r"b\$xb")),
            (r"${FOO//a/\$x}", &[("FOO", "bab")], Some(r"b\b")),
        ];
        for (input, env, want) in cases {
            let vars = v(env);
            let got = expand(input, &vars, '\\');
            match want {
                Some(w) => assert_eq!(got.as_deref(), Ok(*w), "input {input:?}"),
                None => assert!(got.is_err(), "input {input:?} gave {got:?}"),
            }
        }
    }

    #[test]
    fn reverse_pattern_keeps_escape_pairs() {
        assert_eq!(reverse_pattern(r"a\*c"), r"c\*a");
        assert_eq!(reverse_pattern(r"\\\ab"), r"b\a\\");
        assert_eq!(reverse_pattern(r"ab\"), r"\ba");
        assert_eq!(reverse_pattern("👽\\🚀🖖"), "🖖\\🚀👽");
        assert_eq!(reverse_pattern(r"\\b"), r"b\\");
        assert_eq!(reverse_pattern(""), "");
    }

    #[test]
    fn invalid_patterns_are_errors() {
        for p in [r"\", r"\x", r"\\\"] {
            assert!(parse_pattern(p).is_err(), "{p:?}");
        }
    }

    /// What would take a backtracking matcher longer than anyone waits.
    #[test]
    fn patterns_match_in_bounded_time() {
        let vars = v(&[("A", &"a".repeat(3000))]);
        let stars = "*a".repeat(200);
        assert_eq!(ex(&format!("${{A#{stars}b}}"), &vars).len(), 3000);
        assert_eq!(ex(&format!("${{A#{stars}}}"), &vars).len(), 2800);
        assert_eq!(ex(&format!("${{A##{stars}}}"), &vars), "");
        assert_eq!(ex(&format!("${{A%%{stars}b}}"), &vars).len(), 3000);
        assert_eq!(ex(&format!("${{A//{stars}b/x}}"), &vars).len(), 3000);
    }

    #[test]
    fn nesting_is_bounded() {
        let vars = Vars::new();
        let nested = |n: usize| format!("{}x{}", "${A:-".repeat(n), "}".repeat(n));
        assert_eq!(ex(&nested(100), &vars), "x");
        assert!(expand(&nested(101), &vars, '\\').unwrap_err().contains("nests"));
        assert!(expand(&nested(100_000), &vars, '\\').is_err());
    }

    #[test]
    fn malformed_is_an_error() {
        let vars = Vars::new();
        assert!(expand("${A", &vars, '\\').is_err());
        assert!(expand("${}", &vars, '\\').is_err());
        assert!(expand("'a", &vars, '\\').is_err());
        assert!(expand("\"a", &vars, '\\').is_err());
    }

    #[test]
    fn words_split() {
        let vars = v(&[("L", "x y")]);
        let w = expand_words("a \"b c\" d\\ e", &vars, '\\').unwrap();
        assert_eq!(w, ["a", "b c", "d e"]);
        assert_eq!(expand_words("  a   b  ", &vars, '\\').unwrap(), ["a", "b"]);
        assert_eq!(expand_words("$L \"$L\"", &vars, '\\').unwrap(), ["x", "y", "x y"]);
        assert!(expand_words("", &vars, '\\').unwrap().is_empty());
    }

    /// Words that expand to nothing are dropped, as in lex.go's `getWords`.
    #[test]
    fn empty_words_are_dropped() {
        let vars = Vars::new();
        assert_eq!(expand_words("a '' b", &vars, '\\').unwrap(), ["a", "b"]);
        assert!(expand_words("\"${U}\"", &vars, '\\').unwrap().is_empty());
        assert_eq!(expand_words("a $U b", &vars, '\\').unwrap(), ["a", "b"]);
    }

    /// lex.go's own `wordsTest` vectors.
    #[test]
    fn lex_go_words_vectors() {
        let cases: &[(&str, Env, &[&str])] = &[
            ("hello${hi}bye", &[], &["hellobye"]),
            ("hello${hi}bye", &[("hi", "hi")], &["hellohibye"]),
            ("hello${space}bye", &[("space", "abc  def")], &["helloabc", "defbye"]),
            ("hello\"${space}\"bye", &[("space", "abc  def")], &["helloabc  defbye"]),
            (
                "hello \"${space}\"bye",
                &[("space", "abc  def")],
                &["hello", "abc  defbye"],
            ),
            ("hello${leading}def", &[("leading", "  ab c")], &["hello", "ab", "cdef"]),
            (
                "hello\"${leading}\" def",
                &[("leading", "  ab c")],
                &["hello  ab c", "def"],
            ),
            ("hello${leading}", &[("leading", "  ab c")], &["hello", "ab", "c"]),
            ("hello${trailing}d", &[("trailing", "ab c   ")], &["helloab", "c", "d"]),
            ("hello there     ", &[], &["hello", "there"]),
            ("hello\\ there", &[], &["hello there"]),
            ("hello\\\" there", &[], &["hello\"", "there"]),
            ("hello\"\\\\there\"", &[], &["hello\\there"]),
            ("hello\"\\there\"", &[], &["hello\\there"]),
        ];
        for (input, env, want) in cases {
            let vars = v(env);
            assert_eq!(expand_words(input, &vars, '\\').unwrap(), *want, "input {input:?}");
        }
        assert!(expand_words("hello\" there", &Vars::new(), '\\').is_err());
    }

    #[test]
    fn vars_set_overwrites() {
        let mut vars = Vars::new();
        vars.set("A", "1");
        vars.set("A", "2");
        assert_eq!(vars.get("A"), Some("2"));
        assert_eq!(vars.get("B"), None);
    }

    #[test]
    fn predefined_args() {
        let p = predefined("linux/arm64");
        assert_eq!(p["TARGETARCH"], "arm64");
        assert_eq!(p["TARGETOS"], "linux");
        assert_eq!(p["BUILDPLATFORM"], "linux/arm64");
        assert_eq!(p["TARGETVARIANT"], "");
        assert_eq!(predefined("linux/arm64/v8")["BUILDVARIANT"], "v8");
        assert_eq!(predefined("linux/amd64")["TARGETPLATFORM"], "linux/amd64");
    }
}

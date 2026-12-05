//! Word expansion for Dockerfile instruction arguments, following BuildKit's
//! `frontend/dockerfile/shell/lex.go` (`ProcessWord` / `ProcessWords`) for the default syntax.
//!
//! Supported: `$NAME`, `${NAME}`, `${NAME:-w}`, `${NAME-w}`, `${NAME:+w}`, `${NAME+w}` (words nest), single
//! quotes, double quotes and the escape character. Every other `${NAME<modifier>...}` form is an error.

use std::collections::BTreeMap;

/// Variable scope used while expanding: ARG and ENV values by name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Vars {
    map: BTreeMap<String, String>,
}

impl Vars {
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
    pub(crate) fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.map.insert(name.into(), value.into());
    }
}

/// Expand one word (quotes removed, variables substituted, no splitting).
pub(crate) fn expand(word: &str, vars: &Vars, escape: char) -> Result<String, String> {
    let mut s = Scanner::new(word, vars, escape);
    let mut out = Out::new(false);
    s.run(false, false, &mut out)?;
    Ok(out.cur)
}

/// Split `text` on unquoted whitespace and expand every word. Unquoted variable values are split too.
pub(crate) fn expand_words(text: &str, vars: &Vars, escape: char) -> Result<Vec<String>, String> {
    let mut s = Scanner::new(text, vars, escape);
    let mut out = Out::new(true);
    s.run(false, false, &mut out)?;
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

/// Accumulates output: one string, or a list of words when splitting.
struct Out {
    split: bool,
    words: Vec<String>,
    cur: String,
    /// A word is in progress (distinguishes an empty quoted word from nothing).
    started: bool,
}

impl Out {
    fn new(split: bool) -> Self {
        Self {
            split,
            words: Vec::new(),
            cur: String::new(),
            started: false,
        }
    }

    fn lit(&mut self, c: char) {
        self.cur.push(c);
        self.started = true;
    }

    fn flush(&mut self) {
        if self.started {
            self.words.push(std::mem::take(&mut self.cur));
            self.started = false;
        }
    }

    /// Text from an unquoted expansion: splits on whitespace when splitting.
    fn expanded(&mut self, s: &str) {
        for c in s.chars() {
            if self.split && c.is_whitespace() {
                self.flush();
            } else {
                self.lit(c);
            }
        }
    }
}

struct Scanner<'a> {
    chars: Vec<char>,
    pos: usize,
    vars: &'a Vars,
    escape: char,
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl<'a> Scanner<'a> {
    fn new(text: &str, vars: &'a Vars, escape: char) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
            vars,
            escape,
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

    /// Scan words into `out`. With `in_brace`, stop after the closing `}` (an unterminated `${` is an error).
    /// `in_dq` marks a `${...}` nested in double quotes, where `'` is an ordinary character.
    fn run(&mut self, in_brace: bool, in_dq: bool, out: &mut Out) -> Result<(), String> {
        while let Some(c) = self.next() {
            match c {
                '}' if in_brace => return Ok(()),
                '\'' if !in_dq => {
                    out.started = true;
                    loop {
                        match self.next() {
                            Some('\'') => break,
                            Some(c) => out.cur.push(c),
                            None => return Err("unterminated single quote".into()),
                        }
                    }
                }
                '"' => {
                    out.started = true;
                    self.double_quoted(out)?;
                }
                '$' => self.dollar(false, in_dq, out)?,
                c if c == self.escape => {
                    // A trailing escape char is dropped.
                    if let Some(n) = self.next() {
                        out.lit(n);
                    }
                }
                c if c.is_whitespace() && out.split && !in_brace => out.flush(),
                c => out.lit(c),
            }
        }
        if in_brace {
            return Err("unterminated ${ in substitution".into());
        }
        Ok(())
    }

    fn double_quoted(&mut self, out: &mut Out) -> Result<(), String> {
        loop {
            match self.next() {
                None => return Err("unterminated double quote".into()),
                Some('"') => return Ok(()),
                Some('$') => self.dollar(true, true, out)?,
                Some(c) if c == self.escape => match self.next() {
                    // Only these are escapable inside double quotes; otherwise the escape char stays.
                    Some(n) if n == '"' || n == '$' || n == self.escape => out.cur.push(n),
                    Some(n) => {
                        out.cur.push(self.escape);
                        out.cur.push(n);
                    }
                    None => out.cur.push(self.escape),
                },
                Some(c) => out.cur.push(c),
            }
        }
    }

    /// Handle what follows a `$`. `quoted` values are not split.
    fn dollar(&mut self, quoted: bool, in_dq: bool, out: &mut Out) -> Result<(), String> {
        if self.peek() == Some('{') {
            self.pos += 1;
            return self.braced(quoted, in_dq, out);
        }
        let start = self.pos;
        while self.peek().is_some_and(is_name_char) {
            self.pos += 1;
        }
        if start == self.pos {
            out.lit('$');
            return Ok(());
        }
        let name: String = self.chars[start..self.pos].iter().collect();
        let value = self.vars.get(&name).unwrap_or("").to_string();
        emit(out, &value, quoted);
        Ok(())
    }

    fn braced(&mut self, quoted: bool, in_dq: bool, out: &mut Out) -> Result<(), String> {
        let start = self.pos;
        while self.peek().is_some_and(is_name_char) {
            self.pos += 1;
        }
        let name: String = self.chars[start..self.pos].iter().collect();
        if name.is_empty() {
            return Err("bad substitution: missing variable name after ${".into());
        }
        let value = self.vars.get(&name);
        let op = match self.next() {
            Some('}') => {
                let v = value.unwrap_or("").to_string();
                emit(out, &v, quoted);
                return Ok(());
            }
            Some(':') => match self.next() {
                Some(m @ ('-' | '+')) => (true, m),
                Some(m) => return Err(unsupported(&name, &format!(":{m}"))),
                None => return Err("unterminated ${ in substitution".into()),
            },
            Some(m @ ('-' | '+')) => (false, m),
            Some(m) => return Err(unsupported(&name, &m.to_string())),
            None => return Err("unterminated ${ in substitution".into()),
        };
        let mut word = Out::new(false);
        self.run(true, in_dq || quoted, &mut word)?;
        let (colon, kind) = op;
        let set = if colon {
            value.is_some_and(|v| !v.is_empty())
        } else {
            value.is_some()
        };
        let result = match (kind, set) {
            ('-', true) => value.unwrap_or("").to_string(),
            ('-', false) | ('+', true) => word.cur,
            _ => String::new(),
        };
        emit(out, &result, quoted);
        Ok(())
    }
}

fn emit(out: &mut Out, value: &str, quoted: bool) {
    if quoted {
        out.cur.push_str(value);
        out.started = true;
    } else {
        out.expanded(value);
    }
}

fn unsupported(name: &str, op: &str) -> String {
    format!("unsupported variable substitution `${{{name}{op}...}}`; only :-, -, :+ and + are supported")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(pairs: &[(&str, &str)]) -> Vars {
        Vars::from_pairs(pairs.iter().copied())
    }

    fn ex(w: &str, vars: &Vars) -> String {
        expand(w, vars, '\\').unwrap()
    }

    #[test]
    fn simple_and_braced() {
        let vars = v(&[("A", "1")]);
        assert_eq!(ex("$A", &vars), "1");
        assert_eq!(ex("${A}", &vars), "1");
        assert_eq!(ex("x${A}y", &vars), "x1y");
        assert_eq!(ex("$B", &vars), "");
        assert_eq!(ex("$", &vars), "$");
        assert_eq!(ex("a$-b", &vars), "a$-b");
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
    fn quotes_and_escapes() {
        let vars = v(&[("A", "1")]);
        assert_eq!(ex("'$A'", &vars), "$A");
        assert_eq!(ex("\"$A\"", &vars), "1");
        assert_eq!(ex("\\$A", &vars), "$A");
        assert_eq!(expand("`$A", &vars, '`').unwrap(), "$A");
        assert_eq!(ex("\"a\\\"b\\$c\\d\"", &vars), "a\"b$c\\d");
        assert_eq!(ex("\"${U:-it's}\"", &vars), "it's");
    }

    #[test]
    fn unsupported_modifier_is_an_error() {
        let vars = v(&[("A", "1")]);
        let e = expand("${A:?x}", &vars, '\\').unwrap_err();
        assert!(e.contains("${A:?"), "{e}");
        let e = expand("${A/x/y}", &vars, '\\').unwrap_err();
        assert!(e.contains("${A/"), "{e}");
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
        assert_eq!(expand_words("a '' b", &vars, '\\').unwrap(), ["a", "", "b"]);
        assert!(expand_words("", &vars, '\\').unwrap().is_empty());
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

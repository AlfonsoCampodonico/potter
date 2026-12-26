//! The parser: a port of BuildKit's `frontend/dockerfile/parser`, checked against its own test files in
//! `tests/corpus.rs`. It was also compared with BuildKit v0.35.2 on 640,000 mutated files. What is left differs
//! on purpose: an instruction that does not exist and `ONBUILD ONBUILD` are errors of the parser, not of the
//! step after it; a flag's non-ASCII characters are kept whole; and `<<a${b:-c}` is one heredoc word, of
//! which BuildKit's lexer loses the start.

use crate::error::ParseError;
use crate::expand;

/// The longest line read, without its newline (Go's `bufio.MaxScanTokenSize - 1`).
const MAX_LINE: usize = 65535;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dockerfile {
    pub escape: char,
    pub syntax: Option<String>,
    /// The 1-based line of the `# syntax=` directive, when there is one.
    pub syntax_line: Option<usize>,
    pub instructions: Vec<Instruction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    From,
    Arg,
    Env,
    Run,
    Copy,
    Add,
    Workdir,
    User,
    Shell,
    Label,
    Expose,
    Entrypoint,
    Cmd,
    Stopsignal,
    Healthcheck,
    Volume,
    Onbuild,
    Maintainer,
}

/// A `--name[=value]` before an instruction's arguments, its quotes and escapes removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flag {
    pub name: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Args {
    Json(Vec<String>),
    Shell(String),
    Words(Vec<String>),
    /// `ENV` and `LABEL`: the names and values, unexpanded. `spaced` is the old `ENV name value` form.
    Pairs {
        pairs: Vec<(String, String)>,
        spaced: bool,
    },
    /// `ONBUILD`: the instruction it holds, `None` when there is none.
    Trigger(Option<Box<Instruction>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heredoc {
    pub delimiter: String,
    /// The number before the `<<`, 0 without one.
    pub file_descriptor: u64,
    /// The body as written, its leading tabs too when `strip_tabs`.
    pub content: String,
    pub expand: bool,
    pub strip_tabs: bool,
}

impl Heredoc {
    /// The body as the instruction reads it: without its lines' leading tabs for `<<-`.
    pub fn text(&self) -> String {
        if !self.strip_tabs {
            return self.content.clone();
        }
        let lines = self.content.split_inclusive('\n');
        lines.map(|l| l.trim_start_matches('\t')).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    pub line: usize,
    pub keyword: Keyword,
    pub flags: Vec<Flag>,
    pub args: Args,
    pub heredocs: Vec<Heredoc>,
    pub original: String,
}

impl Keyword {
    fn from_word(word: &str) -> Option<Self> {
        Some(match word.to_ascii_lowercase().as_str() {
            "from" => Self::From,
            "arg" => Self::Arg,
            "env" => Self::Env,
            "run" => Self::Run,
            "copy" => Self::Copy,
            "add" => Self::Add,
            "workdir" => Self::Workdir,
            "user" => Self::User,
            "shell" => Self::Shell,
            "label" => Self::Label,
            "expose" => Self::Expose,
            "entrypoint" => Self::Entrypoint,
            "cmd" => Self::Cmd,
            "stopsignal" => Self::Stopsignal,
            "healthcheck" => Self::Healthcheck,
            "volume" => Self::Volume,
            "onbuild" => Self::Onbuild,
            "maintainer" => Self::Maintainer,
            _ => return None,
        })
    }

    fn takes_heredocs(self) -> bool {
        matches!(self, Self::Run | Self::Copy | Self::Add)
    }
}

/// Parse a Dockerfile, following BuildKit's `frontend/dockerfile/parser`.
pub fn parse(text: &str) -> Result<Dockerfile, ParseError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // With their newlines, which a heredoc's body keeps.
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if let Some(i) = lines
        .iter()
        .position(|l| l.strip_suffix('\n').unwrap_or(l).len() > MAX_LINE)
    {
        return Err(ParseError::new(
            i + 1,
            format!("dockerfile line greater than max allowed size of {MAX_LINE}"),
        ));
    }

    let (escape, syntax, syntax_line, first) = read_directives(&lines)?;
    let mut instructions = Vec::new();
    let mut pos = first;
    while pos < lines.len() {
        if is_blank(lines[pos]) || is_comment(lines[pos]) {
            pos += 1;
            continue;
        }
        let start = pos + 1;
        let joined = join_continuations(&lines, &mut pos, escape);
        let mut instruction = parse_instruction(start, &joined, escape, false)?;
        if takes_heredocs(&instruction) {
            instruction.heredocs = heredocs(&joined).map_err(|m| ParseError::new(start, m))?;
            read_heredoc_bodies(&lines, &mut pos, &mut instruction)?;
        }
        instructions.push(instruction);
    }
    if instructions.is_empty() {
        return Err(ParseError::new(lines.len().max(1), "file with no instructions"));
    }
    Ok(Dockerfile {
        escape,
        syntax,
        syntax_line,
        instructions,
    })
}

fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with('#')
}

fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

fn without_newline(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

/// Directives are `# name=value` comments before the first non-directive line. Only `syntax`,
/// `escape` and `check` are directives; anything else (including a plain comment) ends the block.
fn read_directives(lines: &[&str]) -> Result<(char, Option<String>, Option<usize>, usize), ParseError> {
    let mut escape = '\\';
    let mut syntax = None;
    let mut syntax_line = None;
    let mut seen: Vec<String> = Vec::new();
    let mut pos = 0;
    while pos < lines.len() {
        let Some((name, value)) = directive(lines[pos].trim_start()) else {
            break;
        };
        if !matches!(name.as_str(), "syntax" | "escape" | "check") {
            break;
        }
        if seen.contains(&name) {
            return Err(ParseError::new(
                pos + 1,
                format!("only one {name} parser directive can be used"),
            ));
        }
        match name.as_str() {
            "escape" => {
                escape = match value.as_str() {
                    "\\" => '\\',
                    "`" => '`',
                    other => {
                        return Err(ParseError::new(
                            pos + 1,
                            format!("invalid escape directive '{other}': must be ` or \\"),
                        ));
                    }
                };
            }
            "syntax" => {
                syntax = Some(value);
                syntax_line = Some(pos + 1);
            }
            _ => {}
        }
        seen.push(name);
        pos += 1;
    }
    Ok((escape, syntax, syntax_line, pos))
}

/// `^#\s*([a-zA-Z][a-zA-Z0-9]*)\s*=\s*(.+?)\s*$`, name lowercased. Go's `\s` is ASCII, without `\v`.
fn directive(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix('#')?.trim_start();
    let name_len = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
    let (name, rest) = rest.split_at(name_len);
    if !name.chars().next()?.is_ascii_alphabetic() {
        return None;
    }
    const SPACE: [char; 5] = ['\t', '\n', '\u{c}', '\r', ' '];
    let value = rest.trim_start_matches(SPACE).strip_prefix('=')?.trim_matches(SPACE);
    if value.is_empty() {
        return None;
    }
    Some((name.to_ascii_lowercase(), value.to_string()))
}

/// `line` without its continuation (`<escape>[ \t]*` at its end), and whether it had one. An escape
/// character before that one makes it an ordinary character.
fn strip_continuation(line: &str, escape: char) -> (&str, bool) {
    match line.trim_end_matches([' ', '\t']).strip_suffix(escape) {
        Some(head) if !head.ends_with(escape) => (head, true),
        _ => (line, false),
    }
}

/// Join the logical line starting at `pos`, which moves past it. Inside a continuation, comment lines and
/// blank lines are dropped and other lines are appended unmodified (leading whitespace kept), as BuildKit
/// does.
fn join_continuations(lines: &[&str], pos: &mut usize, escape: char) -> String {
    let (head, mut continues) = strip_continuation(without_newline(lines[*pos]).trim_start(), escape);
    let mut joined = head.to_string();
    *pos += 1;
    while continues && *pos < lines.len() {
        let line = without_newline(lines[*pos]);
        *pos += 1;
        if is_comment(line) || is_blank(line) {
            continue;
        }
        let (part, more) = strip_continuation(line, escape);
        joined.push_str(part);
        continues = more;
    }
    joined
}

/// BuildKit's `reWhitespace`: what separates an instruction and its plain words.
const SPACE: [char; 5] = ['\t', '\u{b}', '\u{c}', '\r', ' '];

/// `s` split at its first run of [`SPACE`].
fn first_word(s: &str) -> (&str, Option<&str>) {
    match s.split_once(SPACE) {
        Some((word, rest)) => (word, Some(rest.trim_start_matches(SPACE))),
        None => (s, None),
    }
}

fn parse_instruction(line: usize, joined: &str, escape: char, trigger: bool) -> Result<Instruction, ParseError> {
    let (word, rest) = first_word(joined.trim());
    let keyword = Keyword::from_word(word)
        .ok_or_else(|| ParseError::new(line, format!("unknown instruction: {}", word.to_ascii_uppercase())))?;
    let (flags, rest) = take_flags(rest.unwrap_or(""), escape);
    let args = if keyword == Keyword::Onbuild {
        if trigger {
            return Err(ParseError::new(
                line,
                "Chaining ONBUILD via `ONBUILD ONBUILD` isn't allowed",
            ));
        }
        let held = (!rest.is_empty()).then(|| parse_instruction(line, &rest, escape, true));
        Args::Trigger(held.transpose()?.map(Box::new))
    } else {
        parse_args(keyword, &flags, &rest, escape).map_err(|m| ParseError::new(line, m))?
    };
    Ok(Instruction {
        line,
        keyword,
        flags,
        args,
        heredocs: Vec::new(),
        original: joined.to_string(),
    })
}

fn parse_args(keyword: Keyword, flags: &[Flag], rest: &str, escape: char) -> Result<Args, String> {
    let shell = |r: &str| Args::Shell(r.to_string());
    Ok(match keyword {
        Keyword::Run | Keyword::Cmd | Keyword::Entrypoint | Keyword::Shell => json_or(rest, shell)?,
        Keyword::Healthcheck => {
            let (kind, command) = first_word(rest);
            let command = json_or(command.unwrap_or(""), shell)?;
            if kind.eq_ignore_ascii_case("cmd") {
                return Ok(command);
            }
            let mut words: Vec<String> = Some(kind)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .into_iter()
                .collect();
            match command {
                Args::Shell(c) if !c.is_empty() => words.push(c),
                Args::Json(items) => words.extend(items),
                _ => {}
            }
            Args::Words(words)
        }
        Keyword::Copy | Keyword::Add | Keyword::Volume => json_or(rest, plain_words)?,
        Keyword::From | Keyword::Expose => plain_words(rest),
        Keyword::Env | Keyword::Label if !unsets(flags) => {
            let what = if keyword == Keyword::Env { "ENV" } else { "LABEL" };
            pairs(rest, what, escape)?
        }
        // BuildKit reads these as one string, spaces included.
        Keyword::Workdir | Keyword::User | Keyword::Stopsignal | Keyword::Maintainer => Args::Words(
            Some(rest)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .into_iter()
                .collect(),
        ),
        Keyword::Arg | Keyword::Env | Keyword::Label | Keyword::Onbuild => Args::Words(quoted_words(rest, escape)),
    })
}

/// `--unset`, which makes `ENV` and `LABEL` read a list of names.
fn unsets(flags: &[Flag]) -> bool {
    let value = flags.iter().find(|f| f.name == "unset").map(|f| f.value.as_deref());
    value.is_some_and(|v| !v.unwrap_or("").eq_ignore_ascii_case("false"))
}

/// A JSON array of strings, or what `fallback` makes of the text when it is not JSON.
fn json_or(rest: &str, fallback: impl FnOnce(&str) -> Args) -> Result<Args, String> {
    let items = rest
        .starts_with('[')
        .then(|| serde_json::from_str::<Vec<serde_json::Value>>(rest).ok())
        .flatten();
    let Some(items) = items else {
        return Ok(fallback(rest));
    };
    let strings = items.into_iter().map(|i| match i {
        serde_json::Value::String(s) => Ok(s),
        _ => Err("when using JSON array syntax, arrays must be comprised of strings only".to_string()),
    });
    Ok(Args::Json(strings.collect::<Result<_, _>>()?))
}

/// The words between [`SPACE`]s; quotes mean nothing.
fn plain_words(rest: &str) -> Args {
    let words = rest.split(SPACE).filter(|w| !w.is_empty());
    Args::Words(words.map(str::to_string).collect())
}

/// `name=value …`, or the old `name value with spaces` when the first word has no `=`.
fn pairs(rest: &str, what: &str, escape: char) -> Result<Args, String> {
    let words = quoted_words(rest, escape);
    if words.first().is_some_and(|w| !w.contains('=')) {
        let (name, value) = first_word(rest);
        let value = value.ok_or_else(|| format!("{what} must have two arguments"))?;
        return Ok(Args::Pairs {
            pairs: vec![(name.to_string(), value.to_string())],
            spaced: true,
        });
    }
    let pairs = words.iter().map(|w| match w.split_once('=') {
        Some((name, value)) => Ok((name.to_string(), value.to_string())),
        None => Err(format!(
            "Syntax error - can't find = in {w:?}. Must be of the form: name=value"
        )),
    });
    Ok(Args::Pairs {
        pairs: pairs.collect::<Result<_, _>>()?,
        spaced: false,
    })
}

/// Whitespace-separated words (BuildKit's `parseWords`). Quotes group and stay in the word; the escape
/// character protects the next character outside single quotes, and is dropped at the end of the text.
fn quoted_words(s: &str, escape: char) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if quote.is_none() && c.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            continue;
        }
        if c == escape && quote != Some('\'') {
            if let Some(next) = chars.next() {
                word.extend([c, next]);
            }
            continue;
        }
        match quote {
            Some(q) if q == c => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            _ => {}
        }
        word.push(c);
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Leading `--name[=value]` words, quotes and escapes removed, and the text after them (BuildKit's
/// `extractBuilderFlags`). A bare `--` ends the flags.
fn take_flags(rest: &str, escape: char) -> (Vec<Flag>, String) {
    let mut flags = Vec::new();
    let mut left = rest;
    loop {
        left = left.trim_start();
        if !left.starts_with("--") {
            break;
        }
        let mut word = String::new();
        let mut quote = None;
        let mut end = left.len();
        let mut chars = left.char_indices();
        while let Some((i, c)) = chars.next() {
            match quote {
                Some(q) if q == c => quote = None,
                None if c == '\'' || c == '"' => quote = Some(c),
                None if c.is_whitespace() => {
                    end = i;
                    break;
                }
                _ if c == escape => word.extend(chars.next().map(|(_, next)| next)),
                _ => word.push(c),
            }
        }
        left = &left[end..];
        let Some(body) = word.strip_prefix("--").filter(|b| !b.is_empty()) else {
            break;
        };
        let (name, value) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (body, None),
        };
        flags.push(Flag {
            name: name.to_string(),
            value,
        });
    }
    (flags, left.trim().to_string())
}

/// `RUN`, `COPY` and `ADD` take heredocs, under `ONBUILD` too, but not in their JSON form.
fn takes_heredocs(ins: &Instruction) -> bool {
    match &ins.args {
        Args::Json(_) => false,
        Args::Trigger(held) => held.as_deref().is_some_and(takes_heredocs),
        _ => ins.keyword.takes_heredocs(),
    }
}

/// The heredocs a logical line opens, in order, with empty bodies. As in BuildKit, a line the shell lexer
/// cannot read (an open quote, say) has none.
fn heredocs(line: &str) -> Result<Vec<Heredoc>, String> {
    if !line.contains("<<") {
        return Ok(Vec::new());
    }
    let words = expand::raw_words(line).unwrap_or_default();
    let found = words.iter().map(|w| parse_heredoc(w));
    found.filter_map(Result::transpose).collect()
}

/// `^(\d*)<<(-?)\s*([^<]*)$`, where the last part is one shell word: a heredoc with an empty body. Quotes
/// anywhere in the word turn expansion off.
pub(crate) fn parse_heredoc(word: &str) -> Result<Option<Heredoc>, String> {
    let digits = word.len() - word.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (fd, rest) = word.split_at(digits);
    let Some(rest) = rest.strip_prefix("<<").filter(|r| !r.contains('<')) else {
        return Ok(None);
    };
    let (strip_tabs, rest) = match rest.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let (names, raw) = expand::heredoc_words(rest.trim_ascii_start())?;
    let ([name], [raw]) = (names.as_slice(), raw.as_slice()) else {
        return Ok(None);
    };
    let quotes = |s: &str| s.matches(['\'', '"']).count();
    Ok(Some(Heredoc {
        delimiter: name.clone(),
        file_descriptor: fd.parse().unwrap_or(0),
        content: String::new(),
        expand: quotes(name) == quotes(raw),
        strip_tabs,
    }))
}

/// Bodies follow the instruction's logical line, one per heredoc, each ending at a line equal to its
/// delimiter (after leading tabs for `<<-`). Bodies are verbatim: no continuations, no comments.
fn read_heredoc_bodies(lines: &[&str], pos: &mut usize, instruction: &mut Instruction) -> Result<(), ParseError> {
    for heredoc in &mut instruction.heredocs {
        loop {
            let Some(raw) = lines.get(*pos) else {
                return Err(ParseError::new(
                    instruction.line,
                    format!(
                        "unterminated heredoc <<{} opened on line {}",
                        heredoc.delimiter, instruction.line
                    ),
                ));
            };
            *pos += 1;
            let line = without_newline(raw);
            let line = if heredoc.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if line == heredoc.delimiter {
                break;
            }
            heredoc.content.push_str(raw);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Instruction {
        let mut df = parse(text).unwrap();
        assert_eq!(df.instructions.len(), 1, "{:?}", df.instructions);
        df.instructions.remove(0)
    }

    fn flag(name: &str, value: &str) -> Flag {
        Flag {
            name: name.into(),
            value: Some(value.into()),
        }
    }

    fn words(w: &[&str]) -> Args {
        Args::Words(w.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn directives_before_first_instruction() {
        let df = parse("# syntax=docker/dockerfile:1\n# escape=`\nFROM x").unwrap();
        assert_eq!(df.syntax.as_deref(), Some("docker/dockerfile:1"));
        assert_eq!(df.escape, '`');
        assert_eq!(df.instructions.len(), 1);

        let df = parse("# just a comment\n# escape=`\nFROM x").unwrap();
        assert_eq!(df.escape, '\\');
        assert_eq!(df.syntax, None);

        let df = parse("FROM x\n# syntax=docker/dockerfile:1\n").unwrap();
        assert_eq!(df.syntax, None);
    }

    #[test]
    fn line_continuations_and_comments_inside() {
        let i = one("RUN a \\\n  # c\n  b");
        assert_eq!(i.line, 1);
        assert_eq!(i.keyword, Keyword::Run);
        assert_eq!(i.args, Args::Shell("a   b".into()));
    }

    #[test]
    fn escape_backtick_continuation() {
        let df = parse("# escape=`\nRUN a `\n b").unwrap();
        assert_eq!(df.instructions[0].args, Args::Shell("a  b".into()));
        assert_eq!(df.instructions[0].line, 2);
    }

    #[test]
    fn json_and_shell_forms() {
        assert_eq!(one("CMD [\"a\",\"b\"]").args, Args::Json(vec!["a".into(), "b".into()]));
        assert_eq!(one("CMD [a, b]").args, Args::Shell("[a, b]".into()));
        assert_eq!(one("ENTRYPOINT top -b").args, Args::Shell("top -b".into()));
        assert_eq!(
            one("HEALTHCHECK --interval=5s CMD [\"x\"]").args,
            Args::Json(vec!["x".into()])
        );
        assert_eq!(one("HEALTHCHECK CMD curl -f /").args, Args::Shell("curl -f /".into()));
        assert_eq!(one("HEALTHCHECK NONE").args, words(&["NONE"]));
        assert_eq!(
            one("COPY [\"a b\", \"/d\"]").args,
            Args::Json(vec!["a b".into(), "/d".into()])
        );
    }

    #[test]
    fn flags_parse_in_order() {
        let i = one("COPY --from=build --chown=1:2 a b");
        assert_eq!(i.flags, vec![flag("from", "build"), flag("chown", "1:2")]);
        assert_eq!(i.args, words(&["a", "b"]));

        let i = one("RUN --mount=type=cache,target=/x --mount=type=secret,id=s cmd");
        assert_eq!(
            i.flags,
            vec![flag("mount", "type=cache,target=/x"), flag("mount", "type=secret,id=s")]
        );
        assert_eq!(i.args, Args::Shell("cmd".into()));

        let i = one("RUN --network=none true");
        assert_eq!(i.flags, vec![flag("network", "none")]);
        assert_eq!(i.args, Args::Shell("true".into()));

        let i = one("COPY --link a b");
        assert_eq!(
            i.flags,
            vec![Flag {
                name: "link".into(),
                value: None
            }]
        );

        // A flag value may be quoted and contain spaces.
        let i = one("RUN --mount=type=cache,target=\"/a b\" ls");
        assert_eq!(i.flags, vec![flag("mount", "type=cache,target=/a b")]);
        assert_eq!(i.args, Args::Shell("ls".into()));

        // Escapes go too, and a bare `--` ends the flags.
        let i = one("COPY --chown=a\\ b\\\"c -- --x y");
        assert_eq!(i.flags, vec![flag("chown", "a b\"c")]);
        assert_eq!(i.args, words(&["--x", "y"]));

        // Every instruction reads them; lowering refuses those it does not know.
        let i = one("ENV --x a=b");
        assert_eq!(i.flags.len(), 1);
    }

    #[test]
    fn heredocs() {
        let i = one("RUN <<EOF\necho hi\nEOF");
        assert_eq!(
            i.heredocs,
            vec![Heredoc {
                delimiter: "EOF".into(),
                file_descriptor: 0,
                content: "echo hi\n".into(),
                expand: true,
                strip_tabs: false
            }]
        );
        assert_eq!(i.args, Args::Shell("<<EOF".into()));

        let df = parse("RUN <<-EOT\n\t\tone\n\ttwo\n\tEOT\nRUN x").unwrap();
        assert_eq!(df.instructions.len(), 2);
        assert_eq!(df.instructions[0].heredocs[0].content, "\t\tone\n\ttwo\n");
        assert_eq!(df.instructions[0].heredocs[0].text(), "one\ntwo\n");
        assert!(df.instructions[0].heredocs[0].strip_tabs);
        assert_eq!(df.instructions[1].line, 5);
        assert_eq!(df.instructions[0].original, "RUN <<-EOT");

        assert!(!one("RUN <<\"EOF\"\n$x\nEOF").heredocs[0].expand);
        assert!(!one("RUN <<'EOF'\n$x\nEOF").heredocs[0].expand);
        assert_eq!(one("RUN <<'EOF'\n$x\nEOF").heredocs[0].delimiter, "EOF");

        let i = one("COPY <<a.txt <<b.txt /dst/\nA\na.txt\nB\nb.txt");
        assert_eq!(i.args, words(&["<<a.txt", "<<b.txt", "/dst/"]));
        assert_eq!(i.heredocs.len(), 2);
        assert_eq!(
            (i.heredocs[0].delimiter.as_str(), i.heredocs[0].content.as_str()),
            ("a.txt", "A\n")
        );
        assert_eq!(
            (i.heredocs[1].delimiter.as_str(), i.heredocs[1].content.as_str()),
            ("b.txt", "B\n")
        );

        let i = one("RUN <<EOF python3\nprint(1)\nEOF");
        assert_eq!(i.args, Args::Shell("<<EOF python3".into()));
        assert_eq!(i.heredocs[0].content, "print(1)\n");

        // Comments and continuation characters inside a body are content.
        let i = one("RUN <<EOF\n# not a comment \\\n\nEOF");
        assert_eq!(i.heredocs[0].content, "# not a comment \\\n\n");

        // Here-strings and arithmetic are not heredocs.
        assert!(one("RUN cat <<< hi").heredocs.is_empty());
        assert!(one("RUN echo $((1<<2))").heredocs.is_empty());
    }

    #[test]
    fn crlf_and_bom_parse_like_lf() {
        let lf = "# syntax=docker/dockerfile:1\nFROM x AS b\nRUN a \\\n  b\nRUN <<EOF\nhi\nEOF\nCOPY --from=b a b\n";
        let crlf = format!("\u{feff}{}", lf.replace('\n', "\r\n"));
        let (mut lf, mut crlf) = (parse(lf).unwrap(), parse(&crlf).unwrap());
        // As in BuildKit, a heredoc's body keeps its line endings.
        let body = |df: &mut Dockerfile| std::mem::take(&mut df.instructions[2].heredocs[0].content);
        assert_eq!((body(&mut lf), body(&mut crlf)), ("hi\n".into(), "hi\r\n".into()));
        assert_eq!(lf, crlf);
    }

    #[test]
    fn unknown_instruction_is_an_error() {
        let e = parse("FROM x\nFROMM x").unwrap_err();
        assert_eq!(e.line, 2);
        assert!(e.message.contains("unknown instruction"), "{e}");
        assert_eq!(e.exit_code(), 2);
        assert_eq!(parse("FROMM x").unwrap_err().line, 1);
    }

    #[test]
    fn unterminated_heredoc_is_an_error() {
        let e = parse("FROM x\nRUN <<EOF\necho hi\n").unwrap_err();
        assert_eq!(e.line, 2);
        assert!(e.message.contains("EOF"), "{e}");
        assert!(e.message.contains("unterminated"), "{e}");
    }

    #[test]
    fn empty_continuation_lines() {
        let i = one("RUN a \\\n\n  \nb");
        assert_eq!(i.args, Args::Shell("a b".into()));
    }

    #[test]
    fn keywords_are_case_insensitive() {
        let i = one("from x");
        assert_eq!(i.keyword, Keyword::From);
        assert_eq!(i.args, words(&["x"]));
        assert_eq!(one("Run echo").keyword, Keyword::Run);
    }

    #[test]
    fn words_keep_quotes_and_group_on_them() {
        let pairs = |p: &[(&str, &str)], spaced| Args::Pairs {
            pairs: p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            spaced,
        };
        assert_eq!(
            one("ENV a=\"b c\" d='e f'").args,
            pairs(&[("a", "\"b c\""), ("d", "'e f'")], false)
        );
        assert_eq!(one("ENV a  b \"c d").args, pairs(&[("a", "b \"c d")], true));
        assert_eq!(one("ARG a='b c' d").args, words(&["a='b c'", "d"]));
        assert_eq!(one("FROM x AS y").args, words(&["x", "AS", "y"]));
        assert_eq!(one("WORKDIR /a b").args, words(&["/a b"]));
        // Quotes group nothing in the instructions that split on spaces alone.
        assert_eq!(one("COPY \"a b\" /d").args, words(&["\"a", "b\"", "/d"]));
        assert!(parse("ENV a").is_err());
        assert!(parse("ENV a=b c").is_err());
    }

    #[test]
    fn an_escaped_escape_does_not_continue_the_line() {
        let df = parse("RUN a \\\\\nCMD b").unwrap();
        assert_eq!(df.instructions[0].args, Args::Shell("a \\\\".into()));
        assert_eq!(df.instructions.len(), 2);
    }

    #[test]
    fn onbuild_holds_an_instruction() {
        match one("ONBUILD COPY --from=a b c").args {
            Args::Trigger(Some(held)) => {
                assert_eq!(held.keyword, Keyword::Copy);
                assert_eq!(held.flags, vec![flag("from", "a")]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(one("ONBUILD").args, Args::Trigger(None));
        // Bounded: a long chain neither recurses nor parses.
        assert!(
            parse(&"ONBUILD ".repeat(8000))
                .unwrap_err()
                .message
                .contains("Chaining")
        );
    }

    #[test]
    fn invalid_escape_directive_and_blank_lines() {
        assert!(parse("# escape=x\nFROM a").is_err());
        let df = parse("\n\n# c\n\nFROM a\n\n   \nRUN b\n").unwrap();
        assert_eq!(df.instructions.iter().map(|i| i.line).collect::<Vec<_>>(), vec![5, 8]);
    }
}

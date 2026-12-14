use crate::error::ParseError;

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heredoc {
    pub delimiter: String,
    pub content: String,
    pub expand: bool,
    pub strip_tabs: bool,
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

    fn takes_flags(self) -> bool {
        matches!(
            self,
            Self::From | Self::Run | Self::Copy | Self::Add | Self::Healthcheck
        )
    }

    fn takes_heredocs(self) -> bool {
        matches!(self, Self::Run | Self::Copy | Self::Add)
    }
}

/// Parse a Dockerfile, following BuildKit's `frontend/dockerfile/parser`.
pub fn parse(text: &str) -> Result<Dockerfile, ParseError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }

    let (escape, syntax, syntax_line, first) = read_directives(&lines)?;
    let mut instructions = Vec::new();
    let mut pos = first;
    while pos < lines.len() {
        let raw = lines[pos];
        if raw.trim().is_empty() || is_comment(raw) {
            pos += 1;
            continue;
        }
        let start = pos + 1;
        let (joined, next) = join_continuations(&lines, pos, escape);
        pos = next;
        let mut instruction = parse_instruction(start, &joined, escape)?;
        read_heredoc_bodies(&lines, &mut pos, &mut instruction)?;
        instructions.push(instruction);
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

/// Directives are `# name=value` comments before the first non-directive line. Only `syntax`,
/// `escape` and `check` are directives; anything else (including a plain comment) ends the block.
fn read_directives(lines: &[&str]) -> Result<(char, Option<String>, Option<usize>, usize), ParseError> {
    let mut escape = '\\';
    let mut syntax = None;
    let mut syntax_line = None;
    let mut seen: Vec<String> = Vec::new();
    let mut pos = 0;
    while pos < lines.len() {
        let Some((name, value)) = directive(lines[pos]) else {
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

/// `^#\s*([a-zA-Z][a-zA-Z0-9]*)\s*=\s*(.+?)\s*$`, name lowercased.
fn directive(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix('#')?.trim_start();
    let name_len = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
    let (name, rest) = rest.split_at(name_len);
    if !name.chars().next()?.is_ascii_alphabetic() {
        return None;
    }
    let value = rest.trim_start().strip_prefix('=')?.trim();
    if value.is_empty() {
        return None;
    }
    Some((name.to_ascii_lowercase(), value.to_string()))
}

/// Strip a trailing `<escape>[ \t]*`, reporting whether the line continues.
fn strip_continuation(line: &str, escape: char) -> (&str, bool) {
    let trimmed = line.trim_end_matches([' ', '\t']);
    match trimmed.strip_suffix(escape) {
        Some(head) => (head, true),
        None => (line, false),
    }
}

/// Join the logical line starting at `pos`. Inside a continuation, comment lines and blank lines are
/// dropped and other lines are appended unmodified (leading whitespace kept), as BuildKit does.
fn join_continuations(lines: &[&str], pos: usize, escape: char) -> (String, usize) {
    let (head, mut continues) = strip_continuation(lines[pos].trim_start(), escape);
    let mut joined = head.to_string();
    let mut next = pos + 1;
    while continues && next < lines.len() {
        let raw = lines[next];
        next += 1;
        if is_comment(raw) || raw.trim().is_empty() {
            continue;
        }
        let (part, more) = strip_continuation(raw, escape);
        joined.push_str(part);
        continues = more;
    }
    (joined, next)
}

fn parse_instruction(line: usize, joined: &str, escape: char) -> Result<Instruction, ParseError> {
    let word_end = joined.find(char::is_whitespace).unwrap_or(joined.len());
    let (word, rest) = joined.split_at(word_end);
    let keyword = Keyword::from_word(word)
        .ok_or_else(|| ParseError::new(line, format!("unknown instruction: {}", word.to_ascii_uppercase())))?;
    let rest = rest.trim_start();

    let (flags, rest) = if keyword.takes_flags() {
        take_flags(rest, escape)
    } else {
        (Vec::new(), rest)
    };
    let heredocs = if keyword.takes_heredocs() {
        heredoc_openers(rest, escape)
    } else {
        Vec::new()
    };
    let args = parse_args(keyword, rest, escape);
    Ok(Instruction {
        line,
        keyword,
        flags,
        args,
        heredocs,
        original: joined.to_string(),
    })
}

fn parse_args(keyword: Keyword, rest: &str, escape: char) -> Args {
    match keyword {
        Keyword::Run | Keyword::Cmd | Keyword::Entrypoint | Keyword::Shell => {
            json_or(rest, |r| Args::Shell(r.to_string()))
        }
        Keyword::Healthcheck => {
            let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let (head, tail) = rest.split_at(word_end);
            if head.eq_ignore_ascii_case("cmd") {
                json_or(tail.trim_start(), |r| Args::Shell(r.to_string()))
            } else {
                Args::Words(split_words(rest, escape))
            }
        }
        Keyword::Copy | Keyword::Add | Keyword::Volume => json_or(rest, |r| Args::Words(split_words(r, escape))),
        // BuildKit reads these as one string, spaces included.
        Keyword::Workdir | Keyword::User | Keyword::Stopsignal | Keyword::Maintainer => {
            Args::Words(if rest.is_empty() {
                Vec::new()
            } else {
                vec![rest.to_string()]
            })
        }
        _ => Args::Words(split_words(rest, escape)),
    }
}

fn json_or(rest: &str, fallback: impl FnOnce(&str) -> Args) -> Args {
    let trimmed = rest.trim();
    if trimmed.starts_with('[')
        && let Ok(items) = serde_json::from_str::<Vec<String>>(trimmed)
    {
        return Args::Json(items);
    }
    fallback(rest)
}

/// Byte spans of whitespace-separated words. Quotes group (and stay in the span); the escape
/// character protects the next character outside single quotes.
fn word_spans(s: &str, escape: char) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let (mut start, mut single, mut double) = (None, false, false);
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if !single && !double && c.is_whitespace() {
            if let Some(st) = start.take() {
                spans.push((st, i));
            }
            continue;
        }
        start.get_or_insert(i);
        if c == escape && !single {
            chars.next();
        } else if c == '\'' && !double {
            single = !single;
        } else if c == '"' && !single {
            double = !double;
        }
    }
    if let Some(st) = start {
        spans.push((st, s.len()));
    }
    spans
}

fn split_words(s: &str, escape: char) -> Vec<String> {
    word_spans(s, escape)
        .into_iter()
        .map(|(a, b)| s[a..b].to_string())
        .collect()
}

/// Leading `--name[=value]` words. Returns the flags and the remaining text, untouched.
fn take_flags(rest: &str, escape: char) -> (Vec<Flag>, &str) {
    let mut flags = Vec::new();
    let mut end = 0;
    for (a, b) in word_spans(rest, escape) {
        let word = &rest[a..b];
        let Some(body) = word.strip_prefix("--").filter(|b| !b.is_empty()) else {
            break;
        };
        flags.push(match body.split_once('=') {
            Some((name, value)) => Flag {
                name: name.to_string(),
                value: Some(value.to_string()),
            },
            None => Flag {
                name: body.to_string(),
                value: None,
            },
        });
        end = b;
    }
    (flags, rest[end..].trim_start())
}

/// `<<[-]["']WORD["']` words, in order, with empty bodies.
fn heredoc_openers(rest: &str, escape: char) -> Vec<Heredoc> {
    word_spans(rest, escape)
        .into_iter()
        .filter_map(|(a, b)| heredoc_opener(&rest[a..b]))
        .collect()
}

fn heredoc_opener(word: &str) -> Option<Heredoc> {
    let body = word.strip_prefix("<<")?;
    let (strip_tabs, body) = match body.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, body),
    };
    let (delimiter, expand) = match body.chars().next()? {
        q @ ('"' | '\'') => (body.strip_prefix(q)?.strip_suffix(q)?, false),
        _ => (body, true),
    };
    if delimiter.is_empty() || delimiter.contains(['<', '"', '\'']) {
        return None;
    }
    Some(Heredoc {
        delimiter: delimiter.to_string(),
        content: String::new(),
        expand,
        strip_tabs,
    })
}

/// Bodies follow the instruction's logical line, one per heredoc, each ending at a line equal to its
/// delimiter (after leading tabs for `<<-`). Bodies are verbatim: no continuations, no comments.
fn read_heredoc_bodies(lines: &[&str], pos: &mut usize, instruction: &mut Instruction) -> Result<(), ParseError> {
    for heredoc in &mut instruction.heredocs {
        let mut terminated = false;
        while *pos < lines.len() {
            let raw = lines[*pos];
            *pos += 1;
            let line = if heredoc.strip_tabs {
                raw.trim_start_matches('\t')
            } else {
                raw
            };
            if line == heredoc.delimiter {
                terminated = true;
                break;
            }
            heredoc.content.push_str(line);
            heredoc.content.push('\n');
        }
        if !terminated {
            return Err(ParseError::new(
                instruction.line,
                format!(
                    "unterminated heredoc <<{} opened on line {}",
                    heredoc.delimiter, instruction.line
                ),
            ));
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
        assert_eq!(i.flags, vec![flag("mount", "type=cache,target=\"/a b\"")]);
        assert_eq!(i.args, Args::Shell("ls".into()));

        // Instructions that take no flags keep `--x` as an argument.
        assert_eq!(one("ENV --x y").args, words(&["--x", "y"]));
    }

    #[test]
    fn heredocs() {
        let i = one("RUN <<EOF\necho hi\nEOF");
        assert_eq!(
            i.heredocs,
            vec![Heredoc {
                delimiter: "EOF".into(),
                content: "echo hi\n".into(),
                expand: true,
                strip_tabs: false
            }]
        );
        assert_eq!(i.args, Args::Shell("<<EOF".into()));

        let df = parse("RUN <<-EOT\n\t\tone\n\ttwo\n\tEOT\nRUN x").unwrap();
        assert_eq!(df.instructions.len(), 2);
        assert_eq!(df.instructions[0].heredocs[0].content, "one\ntwo\n");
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
        assert_eq!(parse(lf).unwrap(), parse(&crlf).unwrap());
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
        assert_eq!(one("ENV a=\"b c\" d='e f'").args, words(&["a=\"b c\"", "d='e f'"]));
        assert_eq!(one("FROM x AS y").args, words(&["x", "AS", "y"]));
        assert_eq!(one("WORKDIR /a b").args, words(&["/a b"]));
    }

    #[test]
    fn invalid_escape_directive_and_blank_lines() {
        assert!(parse("# escape=x\nFROM a").is_err());
        let df = parse("\n\n# c\n\nFROM a\n\n   \nRUN b\n").unwrap();
        assert_eq!(df.instructions.iter().map(|i| i.line).collect::<Vec<_>>(), vec![5, 8]);
    }
}

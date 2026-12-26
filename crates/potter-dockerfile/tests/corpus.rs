//! potter's Dockerfile parser against BuildKit's own parser tests (`tests/buildkit`, from v0.35.2): the same
//! files give the same syntax tree, printed as BuildKit's `Node.Dump` prints it, and the same files fail.

use std::path::{Path, PathBuf};

use potter_dockerfile::{Args, Heredoc, Instruction, Keyword, parse};

fn corpus(dir: &str) -> Vec<(String, PathBuf)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/buildkit").join(dir);
    let mut out: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap())
        .map(|e| (e.file_name().into_string().unwrap(), e.path()))
        .collect();
    out.sort();
    out
}

/// Go's `strconv.Quote`, for the characters the corpus holds.
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{b}' => out.push_str("\\v"),
            '\u{c}' => out.push_str("\\f"),
            c if c.is_ascii_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// BuildKit's `Node.Dump` of one instruction.
fn dump(ins: &Instruction) -> String {
    let word = ins.original.split_whitespace().next().unwrap();
    let mut out = word.to_lowercase();
    if !ins.flags.is_empty() {
        let flags = ins.flags.iter().map(|f| match &f.value {
            Some(v) => quote(&format!("--{}={v}", f.name)),
            None => quote(&format!("--{}", f.name)),
        });
        out.push_str(&format!(" [{}]", flags.collect::<Vec<_>>().join(" ")));
    }
    let mut words: Vec<String> = match &ins.args {
        Args::Shell(s) if s.is_empty() => Vec::new(),
        Args::Shell(s) => vec![quote(s)],
        Args::Json(w) | Args::Words(w) => w.iter().map(|w| quote(w)).collect(),
        Args::Pairs { pairs, spaced } => pairs
            .iter()
            .flat_map(|(k, v)| [quote(k), quote(v), quote(if *spaced { "" } else { "=" })])
            .collect(),
        Args::Trigger(held) => held.iter().map(|i| format!("({})", dump(i))).collect(),
    };
    // Only `HEALTHCHECK CMD` has a command; its other forms are words.
    if ins.keyword == Keyword::Healthcheck && !matches!(ins.args, Args::Words(_)) {
        words.insert(0, quote("CMD"));
    }
    for w in words {
        out.push(' ');
        out.push_str(&w);
    }
    out
}

#[test]
fn the_same_syntax_trees() {
    let cases = corpus("testfiles");
    assert_eq!(cases.len(), 34);
    for (name, dir) in cases {
        let text = std::fs::read_to_string(dir.join("Dockerfile")).unwrap();
        let want = std::fs::read_to_string(dir.join("result")).unwrap();
        let df = parse(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        let got: String = df.instructions.iter().map(|i| format!("({})\n", dump(i))).collect();
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn the_same_failures() {
    let cases = corpus("testfiles-negative");
    assert_eq!(cases.len(), 4);
    for (name, dir) in cases {
        let text = std::fs::read_to_string(dir.join("Dockerfile")).unwrap();
        assert!(parse(&text).is_err(), "{name}");
    }
}

#[test]
fn the_same_line_numbers() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/buildkit/testfile-line/Dockerfile");
    let df = parse(&std::fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!(df.instructions.iter().map(|i| i.line).collect::<Vec<_>>(), [5, 11, 17]);
}

/// `TestParseExtractsHeredoc`: the lines after `FROM`, and the heredoc each opens as
/// (delimiter, body, expand, `<<-`, file descriptor).
#[test]
fn the_same_heredocs() {
    type Doc = (&'static str, &'static str, bool, bool, u64);
    let cases: &[(&str, &[Doc])] = &[
        ("USER <<INVALID", &[]),
        ("RUN <<EMPTY\nEMPTY", &[("EMPTY", "", true, false, 0)]),
        ("RUN 3<<EMPTY2\nEMPTY2", &[("EMPTY2", "", true, false, 3)]),
        ("RUN \"<<NOHEREDOC\"", &[]),
        (
            "RUN <<INDENT\n\tfoo\n\tbar\nINDENT",
            &[("INDENT", "\tfoo\n\tbar\n", true, false, 0)],
        ),
        (
            "RUN <<-UNINDENT\n\tbaz\n\tquux\nUNINDENT",
            &[("UNINDENT", "\tbaz\n\tquux\n", true, true, 0)],
        ),
        (
            "RUN <<-UNINDENT2\n\tbaz\n\tquux\n\tUNINDENT2",
            &[("UNINDENT2", "\tbaz\n\tquux\n", true, true, 0)],
        ),
        (
            "RUN <<-'NOEXPAND'\n\tdon't expand $NAME\nNOEXPAND",
            &[("NOEXPAND", "\tdon't expand $NAME\n", false, true, 0)],
        ),
        (
            "RUN <<COMMENT\n# internal comment\necho foo bar # trailing comment\nCOMMENT",
            &[(
                "COMMENT",
                "# internal comment\necho foo bar # trailing comment\n",
                true,
                false,
                0,
            )],
        ),
        (
            "RUN --mount=type=cache,target=/foo <<MOUNT\necho hello\nMOUNT",
            &[("MOUNT", "echo hello\n", true, false, 0)],
        ),
        (
            "COPY <<FILE1 <<FILE2 /dest\ncontent 1\nFILE1\ncontent 2\nFILE2",
            &[
                ("FILE1", "content 1\n", true, false, 0),
                ("FILE2", "content 2\n", true, false, 0),
            ],
        ),
        (
            "COPY <<EOF /quotes\n\"foo\"\n'bar'\nEOF",
            &[("EOF", "\"foo\"\n'bar'\n", true, false, 0)],
        ),
        (
            "COPY <<X <<Y /dest\nY\nX\nX\nY",
            &[("X", "Y\n", true, false, 0), ("Y", "X\n", true, false, 0)],
        ),
        (
            "RUN <<COMPLEX python3\nprint('hello world')\nCOMPLEX",
            &[("COMPLEX", "print('hello world')\n", true, false, 0)],
        ),
        (
            "COPY <<file.txt /dest\nhello world\nfile.txt",
            &[("file.txt", "hello world\n", true, false, 0)],
        ),
        ("RUN <<eo'f'\necho foo\neof", &[("eof", "echo foo\n", false, false, 0)]),
        (
            "RUN <<eo\\'f\necho foo\neo'f",
            &[("eo'f", "echo foo\n", true, false, 0)],
        ),
        (
            "RUN <<'e'o\\'f\necho foo\neo'f",
            &[("eo'f", "echo foo\n", false, false, 0)],
        ),
        (
            "RUN <<'one two'\necho bar\none two",
            &[("one two", "echo bar\n", false, false, 0)],
        ),
        ("RUN <<$EOF\n$EOF", &[("$EOF", "", true, false, 0)]),
        ("RUN <<  EOF\nEOF", &[("EOF", "", true, false, 0)]),
        ("RUN <<  EOF  > foo\nEOF", &[("EOF", "", true, false, 0)]),
        // TestParseJSONHeredoc, TestHeredocsFromLine and TestParseHeredocHelpers.
        ("RUN [\"<<EOF\"]", &[]),
        ("RUN <<- EOF", &[]),
        ("RUN << -EOF\n-EOF", &[("-EOF", "", true, false, 0)]),
        ("RUN '<<EOF'", &[]),
        ("RUN <<EO\"F\"\nEOF", &[("EOF", "", false, false, 0)]),
        ("RUN <<", &[]),
        ("RUN <<-", &[]),
        ("RUN <<<EOF", &[]),
        ("ONBUILD RUN <<EOF\nx\nEOF", &[("EOF", "x\n", true, false, 0)]),
        // An open quote: BuildKit's lexer gives up on the line, so nothing here is a heredoc.
        ("RUN it's <<EOF", &[]),
    ];
    for (text, want) in cases {
        let df = parse(&format!("FROM alpine:3.6\n\n{text}\nCMD x")).unwrap_or_else(|e| panic!("{text}: {e}"));
        let [_, ins, _] = df.instructions.as_slice() else {
            panic!("{text}: {:?}", df.instructions)
        };
        let want: Vec<Heredoc> = want
            .iter()
            .map(|&(delimiter, content, expand, strip_tabs, file_descriptor)| Heredoc {
                delimiter: delimiter.into(),
                file_descriptor,
                content: content.into(),
                expand,
                strip_tabs,
            })
            .collect();
        assert_eq!(ins.heredocs, want, "{text}");
    }
}

/// `TestJSONArraysOfStrings`.
#[test]
fn the_same_json_arrays() {
    let valid: &[(&str, &[&str])] = &[
        ("[]", &[]),
        (r#"[""]"#, &[""]),
        (r#"["a","b"]"#, &["a", "b"]),
        (r#"[ "a", "b" ]"#, &["a", "b"]),
        ("\t[\t\"a\",\t\"b\"\t]\t", &["a", "b"]),
        (
            r#"["abc 123", "♥", "☃", "\" \\ \/ \b \f \n \r \t \u0000"]"#,
            &["abc 123", "♥", "☃", "\" \\ / \u{8} \u{c} \n \r \t \0"],
        ),
    ];
    for (json, want) in valid {
        let df = parse(&format!("CMD {json}")).unwrap();
        let want = want.iter().map(|s| s.to_string()).collect();
        assert_eq!(df.instructions[0].args, Args::Json(want), "{json}");
    }
    for item in [
        "42",
        "123.456",
        "{}",
        r#"{"c": "d"}"#,
        r#"["c"]"#,
        "true",
        "false",
        "null",
    ] {
        for keyword in ["CMD", "RUN", "COPY", "VOLUME", "HEALTHCHECK CMD", "ONBUILD RUN"] {
            let e = parse(&format!("FROM x\n{keyword} [\"a\",{item},\"b\"]")).unwrap_err();
            assert_eq!(e.line, 2);
            assert!(e.message.contains("strings only"), "{e}");
        }
    }
}

/// `TestParseReturnsScannerErrors`.
#[test]
fn the_same_line_limit() {
    let line = |n: usize| format!("FROM image\nLABEL test={}\n", "a".repeat(n - "LABEL test=".len()));
    assert!(parse(&line(65535)).is_ok());
    let e = parse(&line(65536)).unwrap_err();
    assert_eq!(
        e.to_string(),
        "Dockerfile:2: dockerfile line greater than max allowed size of 65535"
    );
}

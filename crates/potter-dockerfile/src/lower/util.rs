//! Flags, paths and small parsers shared by the lowering modules.

use crate::error::LowerError;
use crate::syntax::Instruction;

/// An instruction's `--name[=value]` flags. Each
/// accessor consumes the flags it reads; `finish` refuses what is left, as `BFlags.Parse` does.
pub(super) struct Flags {
    line: usize,
    items: Vec<(String, Option<String>)>,
}

impl Flags {
    pub(super) fn new(ins: &Instruction) -> Self {
        Flags {
            line: ins.line,
            items: ins.flags.iter().map(|f| (f.name.clone(), f.value.clone())).collect(),
        }
    }

    fn take(&mut self, name: &str) -> Vec<Option<String>> {
        let mut taken = Vec::new();
        self.items.retain(|(n, v)| {
            if n == name {
                taken.push(v.clone());
                false
            } else {
                true
            }
        });
        taken
    }

    /// The one value of a flag that is given at most once.
    fn once(&mut self, name: &str) -> Result<Option<Option<String>>, LowerError> {
        let mut taken = self.take(name);
        if taken.len() > 1 {
            return Err(LowerError::at(self.line, format!("duplicate flag specified: --{name}")));
        }
        Ok(taken.pop())
    }

    fn missing(&self, name: &str) -> LowerError {
        LowerError::at(self.line, format!("missing a value on flag: --{name}"))
    }

    /// A string flag.
    pub(super) fn string(&mut self, name: &str) -> Result<Option<String>, LowerError> {
        match self.once(name)? {
            Some(None) => Err(self.missing(name)),
            given => Ok(given.flatten()),
        }
    }

    /// A repeatable string flag, in order.
    pub(super) fn strings(&mut self, name: &str) -> Result<Vec<String>, LowerError> {
        let taken = self.take(name).into_iter();
        taken.map(|v| v.ok_or_else(|| self.missing(name))).collect()
    }

    /// A boolean flag: `--name`, `--name=true` or `--name=false`.
    pub(super) fn bool(&mut self, name: &str) -> Result<bool, LowerError> {
        match self.once(name)? {
            None => Ok(false),
            Some(None) => Ok(true),
            Some(Some(v)) => match v.to_ascii_lowercase().as_str() {
                "true" => Ok(true),
                "false" => Ok(false),
                "" => Err(self.missing(name)),
                _ => Err(LowerError::at(
                    self.line,
                    format!("expecting boolean value for flag --{name}, not: {v}"),
                )),
            },
        }
    }

    /// Whether a flag was given (it stays unconsumed).
    pub(super) fn has(&self, name: &str) -> bool {
        self.items.iter().any(|(n, _)| n == name)
    }

    pub(super) fn finish(self) -> Result<(), LowerError> {
        match self.items.first() {
            Some((name, _)) => Err(LowerError::at(self.line, format!("unknown flag: {name}"))),
            None => Ok(()),
        }
    }
}

/// The comma-separated fields of a `--mount` value: lowercased keys, raw values (`None` for a bare key).
pub(crate) fn mount_fields(value: &str) -> Vec<(String, Option<String>)> {
    value
        .split(',')
        .filter(|f| !f.is_empty())
        .map(|f| match f.split_once('=') {
            Some((k, v)) => (k.to_ascii_lowercase(), Some(v.to_string())),
            None => (f.to_ascii_lowercase(), None),
        })
        .collect()
}

/// Go's `strconv.ParseBool`.
pub(super) fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// `os/arch[/variant]`, lowercased, with containerd's architecture aliases and default variants folded.
pub(super) fn normalize_platform(p: &str) -> String {
    let lower = p.to_ascii_lowercase();
    let mut parts = lower.split('/');
    let os = parts.next().unwrap_or("");
    let arch = match parts.next().unwrap_or("") {
        "x86_64" | "x86-64" => "amd64",
        "aarch64" => "arm64",
        a => a,
    };
    let variant = match (arch, parts.next().unwrap_or("")) {
        ("arm64", "v8") | ("amd64", "v1") => "",
        (_, v) => v,
    };
    if variant.is_empty() {
        format!("{os}/{arch}")
    } else {
        format!("{os}/{arch}/{variant}")
    }
}

/// Go's `path.Clean`.
pub(super) fn clean(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    let joined = out.join("/");
    if rooted {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `p` if absolute, else `p` under `dir` (`/` when empty); cleaned.
pub(super) fn join_abs(dir: &str, p: &str) -> String {
    if p.starts_with('/') {
        clean(p)
    } else {
        clean(&format!("/{dir}/{p}"))
    }
}

/// BuildKit's `pathRelativeToWorkingDir`: a `COPY` destination, joined to the working directory and
/// cleaned, keeping a trailing `/` (`.` counts as `./`).
pub(super) fn dest_path(workdir: &str, p: &str) -> String {
    let p = if p.is_empty() || p == "." { "./" } else { p };
    let mut out = join_abs(workdir, p);
    if p.ends_with('/') && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// A source path in the build context, relative to its root (`.` for the root itself).
pub(super) fn context_path(src: &str) -> String {
    let cleaned = clean(&format!("/{src}"));
    match cleaned.trim_start_matches('/') {
        "" => ".".into(),
        rel => rel.to_string(),
    }
}

/// `[A-Za-z_][A-Za-z0-9_]*`, the plan's environment key rule.
pub(super) fn is_env_key(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Single-quote a word for `sh`.
pub(super) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Go's `time.ParseDuration`, in nanoseconds (non-negative durations only).
pub(super) fn parse_duration(s: &str) -> Option<u64> {
    if s == "0" {
        return Some(0);
    }
    let mut rest = s.strip_prefix('+').unwrap_or(s);
    if rest.is_empty() {
        return None;
    }
    let mut total: f64 = 0.0;
    while !rest.is_empty() {
        let num_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let (num, tail) = rest.split_at(num_len);
        if num.is_empty() || num == "." || num.matches('.').count() > 1 {
            return None;
        }
        let value: f64 = num.parse().ok()?;
        let unit_len = tail
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(unit_len);
        let scale = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        total += value * scale;
        rest = tail;
    }
    if total > u64::MAX as f64 {
        return None;
    }
    Some(total.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_path_clean() {
        assert_eq!(clean("/a/./b/../c/"), "/a/c");
        assert_eq!(clean("/../x"), "/x");
        assert_eq!(clean("a/../../b"), "../b");
        assert_eq!(clean(""), ".");
        assert_eq!(clean("/"), "/");
    }

    #[test]
    fn copy_destinations() {
        assert_eq!(dest_path("/go/src", "."), "/go/src/");
        assert_eq!(dest_path("", "."), "/");
        assert_eq!(dest_path("/w", "bin"), "/w/bin");
        assert_eq!(dest_path("/w", "bin/"), "/w/bin/");
        assert_eq!(dest_path("/w", "/abs//x/"), "/abs/x/");
        assert_eq!(context_path("./src/"), "src");
        assert_eq!(context_path("."), ".");
        assert_eq!(context_path("../x"), "x");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30s"), Some(30_000_000_000));
        assert_eq!(parse_duration("1m30s"), Some(90_000_000_000));
        assert_eq!(parse_duration("500ms"), Some(500_000_000));
        assert_eq!(parse_duration("1.5h"), Some(5_400_000_000_000));
        assert_eq!(parse_duration("0"), Some(0));
        assert_eq!(parse_duration("10"), None);
        assert_eq!(parse_duration("-1s"), None);
        assert_eq!(parse_duration("s"), None);
    }

    #[test]
    fn platforms() {
        assert_eq!(normalize_platform("linux/arm64/v8"), "linux/arm64");
        assert_eq!(normalize_platform("Linux/x86_64"), "linux/amd64");
        assert_eq!(normalize_platform("linux/arm/v7"), "linux/arm/v7");
    }
}

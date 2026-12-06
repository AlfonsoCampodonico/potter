//! `COPY` and `ADD` (BuildKit `dispatchCopy`), and `.dockerignore`.

use potter_plan::{CopySource, GeneratedFile, IgnoreRules, InputsLayout, Step};

use super::util::{self, Flags};
use super::{Lowerer, Source, StageCx, step_name};
use crate::error::LowerError;
use crate::expand;
use crate::syntax::{Args, Heredoc, Instruction, Keyword};

/// Local `ADD` sources Docker would unpack; P5a refuses them by name (lower case: names are compared
/// lower-cased, so `.tar.z` stands for `.tar.Z`).
const ARCHIVE_SUFFIXES: [&str; 11] = [
    ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz", ".tbz2", ".tar.xz", ".txz", ".tar.zst", ".tzst", ".tar.z",
];

/// The `.dockerignore` patterns, read as `ignorefile.ReadAll` does: `#` lines and blank lines dropped, each
/// pattern trimmed and cleaned, one leading `/` removed, `!` kept.
pub(super) fn dockerignore_patterns(text: Option<&str>) -> Vec<String> {
    let Some(text) = text else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| ignore_pattern(l.trim()))
        .collect()
}

fn ignore_pattern(pattern: &str) -> Option<String> {
    if pattern.is_empty() {
        return None;
    }
    let (invert, p) = match pattern.strip_prefix('!') {
        Some(rest) => (true, rest.trim()),
        None => (false, pattern),
    };
    let mut p = if p.is_empty() { String::new() } else { util::clean(p) };
    if p.len() > 1 && p.starts_with('/') {
        p.remove(0);
    }
    // `/` and patterns above the context stay as they are in Docker, where no path in the
    // context (always relative, never with `..`) can match them: they are dropped here.
    if p == "/" || p == ".." || p.starts_with("../") {
        return None;
    }
    Some(if invert { format!("!{p}") } else { p })
}

/// Sources a plan never fetches (P10).
fn is_remote(src: &str) -> bool {
    let lower = src.to_ascii_lowercase();
    ["http://", "https://", "git://", "ssh://"]
        .iter()
        .any(|p| lower.starts_with(p))
        || src.starts_with("git@")
}

/// `<<NAME`, `<<-NAME`, `<<"NAME"` → `NAME`.
fn heredoc_name(word: &str) -> Option<&str> {
    let body = word.strip_prefix("<<")?;
    let body = body.strip_prefix('-').unwrap_or(body);
    let body = match body.chars().next()? {
        q @ ('"' | '\'') => body.strip_prefix(q)?.strip_suffix(q)?,
        _ => body,
    };
    (!body.is_empty()).then_some(body)
}

impl Lowerer<'_> {
    pub(super) fn copy(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        let add = ins.keyword == Keyword::Add;
        let what = if add { "ADD" } else { "COPY" };
        let line = ins.line;
        let mut flags = Flags::new(ins, self.escape);
        let chown = flags.string("chown")?;
        let chmod = flags.string("chmod")?;
        flags.bool("link")?; // Every potter layer is already independent of the ones below.
        let excludes = flags.strings("exclude")?;
        // `--from=` with no value is no `--from` (BuildKit tests `c.From != ""`).
        let from = if add {
            None
        } else {
            flags.string("from")?.filter(|f| !f.is_empty())
        };
        if !add && flags.bool("parents")? {
            return Err(LowerError::at(line, "COPY --parents is not supported (labs syntax)"));
        }
        if add {
            for (flag, why) in [
                (
                    "checksum",
                    "ADD --checksum is for remote sources, which potter does not fetch",
                ),
                (
                    "keep-git-dir",
                    "ADD --keep-git-dir is for git sources, which potter does not fetch",
                ),
                ("unpack", "ADD --unpack is not supported"),
            ] {
                if flags.has(flag) {
                    return Err(LowerError::at(line, why));
                }
            }
        }
        flags.finish()?;

        let words = match &ins.args {
            Args::Json(w) | Args::Words(w) => w,
            Args::Shell(_) => return Err(LowerError::at(line, format!("internal error: {what} arguments"))),
        };
        if words.len() < 2 {
            return Err(LowerError::at(
                line,
                format!(
                    "{what} requires at least two arguments, but only one was provided. Destination could not be determined"
                ),
            ));
        }
        let (dest_word, sources) = words
            .split_last()
            .ok_or_else(|| LowerError::at(line, "no destination"))?;
        let heredoc_words = matches!(ins.args, Args::Words(_));
        if heredoc_words && heredoc_name(dest_word).is_some() {
            return Err(LowerError::at(
                line,
                format!("{what} cannot accept a heredoc as a destination"),
            ));
        }

        let state = &sx.state;
        let owner = match chown {
            Some(c) => self.expand(ins, &c, state)?,
            None => String::new(),
        };
        let owner = if owner.is_empty() { "0:0".to_string() } else { owner };
        let mode = match chmod {
            Some(c) => parse_chmod(&self.expand(ins, &c, state)?).map_err(|m| LowerError::at(line, m))?,
            None => None,
        };
        let dest = util::dest_path(&state.workdir, &self.expand(ins, dest_word, state)?);

        let mut paths = Vec::new();
        let mut inline: Vec<&Heredoc> = Vec::new();
        for word in sources {
            if heredoc_words && let Some(name) = heredoc_name(word) {
                match ins.heredocs.iter().find(|h| h.delimiter == name) {
                    Some(h) => inline.push(h),
                    None => return Err(LowerError::at(line, format!("heredoc <<{name} has no body"))),
                }
                continue;
            }
            let src = self.expand(ins, word, state)?;
            if is_remote(&src) {
                return Err(LowerError::at(
                    line,
                    format!(
                        "{what} {src}: remote sources are not supported; a build never fetches URLs or repositories"
                    ),
                ));
            }
            if add && from.is_none() {
                let lower = src.to_ascii_lowercase();
                if ARCHIVE_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
                    return Err(LowerError::at(
                        line,
                        format!("ADD {src}: extracting a local archive needs P5b; use COPY to copy it as a file"),
                    ));
                }
                // Docker decides by content; lowering sees names only.
                self.warnings.push(format!(
                    "Dockerfile:{line}: ADD {src}: archive extraction is not implemented (P5b); an archive under \
                     another name is copied as-is"
                ));
            }
            paths.push(src);
        }
        let several = sources.len() > 1;

        let mut steps = Vec::new();
        if let Some(from) = &from {
            if !inline.is_empty() {
                return Err(LowerError::at(line, "COPY --from cannot copy a heredoc"));
            }
            if !excludes.is_empty() {
                return Err(LowerError::at(line, "COPY --from with --exclude is not supported"));
            }
            let from = match self.source(sx, ins, from, true)? {
                Source::Stage(j) => CopySource::Stage(self.table.stages[j].key.clone()),
                Source::Image(reference) => {
                    let digest = self.base_config(line, &reference)?.digest.clone();
                    CopySource::Image {
                        reference,
                        digest: Some(digest),
                    }
                }
            };
            steps.push(Step::CopyFrom {
                name: step_name(ins, None),
                from,
                paths: paths.iter().map(|p| util::clean(&format!("/{p}"))).collect(),
                dest: dest.clone(),
                owner: owner.clone(),
                mode,
            });
        } else if !paths.is_empty() {
            let mut exclude = self.dockerignore.clone();
            exclude.extend(excludes.iter().filter_map(|e| ignore_pattern(e.trim())));
            steps.push(Step::Inputs {
                name: step_name(ins, None),
                include: paths.iter().map(|p| util::context_path(p)).collect(),
                exclude,
                dest: dest.clone(),
                owner: owner.clone(),
                layout: InputsLayout::Docker,
                ignore: IgnoreRules::Docker,
                mode,
            });
        }

        if !inline.is_empty() {
            let into_dir = dest.ends_with('/') || several;
            let mut files = Vec::new();
            for h in inline {
                let content = if h.expand {
                    expand::expand_heredoc(&h.content, &sx.state.expand_vars()).map_err(|m| LowerError::at(line, m))?
                } else {
                    h.content.clone()
                };
                let path = if into_dir {
                    util::join_abs(&dest, &h.delimiter)
                } else {
                    util::clean(&dest)
                };
                files.push(GeneratedFile {
                    path,
                    content,
                    mode: mode.unwrap_or(0o644),
                    // Onto a directory below, the file goes inside it (as COPY puts a file).
                    name_in_dir: (!into_dir).then(|| h.delimiter.clone()),
                });
            }
            let suffix = (!steps.is_empty()).then_some("heredoc");
            steps.push(Step::Write {
                name: step_name(ins, suffix),
                dirs: Vec::new(),
                files,
                owner,
            });
        }
        sx.steps.extend(steps);
        Ok(())
    }
}

/// `--chmod`: an octal mode up to `07777`. Symbolic modes (`u+x`) are refused.
fn parse_chmod(value: &str) -> Result<Option<u32>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "--chmod={value}: potter supports octal modes only (symbolic modes are not supported)"
        ));
    }
    match u32::from_str_radix(value, 8) {
        Ok(m) if m <= 0o7777 => Ok(Some(m)),
        _ => Err(format!(
            "invalid chmod parameter: '{value}'. it should be octal string and between 0 and 07777"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dockerignore_like_ignorefile() {
        assert_eq!(
            dockerignore_patterns(Some("# c\n  node_modules/  \n\n !keep\n/a/../b\n /\n**/*.log\n")),
            vec!["node_modules", "!keep", "b", "**/*.log"]
        );
        // Patterns no context path can match, as Docker keeps them: dropped.
        assert_eq!(
            dockerignore_patterns(Some("/\n../x\n!../y\n..\n/../z\na/../../w\nkeep\n")),
            vec!["z", "keep"]
        );
        assert!(dockerignore_patterns(None).is_empty());
    }

    #[test]
    fn chmod_values() {
        assert_eq!(parse_chmod("755"), Ok(Some(0o755)));
        assert_eq!(parse_chmod("0644"), Ok(Some(0o644)));
        assert!(parse_chmod("u+x").is_err());
        assert!(parse_chmod("8").is_err());
        assert!(parse_chmod("17777").is_err());
    }

    #[test]
    fn remote_sources() {
        assert!(is_remote("https://example.com/x"));
        assert!(is_remote("git@github.com:a/b"));
        assert!(!is_remote("src/http.rs"));
    }
}

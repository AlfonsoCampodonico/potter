//! `RUN`: the command (shell, exec and heredoc forms), `--mount` and `--network`.

use std::collections::BTreeMap;

use potter_plan::{Bind, BindSource, CacheMount, Command, SecretRef, Sharing, Step};

use super::util::{self, Flags};
use super::{Lowerer, Source, StageCx, State, is_proxy_arg, step_name};
use crate::error::LowerError;
use crate::syntax::{Args, Instruction};

/// The first heredoc delimiter tried for a shebang script; `_1`, `_2`, … follow when the body contains it.
const HEREDOC_DELIMITER: &str = "POTTER_HEREDOC";

/// The mounts of one `RUN`, by kind.
#[derive(Default)]
struct Mounts {
    cache: Vec<CacheMount>,
    secrets: Vec<SecretRef>,
    binds: Vec<Bind>,
}

/// One `--mount` value after expansion (BuildKit `parseMount`).
#[derive(Default)]
struct MountSpec {
    ty: String,
    from: Option<String>,
    source: Option<String>,
    target: Option<String>,
    /// `None`: not given (bind and secret mounts are read-only then).
    readonly: Option<bool>,
    id: Option<String>,
    sharing: Option<String>,
    required: bool,
    env: Option<String>,
    file_info: bool,
}

impl Lowerer<'_> {
    pub(super) fn run(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        let mut flags = Flags::new(ins, self.escape);
        let mount_values = flags.strings("mount")?;
        let network = match flags.string("network")?.as_deref() {
            None | Some("default") => true,
            Some("none") => false,
            Some("host") => {
                return Err(LowerError::at(ins.line, "RUN --network=host is not supported"));
            }
            Some(other) => {
                return Err(LowerError::at(ins.line, format!("unsupported network mode {other:?}")));
            }
        };
        if flags.has("security") {
            return Err(LowerError::at(ins.line, "RUN --security is not supported"));
        }
        if flags.has("device") {
            return Err(LowerError::at(ins.line, "RUN --device is not supported"));
        }
        flags.finish()?;

        let command = self.run_command(&sx.state, ins)?;
        let mut mounts = Mounts::default();
        for value in &mount_values {
            self.mount(sx, ins, value, &mut mounts)?;
        }

        let mut env: BTreeMap<String, String> = sx.state.vars.iter().cloned().collect();
        for (k, v) in &self.opts.build_args {
            if is_proxy_arg(k) && !env.contains_key(k) {
                env.insert(k.clone(), v.clone());
            }
        }
        sx.steps.push(Step::Run {
            name: step_name(ins, None),
            command,
            env,
            workdir: sx.state.run_workdir(),
            user: if sx.state.user.is_empty() {
                "0".into()
            } else {
                sx.state.user.clone()
            },
            network,
            cache_mounts: mounts.cache,
            secrets: mounts.secrets,
            binds: mounts.binds,
            timeout_secs: None,
        });
        Ok(())
    }

    /// The command, as BuildKit's `dispatchRun` builds it. A lone heredoc (`RUN <<EOF`) is the script; with a
    /// shebang it runs under that interpreter, fed on stdin (BuildKit mounts it as a file instead). Any other
    /// heredoc form goes to the shell as written, which reads the bodies itself.
    fn run_command(&self, state: &State, ins: &Instruction) -> Result<Command, LowerError> {
        match &ins.args {
            Args::Json(argv) => {
                if !ins.heredocs.is_empty() {
                    return Err(LowerError::at(ins.line, "a heredoc needs the shell form of RUN"));
                }
                if argv.first().is_none_or(|a| a.trim().is_empty()) {
                    return Err(LowerError::at(ins.line, "RUN requires a command"));
                }
                Ok(Command::Argv(argv.clone()))
            }
            Args::Shell(text) => {
                let text = text.trim();
                if ins.heredocs.is_empty() {
                    if text.is_empty() {
                        return Err(LowerError::at(ins.line, "RUN requires a command"));
                    }
                    return Ok(state.shell_command(text));
                }
                let lone = ins.heredocs.len() == 1
                    && text.split_whitespace().count() == 1
                    && text.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with("<<");
                if lone {
                    let data = &ins.heredocs[0].content;
                    if let Some(script) = shebang_script(data) {
                        return Ok(state.shell_command(&script));
                    }
                    return Ok(state.shell_command(data));
                }
                let mut script = text.to_string();
                for h in &ins.heredocs {
                    script.push('\n');
                    script.push_str(&h.content);
                    script.push_str(&h.delimiter);
                }
                Ok(state.shell_command(&script))
            }
            Args::Words(_) => Err(LowerError::at(ins.line, "internal error: RUN arguments")),
        }
    }

    fn mount(&mut self, sx: &StageCx, ins: &Instruction, value: &str, out: &mut Mounts) -> Result<(), LowerError> {
        let m = self.parse_mount(sx, ins, value)?;
        let line = ins.line;
        match m.ty.as_str() {
            "ssh" => Err(LowerError::at(
                line,
                "RUN --mount=type=ssh is not supported: a build cannot reach an SSH agent",
            )),
            "tmpfs" => Err(LowerError::at(line, "RUN --mount=type=tmpfs is not supported")),
            "cache" => {
                if m.from.is_some() || m.source.is_some() {
                    return Err(LowerError::at(
                        line,
                        "cache mounts with from or source are not supported",
                    ));
                }
                if m.file_info {
                    return Err(LowerError::at(
                        line,
                        "cache mounts with uid, gid or mode are not supported",
                    ));
                }
                if m.readonly == Some(true) {
                    return Err(LowerError::at(line, "read-only cache mounts are not supported"));
                }
                let raw_target = m.target.as_deref().unwrap_or("");
                let target = mount_target(&sx.state, raw_target).map_err(|e| LowerError::at(line, e))?;
                // BuildKit's default id is the target as written, cleaned.
                let id = cache_id(m.id.as_deref().unwrap_or(&util::clean(raw_target)));
                if id.is_empty() {
                    return Err(LowerError::at(
                        line,
                        format!("cannot derive a cache id from {raw_target:?}"),
                    ));
                }
                if m.sharing.as_deref() == Some("shared") {
                    self.warnings.push(format!(
                        "Dockerfile:{line}: cache mount {target}: sharing=shared is treated as exclusive (one build \
                         step uses a cache at a time)"
                    ));
                }
                out.cache.push(CacheMount {
                    id,
                    target,
                    sharing: Sharing::Exclusive,
                });
                Ok(())
            }
            "secret" => {
                if m.from.is_some() {
                    return Err(LowerError::at(line, "secret mount should not have a from"));
                }
                if m.sharing.is_some() {
                    return Err(LowerError::at(line, "secret mount should not define sharing"));
                }
                if m.env.is_some() {
                    return Err(LowerError::at(line, "secret mounts with env are not supported"));
                }
                if m.file_info {
                    return Err(LowerError::at(
                        line,
                        "secret mounts with uid, gid or mode are not supported",
                    ));
                }
                if m.source.is_some() && m.id.is_some() {
                    return Err(LowerError::at(line, "both source and id can't be set"));
                }
                let target_raw = m.target.as_deref().filter(|t| !t.is_empty());
                let id = match (m.source.or(m.id).filter(|s| !s.is_empty()), target_raw) {
                    (Some(id), _) => id,
                    (None, Some(t)) => basename(t),
                    (None, None) => {
                        return Err(LowerError::at(
                            line,
                            "invalid secret mount. one of source, target required",
                        ));
                    }
                };
                if !potter_plan::is_secret_id(&id) {
                    return Err(LowerError::at(
                        line,
                        format!("secret id {id:?} must match [A-Za-z0-9._-]{{1,64}}"),
                    ));
                }
                let target = match target_raw {
                    Some(t) => mount_target(&sx.state, t).map_err(|e| LowerError::at(line, e))?,
                    None => format!("/run/secrets/{}", basename(&id)),
                };
                if m.required {
                    self.required_secrets.insert(id.clone());
                } else {
                    self.optional_secrets.insert(id.clone());
                }
                out.secrets.push(SecretRef { id, target });
                Ok(())
            }
            "bind" => {
                if m.readonly == Some(false) {
                    return Err(LowerError::at(line, "read-write bind mounts are not supported"));
                }
                if m.file_info {
                    return Err(LowerError::at(
                        line,
                        "uid, gid and mode are not allowed for bind mounts",
                    ));
                }
                if m.sharing.is_some() {
                    return Err(LowerError::at(line, "invalid cache sharing set for bind mount"));
                }
                let target =
                    mount_target(&sx.state, m.target.as_deref().unwrap_or("")).map_err(|e| LowerError::at(line, e))?;
                let source = m.source.as_deref().unwrap_or("");
                let bind = match m.from.as_deref().filter(|f| !f.is_empty()) {
                    None => Bind {
                        from: BindSource::Context,
                        source: util::context_path(source),
                        target,
                        exclude: self.dockerignore.clone(),
                    },
                    Some(from) => {
                        let from = match self.source(sx, ins, from, false)? {
                            Source::Stage(j) => BindSource::Stage(self.table.stages[j].key.clone()),
                            Source::Image(reference) => {
                                let digest = self.base_config(line, &reference)?.digest.clone();
                                BindSource::Image {
                                    reference,
                                    digest: Some(digest),
                                }
                            }
                        };
                        Bind {
                            from,
                            source: util::clean(&format!("/{source}")),
                            target,
                            exclude: Vec::new(),
                        }
                    }
                };
                out.binds.push(bind);
                Ok(())
            }
            other => Err(LowerError::at(line, format!("unsupported mount type {other:?}"))),
        }
    }

    fn parse_mount(&self, sx: &StageCx, ins: &Instruction, value: &str) -> Result<MountSpec, LowerError> {
        let line = ins.line;
        let mut m = MountSpec {
            ty: "bind".into(),
            ..MountSpec::default()
        };
        for (key, raw) in util::mount_fields(value) {
            let Some(raw) = raw else {
                match key.as_str() {
                    "readonly" | "ro" => m.readonly = Some(true),
                    "readwrite" | "rw" => m.readonly = Some(false),
                    "required" if matches!(m.ty.as_str(), "secret" | "ssh") => m.required = true,
                    "required" => {
                        return Err(LowerError::at(
                            line,
                            format!("unexpected key 'required' for mount type '{}'", m.ty),
                        ));
                    }
                    _ => {
                        return Err(LowerError::at(
                            line,
                            format!("invalid field '{key}' must be a key=value pair"),
                        ));
                    }
                }
                continue;
            };
            let v = self.expand(ins, &raw, &sx.state)?;
            let bool_value = |v: &str| {
                util::parse_bool(v).ok_or_else(|| LowerError::at(line, format!("invalid value for {key}: {v}")))
            };
            match key.as_str() {
                "type" => {
                    let ty = v.to_ascii_lowercase();
                    if !matches!(ty.as_str(), "bind" | "cache" | "tmpfs" | "secret" | "ssh") {
                        return Err(LowerError::at(line, format!("unsupported mount type {v:?}")));
                    }
                    m.ty = ty;
                }
                "from" => m.from = Some(v),
                "source" | "src" => m.source = Some(v),
                "target" | "dst" | "destination" => m.target = Some(v),
                "readonly" | "ro" => m.readonly = Some(bool_value(&v)?),
                "readwrite" | "rw" => m.readonly = Some(!bool_value(&v)?),
                "required" if matches!(m.ty.as_str(), "secret" | "ssh") => m.required = bool_value(&v)?,
                "required" => {
                    return Err(LowerError::at(
                        line,
                        format!("unexpected key 'required' for mount type '{}'", m.ty),
                    ));
                }
                "id" => m.id = Some(v),
                "sharing" => {
                    let s = v.to_ascii_lowercase();
                    if !matches!(s.as_str(), "shared" | "private" | "locked") {
                        return Err(LowerError::at(line, format!("unsupported sharing value {v:?}")));
                    }
                    m.sharing = Some(s);
                }
                "size" if m.ty == "tmpfs" => {}
                "size" => {
                    return Err(LowerError::at(
                        line,
                        format!("unexpected key 'size' for mount type '{}'", m.ty),
                    ));
                }
                "mode" | "uid" | "gid" => m.file_info = true,
                "env" => m.env = Some(v),
                _ => return Err(LowerError::at(line, format!("unexpected key '{key}' in '{key}={raw}'"))),
            }
        }
        Ok(m)
    }
}

/// A mount target: a relative one joins the working directory; `/` is refused.
fn mount_target(state: &State, target: &str) -> Result<String, String> {
    let t = util::join_abs(&state.run_workdir(), target);
    if t == "/" {
        return Err(format!("invalid mount target {target:?}"));
    }
    Ok(t)
}

/// A plan cache id (`[a-z0-9._-]{1,64}`) from a Docker one: `/` becomes `-`, a leading `-` goes, other
/// characters outside the set become `-`, upper case is lowered, and the result is cut to 64.
fn cache_id(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '.' | '_' | '-') => c,
            _ => '-',
        })
        .collect();
    mapped.trim_start_matches('-').chars().take(64).collect()
}

fn basename(p: &str) -> String {
    let cleaned = util::clean(p);
    cleaned.rsplit('/').next().unwrap_or("").to_string()
}

/// A lone heredoc starting with `#!`: run the body under the shebang's interpreter, fed on stdin through a
/// quoted heredoc whose delimiter is not in the body.
fn shebang_script(data: &str) -> Option<String> {
    let first = data.strip_prefix("#!")?.lines().next()?.trim();
    let (interpreter, arg) = match first.split_once(char::is_whitespace) {
        Some((i, a)) => (i, a.trim()),
        None => (first, ""),
    };
    if interpreter.is_empty() {
        return None;
    }
    let mut delimiter = HEREDOC_DELIMITER.to_string();
    let mut n = 0;
    while data.contains(&delimiter) {
        n += 1;
        delimiter = format!("{HEREDOC_DELIMITER}_{n}");
    }
    let mut command = util::sh_quote(interpreter);
    if !arg.is_empty() {
        command.push(' ');
        command.push_str(&util::sh_quote(arg));
    }
    Some(format!("{command} <<'{delimiter}'\n{data}{delimiter}\n"))
}

#[cfg(test)]
mod tests {
    use super::{cache_id, shebang_script};

    #[test]
    fn cache_ids() {
        assert_eq!(cache_id("/root/.cache/go-build"), "root-.cache-go-build");
        assert_eq!(cache_id("/var/cache/APT"), "var-cache-apt");
        assert_eq!(cache_id("my cache"), "my-cache");
        assert_eq!(cache_id(&format!("/{}", "a".repeat(80))).len(), 64);
        assert_eq!(cache_id("/"), "");
    }

    #[test]
    fn shebang_scripts() {
        assert_eq!(shebang_script("echo hi\n"), None);
        assert_eq!(
            shebang_script("#!/bin/bash -e\necho hi\n").unwrap(),
            "'/bin/bash' '-e' <<'POTTER_HEREDOC'\n#!/bin/bash -e\necho hi\nPOTTER_HEREDOC\n"
        );
    }
}

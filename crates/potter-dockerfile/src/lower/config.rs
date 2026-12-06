//! `ARG`, `ENV`, `WORKDIR`, `USER`, `SHELL` and the instructions that only change the image config.

use std::collections::BTreeMap;

use potter_plan::{Healthcheck, Step};

use super::util::{self, Flags};
use super::{Lowerer, StageCx, set_var, step_name};
use crate::error::LowerError;
use crate::syntax::{Args, Instruction};

/// `ARG k[=v] …`: names with their unexpanded defaults.
pub(super) fn arg_words(ins: &Instruction) -> Result<Vec<(String, Option<&str>)>, LowerError> {
    let words = match &ins.args {
        Args::Words(w) if !w.is_empty() => w,
        _ => return Err(LowerError::at(ins.line, "ARG requires at least one argument")),
    };
    let mut out = Vec::new();
    for w in words {
        let (key, default) = match w.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (w.as_str(), None),
        };
        if key.is_empty() {
            return Err(LowerError::at(ins.line, "ARG names can not be blank"));
        }
        if !util::is_env_key(key) {
            return Err(LowerError::at(
                ins.line,
                format!("ARG name {key} is not a valid environment variable name ([A-Za-z_][A-Za-z0-9_]*)"),
            ));
        }
        out.push((key.to_string(), default));
    }
    Ok(out)
}

/// `ENV`/`LABEL` pairs, unexpanded: `k=v …`, or the old `k value with spaces` form whose value is the rest of
/// the line, as BuildKit's `parseNameVal` reads it.
fn name_values<'i>(ins: &'i Instruction, what: &str) -> Result<Vec<(&'i str, &'i str)>, LowerError> {
    let words = match &ins.args {
        Args::Words(w) if !w.is_empty() => w,
        _ => {
            return Err(LowerError::at(
                ins.line,
                format!("{what} requires at least one argument"),
            ));
        }
    };
    if !words[0].contains('=') {
        let rest = ins
            .original
            .trim_start()
            .split_once(char::is_whitespace)
            .map_or("", |(_, r)| r)
            .trim_start();
        let (key, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let value = value.trim();
        if value.is_empty() {
            return Err(LowerError::at(ins.line, format!("{what} must have two arguments")));
        }
        return Ok(vec![(key, value)]);
    }
    let mut out = Vec::new();
    for w in words {
        let Some((k, v)) = w.split_once('=') else {
            return Err(LowerError::at(
                ins.line,
                format!("Syntax error - can't find = in {w:?}. Must be of the form: name=value"),
            ));
        };
        if k.is_empty() {
            return Err(LowerError::at(ins.line, format!("{what} names can not be blank")));
        }
        out.push((k, v));
    }
    Ok(out)
}

/// The single argument of `WORKDIR`, `USER` or `STOPSIGNAL`.
fn one_word<'i>(ins: &'i Instruction, what: &str) -> Result<&'i str, LowerError> {
    match &ins.args {
        Args::Words(w) if w.len() == 1 => Ok(&w[0]),
        _ => Err(LowerError::at(
            ins.line,
            format!("{what} requires exactly one argument"),
        )),
    }
}

impl Lowerer<'_> {
    pub(super) fn arg(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        for (key, default) in arg_words(ins)? {
            self.declared.insert(key.clone());
            let value = match (self.opts.build_args.get(&key), default) {
                (Some(v), _) => Some(v.clone()),
                (None, Some(d)) => Some(self.expand(ins, d, &sx.state)?),
                (None, None) => self
                    .table
                    .global
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.clone()),
            };
            if let Some(v) = value {
                set_var(&mut sx.state.vars, &key, &v);
            }
        }
        Ok(())
    }

    pub(super) fn env(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        // Every pair expands against the state before the instruction, as in BuildKit.
        let mut pairs = Vec::new();
        for (k, v) in name_values(ins, "ENV")? {
            let key = self.expand(ins, k, &sx.state)?;
            if !util::is_env_key(&key) {
                return Err(LowerError::at(
                    ins.line,
                    format!("ENV name {key} is not a valid environment variable name ([A-Za-z_][A-Za-z0-9_]*)"),
                ));
            }
            pairs.push((key, self.expand(ins, v, &sx.state)?));
        }
        let mut env = BTreeMap::new();
        for (k, v) in pairs {
            set_var(&mut sx.state.vars, &k, &v);
            set_var(&mut sx.state.env, &k, &v);
            env.insert(k, v);
        }
        sx.steps.push(Step::Meta {
            name: step_name(ins, None),
            env,
            workdir: None,
            user: None,
            labels: BTreeMap::new(),
        });
        Ok(())
    }

    pub(super) fn label(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        let mut pairs = Vec::new();
        for (k, v) in name_values(ins, "LABEL")? {
            pairs.push((self.expand(ins, k, &sx.state)?, self.expand(ins, v, &sx.state)?));
        }
        sx.state.labels.extend(pairs);
        Ok(())
    }

    /// `WORKDIR p`: joins a relative path to the current one and creates the directory, owned by the
    /// current user, as BuildKit's `Mkdir` does (no step for `/`).
    pub(super) fn workdir(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        let p = self.expand(ins, one_word(ins, "WORKDIR")?, &sx.state)?;
        if p.is_empty() {
            return Err(LowerError::at(ins.line, "WORKDIR requires exactly one argument"));
        }
        let wd = util::join_abs(&sx.state.workdir, &p);
        sx.state.workdir = wd.clone();
        if wd != "/" {
            sx.steps.push(Step::Write {
                name: step_name(ins, None),
                dirs: vec![wd],
                files: Vec::new(),
                owner: if sx.state.user.is_empty() {
                    "0:0".into()
                } else {
                    sx.state.user.clone()
                },
            });
        }
        Ok(())
    }

    pub(super) fn user(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        let u = self.expand(ins, one_word(ins, "USER")?, &sx.state)?;
        if u.is_empty() {
            return Err(LowerError::at(ins.line, "USER requires exactly one argument"));
        }
        sx.state.user = u;
        Ok(())
    }

    pub(super) fn shell(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        match &ins.args {
            Args::Json(list) if !list.is_empty() => {
                sx.state.shell = Some(list.clone());
                Ok(())
            }
            Args::Json(_) => Err(LowerError::at(ins.line, "SHELL requires at least one argument")),
            _ => Err(LowerError::at(
                ins.line,
                "SHELL requires the arguments to be in JSON form, e.g. SHELL [\"/bin/bash\", \"-c\"]",
            )),
        }
    }

    /// `EXPOSE`: each word expands (and splits); `[ip:][host:]port[-end][/proto]`, proto `tcp` by default.
    pub(super) fn expose(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        let words = match &ins.args {
            Args::Words(w) if !w.is_empty() => w,
            _ => return Err(LowerError::at(ins.line, "EXPOSE requires at least one argument")),
        };
        for w in words {
            for spec in self.expand_words(ins, w, &sx.state)? {
                for port in parse_port(&spec).map_err(|m| LowerError::at(ins.line, m))? {
                    sx.state.exposed_ports.insert(port);
                }
            }
        }
        Ok(())
    }

    /// `ENTRYPOINT` resets `CMD` unless this stage set one (Docker's rule, BuildKit `dispatchEntrypoint`).
    pub(super) fn entrypoint(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        sx.state.entrypoint = match &ins.args {
            Args::Json(list) if list.is_empty() => None,
            Args::Json(list) => Some(list.clone()),
            Args::Shell(text) if text.trim().is_empty() => None,
            Args::Shell(text) => Some(sx.state.with_shell(text.trim())),
            Args::Words(_) => return Err(LowerError::at(ins.line, "internal error: ENTRYPOINT arguments")),
        };
        if !sx.cmd_set {
            sx.state.cmd = None;
        }
        Ok(())
    }

    pub(super) fn cmd(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        sx.state.cmd = Some(match &ins.args {
            Args::Json(list) => list.clone(),
            Args::Shell(text) if text.trim().is_empty() => Vec::new(),
            Args::Shell(text) => sx.state.with_shell(text.trim()),
            Args::Words(_) => return Err(LowerError::at(ins.line, "internal error: CMD arguments")),
        });
        sx.cmd_set = true;
        Ok(())
    }

    pub(super) fn stopsignal(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        let sig = self.expand(ins, one_word(ins, "STOPSIGNAL")?, &sx.state)?;
        let valid =
            !sig.is_empty() && sig.len() <= 16 && sig.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        if !valid {
            return Err(LowerError::at(
                ins.line,
                format!("STOPSIGNAL {sig:?}: potter accepts an upper-case signal name like SIGTERM, or a number"),
            ));
        }
        sx.state.stop_signal = Some(sig);
        Ok(())
    }

    /// `HEALTHCHECK NONE` or `HEALTHCHECK [--interval …] CMD …`; the command is not expanded.
    pub(super) fn healthcheck(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        let none = |test| Healthcheck {
            test,
            interval_ns: None,
            timeout_ns: None,
            start_period_ns: None,
            start_interval_ns: None,
            retries: None,
        };
        let test = match &ins.args {
            Args::Words(w) if w.is_empty() => {
                return Err(LowerError::at(ins.line, "HEALTHCHECK requires at least one argument"));
            }
            Args::Words(w) if w[0].eq_ignore_ascii_case("none") => {
                if w.len() != 1 {
                    return Err(LowerError::at(ins.line, "HEALTHCHECK NONE takes no arguments"));
                }
                // As BuildKit, flags are not read for NONE.
                sx.state.healthcheck = Some(none(vec!["NONE".into()]));
                return Ok(());
            }
            Args::Words(w) => {
                return Err(LowerError::at(
                    ins.line,
                    format!("Unknown type {:?} in HEALTHCHECK (try CMD)", w[0].to_ascii_uppercase()),
                ));
            }
            Args::Json(list) if list.is_empty() => {
                return Err(LowerError::at(ins.line, "Missing command after HEALTHCHECK CMD"));
            }
            Args::Json(list) => std::iter::once("CMD".to_string()).chain(list.iter().cloned()).collect(),
            Args::Shell(text) if text.trim().is_empty() => {
                return Err(LowerError::at(ins.line, "Missing command after HEALTHCHECK CMD"));
            }
            Args::Shell(text) => vec!["CMD-SHELL".into(), text.trim().to_string()],
        };
        let mut flags = Flags::new(ins, self.escape);
        let mut duration = |name: &str| -> Result<Option<u64>, LowerError> {
            let Some(v) = flags.string(name)? else {
                return Ok(None);
            };
            if v.is_empty() {
                return Ok(None);
            }
            match util::parse_duration(&v) {
                Some(0) => Ok(None),
                Some(ns) if ns < 1_000_000 => Err(LowerError::at(
                    ins.line,
                    format!("Interval {name:?} cannot be less than 1ms"),
                )),
                Some(ns) => Ok(Some(ns)),
                None => Err(LowerError::at(ins.line, format!("invalid duration {v:?} for --{name}"))),
            }
        };
        let mut h = none(test);
        h.interval_ns = duration("interval")?;
        h.timeout_ns = duration("timeout")?;
        h.start_period_ns = duration("start-period")?;
        h.start_interval_ns = duration("start-interval")?;
        h.retries = match flags.string("retries")?.filter(|v| !v.is_empty()) {
            None => None,
            Some(v) => match v.parse::<u32>() {
                Ok(0) => None,
                Ok(n) if n <= i32::MAX as u32 => Some(n),
                _ => return Err(LowerError::at(ins.line, format!("invalid --retries value {v:?}"))),
            },
        };
        flags.finish()?;
        sx.state.healthcheck = Some(h);
        Ok(())
    }

    pub(super) fn volume(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        Flags::new(ins, self.escape).finish()?;
        let words = match &ins.args {
            Args::Json(w) | Args::Words(w) if !w.is_empty() => w,
            _ => return Err(LowerError::at(ins.line, "VOLUME requires at least one argument")),
        };
        for w in words {
            let v = self.expand(ins, w, &sx.state)?;
            let v = v.trim();
            if v.is_empty() {
                return Err(LowerError::at(ins.line, "VOLUME specified can not be an empty string"));
            }
            if !v.starts_with('/') {
                return Err(LowerError::at(
                    ins.line,
                    format!("VOLUME {v:?} must be an absolute path"),
                ));
            }
            sx.state.volumes.insert(v.to_string());
        }
        Ok(())
    }
}

/// BuildKit's `parsePort`: `[ip:][host:]port[-end][/proto]` → `port/proto` for each port in the range.
fn parse_port(spec: &str) -> Result<Vec<String>, String> {
    let container = spec.rsplit(':').next().unwrap_or(spec);
    let (range, proto) = container.split_once('/').unwrap_or((container, "tcp"));
    let proto = if proto.is_empty() {
        "tcp".to_string()
    } else {
        proto.to_ascii_lowercase()
    };
    if !matches!(proto.as_str(), "tcp" | "udp" | "sctp") {
        return Err(format!("invalid port {spec:?}: unknown protocol {proto}"));
    }
    let number = |s: &str| -> Result<u32, String> {
        match s.parse::<u32>() {
            Ok(n) if (1..=65535).contains(&n) => Ok(n),
            _ => Err(format!("invalid port {spec:?}: ports are 1-65535")),
        }
    };
    let (start, end) = match range.split_once('-') {
        Some((a, b)) if a != b => (number(a)?, number(b)?),
        Some((a, _)) => (number(a)?, number(a)?),
        None => (number(range)?, number(range)?),
    };
    if end < start {
        return Err(format!("invalid port range {range:?}"));
    }
    Ok((start..=end).map(|p| format!("{p}/{proto}")).collect())
}

#[cfg(test)]
mod tests {
    use super::parse_port;

    #[test]
    fn ports() {
        assert_eq!(parse_port("80").unwrap(), vec!["80/tcp"]);
        assert_eq!(parse_port("53/UDP").unwrap(), vec!["53/udp"]);
        assert_eq!(
            parse_port("8000-8002/tcp").unwrap(),
            vec!["8000/tcp", "8001/tcp", "8002/tcp"]
        );
        assert_eq!(parse_port("127.0.0.1:8080:80").unwrap(), vec!["80/tcp"]);
        assert!(parse_port("0").is_err());
        assert!(parse_port("80/icmp").is_err());
        assert!(parse_port("x").is_err());
    }
}

//! Plan validation (spec §5.3). Collects every issue rather than stopping at the first.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{Issue, PlanError};
use crate::ir::*;

const MAX_ID: u64 = (1 << 31) - 1;

pub fn validate(plan: &Plan) -> Result<(), PlanError> {
    let mut v = Validator::default();
    if plan.schema != SCHEMA {
        v.issue("schema", format!("expected `{SCHEMA}`, found `{}`", plan.schema));
    }
    let mut names = BTreeSet::new();
    for (i, t) in plan.targets.iter().enumerate() {
        let at = format!("targets[{i}]");
        v.name(&format!("{at}.name"), &t.name);
        if !names.insert(t.name.as_str()) {
            v.issue(&format!("{at}.name"), format!("duplicate target name `{}`", t.name));
        }
        if !is_relative_path(&t.root) {
            v.issue(&format!("{at}.root"), "must be a relative path without `..`");
        }
        v.name(&format!("{at}.provider"), &t.provider);
        v.stages = t.stages.keys().cloned().collect();
        for (name, c) in &t.stages {
            let sat = format!("{at}.stages.{name}");
            v.name(&sat, name);
            v.chain(&sat, c);
        }
        v.stage_cycles(&at, &t.stages);
        v.chain(&format!("{at}.build"), &t.build);
        v.image(&format!("{at}.image"), &t.image);
    }
    if v.issues.is_empty() {
        Ok(())
    } else {
        Err(PlanError::Invalid(v.issues))
    }
}

/// `[a-z0-9._-]{1,64}`.
pub fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// Relative, no `..` components, no NUL; "." is allowed.
pub fn is_relative_path(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('/') && !s.contains('\0') && !s.split('/').any(|c| c == "..")
}

fn is_absolute_path(s: &str) -> bool {
    s.starts_with('/') && s.len() <= 4096 && !s.contains('\0') && !s.split('/').any(|c| c == "..")
}

fn is_numeric_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 10
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u64>().is_ok_and(|n| n <= MAX_ID)
}

/// A user or group name: `[A-Za-z0-9._-]{1,32}`, not starting with `-`, and not all digits
/// (those are ids).
fn is_user_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && !s.starts_with('-')
        && !s.bytes().all(|b| b.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `uid`, `name`, or either of them, `:`, a gid or a group name (`Run.user` and owners alike).
fn is_user(s: &str) -> bool {
    let id = |p: &str| is_numeric_id(p) || is_user_name(p);
    match s.split_once(':') {
        Some((u, g)) => id(u) && id(g),
        None => id(s),
    }
}

/// A build secret's id: `[A-Za-z0-9._-]{1,64}`.
pub fn is_secret_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `"<port>/<tcp|udp|sctp>"`, port 1-65535.
fn is_exposed_port(s: &str) -> bool {
    s.split_once('/').is_some_and(|(port, proto)| {
        port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p > 0)
            && matches!(proto, "tcp" | "udp" | "sctp")
    })
}

/// The stages a chain uses: its base, and the sources of its copies and binds.
fn stage_refs(c: &Chain) -> Vec<&str> {
    let mut out = Vec::new();
    if let Base::Stage { name } = &c.base {
        out.push(name.as_str());
    }
    for s in &c.steps {
        match s {
            Step::CopyFrom {
                from: CopySource::Stage(n),
                ..
            } => out.push(n.as_str()),
            Step::Run { binds, .. } => {
                for b in binds {
                    if let BindSource::Stage(n) = &b.from {
                        out.push(n.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn is_env_key(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn is_package(s: &str) -> bool {
    s.len() >= 2
        && s.len() <= 128
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b))
}

fn is_snapshot(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 16 && b[8] == b'T' && b[15] == b'Z' && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit)
}

fn is_signal(s: &str) -> bool {
    !s.is_empty() && s.len() <= 16 && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn is_version_label(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
}

fn is_empty_argv(argv: &[String]) -> bool {
    argv.first().is_none_or(|s| s.trim().is_empty())
}

#[derive(Default)]
struct Validator {
    issues: Vec<Issue>,
    /// The stage names of the target being validated.
    stages: BTreeSet<String>,
}

impl Validator {
    fn issue(&mut self, at: &str, reason: impl Into<String>) {
        self.issues.push(Issue {
            at: at.to_string(),
            reason: reason.into(),
        });
    }

    fn name(&mut self, at: &str, s: &str) {
        if !is_name(s) {
            self.issue(at, format!("`{s}` must match [a-z0-9._-]{{1,64}}"));
        }
    }

    fn abs(&mut self, at: &str, s: &str) {
        if !is_absolute_path(s) {
            self.issue(at, "must be an absolute path without `..` or NUL");
        }
    }

    fn glob(&mut self, at: &str, g: &str) {
        if g.is_empty() || g.starts_with('/') || g.contains('\0') || g.split('/').any(|c| c == "..") {
            self.issue(at, "globs are relative to the target root, without `..`");
        } else if let Err(e) = globset::Glob::new(g) {
            self.issue(at, format!("invalid glob: {e}"));
        }
    }

    fn user(&mut self, at: &str, s: &str) {
        if !is_user(s) {
            self.issue(
                at,
                "must be a user name or a numeric id up to 2^31-1, optionally with :group or :gid",
            );
        }
    }

    fn owner(&mut self, at: &str, s: &str) {
        if !is_user(s) {
            self.issue(
                at,
                "must be uid, name, uid:gid or name:group (names as for users, ids up to 2^31-1)",
            );
        }
    }

    fn mode(&mut self, at: &str, mode: Option<u32>) {
        if mode.is_some_and(|m| m > 0o7777) {
            self.issue(at, "mode must be at most 0o7777");
        }
    }

    fn stage_ref(&mut self, at: &str, name: &str) {
        if !self.stages.contains(name) {
            self.issue(at, format!("no stage named `{name}` in this target"));
        }
    }

    fn oci(&mut self, at: &str, reference: &str, digest: Option<&str>) {
        if reference.is_empty() || reference.chars().any(char::is_whitespace) {
            self.issue(&format!("{at}.reference"), "invalid image reference");
        }
        if let Some(d) = digest
            && !is_digest(d)
        {
            self.issue(&format!("{at}.digest"), "digest must be sha256:<64 lowercase hex>");
        }
    }

    fn files(&mut self, at: &str, files: &[GeneratedFile]) {
        let mut paths = BTreeSet::new();
        for (i, f) in files.iter().enumerate() {
            self.abs(&format!("{at}[{i}].path"), &f.path);
            self.mode(&format!("{at}[{i}].mode"), Some(f.mode));
            if let Some(name) = &f.name_in_dir
                && (name.is_empty() || name.contains('/') || name == "." || name == "..")
            {
                self.issue(&format!("{at}[{i}].name_in_dir"), "a file name, without `/`");
            }
            if !paths.insert(f.path.as_str()) {
                self.issue(&format!("{at}[{i}].path"), "duplicate generated file");
            }
        }
    }

    /// Refuses cycles among a target's stages. The build chain can't be named, so a cycle
    /// that reaches it always runs through a stage and is reported there.
    fn stage_cycles(&mut self, at: &str, stages: &BTreeMap<String, Chain>) {
        let edges: BTreeMap<&str, Vec<&str>> = stages
            .iter()
            .map(|(n, c)| {
                let refs = stage_refs(c).into_iter().filter(|r| stages.contains_key(*r));
                (n.as_str(), refs.collect())
            })
            .collect();
        // Absent: unvisited; false: on the current path; true: done.
        let mut done: BTreeMap<&str, bool> = BTreeMap::new();
        for &start in edges.keys() {
            if done.contains_key(start) {
                continue;
            }
            done.insert(start, false);
            let mut path: Vec<(&str, usize)> = vec![(start, 0)];
            while let Some(&(node, next)) = path.last() {
                let Some(&to) = edges.get(node).and_then(|e| e.get(next)) else {
                    done.insert(node, true);
                    path.pop();
                    continue;
                };
                if let Some(top) = path.last_mut() {
                    top.1 += 1;
                }
                match done.get(to) {
                    None => {
                        done.insert(to, false);
                        path.push((to, 0));
                    }
                    Some(false) => {
                        let from = path.iter().position(|(n, _)| *n == to).unwrap_or(0);
                        let cycle: Vec<&str> = path[from..].iter().map(|(n, _)| *n).chain([to]).collect();
                        self.issue(
                            &format!("{at}.stages.{to}"),
                            format!("stage cycle: {}", cycle.join(" -> ")),
                        );
                    }
                    Some(true) => {}
                }
            }
        }
    }

    fn env(&mut self, at: &str, env: &BTreeMap<String, String>) {
        for (k, val) in env {
            if !is_env_key(k) {
                self.issue(&format!("{at}.{k}"), "environment keys match [A-Za-z_][A-Za-z0-9_]*");
            }
            if val.contains('\0') {
                self.issue(&format!("{at}.{k}"), "environment values cannot contain NUL");
            }
        }
    }

    fn command(&mut self, at: &str, c: &Command) {
        let empty = match c {
            Command::Argv(a) => is_empty_argv(a),
            Command::Shell(s) => s.trim().is_empty(),
        };
        if empty {
            self.issue(at, "command is empty");
        }
    }

    fn base(&mut self, at: &str, b: &Base) {
        match b {
            Base::Catalog { layers } => {
                if layers.is_empty() {
                    self.issue(&format!("{at}.layers"), "a catalog base needs at least one layer");
                }
                for (i, l) in layers.iter().enumerate() {
                    self.name(&format!("{at}.layers[{i}].name"), &l.name);
                    if let Some(v) = &l.version
                        && !is_version_label(v)
                    {
                        self.issue(&format!("{at}.layers[{i}].version"), format!("invalid version `{v}`"));
                    }
                }
            }
            Base::Oci { reference, digest } => self.oci(at, reference, digest.as_deref()),
            Base::Stage { name } => self.stage_ref(&format!("{at}.name"), name),
        }
    }

    fn step(&mut self, at: &str, s: &Step) {
        self.name(&format!("{at}.name"), s.name());
        match s {
            Step::Inputs {
                include,
                exclude,
                dest,
                owner,
                mode,
                layout,
                unpack,
                ..
            } => {
                if unpack.is_some() && *layout != InputsLayout::Docker {
                    self.issue(&format!("{at}.unpack"), "unpack needs the docker layout");
                }
                if include.is_empty() {
                    self.issue(&format!("{at}.include"), "an inputs step needs at least one glob");
                }
                for (i, g) in include.iter().enumerate() {
                    self.glob(&format!("{at}.include[{i}]"), g);
                }
                for (i, g) in exclude.iter().enumerate() {
                    self.glob(&format!("{at}.exclude[{i}]"), g);
                }
                self.abs(&format!("{at}.dest"), dest);
                self.owner(&format!("{at}.owner"), owner);
                self.mode(&format!("{at}.mode"), *mode);
            }
            Step::Run {
                command,
                env,
                workdir,
                user,
                cache_mounts,
                secrets,
                binds,
                timeout_secs,
                ..
            } => {
                self.command(&format!("{at}.command"), command);
                self.env(&format!("{at}.env"), env);
                self.abs(&format!("{at}.workdir"), workdir);
                self.user(&format!("{at}.user"), user);
                for (i, m) in cache_mounts.iter().enumerate() {
                    self.name(&format!("{at}.cache_mounts[{i}].id"), &m.id);
                    self.abs(&format!("{at}.cache_mounts[{i}].target"), &m.target);
                }
                for (i, sec) in secrets.iter().enumerate() {
                    if !is_secret_id(&sec.id) {
                        self.issue(
                            &format!("{at}.secrets[{i}].id"),
                            format!("`{}` must match [A-Za-z0-9._-]{{1,64}}", sec.id),
                        );
                    }
                    self.abs(&format!("{at}.secrets[{i}].target"), &sec.target);
                }
                for (i, b) in binds.iter().enumerate() {
                    self.bind(&format!("{at}.binds[{i}]"), b);
                }
                if *timeout_secs == Some(0) {
                    self.issue(&format!("{at}.timeout_secs"), "timeout must be positive");
                }
            }
            Step::CopyFrom {
                from,
                paths,
                dest,
                owner,
                mode,
                ..
            } => {
                match from {
                    CopySource::Stage(n) => self.stage_ref(&format!("{at}.from"), n),
                    CopySource::Target(n) => self.name(&format!("{at}.from"), n),
                    CopySource::Image { reference, digest } => {
                        self.oci(&format!("{at}.from"), reference, digest.as_deref())
                    }
                }
                for (i, p) in paths.iter().enumerate() {
                    self.abs(&format!("{at}.paths[{i}]"), p);
                }
                self.abs(&format!("{at}.dest"), dest);
                self.owner(&format!("{at}.owner"), owner);
                self.mode(&format!("{at}.mode"), *mode);
            }
            Step::Apt { packages, snapshot, .. } => {
                if packages.is_empty() {
                    self.issue(&format!("{at}.packages"), "an apt step needs at least one package");
                }
                for (i, p) in packages.iter().enumerate() {
                    if !is_package(p) {
                        self.issue(
                            &format!("{at}.packages[{i}]"),
                            format!("`{p}` is not a Debian package name"),
                        );
                    }
                }
                if !is_snapshot(snapshot) {
                    self.issue(&format!("{at}.snapshot"), "snapshot must look like 20261001T000000Z");
                }
            }
            Step::Meta { env, workdir, user, .. } => {
                self.env(&format!("{at}.env"), env);
                if let Some(w) = workdir {
                    self.abs(&format!("{at}.workdir"), w);
                }
                if let Some(u) = user {
                    self.user(&format!("{at}.user"), u);
                }
            }
            Step::Write { dirs, files, owner, .. } => {
                for (i, d) in dirs.iter().enumerate() {
                    self.abs(&format!("{at}.dirs[{i}]"), d);
                }
                self.files(&format!("{at}.files"), files);
                self.owner(&format!("{at}.owner"), owner);
            }
        }
    }

    fn bind(&mut self, at: &str, b: &Bind) {
        let from = format!("{at}.from");
        match &b.from {
            BindSource::Context => {
                if !is_relative_path(&b.source) {
                    self.issue(
                        &format!("{at}.source"),
                        "a context source is a relative path without `..`",
                    );
                }
            }
            BindSource::Stage(n) => {
                self.stage_ref(&from, n);
                self.abs(&format!("{at}.source"), &b.source);
            }
            BindSource::Image { reference, digest } => {
                self.oci(&from, reference, digest.as_deref());
                self.abs(&format!("{at}.source"), &b.source);
            }
        }
        self.abs(&format!("{at}.target"), &b.target);
        for (i, g) in b.exclude.iter().enumerate() {
            self.glob(&format!("{at}.exclude[{i}]"), g);
        }
    }

    fn chain(&mut self, at: &str, c: &Chain) {
        self.base(&format!("{at}.base"), &c.base);
        let mut names = BTreeSet::new();
        for (i, s) in c.steps.iter().enumerate() {
            let sat = format!("{at}.steps[{i}]");
            self.step(&sat, s);
            if !names.insert(s.name()) {
                self.issue(&format!("{sat}.name"), format!("duplicate step name `{}`", s.name()));
            }
        }
    }

    fn config(&mut self, at: &str, c: &ImageConfig) {
        self.env(&format!("{at}.env"), &c.env);
        // Empty: a Dockerfile image with no WORKDIR or USER anywhere (the runtime's defaults).
        if !c.workdir.is_empty() {
            self.abs(&format!("{at}.workdir"), &c.workdir);
        }
        if !c.user.is_empty() {
            self.user(&format!("{at}.user"), &c.user);
        }
        if c.port == Some(0) {
            self.issue(&format!("{at}.port"), "port must be 1-65535");
        }
        if let Some(sig) = &c.stop_signal
            && !is_signal(sig)
        {
            self.issue(
                &format!("{at}.stop_signal"),
                "signals are upper-case names like SIGQUIT",
            );
        }
        for (i, p) in c.exposed_ports.iter().enumerate() {
            if !is_exposed_port(p) {
                self.issue(
                    &format!("{at}.exposed_ports[{i}]"),
                    "ports look like 80/tcp: 1-65535, then tcp, udp or sctp",
                );
            }
        }
        for (i, v) in c.volumes.iter().enumerate() {
            self.abs(&format!("{at}.volumes[{i}]"), v);
        }
        if let Some(h) = &c.healthcheck
            && !matches!(h.test.first().map(String::as_str), Some("NONE" | "CMD" | "CMD-SHELL"))
        {
            self.issue(
                &format!("{at}.healthcheck.test"),
                "a healthcheck test starts with NONE, CMD or CMD-SHELL",
            );
        }
    }

    fn image(&mut self, at: &str, img: &Image) {
        self.base(&format!("{at}.base"), &img.base);
        for (i, s) in img.runtime_steps.iter().enumerate() {
            let sat = format!("{at}.runtime_steps[{i}]");
            if matches!(s, Step::Apt { .. }) {
                self.step(&sat, s);
            } else {
                self.issue(&sat, "runtime steps may only be apt steps");
            }
        }
        for (i, e) in img.export.iter().enumerate() {
            self.abs(&format!("{at}.export[{i}].path"), &e.path);
            self.abs(&format!("{at}.export[{i}].dest"), &e.dest);
            for (j, g) in e.exclude.iter().enumerate() {
                self.glob(&format!("{at}.export[{i}].exclude[{j}]"), g);
            }
        }
        self.files(&format!("{at}.files"), &img.files);
        if let Some(why) = img.max_layers.and_then(crate::budget::check_max_layers) {
            self.issue(&format!("{at}.max_layers"), why);
        }
        self.config(&format!("{at}.config"), &img.config);
        for (name, p) in &img.processes {
            self.name(&format!("{at}.processes.{name}"), name);
            if is_empty_argv(&p.command) {
                self.issue(&format!("{at}.processes.{name}.command"), "command is empty");
            }
            self.env(&format!("{at}.processes.{name}.env"), &p.env);
            if let Some(w) = &p.workdir {
                self.abs(&format!("{at}.processes.{name}.workdir"), w);
            }
        }
        for (process, services) in &img.services {
            if !img.processes.contains_key(process) {
                self.issue(
                    &format!("{at}.services.{process}"),
                    format!("no process named `{process}`"),
                );
            }
            let mut names = BTreeSet::new();
            for (i, s) in services.iter().enumerate() {
                let sat = format!("{at}.services.{process}[{i}]");
                self.name(&format!("{sat}.name"), &s.name);
                if !names.insert(s.name.as_str()) {
                    self.issue(&format!("{sat}.name"), "duplicate service name");
                }
                if is_empty_argv(&s.command) {
                    self.issue(&format!("{sat}.command"), "command is empty");
                }
                if let Ready::Unix(p) = &s.ready {
                    self.abs(&format!("{sat}.ready"), p);
                }
                if !is_signal(&s.stop_signal) {
                    self.issue(
                        &format!("{sat}.stop_signal"),
                        "signals are upper-case names like SIGQUIT",
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{bind, copy_from_step, run_with_binds, sample_plan, stage_base, stage_chain, write_step};

    fn issues(plan: &Plan) -> Vec<Issue> {
        match validate(plan) {
            Ok(()) => vec![],
            Err(PlanError::Invalid(issues)) => issues,
            Err(other) => panic!("unexpected error {other}"),
        }
    }

    fn has(issues: &[Issue], at: &str) -> bool {
        issues.iter().any(|i| i.at == at)
    }

    /// The plan JSON of a `potter-config` fixture snapshot (insta header and decisions stripped).
    fn snapshot_plan_json(fixture: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../potter-config/tests/snapshots")
            .join(format!("fixtures__{fixture}.snap"));
        let text = std::fs::read_to_string(&path).unwrap();
        let body = text.splitn(3, "---\n").nth(2).unwrap();
        body.split("\n\n# decisions").next().unwrap().to_string()
    }

    #[test]
    fn existing_plans_hash_unchanged() {
        // Hashes computed at 904be4a, before stages, binds, write steps and the new config fields.
        // The laravel plan itself changed when its image stopped running as root; its hash is from then.
        for (fixture, expected) in [
            (
                "laravel",
                "sha256:38e84550161c260d7143d19e75e83ed5b860c18ba9ed887f7e10a788a9c8f264",
            ),
            (
                "explicit_go",
                "sha256:31a4b6ad17c2db248481ee8a968e270005e0214e485ca5e7618d4dd66c8533b9",
            ),
        ] {
            let json = snapshot_plan_json(fixture);
            let old: serde_json::Value = serde_json::from_str(&json).unwrap();
            let plan: Plan = serde_json::from_str(&json).unwrap();
            assert_eq!(
                crate::canonical_json(&plan).unwrap(),
                crate::canonical_json(&old).unwrap(),
                "{fixture}"
            );
            assert_eq!(crate::plan_hash(&plan).unwrap().to_string(), expected, "{fixture}");
        }
    }

    #[test]
    fn sample_is_valid() {
        assert_eq!(issues(&sample_plan()), vec![]);
    }

    #[test]
    fn wrong_schema() {
        let mut p = sample_plan();
        p.schema = "potter.plan/v0".into();
        assert!(has(&issues(&p), "schema"));
    }

    #[test]
    fn bad_and_duplicate_names() {
        let mut p = sample_plan();
        p.targets.push(p.targets[0].clone());
        assert!(has(&issues(&p), "targets[1].name"));
        let mut p = sample_plan();
        p.targets[0].name = "App".into();
        assert!(has(&issues(&p), "targets[0].name"));
        let mut p = sample_plan();
        let dup = p.targets[0].build.steps[1].clone();
        p.targets[0].build.steps.push(dup);
        assert!(has(&issues(&p), "targets[0].build.steps[2].name"));
    }

    #[test]
    fn paths() {
        let mut p = sample_plan();
        p.targets[0].root = "../escape".into();
        assert!(has(&issues(&p), "targets[0].root"));
        let mut p = sample_plan();
        p.targets[0].image.export[0].dest = "relative".into();
        assert!(has(&issues(&p), "targets[0].image.export[0].dest"));
        let mut p = sample_plan();
        p.targets[0].image.export[0].path = "/app/../etc".into();
        assert!(has(&issues(&p), "targets[0].image.export[0].path"));
        let mut p = sample_plan();
        p.targets[0].image.files[0].path = "/etc/\0x".into();
        assert!(has(&issues(&p), "targets[0].image.files[0].path"));
    }

    #[test]
    fn globs() {
        let mut p = sample_plan();
        if let Step::Inputs { include, .. } = &mut p.targets[0].build.steps[0] {
            include.push("/abs/**".into());
            include.push("a/[".into());
        }
        let found = issues(&p);
        assert!(has(&found, "targets[0].build.steps[0].include[2]"));
        assert!(has(&found, "targets[0].build.steps[0].include[3]"));
    }

    #[test]
    fn users_and_owners() {
        for (user, ok) in [
            ("root", true),
            ("www-data", true),
            ("1000", true),
            ("1000:1000", true),
            ("2147483648", false),
            ("Root", true),
            ("app:app", true),
            ("node:staff", true),
            ("1000:Staff", true),
            ("node:1000", true),
            ("1000:2147483648", false),
            ("-x", false),
            ("x:-y", false),
            ("a b", false),
            ("a:", false),
            (":a", false),
            ("", false),
        ] {
            let mut p = sample_plan();
            if let Step::Run { user: u, .. } = &mut p.targets[0].build.steps[1] {
                *u = user.into();
            }
            assert_eq!(issues(&p).is_empty(), ok, "user {user:?}");
        }
        let mut p = sample_plan();
        if let Step::Inputs { owner, .. } = &mut p.targets[0].build.steps[0] {
            *owner = "-root".into();
        }
        assert!(has(&issues(&p), "targets[0].build.steps[0].owner"));
    }

    #[test]
    fn secret_ids() {
        for (id, ok) in [
            ("npm", true),
            ("GITHUB_TOKEN", true),
            ("a.b-c_d", true),
            (&"x".repeat(64), true),
            (&"x".repeat(65), false),
            ("", false),
            ("a b", false),
            ("a/b", false),
        ] {
            let mut p = sample_plan();
            if let Step::Run { secrets, .. } = &mut p.targets[0].build.steps[1] {
                secrets.push(SecretRef {
                    id: id.to_string(),
                    target: "/run/secrets/x".into(),
                });
            }
            assert_eq!(issues(&p).is_empty(), ok, "secret id {id:?}");
        }
    }

    #[test]
    fn env_keys() {
        let mut p = sample_plan();
        p.targets[0].image.config.env.insert("1BAD".into(), "x".into());
        assert!(has(&issues(&p), "targets[0].image.config.env.1BAD"));
    }

    #[test]
    fn runtime_steps_only_apt() {
        let mut p = sample_plan();
        let run = p.targets[0].build.steps[1].clone();
        p.targets[0].image.runtime_steps.push(run);
        assert!(has(&issues(&p), "targets[0].image.runtime_steps[0]"));
    }

    #[test]
    fn apt_fields() {
        let mut p = sample_plan();
        p.targets[0].image.runtime_steps.push(Step::Apt {
            name: "apt-runtime".into(),
            packages: vec!["libpq5".into(), "Bad Name".into()],
            snapshot: "2026-10-01".into(),
        });
        let found = issues(&p);
        assert!(has(&found, "targets[0].image.runtime_steps[0].packages[1]"));
        assert!(has(&found, "targets[0].image.runtime_steps[0].snapshot"));
    }

    #[test]
    fn services_need_a_process() {
        let mut p = sample_plan();
        let svc = p.targets[0].image.services.remove("web").unwrap();
        p.targets[0].image.services.insert("worker".into(), svc);
        assert!(has(&issues(&p), "targets[0].image.services.worker"));
    }

    #[test]
    fn empty_commands() {
        let mut p = sample_plan();
        p.targets[0].image.processes.insert("worker".into(), Process::new(&[]));
        assert!(has(&issues(&p), "targets[0].image.processes.worker.command"));
        let mut p = sample_plan();
        if let Step::Run { command, .. } = &mut p.targets[0].build.steps[1] {
            *command = Command::Shell("  ".into());
        }
        assert!(has(&issues(&p), "targets[0].build.steps[1].command"));
    }

    #[test]
    fn oci_digest() {
        let mut p = sample_plan();
        p.targets[0].image.base = Base::Oci {
            reference: "php:8.4-fpm".into(),
            digest: Some("sha256:abc".into()),
        };
        assert!(has(&issues(&p), "targets[0].image.base.digest"));
    }

    #[test]
    fn file_modes() {
        let mut p = sample_plan();
        p.targets[0].image.files[0].mode = 0o17777;
        assert!(has(&issues(&p), "targets[0].image.files[0].mode"));
    }

    #[test]
    fn max_layers_bounds() {
        for (n, ok) in [(2, false), (3, true), (10, true), (128, true), (129, false)] {
            let mut p = sample_plan();
            p.targets[0].image.max_layers = Some(n);
            assert_eq!(!has(&issues(&p), "targets[0].image.max_layers"), ok, "max_layers {n}");
        }
    }

    fn errors(plan: &Plan) -> String {
        issues(plan)
            .iter()
            .map(|i| format!("{}: {}", i.at, i.reason))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn stage_references_must_resolve() {
        let mut p = sample_plan();
        p.targets[0].build.base = stage_base("nope");
        let found = errors(&p);
        assert!(
            found.contains("targets[0].build.base") && found.contains("nope"),
            "{found}"
        );

        let mut p = sample_plan();
        p.targets[0]
            .build
            .steps
            .push(copy_from_step("pick", CopySource::Stage("nope".into())));
        let found = errors(&p);
        assert!(
            found.contains("targets[0].build.steps[2].from") && found.contains("nope"),
            "{found}"
        );

        let mut p = sample_plan();
        p.targets[0].build.steps.push(run_with_binds(
            "bound",
            vec![bind(BindSource::Stage("nope".into()), "/", "/mnt")],
        ));
        let found = errors(&p);
        assert!(
            found.contains("targets[0].build.steps[2].binds[0].from") && found.contains("nope"),
            "{found}"
        );

        let mut p = sample_plan();
        p.targets[0].stages.insert("builder".into(), stage_chain(None));
        p.targets[0].build.base = stage_base("builder");
        p.targets[0]
            .build
            .steps
            .push(copy_from_step("pick", CopySource::Stage("builder".into())));
        p.targets[0].build.steps.push(run_with_binds(
            "bound",
            vec![bind(BindSource::Stage("builder".into()), "/", "/mnt")],
        ));
        assert_eq!(issues(&p), vec![]);
    }

    #[test]
    fn stage_cycles_are_refused() {
        let mut p = sample_plan();
        p.targets[0].stages.insert("a".into(), stage_chain(Some("b")));
        p.targets[0].stages.insert("b".into(), stage_chain(Some("a")));
        let found = errors(&p);
        assert!(found.contains("cycle"), "{found}");

        let mut p = sample_plan();
        let mut own = stage_chain(None);
        own.steps.push(copy_from_step("pick", CopySource::Stage("own".into())));
        p.targets[0].stages.insert("own".into(), own);
        p.targets[0]
            .build
            .steps
            .push(copy_from_step("pick", CopySource::Stage("own".into())));
        let found = errors(&p);
        assert!(found.contains("cycle"), "{found}");

        let mut p = sample_plan();
        p.targets[0].stages.insert("a".into(), stage_chain(None));
        p.targets[0].stages.insert("b".into(), stage_chain(Some("a")));
        p.targets[0].build.base = stage_base("b");
        p.targets[0]
            .build
            .steps
            .push(copy_from_step("pick", CopySource::Stage("a".into())));
        assert_eq!(issues(&p), vec![]);
    }

    #[test]
    fn stage_names_follow_step_name_rule() {
        let mut p = sample_plan();
        p.targets[0].stages.insert("Builder".into(), stage_chain(None));
        assert!(has(&issues(&p), "targets[0].stages.Builder"));
        let mut p = sample_plan();
        p.targets[0].stages.insert("builder".into(), stage_chain(None));
        p.targets[0].stages.insert("0".into(), stage_chain(None));
        assert_eq!(issues(&p), vec![]);
    }

    #[test]
    fn stage_chains_are_validated() {
        let mut p = sample_plan();
        let mut c = stage_chain(None);
        c.steps.push(write_step(&["relative"], vec![], "0:0"));
        p.targets[0].stages.insert("builder".into(), c);
        assert!(has(&issues(&p), "targets[0].stages.builder.steps[0].dirs[0]"));
    }

    #[test]
    fn write_step_paths_are_absolute() {
        let mut p = sample_plan();
        p.targets[0].build.steps.push(write_step(&["app"], vec![], "0:0"));
        assert!(has(&issues(&p), "targets[0].build.steps[2].dirs[0]"));

        let mut p = sample_plan();
        let file = GeneratedFile {
            path: "/etc/../x".into(),
            content: "x".into(),
            mode: 0o644,
            name_in_dir: None,
        };
        p.targets[0].build.steps.push(write_step(&[], vec![file], "0:0"));
        assert!(has(&issues(&p), "targets[0].build.steps[2].files[0].path"));

        let mut p = sample_plan();
        let file = GeneratedFile {
            path: "/x".into(),
            content: "x".into(),
            mode: 0o10000,
            name_in_dir: None,
        };
        p.targets[0].build.steps.push(write_step(&[], vec![file], "0:0"));
        assert!(has(&issues(&p), "targets[0].build.steps[2].files[0].mode"));

        for bad in ["", "a/b", ".."] {
            let mut p = sample_plan();
            let file = GeneratedFile {
                path: "/x".into(),
                content: "x".into(),
                mode: 0o644,
                name_in_dir: Some(bad.into()),
            };
            p.targets[0].build.steps.push(write_step(&[], vec![file], "0:0"));
            assert!(
                has(&issues(&p), "targets[0].build.steps[2].files[0].name_in_dir"),
                "{bad:?}"
            );
        }

        let mut p = sample_plan();
        p.targets[0].build.steps.push(write_step(&["/app"], vec![], "0:0"));
        assert_eq!(issues(&p), vec![]);
        assert_eq!(p.targets[0].build.steps[2].kind(), "write");
        assert_eq!(p.targets[0].build.steps[2].name(), "write");
    }

    #[test]
    fn name_owners_are_accepted() {
        for (owner, ok) in [
            ("node", true),
            ("node:node", true),
            ("1000:staff", true),
            ("node:1000", true),
            ("1000", true),
            ("0:0", true),
            ("a b", false),
            ("x:y:z", false),
            ("", false),
            ("node:", false),
            ("2147483648:0", false),
        ] {
            let mut p = sample_plan();
            if let Step::Inputs { owner: o, .. } = &mut p.targets[0].build.steps[0] {
                *o = owner.into();
            }
            assert_eq!(issues(&p).is_empty(), ok, "owner {owner:?}");
        }
        let mut p = sample_plan();
        p.targets[0]
            .build
            .steps
            .push(copy_from_step("pick", CopySource::Target("web".into())));
        if let Step::CopyFrom { owner, .. } = &mut p.targets[0].build.steps[2] {
            *owner = "www-data:www-data".into();
        }
        p.targets[0].build.steps.push(write_step(&["/app"], vec![], "node"));
        assert_eq!(issues(&p), vec![]);
    }

    #[test]
    fn inputs_mode_is_bounded() {
        for (mode, ok) in [(0o7777, true), (0o10000, false)] {
            let mut p = sample_plan();
            if let Step::Inputs { mode: m, .. } = &mut p.targets[0].build.steps[0] {
                *m = Some(mode);
            }
            assert_eq!(!has(&issues(&p), "targets[0].build.steps[0].mode"), ok, "mode {mode:o}");
        }
    }

    #[test]
    fn exposed_ports_shape() {
        for (port, ok) in [
            ("80/tcp", true),
            ("53/udp", true),
            ("9000/sctp", true),
            ("80", false),
            ("http/tcp", false),
            ("70000/tcp", false),
            ("0/tcp", false),
            ("80/TCP", false),
        ] {
            let mut p = sample_plan();
            p.targets[0].image.config.exposed_ports = vec![port.into()];
            assert_eq!(issues(&p).is_empty(), ok, "port {port:?}");
        }
    }

    #[test]
    fn image_config_workdir_and_user_may_be_empty() {
        let mut p = sample_plan();
        p.targets[0].image.config.workdir = String::new();
        p.targets[0].image.config.user = String::new();
        assert_eq!(issues(&p), vec![]);
        let mut p = sample_plan();
        p.targets[0].image.config.workdir = "rel".into();
        assert!(has(&issues(&p), "targets[0].image.config.workdir"));
    }

    #[test]
    fn image_config_docker_fields() {
        let mut p = sample_plan();
        let c = &mut p.targets[0].image.config;
        c.entrypoint = Some(vec!["/docker-entrypoint.sh".into()]);
        c.cmd = Some(vec![]);
        c.volumes = vec!["/data".into()];
        c.healthcheck = Some(Healthcheck {
            test: vec!["CMD-SHELL".into(), "curl -f localhost".into()],
            interval_ns: Some(30_000_000_000),
            timeout_ns: None,
            start_period_ns: None,
            start_interval_ns: None,
            retries: Some(3),
        });
        assert_eq!(issues(&p), vec![]);

        let mut p = sample_plan();
        p.targets[0].image.config.volumes = vec!["data".into()];
        assert!(has(&issues(&p), "targets[0].image.config.volumes[0]"));

        let mut p = sample_plan();
        p.targets[0].image.config.healthcheck = Some(Healthcheck {
            test: vec![],
            interval_ns: None,
            timeout_ns: None,
            start_period_ns: None,
            start_interval_ns: None,
            retries: None,
        });
        assert!(has(&issues(&p), "targets[0].image.config.healthcheck.test"));
    }

    #[test]
    fn bind_targets_and_sources() {
        let mut p = sample_plan();
        p.targets[0]
            .build
            .steps
            .push(run_with_binds("bound", vec![bind(BindSource::Context, ".", "mnt")]));
        assert!(has(&issues(&p), "targets[0].build.steps[2].binds[0].target"));

        let mut p = sample_plan();
        p.targets[0]
            .build
            .steps
            .push(run_with_binds("bound", vec![bind(BindSource::Context, "../x", "/mnt")]));
        assert!(has(&issues(&p), "targets[0].build.steps[2].binds[0].source"));

        let mut p = sample_plan();
        let mut b = bind(BindSource::Context, "src", "/mnt");
        b.exclude = vec!["/abs".into()];
        p.targets[0].build.steps.push(run_with_binds("bound", vec![b]));
        assert!(has(&issues(&p), "targets[0].build.steps[2].binds[0].exclude[0]"));

        let mut p = sample_plan();
        p.targets[0].build.steps.push(run_with_binds(
            "bound",
            vec![
                bind(BindSource::Context, ".", "/mnt/ctx"),
                bind(
                    BindSource::Image {
                        reference: "golang:1.25".into(),
                        digest: None,
                    },
                    "/usr/local/go",
                    "/mnt/go",
                ),
            ],
        ));
        assert_eq!(issues(&p), vec![]);
    }

    #[test]
    fn copy_from_image_digest_shape() {
        let mut p = sample_plan();
        p.targets[0].build.steps.push(copy_from_step(
            "pick",
            CopySource::Image {
                reference: "nginx:1.27".into(),
                digest: Some("sha256:abc".into()),
            },
        ));
        assert!(has(&issues(&p), "targets[0].build.steps[2].from.digest"));
        let mut p = sample_plan();
        p.targets[0].build.steps.push(copy_from_step(
            "pick",
            CopySource::Image {
                reference: "nginx:1.27".into(),
                digest: Some(format!("sha256:{}", "a".repeat(64))),
            },
        ));
        assert_eq!(issues(&p), vec![]);
    }

    #[test]
    fn new_fields_round_trip_and_hide_their_defaults() {
        let mut p = sample_plan();
        p.targets[0].stages.insert("builder".into(), stage_chain(None));
        p.targets[0].build.steps.push(write_step(&["/app"], vec![], "0:0"));
        p.targets[0]
            .build
            .steps
            .push(run_with_binds("bound", vec![bind(BindSource::Context, ".", "/mnt")]));
        if let Step::Inputs {
            layout, ignore, mode, ..
        } = &mut p.targets[0].build.steps[0]
        {
            *layout = InputsLayout::Docker;
            *ignore = IgnoreRules::Docker;
            *mode = Some(0o755);
        }
        p.targets[0].image.config.exposed_ports = vec!["80/tcp".into()];
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Plan>(&json).unwrap(), p);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["targets"][0]["build"]["steps"][0]["layout"], "docker");
        assert_eq!(v["targets"][0]["build"]["steps"][0]["ignore"], "docker");
        assert_eq!(v["targets"][0]["build"]["steps"][2]["kind"], "write");
        assert_eq!(v["targets"][0]["build"]["steps"][3]["binds"][0]["from"], "context");

        let v = serde_json::to_value(sample_plan()).unwrap();
        let t = &v["targets"][0];
        assert!(t.get("stages").is_none());
        for key in ["layout", "ignore", "mode"] {
            assert!(t["build"]["steps"][0].get(key).is_none(), "{key}");
        }
        assert!(t["build"]["steps"][1].get("binds").is_none());
        for key in ["entrypoint", "cmd", "exposed_ports", "healthcheck", "volumes"] {
            assert!(t["image"]["config"].get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn helper_predicates() {
        assert!(is_name("deps-inputs"));
        assert!(is_name("user-build-1"));
        assert!(!is_name(""));
        assert!(!is_name(&"a".repeat(65)));
        assert!(is_relative_path("."));
        assert!(is_relative_path("services/api"));
        assert!(!is_relative_path("/abs"));
        assert!(!is_relative_path("a/../b"));
    }
}

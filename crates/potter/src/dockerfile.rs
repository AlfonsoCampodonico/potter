//! `-f <Dockerfile>`: the Dockerfile frontend's plan (design §5). The bases resolve now, at plan
//! time, so the plan pins every image it reads; lowering itself is pure.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use kiln_oci::{ImageConfig, Platform};
use kiln_registry::DockerConfig;
use kiln_store::Store;
use potter_dockerfile::{BaseConfig, BaseConfigs, LowerOptions};
use potter_exec::base::KnownBases;
use potter_plan::{Healthcheck, Plan, Step, Target, sanitize};

/// The most a Dockerfile or a `.dockerignore` may hold.
const MAX_FILE: u64 = 1 << 20;
/// The target's name when no `--target` gives one.
pub const DEFAULT_TARGET: &str = "app";

/// The flags of a Dockerfile build.
#[derive(Debug, Clone)]
pub struct DockerfileArgs {
    /// The Dockerfile, relative to the working directory.
    pub file: PathBuf,
    /// The build context.
    pub context: PathBuf,
    pub stage: Option<String>,
    /// `KEY=VALUE`, or `KEY` for the value in potter's environment.
    pub build_args: Vec<String>,
    /// The target's name (default [`DEFAULT_TARGET`]).
    pub target: Option<String>,
    /// The `--secret` flags: only their ids matter here.
    pub secrets: Vec<String>,
}

/// A failure, with the exit code it ends potter with.
#[derive(Debug)]
pub struct CliError {
    pub message: String,
    pub code: u8,
}

impl CliError {
    fn new(message: impl Into<String>, code: u8) -> Self {
        CliError {
            message: message.into(),
            code,
        }
    }
}

/// Dockerfile-derived text for one line of stderr: every control character escaped, newlines and
/// tabs too, so that a hostile Dockerfile can neither colour the terminal nor forge a line.
pub fn one_line(s: &str) -> String {
    sanitize(&s.replace('\n', "\\n").replace('\t', "\\t"))
}

/// The plan of the Dockerfile `args` names, with the warnings to print: the bases resolved for
/// `platform` (their configs kept in `store`), lowered, and validated.
pub fn plan_dockerfile(
    args: &DockerfileArgs,
    store: &Store,
    platform: &Platform,
    auth: DockerConfig,
    known: Option<&KnownBases>,
) -> Result<(Plan, Vec<String>), CliError> {
    let context = canonical_context(&args.context)?;
    let inside = inside_context(&args.file, &args.context, &context)?;
    let text = read_dockerfile(&args.file, &context, inside)?;
    let dockerignore = dockerignore(&args.file, &context, inside)?;
    let opts = LowerOptions {
        name: args.target.clone().unwrap_or_else(|| DEFAULT_TARGET.into()),
        root: ".".into(),
        build_args: build_args(&args.build_args)?,
        stage: args.stage.clone(),
        platform: platform.to_string(),
        dockerignore,
    };
    let dockerfile_error = |e: &dyn std::fmt::Display| CliError::new(one_line(&e.to_string()), 2);
    let df = potter_dockerfile::parse(&text).map_err(|e| dockerfile_error(&e))?;
    let configs = resolve_bases(&df, &opts, store, platform, auth, known)?;
    let lowered = potter_dockerfile::lower(&df, &opts, &configs).map_err(|e| dockerfile_error(&e))?;
    let mut target = lowered.target;
    let supplied = secret_ids(&args.secrets);
    drop_unsupplied_secrets(&mut target, &lowered.optional_secrets, &supplied);
    let mut warnings = lowered.warnings;
    warnings.extend(unsupported_config_warnings(&target));
    let plan = Plan::new(vec![target]);
    potter_plan::validate(&plan).map_err(|e| CliError::new(format!("Dockerfile: {}", one_line(&e.to_string())), 2))?;
    Ok((plan, warnings))
}

/// The config of every base the Dockerfile's chosen stage needs, resolved for `platform` and kept in
/// `store`.
pub fn resolve_bases(
    df: &potter_dockerfile::Dockerfile,
    opts: &LowerOptions,
    store: &Store,
    platform: &Platform,
    auth: DockerConfig,
    known: Option<&KnownBases>,
) -> Result<BaseConfigs, CliError> {
    let refs = potter_dockerfile::bases(df, opts).map_err(|e| CliError::new(one_line(&e.to_string()), 2))?;
    let mut configs = BaseConfigs::new();
    for (line, reference) in refs {
        let failed =
            |e: potter_exec::BuildError| CliError::new(one_line(&format!("Dockerfile:{line}: {e}")), e.exit_code());
        let (digest, config) =
            potter_exec::base::resolve_config_known(store, &reference, platform, auth.clone(), known)
                .map_err(failed)?;
        let raw = potter_exec::base::stored_config(store, &digest).map_err(failed)?;
        configs.insert(reference, base_config(digest, &config, &raw));
    }
    Ok(configs)
}

/// The first `RUN` of `plan` that mounts a secret no `--secret` supplies, as the error to exit with.
pub fn missing_secret(plan: &Plan, supplied: &BTreeSet<String>) -> Option<CliError> {
    plan.targets.iter().flat_map(steps).find_map(|step| match step {
        Step::Run { name, secrets, .. } => secrets.iter().find(|s| !supplied.contains(&s.id)).map(|s| {
            CliError::new(
                format!(
                    "step {name} needs the secret {}: pass --secret id={},src=<file>",
                    s.id, s.id
                ),
                2,
            )
        }),
        _ => None,
    })
}

/// Every build step of `t`: its stages' and its own.
fn steps(t: &Target) -> impl Iterator<Item = &Step> {
    t.stages.values().chain([&t.build]).flat_map(|c| c.steps.iter())
}

/// The build context, canonical: it must be a directory (exit 2 otherwise).
fn canonical_context(context: &Path) -> Result<PathBuf, CliError> {
    let shown = context.display();
    let canonical = context
        .canonicalize()
        .map_err(|e| CliError::new(format!("{shown}: the build context: {e}"), 2))?;
    if !canonical.is_dir() {
        return Err(CliError::new(
            format!("{shown}: the build context is not a directory"),
            2,
        ));
    }
    Ok(canonical)
}

/// The directory `file` sits in, canonical.
fn canonical_dir(file: &Path) -> Result<PathBuf, CliError> {
    let dir = match file.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    dir.canonicalize()
        .map_err(|e| CliError::new(format!("{}: {e}", file.display()), 2))
}

/// `path` made absolute against the working directory, with `.` and `..` removed and no symlink
/// resolved.
fn lexical(path: &Path) -> Result<PathBuf, CliError> {
    use std::path::Component;
    let abs = std::path::absolute(path).map_err(|e| CliError::new(format!("{}: {e}", path.display()), 2))?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Whether the Dockerfile's path, as written, lies in the context (symlinks not followed).
fn lexically_inside(file: &Path, context: &Path) -> Result<bool, CliError> {
    Ok(lexical(file)?.starts_with(lexical(context)?))
}

/// Whether the Dockerfile lies in the context however the two paths are spelled: its path as
/// written under the context as written or under the canonical context (`canonical`), or its
/// directory, canonical, under the canonical context. Outside only when outside by every measure,
/// so that a symlinked spelling of either path cannot loosen the P8 roots.
fn inside_context(file: &Path, context: &Path, canonical: &Path) -> Result<bool, CliError> {
    if lexically_inside(file, context)? || lexical(file)?.starts_with(canonical) {
        return Ok(true);
    }
    // A directory that does not resolve holds no Dockerfile to read.
    Ok(canonical_dir(file).is_ok_and(|dir| dir.starts_with(canonical)))
}

/// For a build elsewhere: the Dockerfile's path in the context, and the `.dockerignore` that
/// applies. A Dockerfile outside the context cannot be sent.
pub fn in_context(file: &Path, context: &Path) -> Result<(String, Option<String>), CliError> {
    let canonical = canonical_context(context)?;
    let outside = || {
        CliError::new(
            format!(
                "-f {}: a remote build needs its Dockerfile inside the context",
                file.display()
            ),
            2,
        )
    };
    if !inside_context(file, context, &canonical)? {
        return Err(outside());
    }
    let ignore = dockerignore(file, &canonical, true)?;
    let rel = lexical(file)?;
    let rel = rel
        .strip_prefix(lexical(context)?)
        .or_else(|_| rel.strip_prefix(&canonical))
        .map_err(|_| outside())?;
    Ok((rel.to_str().ok_or_else(outside)?.to_string(), ignore))
}

/// Where the Dockerfile and the `.dockerignore` beside it may resolve: under the context when the
/// Dockerfile is named inside it (any symlink on the way counts); else the Dockerfile anywhere (as
/// `docker build -f` does) and the `.dockerignore` under the context or the Dockerfile's directory.
fn roots(file: &Path, context: &Path, inside: bool, dockerignore: bool) -> Result<Vec<PathBuf>, CliError> {
    Ok(match (inside, dockerignore) {
        (true, _) => vec![context.to_path_buf()],
        (false, false) => Vec::new(),
        (false, true) => vec![context.to_path_buf(), canonical_dir(file)?],
    })
}

/// The Dockerfile's text (P8: see [`roots`]).
fn read_dockerfile(file: &Path, context: &Path, inside: bool) -> Result<String, CliError> {
    read_bounded(file, &roots(file, context, inside, false)?)?
        .ok_or_else(|| CliError::new(format!("{}: no such Dockerfile", file.display()), 2))
}

/// The `.dockerignore` text: `<Dockerfile>.dockerignore` beside the Dockerfile wins over
/// `<context>/.dockerignore`, which may not resolve out of the context (P8).
fn dockerignore(file: &Path, context: &Path, inside: bool) -> Result<Option<String>, CliError> {
    if let Some(name) = file.file_name() {
        let mut beside = name.to_os_string();
        beside.push(".dockerignore");
        let roots = roots(file, context, inside, true)?;
        if let Some(text) = read_bounded(&file.with_file_name(beside), &roots)? {
            return Ok(Some(text));
        }
    }
    read_bounded(&context.join(".dockerignore"), &[context.to_path_buf()])
}

/// `path` read whole, at most [`MAX_FILE`]; `None` when it does not exist. It must be a regular
/// file that resolves (through any symlink on its path) under one of `roots`, or anywhere when
/// `roots` is empty. A path
/// mistake exits 2; a read that fails part way exits 4.
fn read_bounded(path: &Path, roots: &[PathBuf]) -> Result<Option<String>, CliError> {
    let shown = path.display();
    let refuse = |why: String| CliError::new(format!("{shown}: {why}"), 2);
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(refuse(e.to_string())),
        Ok(_) if roots.is_empty() => {}
        Ok(_) => {
            let target = path
                .canonicalize()
                .map_err(|e| refuse(format!("a symlink that does not resolve ({e})")))?;
            if !roots.iter().any(|r| target.starts_with(r)) {
                return Err(refuse(
                    "a symlink out of the build context, which potter never follows".into(),
                ));
            }
        }
    }
    // Non-blocking, so that a FIFO swapped in cannot hang the open; regular files ignore it.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| refuse(e.to_string()))?;
    let meta = file.metadata().map_err(|e| refuse(e.to_string()))?;
    if !meta.is_file() {
        return Err(refuse("not a regular file".into()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| CliError::new(format!("{shown}: {e}"), 4))?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(refuse("larger than 1 MiB".into()));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| refuse("not UTF-8".into()))
}

/// `--build-arg` flags: `KEY=VALUE`, or `KEY` for its value in the environment (left out when
/// unset, as `docker build` does).
fn build_args(flags: &[String]) -> Result<BTreeMap<String, String>, CliError> {
    let mut out = BTreeMap::new();
    for flag in flags {
        let (key, value) = match flag.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => match std::env::var_os(flag) {
                None => (flag.as_str(), None),
                Some(v) => (
                    flag.as_str(),
                    Some(
                        v.into_string()
                            .map_err(|_| CliError::new(format!("--build-arg {flag}: the value is not UTF-8"), 2))?,
                    ),
                ),
            },
        };
        if key.is_empty() {
            return Err(CliError::new(
                format!("--build-arg {flag:?}: expected KEY=VALUE or KEY"),
                2,
            ));
        }
        if let Some(v) = value {
            out.insert(key.to_string(), v);
        }
    }
    Ok(out)
}

/// The ids `--secret id=<id>,src=<file>` flags name; the flags are checked when the build reads them.
fn secret_ids(flags: &[String]) -> BTreeSet<String> {
    flags
        .iter()
        .flat_map(|f| f.split(','))
        .filter_map(|part| part.strip_prefix("id="))
        .map(str::to_string)
        .collect()
}

/// BuildKit skips a secret mount that is not `required` when no secret is supplied; so does potter.
fn drop_unsupplied_secrets(target: &mut Target, optional: &BTreeSet<String>, supplied: &BTreeSet<String>) {
    for chain in target.stages.values_mut().chain([&mut target.build]) {
        for step in &mut chain.steps {
            if let Step::Run { secrets, .. } = step {
                secrets.retain(|s| !optional.contains(&s.id) || supplied.contains(&s.id));
            }
        }
    }
}

/// One warning per image config field the image sets that kiln-oci cannot write yet.
fn unsupported_config_warnings(target: &Target) -> Vec<String> {
    let c = &target.image.config;
    potter_exec::assemble::UNSUPPORTED_CONFIG_FIELDS
        .iter()
        .filter_map(|&field| {
            let (set, instruction) = match field {
                "ExposedPorts" => (!c.exposed_ports.is_empty(), "EXPOSE"),
                "Healthcheck" => (c.healthcheck.is_some(), "HEALTHCHECK"),
                "Volumes" => (!c.volumes.is_empty(), "VOLUME"),
                // Only ever inherited from a base (and only Windows reads it): nothing to warn about.
                "ArgsEscaped" => (false, field),
                _ => (true, field),
            };
            set.then(|| {
                format!(
                    "{instruction} is not written to the kiln image's config yet (kiln-oci lacks the {field} field); \
                     an image written with --output has it"
                )
            })
        })
        .collect()
}

/// What lowering needs of a base's config: `config` as kiln-oci reads it, and from `raw` (the
/// same config as JSON) the Docker fields kiln-oci does not carry.
fn base_config(digest: String, config: &ImageConfig, raw: &serde_json::Value) -> BaseConfig {
    let c = config.config.clone().unwrap_or_default();
    let docker = &raw["config"];
    let keys = |v: &serde_json::Value| -> Vec<String> {
        v.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
    };
    // A base's triggers are refused, never ignored: anything there that is not a list of strings
    // still counts as one.
    let onbuild = match &docker["OnBuild"] {
        serde_json::Value::Null => Vec::new(),
        serde_json::Value::Array(a) => a
            .iter()
            .map(|t| t.as_str().map_or_else(|| t.to_string(), str::to_string))
            .collect(),
        other => vec![other.to_string()],
    };
    BaseConfig {
        digest,
        env: c
            .env
            .unwrap_or_default()
            .iter()
            .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
            .collect(),
        workdir: c.working_dir.filter(|w| !w.is_empty()),
        user: c.user.filter(|u| !u.is_empty()),
        entrypoint: c.entrypoint,
        cmd: c.cmd,
        exposed_ports: keys(&docker["ExposedPorts"]),
        labels: c.labels.unwrap_or_default(),
        stop_signal: c.stop_signal.filter(|s| !s.is_empty()),
        healthcheck: healthcheck(&docker["Healthcheck"]),
        volumes: keys(&docker["Volumes"]),
        onbuild,
    }
}

/// A Docker `Healthcheck` config; `None` when it names no test (the image has none).
fn healthcheck(v: &serde_json::Value) -> Option<Healthcheck> {
    let test: Vec<String> = v["Test"]
        .as_array()?
        .iter()
        .filter_map(|t| t.as_str())
        .map(str::to_string)
        .collect();
    if test.is_empty() {
        return None;
    }
    let ns = |k: &str| v[k].as_u64().filter(|&n| n > 0);
    Some(Healthcheck {
        test,
        interval_ns: ns("Interval"),
        timeout_ns: ns("Timeout"),
        start_period_ns: ns("StartPeriod"),
        start_interval_ns: ns("StartInterval"),
        retries: v["Retries"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kiln_config(json: &serde_json::Value) -> ImageConfig {
        serde_json::from_value(json.clone()).unwrap()
    }

    #[test]
    fn a_base_config_keeps_the_docker_fields_kiln_oci_drops() {
        let raw = serde_json::json!({
            "architecture": "amd64", "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []},
            "config": {
                "Env": ["PATH=/bin", "B=2=3", "junk"],
                "WorkingDir": "/w", "User": "", "Cmd": ["sh"],
                "Labels": {"l": "1"},
                "ExposedPorts": {"80/tcp": {}, "53/udp": {}},
                "Volumes": {"/data": {}},
                "Healthcheck": {"Test": ["CMD", "true"], "Interval": 30000000000u64, "Retries": 3},
                "OnBuild": ["RUN x"]
            }
        });
        let b = base_config("sha256:x".into(), &kiln_config(&raw), &raw);
        assert_eq!(b.env, [("PATH".into(), "/bin".into()), ("B".into(), "2=3".into())]);
        assert_eq!((b.workdir.as_deref(), b.user.as_deref()), (Some("/w"), None));
        assert_eq!(b.cmd, Some(vec!["sh".to_string()]));
        assert_eq!(b.exposed_ports, ["53/udp", "80/tcp"]);
        assert_eq!(b.volumes, ["/data"]);
        let h = b.healthcheck.unwrap();
        assert_eq!(
            (h.test, h.interval_ns, h.timeout_ns, h.retries),
            (
                vec!["CMD".to_string(), "true".to_string()],
                Some(30_000_000_000),
                None,
                Some(3)
            )
        );
        assert_eq!(b.onbuild, ["RUN x"]);
    }

    #[test]
    fn an_inherited_args_escaped_gives_no_warning() {
        let raw = serde_json::json!({
            "architecture": "amd64", "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []},
            "config": {"Cmd": ["cmd", "/S", "/C", "x"], "ArgsEscaped": true}
        });
        let df = potter_dockerfile::parse("FROM base\nRUN true\n").unwrap();
        let opts = LowerOptions {
            name: DEFAULT_TARGET.into(),
            root: ".".into(),
            build_args: BTreeMap::new(),
            stage: None,
            platform: "linux/amd64".into(),
            dockerignore: None,
        };
        let mut configs = BaseConfigs::new();
        for (_, reference) in potter_dockerfile::bases(&df, &opts).unwrap() {
            configs.insert(reference, base_config("sha256:x".into(), &kiln_config(&raw), &raw));
        }
        let lowered = potter_dockerfile::lower(&df, &opts, &configs).unwrap();
        assert_eq!(unsupported_config_warnings(&lowered.target), Vec::<String>::new());
        assert!(lowered.warnings.is_empty(), "{:?}", lowered.warnings);
    }

    #[test]
    fn malformed_onbuild_still_counts_as_a_trigger() {
        let raw = serde_json::json!({
            "architecture": "amd64", "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []},
            "config": {"OnBuild": "RUN x"}
        });
        assert!(!base_config("d".into(), &kiln_config(&raw), &raw).onbuild.is_empty());
    }

    #[test]
    fn build_args_take_values_from_the_flag_or_the_environment() {
        // SAFETY-free: a variable name no other test reads.
        let key = "POTTER_TEST_BUILD_ARG_UNSET_7f3a";
        let args = build_args(&["A=1".into(), "B=".into(), key.into()]).unwrap();
        assert_eq!(args.get("A").map(String::as_str), Some("1"));
        assert_eq!(args.get("B").map(String::as_str), Some(""));
        assert!(!args.contains_key(key), "an unset KEY is left out");
        assert_eq!(build_args(&["=1".into()]).unwrap_err().code, 2);
    }

    #[test]
    fn one_line_escapes_newlines_and_terminal_controls() {
        let s = one_line("Dockerfile:2: a\nb\t\u{1b}[31m");
        assert!(s.starts_with("Dockerfile:2: "));
        assert!(!s.contains(['\n', '\t', '\u{1b}']), "{s:?}");
    }

    #[test]
    fn inside_the_context_is_decided_without_following_symlinks() {
        assert!(lexically_inside(Path::new("/c/sub/../Dockerfile"), Path::new("/c/./")).unwrap());
        assert!(lexically_inside(Path::new("/c/link/Dockerfile"), Path::new("/c")).unwrap());
        assert!(!lexically_inside(Path::new("/c/../d/Dockerfile"), Path::new("/c")).unwrap());
        assert!(!lexically_inside(Path::new("/cc/Dockerfile"), Path::new("/c")).unwrap());
        // However the two paths are spelled: the context through a symlink and the Dockerfile by
        // its real path, or the other way round.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical = real.canonicalize().unwrap();
        assert!(inside_context(&real.join("Dockerfile"), &link, &canonical).unwrap());
        assert!(inside_context(&link.join("Dockerfile"), &real, &canonical).unwrap());
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        assert!(!inside_context(&other.join("Dockerfile"), &link, &canonical).unwrap());
    }

    #[test]
    fn secret_ids_are_read_from_the_flags() {
        let ids = secret_ids(&["id=a,src=/x".into(), "src=/y,id=b".into()]);
        assert_eq!(ids, BTreeSet::from(["a".to_string(), "b".to_string()]));
    }
}

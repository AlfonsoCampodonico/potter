//! Lowering (design §3): a parsed Dockerfile, the build options and the resolved base configs become one
//! plan target. Behaviour the design leaves open follows BuildKit v0.34 `frontend/dockerfile/dockerfile2llb`
//! and `instructions`.
//!
//! - `mod.rs`: the public API, the stage table (names, bases, the sources each stage reads, reachability),
//!   the per-stage state and the instruction dispatch.
//! - `run.rs`: `RUN` (commands, heredocs, `--mount`, `--network`).
//! - `copy.rs`: `COPY` and `ADD`, `.dockerignore`.
//! - `config.rs`: `ARG`, `ENV`, `WORKDIR` and the instructions that only change the image config.
//! - `util.rs`: flags, paths and small parsers shared by the above.

mod config;
mod copy;
mod run;
mod util;

use std::collections::{BTreeMap, BTreeSet};

use potter_plan::{Base, Chain, Healthcheck, Image, ImageConfig, Step, Target};

use crate::error::LowerError;
use crate::expand::{self, Vars};
use crate::syntax::{Args, Dockerfile, Instruction, Keyword};

use util::Flags;

/// BuildKit's default `PATH` for Linux, set when the base image has none.
pub(crate) const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const SCRATCH: &str = "scratch";
const DEFAULT_SHELL: [&str; 2] = ["/bin/sh", "-c"];
/// Build args BuildKit passes to every `RUN` without an `ARG` (matched without regard to case).
const PROXY_ARGS: [&str; 5] = ["http_proxy", "https_proxy", "ftp_proxy", "no_proxy", "all_proxy"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerOptions {
    /// The target's name.
    pub name: String,
    /// The build context, relative to the repository root.
    pub root: String,
    pub build_args: BTreeMap<String, String>,
    /// The stage to build (`--stage`); the last stage when `None`.
    pub stage: Option<String>,
    /// The build platform, `os/arch[/variant]`.
    pub platform: String,
    /// The `.dockerignore` text, when there is one.
    pub dockerignore: Option<String>,
}

/// The parts of a base image's config lowering needs, with its manifest digest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseConfig {
    pub digest: String,
    pub env: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    /// Each `"<port>/<proto>"`.
    pub exposed_ports: Vec<String>,
    pub labels: BTreeMap<String, String>,
    pub stop_signal: Option<String>,
    pub healthcheck: Option<Healthcheck>,
    pub volumes: Vec<String>,
    pub onbuild: Vec<String>,
}

/// Resolved base configs, keyed by the image reference exactly as it reads after expansion.
pub type BaseConfigs = BTreeMap<String, BaseConfig>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lowered {
    pub target: Target,
    pub warnings: Vec<String>,
    /// Ids of secret mounts that are not `required`: the CLI drops their `SecretRef`s when no `--secret`
    /// supplies them, as BuildKit skips the mount.
    pub optional_secrets: BTreeSet<String>,
}

/// Every image the chosen stage needs (`FROM`, `COPY --from=<image>`, bind `from=<image>`), excluding stages
/// and `scratch`, once each, in first-use order, with the line that first uses it.
pub fn bases(df: &Dockerfile, opts: &LowerOptions) -> Result<Vec<(usize, String)>, LowerError> {
    let table = StageTable::new(df, opts)?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut add = |line: usize, reference: &str| {
        if reference != SCRATCH && seen.insert(reference.to_string()) {
            out.push((line, reference.to_string()));
        }
    };
    for (i, stage) in table.stages.iter().enumerate() {
        if !table.reachable[i] {
            continue;
        }
        if let StageBase::Image(r) = &stage.base {
            add(stage.line, r);
        }
        for (line, source) in &stage.sources {
            if let Source::Image(r) = source {
                add(*line, r);
            }
        }
    }
    Ok(out)
}

/// Lower a Dockerfile onto one plan target.
pub fn lower(df: &Dockerfile, opts: &LowerOptions, bases: &BaseConfigs) -> Result<Lowered, LowerError> {
    let table = StageTable::new(df, opts)?;
    let mut cx = Lowerer {
        escape: df.escape,
        opts,
        bases,
        table: &table,
        finished: vec![None; table.stages.len()],
        warnings: Vec::new(),
        optional_secrets: BTreeSet::new(),
        required_secrets: BTreeSet::new(),
        declared: table.declared.clone(),
        dockerignore: copy::dockerignore_patterns(opts.dockerignore.as_deref()),
    };

    let mut stages = BTreeMap::new();
    let mut build = None;
    for i in 0..table.stages.len() {
        if !table.reachable[i] {
            continue;
        }
        let (chain, state) = cx.stage(i)?;
        cx.finished[i] = Some(state);
        if i == table.target {
            build = Some(chain);
        } else {
            stages.insert(table.stages[i].key.clone(), chain);
        }
    }
    let build = build.ok_or_else(|| LowerError::general("internal error: the chosen stage was not lowered"))?;
    let state = cx.finished[table.target]
        .take()
        .ok_or_else(|| LowerError::general("internal error: the chosen stage has no state"))?;

    for key in opts.build_args.keys() {
        let builtin = table.predefined.contains_key(key) || is_proxy_arg(key);
        if !builtin && !cx.declared.contains(key) {
            cx.warnings.push(format!(
                "build arg {key} is not declared by an ARG in the stages built; it has no effect"
            ));
        }
    }
    let optional_secrets = cx.optional_secrets.difference(&cx.required_secrets).cloned().collect();

    let target = Target {
        name: opts.name.clone(),
        root: opts.root.clone(),
        platform: None,
        provider: potter_plan::DOCKERFILE_PROVIDER.into(),
        stages,
        image: Image {
            base: build.base.clone(),
            runtime_steps: Vec::new(),
            export: Vec::new(),
            files: Vec::new(),
            config: state.image_config(),
            processes: BTreeMap::new(),
            services: BTreeMap::new(),
            max_layers: None,
        },
        build,
    };
    Ok(Lowered {
        target,
        warnings: cx.warnings,
        optional_secrets,
    })
}

fn is_proxy_arg(key: &str) -> bool {
    PROXY_ARGS.contains(&key.to_ascii_lowercase().as_str())
}

/// What a stage starts from.
#[derive(Debug, Clone)]
enum StageBase {
    /// An earlier stage, by index.
    Stage(usize),
    Scratch,
    Image(String),
}

/// What `COPY --from` or a bind mount's `from` names.
#[derive(Debug, Clone)]
enum Source {
    Stage(usize),
    Image(String),
}

struct StageInfo<'a> {
    line: usize,
    /// The lowercased `AS` name.
    name: Option<String>,
    /// The plan's name for the stage: its name, else its index.
    key: String,
    base: StageBase,
    commands: &'a [Instruction],
    /// The stages and images this stage reads besides its base, with each instruction's line.
    sources: Vec<(usize, Source)>,
}

/// The Dockerfile's stages, the global ARG scope and which stages the chosen one needs.
struct StageTable<'a> {
    /// The predefined platform ARGs (after `--build-arg` overrides).
    predefined: BTreeMap<String, String>,
    /// The global scope: predefined ARGs, then the ARGs before the first `FROM`.
    global: Vec<(String, String)>,
    /// ARG names declared before the first `FROM`.
    declared: BTreeSet<String>,
    stages: Vec<StageInfo<'a>>,
    target: usize,
    reachable: Vec<bool>,
}

impl<'a> StageTable<'a> {
    fn new(df: &'a Dockerfile, opts: &LowerOptions) -> Result<Self, LowerError> {
        check_syntax(df)?;
        let escape = df.escape;
        let instructions = &df.instructions;
        if instructions.is_empty() {
            return Err(LowerError::general("the Dockerfile cannot be empty"));
        }

        // Instructions before the first FROM may only be ARGs.
        let first_from = instructions.iter().position(|i| i.keyword == Keyword::From);
        let meta_end = first_from.unwrap_or(instructions.len());
        if let Some(ins) = instructions[..meta_end].iter().find(|i| i.keyword != Keyword::Arg) {
            return Err(LowerError::at(ins.line, "no build stage in current context"));
        }
        let Some(first_from) = first_from else {
            return Err(LowerError::general("the Dockerfile contains no stages to build"));
        };

        // FROM instructions and the commands that follow each.
        let mut froms = Vec::new();
        for (i, ins) in instructions.iter().enumerate().skip(first_from) {
            if ins.keyword == Keyword::From {
                froms.push(i);
            }
        }
        let mut names: Vec<Option<String>> = Vec::new();
        let mut words: Vec<&str> = Vec::new();
        for &at in &froms {
            let ins = &instructions[at];
            let (base, name) = from_words(ins)?;
            if let Some(n) = &name
                && names.iter().flatten().any(|m| m == n)
            {
                return Err(LowerError::at(ins.line, format!("duplicate stage name {n}")));
            }
            words.push(base);
            names.push(name);
        }

        // The global scope (BuildKit `defaultArgs`, then `buildMetaArgs`).
        let target_stage = opts
            .stage
            .clone()
            .or_else(|| names.last().cloned().flatten())
            .unwrap_or_else(|| "default".into());
        let mut predefined = expand::predefined(&opts.platform);
        predefined.insert("TARGETSTAGE".into(), target_stage);
        predefined.insert("BUILDOSVERSION".into(), String::new());
        predefined.insert("TARGETOSVERSION".into(), String::new());
        for (k, v) in predefined.iter_mut() {
            if let Some(o) = opts.build_args.get(k) {
                v.clone_from(o);
            }
        }
        let mut global: Vec<(String, String)> = predefined.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut declared = BTreeSet::new();
        for ins in &instructions[..first_from] {
            for (key, default) in config::arg_words(ins)? {
                declared.insert(key.clone());
                let value = match (opts.build_args.get(&key), default) {
                    (Some(v), _) => Some(v.clone()),
                    (None, Some(d)) => Some(expand_word(ins.line, d, &global, escape)?),
                    (None, None) => None,
                };
                if let Some(v) = value {
                    set_var(&mut global, &key, &v);
                }
            }
        }

        let mut stages: Vec<StageInfo> = Vec::new();
        for (index, &at) in froms.iter().enumerate() {
            let ins = &instructions[at];
            let end = froms.get(index + 1).copied().unwrap_or(instructions.len());
            let base_name = expand_word(ins.line, words[index], &global, escape)?;
            if base_name.is_empty() {
                return Err(LowerError::at(
                    ins.line,
                    format!("base name ({}) expands to an empty image name", words[index]),
                ));
            }
            check_from_flags(ins, &global, escape, &opts.platform)?;
            // A stage name only refers to an earlier stage (BuildKit `addState`).
            let base = match names[..index]
                .iter()
                .position(|n| n.as_deref() == Some(base_name.as_str()))
            {
                Some(j) => StageBase::Stage(j),
                None if base_name == SCRATCH => StageBase::Scratch,
                None => StageBase::Image(base_name),
            };
            let commands = &instructions[at + 1..end];
            let mut sources = Vec::new();
            for c in commands {
                for s in command_sources(c, &names, escape)? {
                    sources.push((c.line, s));
                }
            }
            stages.push(StageInfo {
                line: ins.line,
                key: names[index].clone().unwrap_or_else(|| index.to_string()),
                name: names[index].clone(),
                base,
                commands,
                sources,
            });
        }

        let target = match &opts.stage {
            None => stages.len() - 1,
            Some(want) => {
                let want = want.to_ascii_lowercase();
                stages
                    .iter()
                    .position(|s| s.name.as_deref() == Some(want.as_str()))
                    .ok_or_else(|| {
                        let known: Vec<&str> = stages.iter().filter_map(|s| s.name.as_deref()).collect();
                        LowerError::general(format!(
                            "target stage {want} could not be found; the stages are: {}",
                            if known.is_empty() {
                                "(none named)".to_string()
                            } else {
                                known.join(", ")
                            }
                        ))
                    })?
            }
        };

        let mut reachable = vec![false; stages.len()];
        let mut todo = vec![target];
        while let Some(i) = todo.pop() {
            if std::mem::replace(&mut reachable[i], true) {
                continue;
            }
            if let StageBase::Stage(j) = stages[i].base {
                todo.push(j);
            }
            for (_, s) in &stages[i].sources {
                if let Source::Stage(j) = s {
                    todo.push(*j);
                }
            }
        }

        Ok(StageTable {
            predefined,
            global,
            declared,
            stages,
            target,
            reachable,
        })
    }
}

/// Only the default syntax is implemented: `docker/dockerfile` with no tag, `:1` or `:1.x`.
fn check_syntax(df: &Dockerfile) -> Result<(), LowerError> {
    let Some(syntax) = &df.syntax else {
        return Ok(());
    };
    let line = df.syntax_line.unwrap_or(1);
    let reference = syntax.split('@').next().unwrap_or("");
    let reference = reference.strip_prefix("docker.io/").unwrap_or(reference);
    let (name, tag) = reference.split_once(':').unwrap_or((reference, ""));
    let tag_ok = tag.is_empty()
        || tag == "1"
        || tag
            .strip_prefix("1.")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    if name == "docker/dockerfile" && tag_ok {
        Ok(())
    } else {
        Err(LowerError::at(
            line,
            format!("unsupported syntax {syntax}: potter implements only docker/dockerfile:1, the default syntax"),
        ))
    }
}

/// `FROM <image> [AS <name>]`: the unexpanded base word and the lowercased name.
fn from_words(ins: &Instruction) -> Result<(&str, Option<String>), LowerError> {
    let words = match &ins.args {
        Args::Words(w) => w,
        _ => return Err(LowerError::at(ins.line, "FROM requires either one or three arguments")),
    };
    match words.as_slice() {
        [base] => Ok((base, None)),
        [base, kw, name] if kw.eq_ignore_ascii_case("as") => {
            let lower = name.to_ascii_lowercase();
            let mut bytes = lower.bytes();
            let valid = bytes.next().is_some_and(|b| b.is_ascii_lowercase())
                && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
                && lower.len() <= 64;
            if !valid {
                return Err(LowerError::at(
                    ins.line,
                    format!(
                        "invalid name for build stage: {name:?}, name can't start with a number or contain symbols \
                         (and is at most 64 characters)"
                    ),
                ));
            }
            Ok((base, Some(lower)))
        }
        _ => Err(LowerError::at(ins.line, "FROM requires either one or three arguments")),
    }
}

/// `FROM --platform` is accepted only when it is the build platform.
fn check_from_flags(
    ins: &Instruction,
    global: &[(String, String)],
    escape: char,
    platform: &str,
) -> Result<(), LowerError> {
    let mut flags = Flags::new(ins, escape);
    let wanted = flags.string("platform")?;
    flags.finish()?;
    if let Some(raw) = wanted {
        let value = expand_word(ins.line, &raw, global, escape)?;
        if value.is_empty() {
            return Err(LowerError::at(
                ins.line,
                format!("empty platform value from expression {raw}"),
            ));
        }
        if util::normalize_platform(&value) != util::normalize_platform(platform) {
            return Err(LowerError::at(
                ins.line,
                format!(
                    "--platform={value} differs from the build platform {platform}; cross-platform builds are not supported"
                ),
            ));
        }
    }
    Ok(())
}

/// The stages and images an instruction reads: `COPY --from` and `RUN --mount=type=bind,from=…`.
fn command_sources(ins: &Instruction, names: &[Option<String>], escape: char) -> Result<Vec<Source>, LowerError> {
    let mut out = Vec::new();
    match ins.keyword {
        Keyword::Copy => {
            for f in ins.flags.iter().filter(|f| f.name == "from") {
                let value = util::unquote(f.value.as_deref().unwrap_or(""), escape);
                if value.contains('$') {
                    return Err(LowerError::at(
                        ins.line,
                        "variable expansion is not supported for --from, define a new stage with FROM using ARG \
                         from global scope as a workaround",
                    ));
                }
                if value.is_empty() {
                    continue;
                }
                let source = match value.parse::<usize>() {
                    Ok(index) if index < names.len() => Source::Stage(index),
                    Ok(index) => return Err(LowerError::at(ins.line, format!("invalid stage index {index}"))),
                    Err(_) => named_source(&value, names),
                };
                out.push(source);
            }
        }
        Keyword::Run => {
            for f in ins.flags.iter().filter(|f| f.name == "mount") {
                let value = util::unquote(f.value.as_deref().unwrap_or(""), escape);
                let fields = util::mount_fields(&value);
                let ty = fields
                    .iter()
                    .rev()
                    .find(|(k, _)| k == "type")
                    .and_then(|(_, v)| v.as_deref())
                    .unwrap_or("bind");
                let from = fields
                    .iter()
                    .rev()
                    .find(|(k, _)| k == "from")
                    .and_then(|(_, v)| v.clone());
                if let Some(from) = from {
                    if let Some(i) = from.find('$')
                        && i != from.len() - 1
                    {
                        return Err(LowerError::at(
                            ins.line,
                            "'from' doesn't support variable expansion, define alias stage instead",
                        ));
                    }
                    if ty.eq_ignore_ascii_case("bind") && !from.is_empty() {
                        out.push(named_source(&from, names));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(out)
}

/// A stage by its (case-insensitive) name, else an image reference.
fn named_source(value: &str, names: &[Option<String>]) -> Source {
    let lower = value.to_ascii_lowercase();
    match names.iter().position(|n| n.as_deref() == Some(lower.as_str())) {
        Some(j) => Source::Stage(j),
        None => Source::Image(value.to_string()),
    }
}

/// A stage's state while its instructions are lowered (BuildKit's `dispatchState`: the LLB state's env,
/// dir and user, and the image config).
#[derive(Debug, Clone)]
struct State {
    /// What `RUN` sees and expansion reads: the base env, then ENV and ARG values, latest write wins.
    vars: Vec<(String, String)>,
    /// The image config's env: the base env, then ENV.
    env: Vec<(String, String)>,
    /// Empty when neither the base nor the Dockerfile set one.
    workdir: String,
    user: String,
    /// `SHELL`; `None` is `/bin/sh -c`.
    shell: Option<Vec<String>>,
    labels: BTreeMap<String, String>,
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    exposed_ports: BTreeSet<String>,
    stop_signal: Option<String>,
    healthcheck: Option<Healthcheck>,
    volumes: BTreeSet<String>,
}

impl State {
    /// BuildKit's `emptyImage`: `PATH` and a `/` working directory.
    fn scratch() -> Self {
        let env = vec![("PATH".to_string(), DEFAULT_PATH.to_string())];
        State {
            vars: env.clone(),
            env,
            workdir: "/".into(),
            user: String::new(),
            shell: None,
            labels: BTreeMap::new(),
            entrypoint: None,
            cmd: None,
            exposed_ports: BTreeSet::new(),
            stop_signal: None,
            healthcheck: None,
            volumes: BTreeSet::new(),
        }
    }

    fn from_base(c: &BaseConfig) -> Self {
        let mut env = Vec::new();
        for (k, v) in &c.env {
            set_var(&mut env, k, v);
        }
        // BuildKit makes sure PATH is always set, in the config too.
        if !env.iter().any(|(k, _)| k == "PATH") {
            env.push(("PATH".into(), DEFAULT_PATH.into()));
        }
        State {
            vars: env.clone(),
            env,
            workdir: c.workdir.clone().unwrap_or_default(),
            user: c.user.clone().unwrap_or_default(),
            shell: None,
            labels: c.labels.clone(),
            entrypoint: c.entrypoint.clone(),
            cmd: c.cmd.clone(),
            exposed_ports: c.exposed_ports.iter().cloned().collect(),
            stop_signal: c.stop_signal.clone(),
            healthcheck: c.healthcheck.clone(),
            volumes: c.volumes.iter().cloned().collect(),
        }
    }

    fn expand_vars(&self) -> Vars {
        vars_of(&self.vars)
    }

    /// `Run.workdir`: `/` when unset.
    fn run_workdir(&self) -> String {
        if self.workdir.is_empty() {
            "/".into()
        } else {
            self.workdir.clone()
        }
    }

    /// The shell form of a command line: `Shell` under the default shell, else `shell + [text]`.
    fn shell_command(&self, text: &str) -> potter_plan::Command {
        match &self.shell {
            Some(shell) if !is_default_shell(shell) => {
                let mut argv = shell.clone();
                argv.push(text.to_string());
                potter_plan::Command::Argv(argv)
            }
            _ => potter_plan::Command::Shell(text.to_string()),
        }
    }

    /// `shell + [text]`, as the image config stores a shell-form `CMD` or `ENTRYPOINT`.
    fn with_shell(&self, text: &str) -> Vec<String> {
        let mut argv = match &self.shell {
            Some(shell) => shell.clone(),
            None => DEFAULT_SHELL.iter().map(|s| s.to_string()).collect(),
        };
        argv.push(text.to_string());
        argv
    }

    fn image_config(&self) -> ImageConfig {
        ImageConfig {
            env: self.env.iter().cloned().collect(),
            workdir: self.workdir.clone(),
            user: self.user.clone(),
            labels: self.labels.clone(),
            port: None,
            stop_signal: self.stop_signal.clone(),
            entrypoint: self.entrypoint.clone(),
            cmd: self.cmd.clone(),
            exposed_ports: self.exposed_ports.iter().cloned().collect(),
            healthcheck: self.healthcheck.clone(),
            volumes: self.volumes.iter().cloned().collect(),
        }
    }
}

fn is_default_shell(shell: &[String]) -> bool {
    shell.len() == DEFAULT_SHELL.len() && shell.iter().zip(DEFAULT_SHELL).all(|(a, b)| a == b)
}

/// Set `key` in an ordered env list: replace in place, else append.
fn set_var(list: &mut Vec<(String, String)>, key: &str, value: &str) {
    match list.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value.to_string(),
        None => list.push((key.to_string(), value.to_string())),
    }
}

fn vars_of(list: &[(String, String)]) -> Vars {
    Vars::from_pairs(list.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

/// Expand one word against an ordered scope; an expansion error is a `LowerError` at `line`.
fn expand_word(line: usize, word: &str, scope: &[(String, String)], escape: char) -> Result<String, LowerError> {
    expand::expand(word, &vars_of(scope), escape).map_err(|m| LowerError::at(line, m))
}

/// The step name for an instruction: `<keyword>-<line>`, plus a suffix for a second step.
fn step_name(ins: &Instruction, suffix: Option<&str>) -> String {
    let kw = match ins.keyword {
        Keyword::From => "from",
        Keyword::Arg => "arg",
        Keyword::Env => "env",
        Keyword::Run => "run",
        Keyword::Copy => "copy",
        Keyword::Add => "add",
        Keyword::Workdir => "workdir",
        Keyword::User => "user",
        Keyword::Shell => "shell",
        Keyword::Label => "label",
        Keyword::Expose => "expose",
        Keyword::Entrypoint => "entrypoint",
        Keyword::Cmd => "cmd",
        Keyword::Stopsignal => "stopsignal",
        Keyword::Healthcheck => "healthcheck",
        Keyword::Volume => "volume",
        Keyword::Onbuild => "onbuild",
        Keyword::Maintainer => "maintainer",
    };
    match suffix {
        Some(s) => format!("{kw}-{}-{s}", ins.line),
        None => format!("{kw}-{}", ins.line),
    }
}

/// One stage being lowered.
struct StageCx {
    index: usize,
    state: State,
    /// Whether this stage ran `CMD` (an `ENTRYPOINT` then keeps it).
    cmd_set: bool,
    steps: Vec<Step>,
}

struct Lowerer<'a> {
    escape: char,
    opts: &'a LowerOptions,
    bases: &'a BaseConfigs,
    table: &'a StageTable<'a>,
    /// Each lowered stage's final state, for `FROM <stage>`.
    finished: Vec<Option<State>>,
    warnings: Vec<String>,
    optional_secrets: BTreeSet<String>,
    required_secrets: BTreeSet<String>,
    /// Every ARG name declared before the first FROM or in a lowered stage.
    declared: BTreeSet<String>,
    dockerignore: Vec<String>,
}

impl<'a> Lowerer<'a> {
    fn stage(&mut self, i: usize) -> Result<(Chain, State), LowerError> {
        let info = &self.table.stages[i];
        let (base, state) = match &info.base {
            StageBase::Stage(j) => {
                let state = self.finished[*j]
                    .clone()
                    .ok_or_else(|| LowerError::at(info.line, "internal error: base stage not lowered"))?;
                (
                    Base::Stage {
                        name: self.table.stages[*j].key.clone(),
                    },
                    state,
                )
            }
            StageBase::Scratch => (
                Base::Oci {
                    reference: SCRATCH.into(),
                    digest: None,
                },
                State::scratch(),
            ),
            StageBase::Image(reference) => {
                let config = self.base_config(info.line, reference)?;
                if !config.onbuild.is_empty() {
                    return Err(LowerError::at(
                        info.line,
                        format!("base image {reference} has ONBUILD triggers, which potter does not run"),
                    ));
                }
                (
                    Base::Oci {
                        reference: reference.clone(),
                        digest: Some(config.digest.clone()),
                    },
                    State::from_base(config),
                )
            }
        };
        let mut sx = StageCx {
            index: i,
            state,
            cmd_set: false,
            steps: Vec::new(),
        };
        for ins in info.commands {
            self.instruction(&mut sx, ins)?;
        }
        Ok((Chain { base, steps: sx.steps }, sx.state))
    }

    fn base_config(&self, line: usize, reference: &str) -> Result<&'a BaseConfig, LowerError> {
        self.bases
            .get(reference)
            .ok_or_else(|| LowerError::at(line, format!("no resolved config for image {reference}")))
    }

    fn instruction(&mut self, sx: &mut StageCx, ins: &Instruction) -> Result<(), LowerError> {
        match ins.keyword {
            Keyword::From => Err(LowerError::at(ins.line, "internal error: FROM inside a stage")),
            Keyword::Arg => self.arg(sx, ins),
            Keyword::Env => self.env(sx, ins),
            Keyword::Run => self.run(sx, ins),
            Keyword::Copy | Keyword::Add => self.copy(sx, ins),
            Keyword::Workdir => self.workdir(sx, ins),
            Keyword::User => self.user(sx, ins),
            Keyword::Shell => self.shell(sx, ins),
            Keyword::Label => self.label(sx, ins),
            Keyword::Expose => self.expose(sx, ins),
            Keyword::Entrypoint => self.entrypoint(sx, ins),
            Keyword::Cmd => self.cmd(sx, ins),
            Keyword::Stopsignal => self.stopsignal(sx, ins),
            Keyword::Healthcheck => self.healthcheck(sx, ins),
            Keyword::Volume => self.volume(sx, ins),
            Keyword::Onbuild => Err(LowerError::at(ins.line, "ONBUILD is not supported")),
            Keyword::Maintainer => {
                Flags::new(ins, self.escape).finish()?;
                self.warnings.push(format!(
                    "Dockerfile:{}: MAINTAINER is deprecated and ignored (potter does not set the image author)",
                    ins.line
                ));
                Ok(())
            }
        }
    }

    fn expand(&self, ins: &Instruction, word: &str, state: &State) -> Result<String, LowerError> {
        expand::expand(word, &state.expand_vars(), self.escape).map_err(|m| LowerError::at(ins.line, m))
    }

    fn expand_words(&self, ins: &Instruction, text: &str, state: &State) -> Result<Vec<String>, LowerError> {
        expand::expand_words(text, &state.expand_vars(), self.escape).map_err(|m| LowerError::at(ins.line, m))
    }

    /// A stage or image a `COPY --from` / bind `from` names, checked to be built before the current stage.
    fn source(&self, sx: &StageCx, ins: &Instruction, value: &str, by_index: bool) -> Result<Source, LowerError> {
        let names: Vec<Option<String>> = self.table.stages.iter().map(|s| s.name.clone()).collect();
        let source = match value.parse::<usize>() {
            Ok(index) if by_index && index < names.len() => Source::Stage(index),
            Ok(index) if by_index => return Err(LowerError::at(ins.line, format!("invalid stage index {index}"))),
            _ => named_source(value, &names),
        };
        match &source {
            Source::Stage(j) if *j == sx.index => Err(LowerError::at(
                ins.line,
                format!("stage {value} cannot read from itself (circular dependency)"),
            )),
            Source::Stage(j) if *j > sx.index => Err(LowerError::at(
                ins.line,
                format!("stage {value} is defined after this one; it must be defined before it is used"),
            )),
            Source::Image(r) if r == SCRATCH => Err(LowerError::at(ins.line, "there is nothing to read from scratch")),
            _ => Ok(source),
        }
    }
}

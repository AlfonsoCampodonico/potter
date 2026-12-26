//! package.json, package managers and JS runtimes, shared by Node, Bun, Static and Laravel's assets.

use potter_plan::{CatalogRef, Command, Decision, Origin, Step};
use serde_json::Value;

use crate::catalog::{self, BUN, Line, NODE, VersionSource};
use crate::options::DetectOptions;
use crate::providers::common::*;
use crate::repo::{LOCKFILE_CAP, READ_CAP, RepoView};
use crate::select::ClaimKind;
use crate::version::{parse_npm_range, parse_partial};
use crate::{DetectError, ProviderId};

pub(crate) struct PackageJson {
    pub value: Value,
}

impl PackageJson {
    pub fn read(repo: &RepoView) -> Result<Option<PackageJson>, DetectError> {
        Ok(repo.read_json("package.json")?.map(|value| PackageJson { value }))
    }

    pub fn script(&self, name: &str) -> Option<&str> {
        self.value.get("scripts")?.get(name)?.as_str()
    }

    /// Runtime dependencies only.
    pub fn dep(&self, name: &str) -> bool {
        self.value.get("dependencies").and_then(|d| d.get(name)).is_some()
    }

    pub fn any_dep(&self, name: &str) -> bool {
        self.dep(name) || self.value.get("devDependencies").and_then(|d| d.get(name)).is_some()
    }

    pub fn str_field(&self, name: &str) -> Option<&str> {
        self.value.get(name)?.as_str()
    }

    pub fn engine(&self, name: &str) -> Option<&str> {
        self.value.get("engines")?.get(name)?.as_str()
    }

    /// `"pnpm@9.15.0+sha512.…"` → `("pnpm", "9.15.0")`.
    pub fn package_manager(&self) -> Option<(String, String)> {
        let (name, rest) = self.str_field("packageManager")?.split_once('@')?;
        Some((name.to_string(), rest.split('+').next().unwrap_or(rest).to_string()))
    }

    /// The version `devEngines.packageManager` asks for `name` (one object, or a list of them).
    fn dev_engines_version(&self, name: &str) -> Option<&str> {
        let field = self.value.get("devEngines")?.get("packageManager")?;
        let entries = field.as_array().map_or(std::slice::from_ref(field), Vec::as_slice);
        let entry = entries
            .iter()
            .find(|e| e.get("name").and_then(Value::as_str) == Some(name))?;
        entry.get("version")?.as_str()
    }
}

const NPM_CACHE: &str = "/cache/npm";

pub(crate) const SERVER_DEPS: &[&str] = &[
    "next",
    "nuxt",
    "@nestjs/core",
    "express",
    "fastify",
    "koa",
    "@hono/node-server",
    "@remix-run/serve",
    "@sveltejs/adapter-node",
];

pub(crate) fn js_kind(pkg: &PackageJson, extra_server_deps: &[&str]) -> ClaimKind {
    let serves = pkg.script("start").is_some() || SERVER_DEPS.iter().chain(extra_server_deps).any(|d| pkg.dep(d));
    if serves {
        ClaimKind::JsServer
    } else {
        ClaimKind::JsAssets
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pm {
    Npm,
    Pnpm,
    YarnClassic,
    YarnBerry,
    Bun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Npm,
    Pnpm,
    Yarn,
    Bun,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Npm => "npm",
            Kind::Pnpm => "pnpm",
            Kind::Yarn => "yarn",
            Kind::Bun => "bun",
        }
    }

    fn parse(s: &str) -> Option<Kind> {
        [Kind::Npm, Kind::Pnpm, Kind::Yarn, Kind::Bun]
            .into_iter()
            .find(|k| k.as_str() == s)
    }

    fn lockfiles(self) -> &'static [&'static str] {
        match self {
            Kind::Npm => &["package-lock.json", "npm-shrinkwrap.json"],
            Kind::Pnpm => &["pnpm-lock.yaml"],
            Kind::Yarn => &["yarn.lock"],
            Kind::Bun => &["bun.lock", "bun.lockb"],
        }
    }

    fn present(self, repo: &RepoView) -> Option<&'static str> {
        self.lockfiles().iter().copied().find(|f| repo.is_file(f))
    }
}

impl Pm {
    pub fn name(self) -> &'static str {
        match self {
            Pm::Npm => "npm",
            Pm::Pnpm => "pnpm",
            Pm::YarnClassic | Pm::YarnBerry => "yarn",
            Pm::Bun => "bun",
        }
    }

    fn kind(self) -> Kind {
        match self {
            Pm::Npm => Kind::Npm,
            Pm::Pnpm => Kind::Pnpm,
            Pm::YarnClassic | Pm::YarnBerry => Kind::Yarn,
            Pm::Bun => Kind::Bun,
        }
    }

    /// Installs the dependencies, after `setup` (which installs the package manager itself).
    fn install(self, setup: Option<&str>) -> Command {
        let install: &[&str] = match self {
            Pm::Npm => &["npm", "ci", "--no-audit", "--no-fund"],
            Pm::Pnpm => &["pnpm", "install", "--frozen-lockfile"],
            Pm::YarnClassic => &["yarn", "install", "--frozen-lockfile"],
            Pm::YarnBerry => &["yarn", "install", "--immutable"],
            Pm::Bun => &["bun", "install", "--frozen-lockfile"],
        };
        match setup {
            Some(setup) => Command::shell(&format!("{setup} && {}", install.join(" "))),
            None => Command::argv(install),
        }
    }

    /// The npm package that provides it, for those the node layer doesn't have.
    fn package(self) -> Option<&'static str> {
        match self {
            Pm::Pnpm => Some("pnpm"),
            Pm::YarnClassic => Some("yarn"),
            Pm::YarnBerry => Some("@yarnpkg/cli-dist"),
            Pm::Npm | Pm::Bun => None,
        }
    }

    pub fn run_script(self, script: &str) -> Vec<String> {
        vec![self.name().to_string(), "run".to_string(), script.to_string()]
    }

    /// (cache mount id, mount target, env that points the tool at it)
    fn cache(self) -> (&'static str, &'static str, &'static [(&'static str, &'static str)]) {
        match self {
            Pm::Npm => ("npm", NPM_CACHE, &[("npm_config_cache", NPM_CACHE)]),
            // pnpm 11 reads only the second name. CI=true: without a terminal, pnpm must not ask.
            Pm::Pnpm => (
                "pnpm",
                "/cache/pnpm",
                &[
                    ("CI", "true"),
                    ("npm_config_store_dir", "/cache/pnpm"),
                    ("pnpm_config_store_dir", "/cache/pnpm"),
                ],
            ),
            Pm::YarnClassic => ("yarn", "/cache/yarn", &[("YARN_CACHE_FOLDER", "/cache/yarn")]),
            // Yarn 4 keeps its cache in the global folder and ignores YARN_CACHE_FOLDER.
            Pm::YarnBerry => (
                "yarn",
                "/cache/yarn",
                &[
                    ("YARN_CACHE_FOLDER", "/cache/yarn"),
                    ("YARN_GLOBAL_FOLDER", "/cache/yarn"),
                ],
            ),
            Pm::Bun => ("bun", "/cache/bun", &[("BUN_INSTALL_CACHE_DIR", "/cache/bun")]),
        }
    }

    /// The step that removes development dependencies.
    pub fn prune(self) -> Option<Step> {
        match self {
            Pm::Npm => Some(run("prune", Command::argv(&["npm", "prune", "--omit=dev"]), &[], &[])),
            // With the store it installed from: with any other, pnpm deletes node_modules and
            // installs again.
            Pm::Pnpm => {
                let (id, target, env) = self.cache();
                Some(run(
                    "prune",
                    Command::argv(&["pnpm", "prune", "--prod"]),
                    env,
                    &[(id, target)],
                ))
            }
            _ => None,
        }
    }

    /// The process that runs package.json's `start` script. The run image has node and npm, but
    /// not pnpm or yarn; npm refuses to run in a project whose `devEngines` names another package
    /// manager, so those start with node's own script runner.
    pub fn start(self, pkg: &PackageJson) -> Vec<String> {
        let argv: &[&str] = match self {
            Pm::Npm | Pm::Bun => return self.run_script("start"),
            // `node --run` leaves out `prestart`, which pnpm and yarn 1 run.
            Pm::Pnpm | Pm::YarnClassic if pkg.script("prestart").is_some() => {
                &["sh", "-c", "node --run prestart && exec node --run start"]
            }
            _ => &["node", "--run", "start"],
        };
        argv.iter().map(|a| a.to_string()).collect()
    }

    /// pnpm or yarn, when the scripts `start` runs call it: the run image has neither.
    pub fn missing_at_start(self, pkg: &PackageJson) -> Option<&'static str> {
        self.package()?;
        ["prestart", "start"]
            .iter()
            .filter_map(|s| pkg.script(s))
            .any(|s| s.split_whitespace().any(|word| word == self.name()))
            .then(|| self.name())
    }

    pub fn lock_inputs(self, repo: &RepoView) -> Vec<String> {
        let mut v = vec!["package.json".to_string()];
        v.extend(
            self.kind()
                .lockfiles()
                .iter()
                .filter(|f| repo.is_file(f))
                .map(|f| f.to_string()),
        );
        let optional_files: &[&str] = match self {
            Pm::Pnpm => &["pnpm-workspace.yaml", ".pnpmfile.cjs"],
            Pm::YarnClassic | Pm::YarnBerry => &[".yarnrc.yml"],
            Pm::Bun => &["bunfig.toml"],
            Pm::Npm => &[],
        };
        v.extend(optional_files.iter().filter(|f| repo.is_file(f)).map(|f| f.to_string()));
        let optional_dirs: &[&str] = match self {
            Pm::Pnpm => &["patches"],
            Pm::YarnClassic | Pm::YarnBerry => &[".yarn/releases", ".yarn/plugins", ".yarn/patches"],
            Pm::Npm | Pm::Bun => &[],
        };
        v.extend(
            optional_dirs
                .iter()
                .filter(|d| repo.is_dir(d))
                .map(|d| format!("{d}/**")),
        );
        if repo.is_file(".npmrc") {
            v.push(".npmrc".into());
        }
        v
    }
}

fn yarn_flavor(repo: &RepoView, pkg: &PackageJson) -> Pm {
    if let Some((name, version)) = pkg.package_manager()
        && name == "yarn"
    {
        return if version.starts_with("1.") {
            Pm::YarnClassic
        } else {
            Pm::YarnBerry
        };
    }
    match repo.read_string("yarn.lock", LOCKFILE_CAP) {
        Ok(Some(text)) if text.lines().take(5).any(|l| l.contains("yarn lockfile v1")) => Pm::YarnClassic,
        _ => Pm::YarnBerry,
    }
}

pub(crate) fn detect_pm(
    repo: &RepoView,
    pkg: &PackageJson,
    opts: &DetectOptions,
    provider: ProviderId,
    decisions: &mut Vec<Decision>,
) -> Result<Pm, DetectError> {
    let to_pm = |k: Kind| match k {
        Kind::Npm => Pm::Npm,
        Kind::Pnpm => Pm::Pnpm,
        Kind::Yarn => yarn_flavor(repo, pkg),
        Kind::Bun => Pm::Bun,
    };
    let missing = |k: Kind| DetectError::MissingFile {
        provider,
        file: k.lockfiles()[0].to_string(),
        hint: format!(
            "{} is the package manager but its lockfile is missing; commit it so builds are reproducible",
            k.as_str()
        ),
    };
    let key = opts.key("node.package_manager");
    if let Some(name) = &opts.node.package_manager {
        let k = Kind::parse(name).ok_or_else(|| DetectError::NeedsConfig {
            provider,
            message: format!("unknown package manager `{name}` (npm, pnpm, yarn or bun)"),
            key: key.clone(),
        })?;
        if k.present(repo).is_none() {
            return Err(missing(k));
        }
        decisions.push(Decision::config("node.package_manager", k.as_str(), key));
        return Ok(to_pm(k));
    }
    if let Some((name, _)) = pkg.package_manager()
        && let Some(k) = Kind::parse(&name)
    {
        if k.present(repo).is_none() {
            return Err(missing(k));
        }
        let field = pkg.str_field("packageManager").unwrap_or_default();
        decisions.push(Decision::detected(
            "node.package_manager",
            k.as_str(),
            [format!("package.json packageManager = {field}")],
        ));
        return Ok(to_pm(k));
    }
    let present: Vec<(Kind, &str)> = [Kind::Pnpm, Kind::Yarn, Kind::Npm, Kind::Bun]
        .into_iter()
        .filter_map(|k| k.present(repo).map(|f| (k, f)))
        .collect();
    match present.as_slice() {
        [] => Err(DetectError::MissingFile {
            provider,
            file: "a lockfile".into(),
            hint: "commit package-lock.json, pnpm-lock.yaml, yarn.lock or bun.lock so builds are reproducible".into(),
        }),
        [(k, file)] => {
            decisions.push(Decision::detected(
                "node.package_manager",
                k.as_str(),
                [format!("{file} is present")],
            ));
            Ok(to_pm(*k))
        }
        many => {
            let chosen = if many.iter().any(|(k, _)| *k == Kind::Npm) {
                Kind::Npm
            } else {
                many[0].0
            };
            let files: Vec<&str> = many.iter().map(|(_, f)| *f).collect();
            decisions.push(Decision::detected(
                "node.package_manager",
                chosen.as_str(),
                [format!(
                    "several lockfiles ({}); chose {}; set {key} to change",
                    files.join(", "),
                    chosen.as_str()
                )],
            ));
            Ok(to_pm(chosen))
        }
    }
}

/// The value of the first top-level `key: value` line of a YAML file, without quotes.
fn yaml_scalar<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let value = text
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
        .split(" #")
        .next()?;
    Some(value.trim().trim_matches(['\'', '"']))
}

/// A version of the package manager that reads the project's lockfile as it is, for projects that
/// name none: the last one that writes that lockfile format. pnpm 9 to 12 share a format: 10,
/// because 11 and later fail on dependencies whose build scripts nobody approved.
fn version_for_lockfile(pm: Pm, repo: &RepoView) -> Result<Option<(&'static str, String)>, DetectError> {
    let file = pm.kind().lockfiles()[0];
    let text = repo.read_string(file, LOCKFILE_CAP)?.unwrap_or_default();
    let (format, version) = match pm {
        Pm::YarnClassic => return Ok(Some(("1.22.22", format!("{file} is yarn 1's")))),
        Pm::Pnpm => {
            let format = yaml_scalar(&text, "lockfileVersion").unwrap_or_default();
            let version = match format {
                "5.4" => Some("7.33.7"),
                "6.0" | "6.1" => Some("8.15.9"),
                "9.0" => Some("10.34.10"),
                _ => None,
            };
            (format, version)
        }
        _ => {
            let metadata = text.split_once("__metadata:\n  ").map_or("", |(_, rest)| rest);
            let format = yaml_scalar(metadata, "version").unwrap_or_default();
            let version = match format {
                "4" => Some("3.0.2"),
                "5" => Some("3.1.1"),
                "6" => Some("3.8.7"),
                "8" => Some("4.13.0"),
                "9" => Some("4.14.1"),
                "10" => Some("4.19.0"),
                _ => None,
            };
            (format, version)
        }
    };
    Ok(version.map(|v| (v, format!("{file} has format {format}"))))
}

/// The shell command that installs pnpm or yarn, which the node layer doesn't have (nor
/// corepack: Node 25 dropped it), at the version the project names. With --global, because npm
/// otherwise refuses a project whose `devEngines` names another package manager; it then skips
/// the project's .npmrc (its registry), hence --globalconfig.
fn setup(
    pm: Pm,
    repo: &RepoView,
    pkg: &PackageJson,
    provider: ProviderId,
    decisions: &mut Vec<Decision>,
) -> Result<Option<String>, DetectError> {
    let Some(package) = pm.package() else { return Ok(None) };
    let field = pkg
        .str_field("packageManager")
        .and_then(|f| Some((f, f.strip_prefix(pm.name())?.strip_prefix('@')?)));
    let (version, hash, evidence) = if let Some((field, spec)) = field {
        let (version, hash) = match spec.split_once('+') {
            Some((version, hash)) => (version, Some(hash)),
            None => (spec, None),
        };
        (
            version.to_string(),
            hash,
            format!("package.json packageManager = {field}"),
        )
    } else if let Some(version) = pkg.dev_engines_version(pm.name()) {
        (
            version.to_string(),
            None,
            format!("package.json devEngines.packageManager = {version}"),
        )
    } else if let Some((version, evidence)) = version_for_lockfile(pm, repo)? {
        (version.to_string(), None, evidence)
    } else {
        return Err(DetectError::MissingFile {
            provider,
            file: "packageManager in package.json".into(),
            hint: format!(
                "the format of {} doesn't tell which {} to use; add e.g. \"packageManager\": \"{}@<version>\"",
                pm.kind().lockfiles()[0],
                pm.name(),
                pm.name()
            ),
        });
    };
    let bad = |reason: &str| DetectError::BadConstraint {
        what: pm.name(),
        constraint: version.clone(),
        source_desc: evidence.clone(),
        reason: reason.into(),
    };
    // It goes into a shell command, in single quotes.
    if version.is_empty()
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-^~<>=|* ".contains(c))
    {
        return Err(bad("not a version"));
    }
    let rc = if repo.is_file(".npmrc") {
        " --globalconfig .npmrc"
    } else {
        ""
    };
    let install = format!("npm install --global{rc} --no-audit --no-fund");
    let command = match hash {
        None => format!("{install} '{package}@{version}'"),
        Some(hash) => {
            let (algorithm, hex) = hash.split_once('.').unwrap_or_default();
            if !["sha1", "sha224", "sha256", "sha384", "sha512"].contains(&algorithm)
                || hex.is_empty()
                || !hex.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Err(bad("the hash after `+` is not `<sha algorithm>.<hex>`"));
            }
            // corepack's hash: of the npm tarball, but for yarn 2 and later of yarn.js alone.
            if pm == Pm::YarnBerry {
                format!(
                    "{install} '{package}@{version}' && \
                     echo \"{hex}  $(npm root --global)/{package}/bin/yarn.js\" | {algorithm}sum -c -"
                )
            } else {
                let file = format!("/tmp/{package}-{version}.tgz");
                format!(
                    "npm pack --global{rc} --loglevel=error --pack-destination /tmp '{package}@{version}' && \
                     echo '{hex}  {file}' | {algorithm}sum -c - && {install} '{file}'"
                )
            }
        }
    };
    decisions.push(Decision::detected(
        "node.package_manager.version",
        version.as_str(),
        [evidence],
    ));
    Ok(Some(command))
}

/// The environment of every step that runs the package manager. Yarn's Plug'n'Play leaves the
/// packages in the cache, which is no part of the image, so they go to node_modules instead.
pub(crate) fn step_env(pm: Pm, repo: &RepoView) -> Result<&'static [(&'static str, &'static str)], DetectError> {
    if pm != Pm::YarnBerry {
        return Ok(&[]);
    }
    let rc = repo.read_string(".yarnrc.yml", READ_CAP)?.unwrap_or_default();
    Ok(match yaml_scalar(&rc, "nodeLinker") {
        None | Some("pnp") => &[("YARN_NODE_LINKER", "node-modules")],
        Some(_) => &[],
    })
}

pub(crate) fn deps_steps(
    pm: Pm,
    repo: &RepoView,
    pkg: &PackageJson,
    provider: ProviderId,
    prefix: &str,
    decisions: &mut Vec<Decision>,
) -> Result<Vec<Step>, DetectError> {
    let setup = setup(pm, repo, pkg, provider, decisions)?;
    let linker = step_env(pm, repo)?;
    if !linker.is_empty() {
        decisions.push(Decision::detected(
            "node.linker",
            "node-modules",
            ["Plug'n'Play leaves the packages in yarn's cache, outside the image"],
        ));
    }
    let (id, target, cache_env) = pm.cache();
    let mut env = [cache_env, linker].concat();
    let mut caches = vec![(id, target)];
    if setup.is_some() {
        env.push(("npm_config_cache", NPM_CACHE));
        caches.push(("npm", NPM_CACHE));
    }
    Ok(vec![
        inputs(&format!("{prefix}deps-inputs"), pm.lock_inputs(repo)),
        run(&format!("{prefix}deps"), pm.install(setup.as_deref()), &env, &caches),
    ])
}

fn npm_range_source(range: &str, desc: String) -> Result<VersionSource, DetectError> {
    let set = parse_npm_range(range).map_err(|e| bad_constraint("version", range, &desc, e))?;
    Ok(VersionSource {
        desc: desc.clone(),
        origin: Origin::Detected { evidence: vec![desc] },
        set,
        lts_only: false,
    })
}

pub(crate) fn node_version(
    repo: &RepoView,
    pkg: &PackageJson,
    opts: &DetectOptions,
    decisions: &mut Vec<Decision>,
) -> Result<&'static Line, DetectError> {
    let mut src = version_from_config(opts.runtime.node.as_deref(), &opts.key("runtime.node"), "node")?;
    for f in [".nvmrc", ".node-version"] {
        if src.is_none() {
            src = version_from_file(repo, f, "node")?;
        }
    }
    if src.is_none()
        && let Some(r) = pkg.engine("node")
    {
        src = Some(npm_range_source(r, format!("package.json engines.node = {r}"))?);
    }
    catalog::pick(&NODE, "runtime.node", src, decisions)
}

pub(crate) fn bun_version(
    repo: &RepoView,
    pkg: &PackageJson,
    opts: &DetectOptions,
    decisions: &mut Vec<Decision>,
) -> Result<&'static Line, DetectError> {
    let mut src = version_from_config(opts.runtime.bun.as_deref(), &opts.key("runtime.bun"), "bun")?;
    if src.is_none() {
        src = version_from_file(repo, ".bun-version", "bun")?;
    }
    if src.is_none()
        && let Some((name, version)) = pkg.package_manager()
        && name == "bun"
    {
        let desc = format!("package.json packageManager = bun@{version}");
        let set = parse_partial(&version)
            .and_then(|p| p.x_range())
            .map_err(|e| bad_constraint("bun", &version, &desc, e))?;
        src = Some(VersionSource {
            desc: desc.clone(),
            origin: Origin::Detected { evidence: vec![desc] },
            set,
            lts_only: false,
        });
    }
    if src.is_none()
        && let Some(r) = pkg.engine("bun")
    {
        src = Some(npm_range_source(r, format!("package.json engines.bun = {r}"))?);
    }
    catalog::pick(&BUN, "runtime.bun", src, decisions)
}

pub(crate) struct BackendAssets {
    pub runtime: CatalogRef,
    pub deps: Vec<Step>,
    pub assets: Step,
}

/// Frontend assets for a backend app (Laravel): node or bun deps plus the `build` script.
pub(crate) fn assets_for_backend(
    repo: &RepoView,
    opts: &DetectOptions,
    provider: ProviderId,
    decisions: &mut Vec<Decision>,
) -> Result<Option<BackendAssets>, DetectError> {
    let Some(pkg) = PackageJson::read(repo)? else {
        return Ok(None);
    };
    if pkg.script("build").is_none() {
        decisions.push(Decision::detected(
            "assets",
            "none",
            ["package.json has no build script"],
        ));
        return Ok(None);
    }
    let pm = detect_pm(repo, &pkg, opts, provider, decisions)?;
    let runtime = if pm == Pm::Bun {
        cref("bun", Some(bun_version(repo, &pkg, opts, decisions)?.version))
    } else {
        cref("node", Some(node_version(repo, &pkg, opts, decisions)?.version))
    };
    Ok(Some(BackendAssets {
        runtime,
        deps: deps_steps(pm, repo, &pkg, provider, "node-", decisions)?,
        assets: run(
            "assets",
            Command::Argv(pm.run_script("build")),
            step_env(pm, repo)?,
            &[],
        ),
    }))
}

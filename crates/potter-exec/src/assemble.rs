//! Image assembly (spec §9.6): the run base, the export layer and the generated files, an
//! OCI config from the plan's image, then kiln's conversion and the image's ref.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Seek;
use std::path::Path;

use kiln_image::{BaseImage as KilnBase, ConvertOptions, StoredLayers, convert_resolved};
use kiln_oci::media::{OCI_CONFIG, OCI_LAYER_TAR, OCI_MANIFEST};
use kiln_oci::{
    ContainerConfig, Descriptor, ImageConfig, ImageManifest, Platform, ResolvedImage, RootFs, canonical_json,
};
use kiln_store::{Digest, Store};
use potter_catalog::Resolution;
use potter_plan::{Base, Chain, GeneratedFile, Image, Process, Ready, Service, Target};

use crate::chain::{BuildCtx, LayerRef, Progress, StepRecord, run_chains};
use crate::error::{BuildError, io};
use crate::launcher;
use crate::merge::{ExportSpec, export_layer};
use crate::sonames::Caps;
use crate::tarball::{Meta, TarWriter, epoch};

/// A built target.
#[derive(Debug, Clone)]
pub struct Built {
    pub target: String,
    /// The first ref it was tagged with.
    pub reference: String,
    pub digest: Digest,
    pub executed: usize,
    pub cached: usize,
    /// The layers the build added: the run base's chain, then the build chain.
    pub steps: Vec<StepRecord>,
    /// The OCI bases it resolved: the build base first. A composite of catalog layers is not
    /// one: `catalog` describes it.
    pub bases: Vec<BaseRecord>,
    /// What the catalog resolved its composite bases to: the build base's first, then the run
    /// base's when it is another composite.
    pub catalog: Vec<Resolution>,
    /// The run base's resolution, when it is a composite: the catalog layers in the image (with
    /// no exports, the build base's). Build-only layers are in `catalog` alone.
    pub run_catalog: Option<Resolution>,
    /// The OCI image manifest's digest (`digest` is the kiln image's).
    pub manifest_digest: Digest,
    /// How its layers were fitted into the budget.
    pub layers: LayerReport,
}

/// The image's layers against its budget (`docs/layer-budget.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerReport {
    /// The budget it was built with.
    pub max_layers: u32,
    /// The OCI base's layers at the bottom of the stack.
    pub base: usize,
    /// The run base's layers: the OCI base's, then the runtime steps' (the part a rebase swaps).
    pub run_base: usize,
    /// The layers potter stacked: the run base's, then one per layer-producing step, export and files.
    pub stacked: usize,
    /// The bottom run base layers merged into one composite (0: none).
    pub composite: usize,
    /// The bottom layers above the run base merged into one (0: none).
    pub app_composite: usize,
    /// The kiln image's layers.
    pub kiln: usize,
}

/// How `stacked` layers fit into `budget`: the bottom `run_base` of them are the run base, and
/// the bottom `base` of those the OCI base's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerPlan {
    /// The bottom run base layers to merge into one composite (0: none).
    pub composite: usize,
    /// The bottom layers above the run base to merge into one (0: none).
    pub app_composite: usize,
    /// Whether the image records its run base, so that `potter rebase` can swap it: the run base
    /// has layers and something sits above it.
    pub rebaseable: bool,
}

impl LayerPlan {
    /// The run base's layers left: the composite counts as one.
    pub fn base_layers(&self, run_base: usize) -> usize {
        merged(run_base, self.composite)
    }

    /// The layers left.
    pub fn layers(&self, stacked: usize, run_base: usize) -> usize {
        if self.rebaseable {
            self.base_layers(run_base) + merged(stacked - run_base, self.app_composite)
        } else {
            merged(stacked, self.composite)
        }
    }
}

fn merged(n: usize, composite: usize) -> usize {
    if composite == 0 { n } else { n - composite + 1 }
}

/// The composite policy: nothing is merged while the layers fit. Otherwise the whole OCI base is
/// merged first, so the composite depends on the base alone and every image on that base shares
/// it (kiln caches it by the ordered erofs digests it merges); only when that is not enough are
/// the run base's next-lowest layers merged into it. A merge never crosses the run base's top, so
/// the image stays rebaseable: past it, the lowest layers above the run base merge into one of
/// their own. The top layers, the ones rebuilt most, are always kept.
pub fn layer_plan(stacked: usize, base: usize, run_base: usize, budget: usize) -> LayerPlan {
    let budget = budget.max(1);
    let run_base = run_base.min(stacked);
    let base = base.min(run_base);
    let rebaseable = run_base > 0 && stacked > run_base;
    if stacked <= budget {
        return LayerPlan {
            composite: 0,
            app_composite: 0,
            rebaseable,
        };
    }
    let needed = stacked - budget + 1;
    if !rebaseable {
        return LayerPlan {
            composite: needed.max(base).min(stacked),
            app_composite: 0,
            rebaseable,
        };
    }
    // A single layer merges into nothing.
    let composite = Some(needed.max(base).min(run_base)).filter(|&w| w >= 2).unwrap_or(0);
    let left = merged(run_base, composite);
    let app = stacked - run_base;
    // kiln leaves the app at least one layer, even when the base fills the budget.
    let app_budget = budget.saturating_sub(left).max(1);
    LayerPlan {
        composite,
        app_composite: if app > app_budget { app - app_budget + 1 } else { 0 },
        rebaseable,
    }
}

/// The run base of an image: the bottom of its stack, as an OCI image of its own (spec §16).
#[derive(Debug, Clone)]
pub struct RunBase {
    pub resolved: ResolvedImage,
    /// How many of its layers are the OCI base's; the rest are the runtime steps'.
    pub base: usize,
    /// The name recorded in the image's base record (informational).
    pub name: String,
}

impl RunBase {
    /// `layers` (the OCI base's, then the runtime steps') under `from`'s config with `env`.
    pub fn new(
        store: &Store,
        name: &str,
        from: &crate::base::BaseImage,
        env: &BTreeMap<String, String>,
        layers: &[LayerRef],
    ) -> Result<Self, String> {
        let mut config = from.resolved.config.clone();
        let mut container = config.config.take().unwrap_or_default();
        container.env = Some(env.iter().map(|(k, v)| format!("{k}={v}")).collect());
        config.config = Some(container);
        config.rootfs = RootFs {
            fs_type: "layers".into(),
            diff_ids: layers.iter().map(|l| l.diff_id.clone()).collect(),
        };
        let config_bytes = canonical_json(&config);
        let config_digest = store.put_bytes(&config_bytes).map_err(|e| e.to_string())?;
        let manifest = ImageManifest {
            schema_version: 2,
            media_type: Some(OCI_MANIFEST.into()),
            artifact_type: None,
            config: Descriptor::new(OCI_CONFIG, config_digest.clone(), config_bytes.len() as u64),
            layers: layers.iter().map(|l| l.descriptor.clone()).collect(),
            annotations: None,
        };
        let manifest_digest = store.put_bytes(&canonical_json(&manifest)).map_err(|e| e.to_string())?;
        Ok(RunBase {
            resolved: ResolvedImage {
                platform: from.resolved.platform.clone(),
                manifest_digest,
                manifest,
                config_digest,
                config,
                ref_name: None,
            },
            base: from.layers().len(),
            name: name.to_string(),
        })
    }

    /// The run base a run chain ended in: its base and runtime steps' layers, under its env, with
    /// its catalog layers recorded when it is a composite.
    pub fn of(store: &Store, run: &crate::chain::ChainState) -> Result<Self, String> {
        let b = RunBase::new(store, &run.base_ref, &run.base, &run.env, &run.layers)?;
        match &run.catalog {
            Some(r) => b.with_catalog(store, r),
            None => Ok(b),
        }
    }

    /// Records the catalog layers `r` resolved to on the run base's own manifest. A rebased image
    /// keeps the source manifest it was built from, whose `dev.potter.catalog.layers` then names
    /// the layers it left; its run base's record says which ones it is on now.
    pub fn with_catalog(mut self, store: &Store, r: &Resolution) -> Result<Self, String> {
        let digests: Vec<&str> = r.entries.iter().map(|e| e.digest.as_str()).collect();
        let list = serde_json::to_string(&digests).expect("a string list serialises");
        let manifest = &mut self.resolved.manifest;
        manifest.annotations = Some(BTreeMap::from([(ANN_CATALOG_LAYERS.to_string(), list)]));
        self.resolved.manifest_digest = store
            .put_bytes(&canonical_json(&self.resolved.manifest))
            .map_err(|e| e.to_string())?;
        Ok(self)
    }

    pub fn layers(&self) -> usize {
        self.resolved.manifest.layers.len()
    }

    /// The run base's labels, which the image inherits.
    pub fn labels(&self) -> BTreeMap<String, String> {
        self.resolved
            .config
            .config
            .as_ref()
            .and_then(|c| c.labels.clone())
            .unwrap_or_default()
    }

    /// Converts the run base into a kiln image (untagged: `kiln gc` keeps it for every image that
    /// records it), its bottom `composite` layers merged into one.
    pub fn convert(&self, store: &Store, composite: usize) -> Result<Digest, String> {
        let opts = ConvertOptions {
            max_layers: merged(self.layers(), composite),
            ..ConvertOptions::default()
        };
        let output = convert_resolved(store, std::slice::from_ref(&self.resolved), None, &opts, &StoredLayers)
            .map_err(|e| e.to_string())?;
        let converted = &output.images[0];
        if converted.squashed != composite {
            return Err(format!(
                "kiln merged {} of the run base's {} layers; the layer budget expected {composite}",
                converted.squashed,
                self.layers()
            ));
        }
        Ok(output.digest)
    }
}

/// Converts the OCI image `resolved`, whose bottom layers are `run_base`'s, into a kiln image
/// within `max_layers`, following [`layer_plan`]. The image records its run base, converted on
/// its own, so that `potter rebase` can swap it.
pub fn convert_within_budget(
    store: &Store,
    resolved: ResolvedImage,
    reference: &str,
    run_base: &RunBase,
    max_layers: u32,
) -> Result<(Digest, LayerReport), String> {
    let stacked = resolved.manifest.layers.len();
    let side = run_base.layers();
    if resolved.manifest.layers.get(..side) != Some(&run_base.resolved.manifest.layers[..]) {
        return Err("the image's layers do not start with its run base's".into());
    }
    let plan = layer_plan(stacked, run_base.base, side, max_layers as usize);
    let (opts, expect) = if plan.rebaseable {
        let base = run_base.convert(store, plan.composite)?;
        let image = kiln_image::load(store, &base).map_err(|e| e.to_string())?;
        let opts = ConvertOptions {
            max_layers: max_layers as usize,
            base: Some(KilnBase {
                name: run_base.name.clone(),
                image,
            }),
            ..ConvertOptions::default()
        };
        (opts, plan.app_composite)
    } else {
        let opts = ConvertOptions {
            max_layers: merged(stacked, plan.composite),
            ..ConvertOptions::default()
        };
        (opts, plan.composite)
    };
    let output =
        convert_resolved(store, &[resolved], Some(reference), &opts, &StoredLayers).map_err(|e| e.to_string())?;
    let converted = &output.images[0];
    // A kiln whose squash rule changed would silently break the policy: refuse instead.
    if converted.squashed != expect || converted.layers.len() != plan.layers(stacked, side) {
        return Err(format!(
            "kiln merged {} of {stacked} layers into {}; the layer budget expected {expect} into {}",
            converted.squashed,
            converted.layers.len(),
            plan.layers(stacked, side)
        ));
    }
    Ok((
        output.digest,
        LayerReport {
            max_layers,
            base: run_base.base,
            run_base: side,
            stacked,
            composite: plan.composite,
            app_composite: plan.app_composite,
            kiln: converted.layers.len(),
        },
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRecord {
    pub reference: String,
    /// The manifest digest it resolved to.
    pub digest: Digest,
}

/// The process the image runs by default: `web`, else the only one; none when several
/// processes and no `web` leave the choice to the platform.
pub fn default_process(processes: &BTreeMap<String, Process>) -> Option<&Process> {
    processes
        .get("web")
        .or_else(|| (processes.len() == 1).then(|| processes.values().next()).flatten())
}

/// The services started before the default process.
pub fn default_services(image: &Image) -> &[Service] {
    let named = |n: &str| image.services.get(n).map_or(&[][..], Vec::as_slice);
    match (image.processes.contains_key("web"), image.processes.len()) {
        (true, _) => named("web"),
        (false, 1) => image.processes.keys().next().map_or(&[], |n| named(n)),
        _ => &[],
    }
}

/// The `dev.kiln.services` label for `image`'s default process, whose environment is `env`: kiln
/// gives a service nothing of the main process's, so each entry carries it.
fn services_label(image: &Image, env: &[String]) -> Option<String> {
    let services: Vec<kiln_image::types::Service> = default_services(image)
        .iter()
        .map(|s| kiln_image::types::Service {
            name: s.name.clone(),
            process: kiln_image::types::ServiceProcess {
                entrypoint: s.command.clone(),
                cmd: vec![],
                env: env.to_vec(),
                working_dir: Some(image.config.workdir.clone()),
                user: Some(image.config.user.clone()).filter(|u| !u.is_empty()),
            },
            ready: match &s.ready {
                Ready::Unix(path) => kiln_proto::Ready::Unix(path.clone()),
                Ready::Tcp(port) => kiln_proto::Ready::Tcp(*port),
                Ready::None => kiln_proto::Ready::None,
            },
            stop_signal: Some(s.stop_signal.clone()),
        })
        .collect();
    (!services.is_empty()).then(|| String::from_utf8(canonical_json(&services)).expect("JSON is UTF-8"))
}

/// The Docker config fields kiln-oci's `ContainerConfig` cannot carry yet; `image_config` drops
/// them (`oci_output` writes them), and a comparison against buildx's config must leave them out.
pub const UNSUPPORTED_CONFIG_FIELDS: &[&str] = &["ArgsEscaped", "ExposedPorts", "Healthcheck", "Volumes"];

/// The OCI config of `image` on `platform`, over a base with `base_env` and `base_labels`. The
/// labels are inherited, as an image's are, so that a rebase can tell them from the image's own.
/// `dockerfile`: the image is a Dockerfile target's ([`potter_plan::DOCKERFILE_PROVIDER`]), whose
/// config follows BuildKit's; every other image's is written as it always was.
pub fn image_config(
    platform: &Platform,
    base_env: &BTreeMap<String, String>,
    base_labels: &BTreeMap<String, String>,
    image: &Image,
    dockerfile: bool,
    diff_ids: Vec<Digest>,
) -> ImageConfig {
    let process = default_process(&image.processes);
    let mut env = base_env.clone();
    env.extend(image.config.env.clone());
    if let Some(p) = process {
        env.extend(p.env.clone());
    }
    // A Dockerfile image sets its own entrypoint and cmd (and has no processes); only when it sets
    // neither does the default process decide.
    let dockerfile_process = image.config.entrypoint.is_some() || image.config.cmd.is_some();
    let (entrypoint, cmd) = if dockerfile_process {
        (image.config.entrypoint.clone(), image.config.cmd.clone())
    } else {
        (process.map(|p| p.command.clone()), None)
    };
    // A Dockerfile image's labels sit on top of the base's; any other keeps the base's alone.
    let mut labels = base_labels.clone();
    if dockerfile {
        labels.extend(image.config.labels.clone());
    }
    let env: Vec<String> = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    if let Some(services) = services_label(image, &env) {
        labels.insert(kiln_image::types::LABEL_SERVICES.into(), services);
    }
    // A Dockerfile image leaves an empty user and empty labels out, as BuildKit does.
    let user = Some(image.config.user.clone()).filter(|u| !dockerfile || !u.is_empty());
    let labels = Some(labels).filter(|l| !dockerfile || !l.is_empty());
    ImageConfig {
        architecture: platform.architecture.clone(),
        os: platform.os.clone(),
        variant: platform.variant.clone(),
        config: Some(ContainerConfig {
            user,
            env: Some(env),
            entrypoint,
            cmd,
            working_dir: Some(
                process
                    .and_then(|p| p.workdir.clone())
                    .unwrap_or_else(|| image.config.workdir.clone()),
            ),
            stop_signal: image.config.stop_signal.clone(),
            labels,
        }),
        rootfs: RootFs {
            fs_type: "layers".into(),
            diff_ids,
        },
    }
}

/// Where a rebase finds the run chain to re-run on a new base: the run base and its runtime steps,
/// as canonical JSON.
pub const ANN_RUN_CHAIN: &str = "dev.potter.run_chain";
/// The layer budget the image was built with, which a rebase keeps.
pub const ANN_MAX_LAYERS: &str = "dev.potter.max_layers";
/// The catalog layers behind a catalog image's run-base composite, bottom first (spec §16).
pub const ANN_CATALOG_LAYERS: &str = "dev.potter.catalog.layers";
/// The constraints the run base resolved from, one `name@line` per requested layer.
pub const ANN_CATALOG_CONSTRAINTS: &str = "dev.potter.catalog.constraints";
/// The digest of the index the run base resolved against.
pub const ANN_CATALOG_INDEX: &str = "dev.potter.catalog.index";
/// The layers potter stacked on the run base that a rebase keeps, bottom first: with an export,
/// the runtime steps' layers, the export layer and the generated-files layer; without one, every
/// layer above the base. The init layer is not among them: kiln adds it after the manifest is
/// written, and a rebase stacks the current one.
pub const ANN_CHAIN: &str = "dev.potter.chain";
/// The sonames the app's ELF files need, which a rebase's new run base must provide.
pub const ANN_SONAMES_NEEDED: &str = "dev.potter.sonames.needed";

/// The annotations of an image whose run base is the composite `run_base` resolved to (spec
/// §16): its catalog layers, constraints and index, the `chain` of layers above it, and the
/// sonames those need; `needed` is `None` when they could not all be read, and the annotation is
/// then left out rather than recorded as none.
pub fn catalog_annotations(
    run_base: &Resolution,
    chain: &[Digest],
    needed: Option<&BTreeSet<String>>,
) -> BTreeMap<String, String> {
    let list = |v: &[String]| serde_json::to_string(v).expect("a string list serialises");
    let digests: Vec<String> = run_base.entries.iter().map(|e| e.digest.clone()).collect();
    let chain: Vec<String> = chain.iter().map(ToString::to_string).collect();
    let mut a = BTreeMap::from([
        (ANN_CATALOG_LAYERS.to_string(), list(&digests)),
        (ANN_CATALOG_CONSTRAINTS.to_string(), list(&run_base.constraints)),
        (ANN_CATALOG_INDEX.to_string(), run_base.index_digest.clone()),
        (ANN_CHAIN.to_string(), list(&chain)),
    ]);
    if let Some(needed) = needed {
        let needed: Vec<String> = needed.iter().cloned().collect();
        a.insert(ANN_SONAMES_NEEDED.into(), list(&needed));
    }
    a
}

/// The sonames the ELF files in `layers` need, read within `caps`; `None`, with a warning, when
/// a cap was hit, so that the image records nothing rather than a partial list.
pub fn needed_sonames(
    store: &Store,
    layers: &[Descriptor],
    mut caps: Caps,
    warn: &mut dyn FnMut(String),
) -> Result<Option<BTreeSet<String>>, BuildError> {
    let mut needed = BTreeSet::new();
    for l in layers {
        let mut reader = crate::base::layer_reader(store, l)?;
        needed.extend(crate::sonames::needed(&mut reader, &mut caps)?);
        if let Some(why) = caps.exceeded() {
            warn(format!(
                "the ELF files were not all read ({why}): the image records no {ANN_SONAMES_NEEDED}, and potter rebase will refuse it"
            ));
            return Ok(None);
        }
    }
    Ok(Some(needed))
}

/// The image manifest's annotations (spec §5.1, §18): the plan's labels, the listen port, every
/// process as a JSON argv, and the canonical hash of the target that produced it.
pub fn manifest_annotations(image: &Image, target_hash: &str) -> BTreeMap<String, String> {
    let mut a = image.config.labels.clone();
    if let Some(port) = image.config.port {
        a.insert("dev.potter.port".into(), port.to_string());
    }
    for (name, p) in &image.processes {
        a.insert(
            format!("dev.potter.process.{name}"),
            serde_json::to_string(&p.command).expect("a string list serialises"),
        );
    }
    a.insert("dev.potter.target".into(), target_hash.to_string());
    a
}

/// Stores `file` (a tar written from its start) as an uncompressed layer.
fn store_layer(store: &Store, mut file: std::fs::File, what: &str) -> Result<LayerRef, BuildError> {
    file.rewind().map_err(io(format!("reading the {what} layer")))?;
    let (digest, size) = store
        .put_reader(&mut file)
        .map_err(|e| BuildError::Infra(format!("storing the {what} layer: {e}")))?;
    Ok(LayerRef {
        descriptor: Descriptor::new(OCI_LAYER_TAR, digest.clone(), size),
        diff_id: digest,
    })
}

/// The layer of the image's generated files: root-owned, with their parents.
fn files_layer(files: &[GeneratedFile], out: std::fs::File) -> Result<std::fs::File, BuildError> {
    let mtime = epoch();
    let mut paths: BTreeMap<String, Option<&GeneratedFile>> = BTreeMap::new();
    for f in files {
        let rel = f.path.trim_start_matches('/').to_string();
        let parents: BTreeSet<String> = rel.match_indices('/').map(|(i, _)| rel[..i].to_string()).collect();
        for p in parents {
            paths.entry(p).or_insert(None);
        }
        if paths.insert(rel, Some(f)).flatten().is_some() {
            return Err(BuildError::Plan(format!("the image generates {} twice", f.path)));
        }
    }
    let mut tar = TarWriter::new(out);
    for (path, file) in &paths {
        match file {
            None => tar.dir(path, &Meta::root(0o755, mtime)),
            Some(f) => tar.file(
                path,
                &Meta::root(f.mode & 0o7777, mtime),
                f.content.len() as u64,
                &mut f.content.as_bytes(),
            ),
        }
        .map_err(io(format!("writing /{path}")))?;
    }
    tar.finish().map_err(io("finishing the files layer"))
}

fn tmp(ctx: &BuildCtx) -> Result<std::fs::File, BuildError> {
    std::fs::create_dir_all(ctx.home.runs()).map_err(io("creating the runs directory"))?;
    tempfile::tempfile_in(ctx.home.runs()).map_err(io("creating a layer file"))
}

/// Builds `target` and commits its image to the kiln store under `tags` (default
/// `potter/<target>:latest`).
pub fn build_target(
    ctx: &mut BuildCtx,
    target: &Target,
    repo_root: &Path,
    tags: &[String],
) -> Result<Built, BuildError> {
    let image = &target.image;
    if image.export.is_empty() && (image.base != target.build.base || !image.runtime_steps.is_empty()) {
        return Err(BuildError::Plan(format!(
            "target {}: an image with its own base or runtime steps needs `export` paths",
            target.name
        )));
    }
    // An image that exports has a base of its own: its chain runs beside the build's.
    let own_base = (!image.export.is_empty()).then(|| Chain {
        base: image.base.clone(),
        steps: image.runtime_steps.clone(),
    });
    let (chain, own) = run_chains(ctx, target, repo_root, own_base.as_ref())?;
    ctx.deps.insert(target.name.clone(), chain.layers.clone());
    let infra = |e: &dyn std::fmt::Display| BuildError::Infra(format!("target {}: {e}", target.name));
    // The image's base: its own chain (the run base and its runtime steps), or with no exports
    // the build chain itself, whose run base is the OCI base it was lowered onto or its composite.
    let mut steps = Vec::new();
    let mut bases = Vec::new();
    // Besides the run base and the image's layers: the catalog resolution of a composite run
    // base, the layers above the run base a rebase keeps, and those whose ELF files the app needs.
    let (run_base, run_chain, mut layers, run_catalog, mut kept, app): (
        RunBase,
        Chain,
        Vec<LayerRef>,
        Option<Resolution>,
        Vec<LayerRef>,
        Vec<LayerRef>,
    ) = if let (Some(run_chain), Some(run)) = (own_base, own) {
        let mut layers = run.layers.clone();
        let run_base = RunBase::of(ctx.store, &run).map_err(|e| infra(&e))?;
        steps.extend(run.records.iter().cloned());
        // Neither a composite nor the empty base is an image of its own.
        if run.catalog.is_none() && run.base_ref != crate::base::SCRATCH {
            bases.push(BaseRecord {
                reference: run.base_ref.clone(),
                digest: run.base.resolved.manifest_digest.clone(),
            });
        }
        let store = ctx.store;
        let listings = ctx.home.listings();
        let open: Vec<crate::merge::LayerOpen> = chain
            .layers
            .iter()
            .map(|l| crate::merge::LayerOpen::stored(store, &l.descriptor, &listings))
            .collect();
        let spill = ctx.home.runs();
        let spec = ExportSpec {
            exports: &image.export,
            epoch: epoch(),
            spill_dir: &spill,
        };
        let (file, _) = export_layer(&open, &spec, tmp(ctx)?)?;
        let export = store_layer(ctx.store, file, "export")?;
        // Re-packed on the host from the build chain's layers.
        steps.push(StepRecord {
            chain: target.name.clone(),
            step: "potter:export".into(),
            key: None,
            layer: export.diff_id.clone(),
            class: None,
        });
        let mut kept = run.layers[run.base.layers().len()..].to_vec();
        kept.push(export.clone());
        layers.push(export.clone());
        (run_base, run_chain, layers, run.catalog, kept, vec![export])
    } else {
        let n = chain.base.layers().len();
        let run_base = RunBase::new(
            ctx.store,
            &chain.base_ref,
            &chain.base,
            &chain.base.env(),
            &chain.layers[..n],
        )
        .and_then(|b| match &chain.catalog {
            Some(r) => b.with_catalog(ctx.store, r),
            None => Ok(b),
        })
        .map_err(|e| infra(&e))?;
        // A rebase resolves a composite's catalog base again; any other base is an OCI one.
        let base = match &chain.catalog {
            Some(_) => target.build.base.clone(),
            None => Base::Oci {
                reference: chain.base_ref.clone(),
                digest: None,
            },
        };
        let run_chain = Chain {
            base,
            steps: Vec::new(),
        };
        // With no export, every layer above the base is the app's.
        let above = chain.layers[n..].to_vec();
        (
            run_base,
            run_chain,
            chain.layers.clone(),
            chain.catalog.clone(),
            above.clone(),
            above,
        )
    };
    let mut files = image.files.clone();
    let services = default_services(image);
    if !services.is_empty() {
        files.push(GeneratedFile {
            path: launcher::PATH.into(),
            content: launcher::script(services, image.config.stop_signal.as_deref())?,
            mode: 0o755,
            name_in_dir: None,
        });
    }
    if !files.is_empty() {
        let file = files_layer(&files, tmp(ctx)?)?;
        let files = store_layer(ctx.store, file, "files")?;
        steps.push(StepRecord {
            chain: target.name.clone(),
            step: "potter:files".into(),
            key: None,
            layer: files.diff_id.clone(),
            class: None,
        });
        kept.push(files.clone());
        layers.push(files);
    }

    let base_env = crate::base::env_of(&run_base.resolved.config);
    let config = image_config(
        &ctx.platform,
        &base_env,
        &run_base.labels(),
        image,
        target.provider == potter_plan::DOCKERFILE_PROVIDER,
        layers.iter().map(|l| l.diff_id.clone()).collect(),
    );
    steps.extend(chain.records.iter().cloned());
    if chain.catalog.is_none()
        && chain.base_ref != crate::base::SCRATCH
        && !bases.iter().any(|b| b.digest == chain.base.resolved.manifest_digest)
    {
        bases.insert(
            0,
            BaseRecord {
                reference: chain.base_ref.clone(),
                digest: chain.base.resolved.manifest_digest.clone(),
            },
        );
    }
    let config_bytes = canonical_json(&config);
    let config_digest = ctx.store.put_bytes(&config_bytes).map_err(|e| infra(&e))?;
    let manifest = ImageManifest {
        schema_version: 2,
        media_type: Some(OCI_MANIFEST.into()),
        artifact_type: None,
        config: Descriptor::new(OCI_CONFIG, config_digest.clone(), config_bytes.len() as u64),
        layers: layers.iter().map(|l| l.descriptor.clone()).collect(),
        annotations: Some({
            let mut a = manifest_annotations(image, &potter_plan::hash_of(target).map_err(|e| infra(&e))?.hex());
            a.insert(
                ANN_RUN_CHAIN.into(),
                potter_plan::canonical_json(&run_chain).map_err(|e| infra(&e))?,
            );
            a.insert(ANN_MAX_LAYERS.into(), image.layer_budget().to_string());
            if let Some(r) = &run_catalog {
                let descriptors: Vec<Descriptor> = app.iter().map(|l| l.descriptor.clone()).collect();
                let mut warn = |w: String| (ctx.progress)(Progress::Warning(format!("target {}: {w}", target.name)));
                let needed = needed_sonames(ctx.store, &descriptors, Caps::default(), &mut warn)?;
                let kept: Vec<Digest> = kept.iter().map(|l| l.descriptor.digest.clone()).collect();
                a.extend(catalog_annotations(r, &kept, needed.as_ref()));
            }
            a
        }),
    };
    let manifest_digest = ctx.store.put_bytes(&canonical_json(&manifest)).map_err(|e| infra(&e))?;
    let tags: Vec<String> = if tags.is_empty() {
        vec![format!("potter/{}:latest", target.name)]
    } else {
        tags.to_vec()
    };
    for t in &tags {
        kiln_store::check_ref_name(t).map_err(|e| BuildError::Plan(format!("the tag {t}: {e}")))?;
    }
    let resolved = ResolvedImage {
        platform: ctx.platform.clone(),
        manifest_digest: manifest_digest.clone(),
        manifest,
        config_digest,
        config,
        ref_name: None,
    };
    let max_layers = image.layer_budget();
    if let Some(w) = potter_plan::budget::device_warning(max_layers) {
        (ctx.progress)(Progress::Warning(format!("target {}: {w}", target.name)));
    }
    let (digest, layer_report) =
        convert_within_budget(ctx.store, resolved, &tags[0], &run_base, max_layers).map_err(|e| infra(&e))?;
    let _lock = ctx.store.lock_shared().map_err(|e| infra(&e))?;
    for t in &tags {
        ctx.store.set_ref(t, &digest).map_err(|e| infra(&e))?;
    }
    let mut catalog: Vec<Resolution> = chain.catalog.into_iter().collect();
    catalog.extend(run_catalog.clone().filter(|r| !catalog.contains(r)));
    Ok(Built {
        target: target.name.clone(),
        reference: tags[0].clone(),
        digest,
        executed: chain.executed,
        cached: chain.cached,
        steps,
        bases,
        catalog,
        run_catalog,
        manifest_digest,
        layers: layer_report,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kiln_oci::Platform;
    use kiln_store::Digest;
    use potter_plan::{Base, Image, ImageConfig, Process};

    use super::*;

    fn image(processes: &[(&str, &[&str])]) -> Image {
        let mut config = ImageConfig::new("/app", "1000:1000");
        config.env.insert("B".into(), "image".into());
        config.env.insert("PATH".into(), "/usr/local/bin:/bin".into());
        config.stop_signal = Some("SIGQUIT".into());
        Image {
            base: Base::Oci {
                reference: "x:1".into(),
                digest: None,
            },
            runtime_steps: vec![],
            export: vec![],
            files: vec![],
            config,
            processes: processes
                .iter()
                .map(|(n, c)| {
                    let mut p = Process::new(c);
                    p.env.insert("C".into(), (*n).into());
                    (n.to_string(), p)
                })
                .collect(),
            services: BTreeMap::new(),
            max_layers: None,
        }
    }

    #[test]
    fn the_config_merges_env_and_runs_the_default_process() {
        let base_env: BTreeMap<String, String> = [("A", "base"), ("B", "base"), ("PATH", "/bin")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        let ids = vec![Digest::of(b"a"), Digest::of(b"b")];
        let c = image_config(
            &Platform::parse("linux/arm64").unwrap(),
            &base_env,
            &[("org.opencontainers.image.version", "13")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
            &image(&[("worker", &["w"]), ("web", &["/app/run", "--port", "8080"])]),
            false,
            ids.clone(),
        );
        assert_eq!((c.os.as_str(), c.architecture.as_str()), ("linux", "arm64"));
        assert_eq!(c.rootfs.diff_ids, ids);
        let cc = c.config.unwrap();
        assert_eq!(cc.entrypoint.unwrap(), ["/app/run", "--port", "8080"]);
        assert_eq!(
            cc.env.unwrap(),
            ["A=base", "B=image", "C=web", "PATH=/usr/local/bin:/bin"]
        );
        assert_eq!(cc.working_dir.as_deref(), Some("/app"));
        assert_eq!(cc.user.as_deref(), Some("1000:1000"));
        assert_eq!(cc.stop_signal.as_deref(), Some("SIGQUIT"));
        assert_eq!(
            cc.labels.unwrap()["org.opencontainers.image.version"],
            "13",
            "the base's labels are inherited"
        );
    }

    #[test]
    fn services_are_kilns_label_with_the_image_environment_and_user() {
        let mut img = image(&[("web", &["nginx"]), ("worker", &["w"])]);
        img.services.insert(
            "web".into(),
            vec![Service {
                name: "php-fpm".into(),
                command: vec!["php-fpm".into(), "-F".into()],
                ready: Ready::Unix("/tmp/php-fpm.sock".into()),
                stop_signal: "SIGQUIT".into(),
            }],
        );
        let env = BTreeMap::new();
        let c = image_config(&Platform::host(), &env, &env, &img, false, vec![])
            .config
            .unwrap();
        assert_eq!(c.entrypoint.unwrap(), ["nginx"]);
        let label = &c.labels.unwrap()["dev.kiln.services"];
        let parsed = kiln_image::types::services_from_label(label).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].ready, kiln_proto::Ready::Unix("/tmp/php-fpm.sock".into()));
        assert_eq!(parsed[0].stop_signal.as_deref(), Some("SIGQUIT"));
        assert_eq!(parsed[0].process.entrypoint, ["php-fpm", "-F"]);
        assert_eq!(parsed[0].process.env, c.env.unwrap());
        assert_eq!(parsed[0].process.user.as_deref(), Some("1000:1000"));
        // A worker of its own has no services.
        img.processes.remove("web");
        assert!(default_services(&img).is_empty());
    }

    #[test]
    fn a_lone_process_is_the_default_and_none_means_no_entrypoint() {
        let env = BTreeMap::new();
        let p = Platform::host();
        let lone = image_config(&p, &env, &env, &image(&[("worker", &["w"])]), false, vec![])
            .config
            .unwrap();
        assert_eq!(lone.entrypoint.unwrap(), ["w"]);
        let none = image_config(&p, &env, &env, &image(&[]), false, vec![]).config.unwrap();
        assert_eq!(none.entrypoint, None);
        let two = image_config(&p, &env, &env, &image(&[("a", &["a"]), ("b", &["b"])]), false, vec![])
            .config
            .unwrap();
        assert_eq!(
            two.entrypoint, None,
            "no web and several processes: the platform chooses"
        );
    }

    #[test]
    fn the_manifest_records_port_processes_labels_and_the_target_hash() {
        let mut img = image(&[("web", &["/app/run", "--port", "8080"]), ("worker", &["w"])]);
        img.config.port = Some(8080);
        img.config.labels.insert("team".into(), "a".into());
        let a = manifest_annotations(&img, "ab12");
        assert_eq!(a["dev.potter.port"], "8080");
        assert_eq!(a["dev.potter.process.web"], r#"["/app/run","--port","8080"]"#);
        assert_eq!(a["dev.potter.process.worker"], r#"["w"]"#);
        assert_eq!(a["dev.potter.target"], "ab12");
        assert_eq!(a["team"], "a");
        let none = manifest_annotations(&image(&[]), "ab12");
        assert!(!none.contains_key("dev.potter.port"));
    }

    #[test]
    fn a_process_workdir_wins() {
        let mut img = image(&[("web", &["x"])]);
        img.processes.get_mut("web").unwrap().workdir = Some("/srv".into());
        let c = image_config(
            &Platform::host(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &img,
            false,
            vec![],
        )
        .config
        .unwrap();
        assert_eq!(c.working_dir.as_deref(), Some("/srv"));
    }

    #[test]
    fn dockerfile_config_fields() {
        let mut img = image(&[]);
        img.config.entrypoint = Some(vec!["/app".into()]);
        img.config.cmd = Some(vec!["serve".into()]);
        img.config.exposed_ports.push("80/tcp".into());
        img.config.labels.insert("a".into(), "b".into());
        let base_labels: BTreeMap<String, String> = [("base".to_string(), "x".to_string())].into();
        let c = image_config(&Platform::host(), &BTreeMap::new(), &base_labels, &img, true, vec![])
            .config
            .unwrap();
        assert_eq!(c.entrypoint.unwrap(), ["/app"]);
        assert_eq!(c.cmd.unwrap(), ["serve"]);
        let labels = c.labels.unwrap();
        assert_eq!((labels["a"].as_str(), labels["base"].as_str()), ("b", "x"));
        assert!(UNSUPPORTED_CONFIG_FIELDS.contains(&"ExposedPorts"));
    }

    #[test]
    fn a_dockerfile_image_leaves_an_empty_user_and_empty_labels_out() {
        let mut img = image(&[]);
        img.config.user = String::new();
        let none = BTreeMap::new();
        let c = image_config(&Platform::host(), &none, &none, &img, true, vec![])
            .config
            .unwrap();
        assert_eq!((c.user, c.labels), (None, None), "as BuildKit writes them");
    }

    #[test]
    fn a_potter_toml_image_without_processes_keeps_its_config() {
        // Written before the Dockerfile frontend: base labels only, and the user even when empty.
        let mut img = image(&[]);
        img.config.user = String::new();
        img.config.labels.insert("team".into(), "a".into());
        let c = image_config(
            &Platform::parse("linux/arm64").unwrap(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &img,
            false,
            vec![Digest::of(b"a")],
        );
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"architecture":"arm64","os":"linux","config":{"User":"","Env":["B=image","PATH=/usr/local/bin:/bin"],"WorkingDir":"/app","StopSignal":"SIGQUIT","Labels":{}},"rootfs":{"type":"layers","diff_ids":["sha256:ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"]}}"#
        );
    }

    #[test]
    fn cmd_only_keeps_base_entrypoint_rule() {
        let mut img = image(&[("web", &["/app/run"])]);
        img.config.cmd = Some(vec!["x".into()]);
        let c = image_config(
            &Platform::host(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &img,
            false,
            vec![],
        )
        .config
        .unwrap();
        assert_eq!(
            c.entrypoint, None,
            "a Dockerfile's config, not the default process, decides"
        );
        assert_eq!(c.cmd.unwrap(), ["x"]);
    }

    #[test]
    fn process_images_keep_base_labels_only() {
        let mut img = image(&[("web", &["w"])]);
        img.config.labels.insert("team".into(), "a".into());
        let c = image_config(
            &Platform::host(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &img,
            false,
            vec![],
        )
        .config
        .unwrap();
        assert!(c.labels.unwrap().is_empty());
    }

    #[test]
    fn detected_image_config_unchanged() {
        let base_labels: BTreeMap<String, String> =
            [("org.opencontainers.image.version".to_string(), "13".to_string())].into();
        let c = image_config(
            &Platform::parse("linux/arm64").unwrap(),
            &BTreeMap::new(),
            &base_labels,
            &image(&[("worker", &["w"]), ("web", &["/app/run", "--port", "8080"])]),
            false,
            vec![Digest::of(b"a")],
        );
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"architecture":"arm64","os":"linux","config":{"User":"1000:1000","Env":["B=image","C=web","PATH=/usr/local/bin:/bin"],"Entrypoint":["/app/run","--port","8080"],"WorkingDir":"/app","StopSignal":"SIGQUIT","Labels":{"org.opencontainers.image.version":"13"}},"rootfs":{"type":"layers","diff_ids":["sha256:ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"]}}"#
        );
    }

    fn resolution() -> potter_catalog::Resolution {
        let entry = |name: &str, n: u8| potter_catalog::Entry {
            name: name.into(),
            line: "1".into(),
            version: "1.0".into(),
            arch: potter_catalog::Arch::Aarch64,
            kind: potter_catalog::Kind::Base,
            digest: format!("sha256:{}", format!("{n:02x}").repeat(32)),
            diff_id: format!("sha256:{}", format!("{n:02x}").repeat(32)),
            size: 1,
            media_type: kiln_oci::media::OCI_LAYER_TAR.into(),
            abi: BTreeMap::new(),
            requires: vec![],
            conflicts: vec![],
            env: BTreeMap::new(),
            provides_sonames: vec![],
            executor: "ns".into(),
            source: "https://example.test".into(),
            license: "MIT".into(),
            supersedes: None,
            fixes: vec![],
        };
        potter_catalog::Resolution {
            entries: vec![entry("os-min", 1), entry("go", 2)],
            constraints: vec!["os-min@13".into(), "go@1.27".into()],
            index_digest: format!("sha256:{}", "ab".repeat(32)),
        }
    }

    #[test]
    fn annotations_name_catalog_layers_index_and_constraints() {
        let r = resolution();
        let chain = [Digest::of(b"runtime step"), Digest::of(b"export")];
        let needed: BTreeSet<String> = ["libc.so.6".to_string()].into();
        let a = catalog_annotations(&r, &chain, Some(&needed));
        let json = |k: &str| serde_json::from_str::<serde_json::Value>(&a[k]).unwrap();
        assert_eq!(
            json(ANN_CATALOG_LAYERS),
            serde_json::json!([r.entries[0].digest, r.entries[1].digest]),
            "bottom first"
        );
        assert_eq!(
            json(ANN_CATALOG_CONSTRAINTS),
            serde_json::json!(["os-min@13", "go@1.27"])
        );
        assert_eq!(a[ANN_CATALOG_INDEX], r.index_digest);
        assert_eq!(
            json(ANN_CHAIN),
            serde_json::json!([chain[0].to_string(), chain[1].to_string()])
        );
        assert_eq!(json(ANN_SONAMES_NEEDED), serde_json::json!(["libc.so.6"]));
        assert_eq!(
            a.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                ANN_CATALOG_CONSTRAINTS,
                ANN_CATALOG_INDEX,
                ANN_CATALOG_LAYERS,
                ANN_CHAIN,
                ANN_SONAMES_NEEDED
            ]
        );
        // Sonames that could not be read are left out, not recorded as none.
        let a = catalog_annotations(&r, &chain, None);
        assert!(!a.contains_key(ANN_SONAMES_NEEDED), "{a:?}");
        assert!(a.contains_key(ANN_CATALOG_INDEX));
    }

    #[test]
    fn needed_sonames_read_every_given_layer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let x86 = crate::sonames::fixture::checked_in(crate::sonames::fixture::EM_X86_64);
        let other = crate::sonames::fixture::shared_object(crate::sonames::fixture::EM_X86_64, &["libz.so.1"], None);
        let layers = [
            layer(&store, &[("app/a.so", &x86)]),
            layer(&store, &[("app/b", &other)]),
        ];
        let found = needed_sonames(&store, &layers, crate::sonames::Caps::default(), &mut |w| panic!("{w}"))
            .unwrap()
            .unwrap();
        assert_eq!(
            found,
            ["libc.so.6", "libssl.so.3", "libz.so.1"].map(String::from).into()
        );
    }

    #[test]
    fn oversized_elf_omits_annotation_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let elf = crate::sonames::fixture::checked_in(crate::sonames::fixture::EM_AARCH64);
        let layers = [layer(&store, &[("app/big.so", &elf)])];
        let caps = crate::sonames::Caps::new(elf.len() as u64 - 1, crate::sonames::MAX_TOTAL, 10);
        let mut warnings = Vec::new();
        let found = needed_sonames(&store, &layers, caps, &mut |w| warnings.push(w)).unwrap();
        assert_eq!(found, None);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("/app/big.so") && warnings[0].contains(ANN_SONAMES_NEEDED),
            "{warnings:?}"
        );
    }

    fn layer(store: &Store, files: &[(&str, &[u8])]) -> Descriptor {
        let mut w = TarWriter::new(Vec::new());
        for (path, body) in files {
            w.file(path, &Meta::root(0o755, 0), body.len() as u64, &mut &body[..])
                .unwrap();
        }
        let tar = w.finish().unwrap();
        let digest = store.put_bytes(&tar).unwrap();
        Descriptor::new(OCI_LAYER_TAR, digest, tar.len() as u64)
    }
}

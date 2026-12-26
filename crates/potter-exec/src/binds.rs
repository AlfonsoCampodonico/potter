//! Read-only bind mounts (`RUN --mount=type=bind`, spec §5.1): each bind's source as a host
//! directory built for the step. A context source is the context after its `.dockerignore`
//! patterns, walked as `COPY` walks it (never out of the root); a stage or image source is its
//! subtree of the merged view, read as `copy_from` reads one. Both are written as a tar first, then
//! unpacked here within the unpack limits, and digested for the step's cache key.

use std::collections::BTreeSet;
use std::io::{Read, Seek};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use potter_plan::{Bind, BindSource, IgnoreRules, InputsLayout};
use sha2::{Digest as _, Sha256};

use crate::chain::{BuildCtx, LayerRef, image_layers, openers};
use crate::error::{BuildError, io};
use crate::inputs::{InputsSpec, build_inputs};
use crate::merge::{Below, CopySpec, copy_layer};
use crate::unpack::UnpackLimits;

/// A bind's source on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindTree {
    Dir(PathBuf),
    /// A source that is one file.
    File(PathBuf),
}

impl BindTree {
    pub(crate) fn path(&self) -> &Path {
        match self {
            BindTree::Dir(p) | BindTree::File(p) => p,
        }
    }
}

/// A materialised bind: where it is and the digest of what it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Materialised {
    pub tree: BindTree,
    /// `sha256:<hex>` over every entry's path, kind, mode, uid, gid, size and content (or link
    /// target), in path order.
    pub digest: String,
}

/// The name the source gets in the tar and under `at`.
const TREE: &str = "tree";

/// Builds `bind`'s source under `at` (an empty directory). A context source is under `root`; a
/// stage source is a stage of the target `stages_of` in `ctx.stages`.
pub(crate) fn materialise(
    bind: &Bind,
    ctx: &BuildCtx,
    root: &Path,
    stages_of: &str,
    at: &Path,
) -> Result<Materialised, BuildError> {
    let spill = ctx.home.runs();
    std::fs::create_dir_all(&spill).map_err(io("creating the runs directory"))?;
    let file = tempfile::tempfile_in(&spill).map_err(io("creating a bind file"))?;
    let mut file = match &bind.from {
        BindSource::Context => context_tar(bind, root, file)?,
        BindSource::Stage(stage) => {
            let layers = ctx
                .stages
                .get(&(stages_of.to_string(), stage.clone()))
                .map(|s| s.layers.clone())
                .ok_or_else(|| {
                    BuildError::Plan(format!(
                        "a bind reads the stage {stage}, which target {stages_of} did not build first"
                    ))
                })?;
            layers_tar(ctx, &layers, &bind.source, &spill, file)?
        }
        BindSource::Image { reference, digest } => {
            let layers = image_layers(ctx, reference, digest.as_deref())?;
            layers_tar(ctx, &layers, &bind.source, &spill, file)?
        }
    };
    file.rewind().map_err(io("reading a bind"))?;
    unpack(file, at, UnpackLimits::default())
}

/// The context source of `bind` as a tar, at [`TREE`]: a file there, or a directory's contents
/// under it, the `.dockerignore` patterns applied. Owned by root, as BuildKit sends the context.
fn context_tar(bind: &Bind, root: &Path, out: std::fs::File) -> Result<std::fs::File, BuildError> {
    let below = Below::empty();
    let spec = InputsSpec {
        root,
        include: std::slice::from_ref(&bind.source),
        exclude: &bind.exclude,
        dest: &format!("/{TREE}"),
        owner: (0, 0),
        epoch: 0,
        layout: InputsLayout::Docker,
        ignore: IgnoreRules::Docker,
        mode: None,
        unpack: None,
        below: &below,
        literal: true,
    };
    Ok(build_inputs(&spec, out)?.0)
}

/// `source` in the merged view of `layers` as a tar, at [`TREE`], its owners and modes kept.
fn layers_tar(
    ctx: &BuildCtx,
    layers: &[LayerRef],
    source: &str,
    spill: &Path,
    out: std::fs::File,
) -> Result<std::fs::File, BuildError> {
    let below = Below::empty();
    let paths = [source.to_string()];
    let spec = CopySpec {
        paths: &paths,
        globs: false,
        dest: &format!("/{TREE}"),
        owner: None,
        mode: None,
        made_dirs: ((0, 0), 0o755),
        epoch: 0,
        spill_dir: spill,
        below: &below,
    };
    Ok(copy_layer(&openers(ctx.store, ctx.home, layers), &spec, out)?.0)
}

fn hostile(e: std::io::Error) -> BuildError {
    BuildError::Hostile(format!("a bind's tar: {e}"))
}

/// Unpacks the tar `[context_tar]` or `[layers_tar]` wrote into `at`, within `limits`, and
/// digests it. Every path must stay under [`TREE`] and never pass through a symlink.
fn unpack(tar: impl Read, at: &Path, limits: UnpackLimits) -> Result<Materialised, BuildError> {
    let mut archive = tar::Archive::new(tar);
    let mut manifest = Sha256::new();
    let mut links = BTreeSet::new();
    let mut dirs: Vec<(PathBuf, u32)> = Vec::new();
    let (mut entries, mut bytes) = (0u64, 0u64);
    let mut top: Option<bool> = None;
    for entry in archive.entries().map_err(hostile)? {
        let mut e = entry.map_err(hostile)?;
        entries += 1;
        if entries > limits.max_entries {
            return Err(BuildError::Plan(format!(
                "a bind holds more than {} entries",
                limits.max_entries
            )));
        }
        let path = e.path().map_err(hostile)?.into_owned();
        let rel = relative(&path)?;
        if rel.match_indices('/').any(|(i, _)| links.contains(&rel[..i])) {
            return Err(BuildError::Hostile(format!(
                "a bind's entry {rel} goes through a symlink"
            )));
        }
        let dest = under(at, &rel);
        // Parents the tar left out (none of them a symlink, checked above).
        if let Some(parent) = dest.parent().filter(|_| !rel.is_empty()) {
            std::fs::create_dir_all(parent).map_err(io(format!("creating {}", parent.display())))?;
        }
        let h = e.header();
        let mode = h.mode().map_err(hostile)? & 0o7777;
        let (uid, gid) = (h.uid().map_err(hostile)?, h.gid().map_err(hostile)?);
        let kind = h.entry_type();
        let what = if kind.is_dir() {
            match std::fs::create_dir(&dest) {
                Ok(()) => {}
                // Not following a link: a directory entry over a symlink would chmod its target.
                Err(err)
                    if err.kind() == std::io::ErrorKind::AlreadyExists
                        && std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(BuildError::Hostile(format!(
                        "a bind's directory {rel} is over another entry"
                    )));
                }
                Err(err) => return Err(io(format!("creating {}", dest.display()))(err)),
            }
            dirs.push((dest.clone(), mode));
            "dir".to_string()
        } else if kind.is_file() {
            let size = h.size().map_err(hostile)?;
            bytes = bytes.saturating_add(size);
            if bytes > limits.max_bytes {
                return Err(BuildError::Plan(format!(
                    "a bind holds more than {} bytes",
                    limits.max_bytes
                )));
            }
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&dest)
                .map_err(io(format!("creating {}", dest.display())))?;
            let mut hashing = Hashing {
                inner: (&mut e).take(size),
                hasher: Sha256::new(),
            };
            let n = std::io::copy(&mut hashing, &mut f).map_err(io(format!("writing {}", dest.display())))?;
            if n != size {
                return Err(BuildError::Hostile(format!("a bind's entry {rel} is short")));
            }
            f.set_permissions(std::fs::Permissions::from_mode(mode))
                .map_err(io(format!("setting the mode of {}", dest.display())))?;
            format!("file\0{size}\0{:x}", hashing.hasher.finalize())
        } else if (kind.is_symlink() || kind.is_hard_link()) && rel.is_empty() {
            // The source is resolved before it is tarred (inside the context or the merged view):
            // a link at the top would make the tree's root a host link the mount follows.
            return Err(BuildError::Hostile(
                "a bind's source is a link at the top of its tree".into(),
            ));
        } else if kind.is_symlink() {
            let target = e.link_name().map_err(hostile)?.unwrap_or_default().into_owned();
            std::os::unix::fs::symlink(&target, &dest).map_err(io(format!("creating {}", dest.display())))?;
            links.insert(rel.clone());
            format!("symlink\0{}", target.display())
        } else if kind.is_hard_link() {
            let target = e.link_name().map_err(hostile)?.unwrap_or_default().into_owned();
            let target_rel = relative(&target)?;
            let through_link = target_rel
                .match_indices('/')
                .map(|(i, _)| &target_rel[..i])
                .chain(std::iter::once(target_rel.as_str()))
                .any(|p| links.contains(p));
            if through_link || target_rel.is_empty() {
                return Err(BuildError::Hostile(format!(
                    "a bind's hard link {rel} points at {target_rel}"
                )));
            }
            std::fs::hard_link(under(at, &target_rel), &dest).map_err(io(format!("creating {}", dest.display())))?;
            format!("hardlink\0{target_rel}")
        } else {
            return Err(BuildError::SpecialFile { path: rel });
        };
        if rel.is_empty() {
            top = Some(kind.is_dir());
        }
        manifest.update(format!("{rel}\0{what}\0{mode:o}\0{uid}\0{gid}\n").as_bytes());
    }
    let tree = at.join(TREE);
    if top.is_none() {
        std::fs::create_dir_all(&tree).map_err(io(format!("creating {}", tree.display())))?;
        dirs.push((tree.clone(), 0o755));
        manifest.update(format!("\0dir\0{:o}\00\00\n", 0o755).as_bytes());
    }
    // Deepest first, so a directory without write permission is filled before it is closed.
    for (dir, mode) in dirs.iter().rev() {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*mode))
            .map_err(io(format!("setting the mode of {}", dir.display())))?;
    }
    let tree = if top == Some(false) {
        BindTree::File(tree)
    } else {
        BindTree::Dir(tree)
    };
    Ok(Materialised {
        tree,
        digest: format!("sha256:{:x}", manifest.finalize()),
    })
}

/// Where the entry `rel` (relative to [`TREE`]) goes under `at`.
fn under(at: &Path, rel: &str) -> PathBuf {
    let tree = at.join(TREE);
    if rel.is_empty() { tree } else { tree.join(rel) }
}

/// `path` relative to [`TREE`] (`""` for the tree itself), checked to stay under it.
fn relative(path: &Path) -> Result<String, BuildError> {
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => parts.push(
                p.to_str()
                    .ok_or_else(|| BuildError::Hostile(format!("a bind's entry {} is not UTF-8", path.display())))?,
            ),
            Component::CurDir => {}
            _ => {
                return Err(BuildError::Hostile(format!(
                    "a bind's entry {} leaves its tree",
                    path.display()
                )));
            }
        }
    }
    if parts.first() != Some(&TREE) {
        return Err(BuildError::Hostile(format!(
            "a bind's entry {} is outside its tree",
            path.display()
        )));
    }
    Ok(parts[1..].join("/"))
}

/// Hashes what passes through it.
struct Hashing<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// Removes a directory of bind trees, whatever their modes.
pub(crate) fn remove(dir: &Path) {
    fn open_up(p: &Path) {
        let Ok(m) = std::fs::symlink_metadata(p) else { return };
        if m.is_dir() {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    open_up(&e.path());
                }
            }
        }
    }
    open_up(dir);
    let _ = std::fs::remove_dir_all(dir);
}

/// A step's binds, materialised for as long as it is held: their mounts (host path, target) and
/// the digest of them all for the step's key.
pub(crate) struct Bound {
    dir: Option<PathBuf>,
    pub mounts: Vec<(PathBuf, String)>,
    /// `None` for a step without binds, which keys as before binds existed.
    pub digest: Option<String>,
}

impl Drop for Bound {
    fn drop(&mut self) {
        if let Some(d) = &self.dir {
            remove(d);
        }
    }
}

/// Materialises each of `binds` of step `sname` under a directory of its own.
pub(crate) fn bind_all(
    ctx: &BuildCtx,
    sname: &str,
    binds: &[Bind],
    root: &Path,
    stages_of: &str,
) -> Result<Bound, BuildError> {
    let mut bound = Bound {
        dir: None,
        mounts: Vec::new(),
        digest: None,
    };
    if binds.is_empty() {
        return Ok(bound);
    }
    std::fs::create_dir_all(ctx.home.runs()).map_err(io("creating the runs directory"))?;
    let dir = tempfile::Builder::new()
        .prefix("binds-")
        .tempdir_in(ctx.home.runs())
        .map_err(io("creating a bind directory"))?
        .keep();
    bound.dir = Some(dir.clone());
    let mut digests = Vec::new();
    for (n, b) in binds.iter().enumerate() {
        let at = dir.join(n.to_string());
        std::fs::create_dir(&at).map_err(io(format!("creating {}", at.display())))?;
        let m = materialise(b, ctx, root, stages_of, &at).map_err(|e| match e {
            BuildError::Plan(m) => BuildError::Plan(format!("step {sname}: the bind at {}: {m}", b.target)),
            e => e,
        })?;
        digests.push((b.target.clone(), m.digest));
        let source = m.tree.path().to_path_buf();
        crate::ns::check_bind_source(&source)?;
        bound.mounts.push((source, b.target.clone()));
    }
    bound.digest = Some(binds_digest(&digests));
    Ok(bound)
}

/// One digest of each bind's target and tree digest, in the step's order.
pub(crate) fn binds_digest(binds: &[(String, String)]) -> String {
    let mut h = Sha256::new();
    for (target, digest) in binds {
        h.update(format!("{target}\0{digest}\n").as_bytes());
    }
    format!("sha256:{:x}", h.finalize())
}

/// The size of an ext4 holding `tree_bytes`: 1.25 times them, rounded up to a MiB, and at least
/// 16 MiB.
fn ext4_size(tree_bytes: u64) -> u64 {
    const MIB: u64 = 1 << 20;
    let scaled = tree_bytes.saturating_mul(5).div_ceil(4);
    (16 * MIB).max(scaled.div_ceil(MIB).saturating_mul(MIB))
}

/// The bytes `dir`'s tree takes: every entry rounded up to a 4 KiB block.
fn tree_bytes(dir: &Path) -> Result<u64, BuildError> {
    let m = std::fs::symlink_metadata(dir).map_err(io(format!("reading {}", dir.display())))?;
    let mut total = m.len().div_ceil(4096).max(1) * 4096;
    if m.is_dir() {
        for e in std::fs::read_dir(dir).map_err(io(format!("listing {}", dir.display())))? {
            let e = e.map_err(io(format!("listing {}", dir.display())))?;
            total = total.saturating_add(tree_bytes(&e.path())?);
        }
    }
    Ok(total)
}

/// An ext4 image of `dir` at `out`: `mkfs.ext4 -q -d <dir> -O ^has_journal <out> <size>`.
// The VM executor's bind disks (spec §4): unused until kiln can attach a read-only one.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn ext4_from_dir(dir: &Path, out: &Path) -> Result<(), BuildError> {
    ext4_with(Path::new("mkfs.ext4"), dir, out)
}

fn ext4_with(mkfs: &Path, dir: &Path, out: &Path) -> Result<(), BuildError> {
    let size = ext4_size(tree_bytes(dir)?);
    std::fs::File::create(out)
        .and_then(|f| f.set_len(size))
        .map_err(io(format!("creating {}", out.display())))?;
    let output = std::process::Command::new(mkfs)
        .arg("-q")
        .arg("-d")
        .arg(dir)
        .args(["-O", "^has_journal"])
        .arg(out)
        .arg(format!("{}k", size / 1024))
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                BuildError::Infra(format!(
                    "{} is missing: VM builds with bind mounts need it (e2fsprogs)",
                    mkfs.display()
                ))
            } else {
                BuildError::Infra(format!("running {}: {e}", mkfs.display()))
            }
        })?;
    if !output.status.success() {
        return Err(BuildError::Infra(format!(
            "{} -d {} failed ({}): {}",
            mkfs.display(),
            dir.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use potter_cache::{ExecutorClass, StepInput, base_key, step_key};
    use potter_plan::{Command, Step};

    use super::*;
    use crate::chain::tests_support::with_ctx;

    fn context(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (p, c) in files {
            let path = dir.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, c).unwrap();
        }
        dir
    }

    fn bind(from: BindSource, source: &str, target: &str, exclude: &[&str]) -> Bind {
        Bind {
            from,
            source: source.into(),
            target: target.into(),
            exclude: exclude.iter().map(|e| e.to_string()).collect(),
        }
    }

    /// Every path under `tree`, relative to it, sorted.
    fn listing(tree: &Path) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(root: &Path, p: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(p).unwrap() {
                let e = e.unwrap();
                out.push(e.path().strip_prefix(root).unwrap().display().to_string());
                if e.file_type().unwrap().is_dir() {
                    walk(root, &e.path(), out);
                }
            }
        }
        walk(tree, tree, &mut out);
        out.sort();
        out
    }

    #[test]
    fn context_bind_respects_ignore() {
        let ctx_dir = context(&[("app.js", "a"), ("secret.txt", "s"), ("lib/x.js", "x")]);
        let dir = tempfile::tempdir().unwrap();
        let m = with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
            let at = dir.path().join("at");
            std::fs::create_dir(&at).unwrap();
            materialise(
                &bind(BindSource::Context, ".", "/src", &["secret.txt"]),
                ctx,
                ctx_dir.path(),
                "app",
                &at,
            )
            .unwrap()
        });
        let BindTree::Dir(tree) = &m.tree else { panic!("{m:?}") };
        assert_eq!(listing(tree), ["app.js", "lib", "lib/x.js"]);
        assert_eq!(std::fs::read(tree.join("lib/x.js")).unwrap(), b"x");
    }

    #[test]
    fn a_context_file_bind_is_one_file() {
        let ctx_dir = context(&[("go.mod", "module x\n"), ("main.go", "package main\n")]);
        let dir = tempfile::tempdir().unwrap();
        let m = with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
            let at = dir.path().join("at");
            std::fs::create_dir(&at).unwrap();
            materialise(
                &bind(BindSource::Context, "go.mod", "/src/go.mod", &[]),
                ctx,
                ctx_dir.path(),
                "app",
                &at,
            )
            .unwrap()
        });
        let BindTree::File(file) = &m.tree else { panic!("{m:?}") };
        assert_eq!(std::fs::read(file).unwrap(), b"module x\n");
        // A missing source is the plan's error.
        let e = with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
            let at = dir.path().join("at2");
            std::fs::create_dir(&at).unwrap();
            materialise(
                &bind(BindSource::Context, "nope", "/x", &[]),
                ctx,
                ctx_dir.path(),
                "app",
                &at,
            )
            .unwrap_err()
        });
        assert_eq!(e.exit_code(), 2, "{e}");
    }

    #[test]
    fn a_context_bind_source_is_literal() {
        let ctx_dir = context(&[("a*b", "star"), ("axb", "x"), ("a[x]b", "class")]);
        let dir = tempfile::tempdir().unwrap();
        let bind_at = |n: &str, source: &str| {
            with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
                let at = dir.path().join(n);
                std::fs::create_dir(&at).unwrap();
                materialise(
                    &bind(BindSource::Context, source, "/x", &[]),
                    ctx,
                    ctx_dir.path(),
                    "app",
                    &at,
                )
            })
        };
        for (n, source, want) in [("1", "a*b", "star"), ("2", "a[x]b", "class")] {
            let m = bind_at(n, source).unwrap();
            let BindTree::File(f) = &m.tree else {
                panic!("{source}: {m:?}")
            };
            assert_eq!(std::fs::read_to_string(f).unwrap(), want, "{source}");
        }
        // A pattern that would match `axb` names a file that doesn't exist.
        let e = bind_at("3", "a?b").unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
    }

    /// The key of a `Run` step whose binds digest to `digest`, as the chain computes it.
    fn key(step: &Step, digest: Option<&str>) -> potter_cache::CacheKey {
        let env = Default::default();
        step_key(
            &base_key("sha256:base"),
            &StepInput {
                step,
                inputs_digest: digest,
                env: &env,
                platform: "linux/arm64",
                class: ExecutorClass::Ns,
                secrets: &[],
            },
        )
        .unwrap()
    }

    #[test]
    fn bind_digest_changes_with_content() {
        let ctx_dir = context(&[("src/a.txt", "a"), ("notes.md", "n")]);
        let binds = vec![bind(BindSource::Context, "src", "/src", &[])];
        let step = Step::Run {
            name: "build".into(),
            command: Command::shell("cat /src/a.txt"),
            env: Default::default(),
            workdir: "/".into(),
            user: "0:0".into(),
            network: false,
            cache_mounts: vec![],
            secrets: vec![],
            binds: binds.clone(),
            timeout_secs: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let digest = || {
            with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
                let b = bind_all(ctx, "build", &binds, ctx_dir.path(), "app").unwrap();
                assert_eq!(b.mounts.len(), 1);
                b.digest.clone().unwrap()
            })
        };
        let first = digest();
        assert_eq!(first, digest(), "the same tree digests the same");
        std::fs::write(ctx_dir.path().join("notes.md"), "edited").unwrap();
        assert_eq!(key(&step, Some(&digest())), key(&step, Some(&first)), "an unbound file");
        std::fs::write(ctx_dir.path().join("src/a.txt"), "b").unwrap();
        let edited = digest();
        assert_ne!(edited, first);
        assert_ne!(key(&step, Some(&edited)), key(&step, Some(&first)), "a bound file");
        // A mode change is a change too.
        std::fs::set_permissions(ctx_dir.path().join("src/a.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(digest(), edited);
        // Nothing is left behind once the binds are dropped.
        let left: Vec<_> = std::fs::read_dir(dir.path().join("potter/runs"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().starts_with("binds-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_stage_bind_reads_the_merged_view() {
        use kiln_erofs::testtar::{Opts, TarBuilder};
        let o = Opts::default();
        let mut l0 = TarBuilder::new();
        l0.dir("out", &o.clone().mode(0o755))
            .file("out/app", b"app", &o.clone().mode(0o755))
            .file("out/gone", b"g", &o)
            .symlink("out/link", "app", &o);
        let mut l1 = TarBuilder::new();
        l1.whiteout("out/gone");
        let (reg, _reg_dir) = crate::testing::registry_with_layers("1", &[l0.finish(), l1.finish()], &[], "/");
        let reference = format!("{}/lib/base:1", reg.host());
        let dir = tempfile::tempdir().unwrap();
        let m = with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
            let at = dir.path().join("at");
            std::fs::create_dir(&at).unwrap();
            let image = BindSource::Image {
                reference: reference.clone(),
                digest: None,
            };
            materialise(&bind(image, "/out", "/mnt", &[]), ctx, dir.path(), "app", &at).unwrap()
        });
        let BindTree::Dir(tree) = &m.tree else { panic!("{m:?}") };
        assert_eq!(listing(tree), ["app", "link"]);
        assert_eq!(std::fs::read_link(tree.join("link")).unwrap(), Path::new("app"));
        let mode = std::fs::metadata(tree.join("app")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        // A stage nobody built is the plan's error.
        let e = with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
            let at = dir.path().join("at2");
            std::fs::create_dir(&at).unwrap();
            materialise(
                &bind(BindSource::Stage("s".into()), "/", "/mnt", &[]),
                ctx,
                dir.path(),
                "app",
                &at,
            )
            .unwrap_err()
        });
        assert_eq!(e.exit_code(), 2, "{e}");
    }

    /// A source that is a symlink to an absolute path resolves inside the source's own
    /// filesystem, never on the host; one that leads nowhere there is refused.
    #[test]
    fn a_symlinked_source_resolves_inside_its_filesystem() {
        use kiln_erofs::testtar::{Opts, TarBuilder};
        let o = Opts::default();
        let d = o.clone().mode(0o755);
        let mut l0 = TarBuilder::new();
        l0.dir("etc", &d)
            .file("etc/hosts", b"image hosts\n", &o)
            .dir("out", &d)
            .symlink("out/link", "/etc/hosts", &o)
            .symlink("out/dir", "/etc", &o)
            .symlink("out/nowhere", "/no/such/host/path", &o)
            .symlink("out/up", "../../../../etc/hosts", &o);
        let (reg, _reg_dir) = crate::testing::registry_with_layers("1", &[l0.finish()], &[], "/");
        let reference = format!("{}/lib/base:1", reg.host());
        let dir = tempfile::tempdir().unwrap();
        let bind_at = |n: &str, source: &str| {
            with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
                let at = dir.path().join(n);
                std::fs::create_dir(&at).unwrap();
                let image = BindSource::Image {
                    reference: reference.clone(),
                    digest: None,
                };
                materialise(&bind(image, source, "/x", &[]), ctx, dir.path(), "app", &at)
            })
        };
        for (n, source) in [("1", "/out/link"), ("2", "/out/up")] {
            let m = bind_at(n, source).unwrap();
            let BindTree::File(f) = &m.tree else {
                panic!("{source}: {m:?}")
            };
            assert!(!std::fs::symlink_metadata(f).unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read(f).unwrap(), b"image hosts\n", "{source}");
        }
        let m = bind_at("3", "/out/dir").unwrap();
        let BindTree::Dir(tree) = &m.tree else { panic!("{m:?}") };
        assert!(!std::fs::symlink_metadata(tree).unwrap().file_type().is_symlink());
        assert_eq!(listing(tree), ["hosts"]);
        let e = bind_at("4", "/out/nowhere").unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");

        // A context source that is a symlink out of the context is refused.
        let ctx_dir = context(&[("in.txt", "in")]);
        std::os::unix::fs::symlink("/etc/hosts", ctx_dir.path().join("out")).unwrap();
        std::os::unix::fs::symlink("in.txt", ctx_dir.path().join("ok")).unwrap();
        let e = with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
            let at = dir.path().join("5");
            std::fs::create_dir(&at).unwrap();
            materialise(
                &bind(BindSource::Context, "out", "/x", &[]),
                ctx,
                ctx_dir.path(),
                "app",
                &at,
            )
        })
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let m = with_ctx(dir.path(), &kiln_oci::Platform::host().to_string(), None, |ctx| {
            let at = dir.path().join("6");
            std::fs::create_dir(&at).unwrap();
            materialise(
                &bind(BindSource::Context, "ok", "/x", &[]),
                ctx,
                ctx_dir.path(),
                "app",
                &at,
            )
        })
        .unwrap();
        assert_eq!(std::fs::read(m.tree.path()).unwrap(), b"in");
        assert!(
            !std::fs::symlink_metadata(m.tree.path())
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn hostile_bind_tars_are_refused() {
        use kiln_erofs::testtar::{Opts, TarBuilder};
        let o = Opts::default();
        let mut through = TarBuilder::new();
        through.symlink("tree/l", "/etc", &o).file("tree/l/x", b"x", &o);
        let mut outside = TarBuilder::new();
        outside.file("other/x", b"x", &o);
        // A link at the top would make the tree's root a host link.
        let mut top_link = TarBuilder::new();
        top_link.symlink("tree", "/etc/shadow", &o);
        let mut top_hard = TarBuilder::new();
        top_hard.hardlink("tree", "/etc/shadow");
        // A hard link out of the tree, or through a symlink in it.
        let mut hard_out = TarBuilder::new();
        hard_out
            .dir("tree", &o.clone().mode(0o755))
            .hardlink("tree/h", "/etc/shadow");
        let mut hard_via = TarBuilder::new();
        hard_via
            .dir("tree", &o.clone().mode(0o755))
            .symlink("tree/l", "/etc", &o)
            .hardlink("tree/h", "tree/l/shadow");
        for t in [through, outside, top_link, top_hard, hard_out, hard_via] {
            let dir = tempfile::tempdir().unwrap();
            let e = unpack(&t.finish()[..], dir.path(), UnpackLimits::default()).unwrap_err();
            assert_eq!(e.exit_code(), 3, "{e}");
        }
        let mut big = TarBuilder::new();
        big.dir("tree", &o).file("tree/a", b"aaaa", &o).file("tree/b", b"b", &o);
        let dir = tempfile::tempdir().unwrap();
        let tight = UnpackLimits {
            max_entries: 10,
            max_bytes: 4,
        };
        let e = unpack(&big.finish()[..], dir.path(), tight).unwrap_err();
        assert!(e.to_string().contains("more than 4 bytes"), "{e}");
    }

    #[test]
    fn a_directory_entry_over_a_symlink_is_refused() {
        use kiln_erofs::testtar::{Opts, TarBuilder};
        use std::os::unix::fs::PermissionsExt;
        let o = Opts::default();
        let host = tempfile::tempdir().unwrap();
        std::fs::set_permissions(host.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut t = TarBuilder::new();
        t.dir("tree", &o.clone().mode(0o755))
            .symlink("tree/l", host.path().to_str().unwrap(), &o)
            .dir("tree/l", &o.clone().mode(0o777));
        let dir = tempfile::tempdir().unwrap();
        let e = unpack(&t.finish()[..], dir.path(), UnpackLimits::default()).unwrap_err();
        assert_eq!(e.exit_code(), 3, "{e}");
        let mode = std::fs::metadata(host.path()).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn ext4_size_has_a_floor_and_a_margin() {
        const MIB: u64 = 1 << 20;
        assert_eq!(ext4_size(0), 16 * MIB);
        assert_eq!(ext4_size(12 * MIB), 16 * MIB);
        assert_eq!(ext4_size(16 * MIB), 20 * MIB);
        assert_eq!(ext4_size(100 * MIB + 1), 126 * MIB);
    }

    #[test]
    fn a_missing_mkfs_is_infrastructure_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("f"), "x").unwrap();
        let e = ext4_with(Path::new("/nonexistent/mkfs.ext4"), &tree, &dir.path().join("o.ext4")).unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e}");
        assert!(e.to_string().contains("mkfs.ext4"), "{e}");
    }

    /// Needs `mkfs.ext4` on the PATH; skipped without it.
    #[test]
    fn an_ext4_holds_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("f"), "x").unwrap();
        let out = dir.path().join("o.ext4");
        match ext4_from_dir(&tree, &out) {
            Err(e) if e.to_string().contains("is missing") => return,
            r => r.unwrap(),
        }
        assert_eq!(std::fs::metadata(&out).unwrap().len(), 16 << 20);
    }
}

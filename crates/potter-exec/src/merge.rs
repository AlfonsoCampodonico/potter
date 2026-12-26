//! The merged view of a chain's layers (spec §9.6): export, and reading one file.
//!
//! Pass 1 reads only metadata, bottom layer first: whiteouts delete, opaque directories hide
//! their lower-layer contents, a later entry replaces an earlier one. Pass 2 copies the data of
//! the files that are needed, layer by layer, into a spill file, and the result is written in
//! path order. Layer contents are untrusted: a path with `..` or a leading `/` is a violation.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use kiln_oci::Descriptor;
use kiln_store::{Digest, Hasher, Store};
use potter_plan::Export;

use crate::error::{BuildError, io};
use crate::listing::{self, Listed, What};
use crate::tarball::{Meta, TarWriter};

type Open<'a> = Box<dyn Fn() -> Result<Box<dyn Read + Send>, BuildError> + 'a>;

/// One layer of a merged view: its uncompressed tar stream, which may be opened more than once.
pub struct LayerOpen<'a> {
    open: Open<'a>,
    /// Where its listing is kept, if it is.
    listing: Option<PathBuf>,
}

impl<'a> LayerOpen<'a> {
    pub fn new(open: impl Fn() -> Result<Box<dyn Read + Send>, BuildError> + 'a) -> Self {
        LayerOpen {
            open: Box::new(open),
            listing: None,
        }
    }

    /// The layer `d` in `store`, its listing kept in `listings`.
    pub fn stored(store: &'a Store, d: &'a Descriptor, listings: &Path) -> Self {
        LayerOpen {
            open: Box::new(move || crate::base::layer_reader(store, d)),
            listing: listing::kept_at(listings, &d.digest, d.size),
        }
    }

    fn open(&self) -> Result<Box<dyn Read + Send>, BuildError> {
        (self.open)()
    }

    fn listing(&self) -> Result<Vec<Listed>, BuildError> {
        if let Some(l) = self.listing.as_deref().and_then(listing::load) {
            return Ok(l);
        }
        let l = listing::list(self.open()?)?;
        if let Some(path) = &self.listing {
            listing::save(path, &l);
        }
        Ok(l)
    }
}

pub struct ExportSpec<'a> {
    pub exports: &'a [Export],
    pub epoch: u64,
    /// Where file data is staged while the layer is written.
    pub spill_dir: &'a Path,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportSummary {
    pub entries: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Dir,
    /// Data is the `index`-th entry of layer `layer` (a regular file entry).
    File {
        layer: usize,
        index: usize,
        size: u64,
    },
    Symlink(String),
    Fifo,
}

#[derive(Debug, Clone)]
struct Node {
    kind: Kind,
    mode: u32,
    uid: u64,
    gid: u64,
    /// The layer the entry came from (opaque directories hide only lower layers).
    from: usize,
    xattrs: Vec<(String, Vec<u8>)>,
}

/// A layer path without `./`, a leading `/` refused, `..` refused; `None` for the root itself.
pub(crate) fn normalise(raw: &[u8]) -> Result<Option<String>, BuildError> {
    let s = std::str::from_utf8(raw).map_err(|_| BuildError::Hostile("a layer path is not UTF-8".into()))?;
    if s.starts_with('/') {
        return Err(BuildError::Hostile(format!("the layer path {s:?} is absolute")));
    }
    let mut parts = Vec::new();
    for c in s.split('/') {
        match c {
            "" | "." => {}
            ".." => return Err(BuildError::Hostile(format!("the layer path {s:?} leaves the root"))),
            c => parts.push(c),
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

/// Removes `path` and everything under it (only entries from layers below `below`, if given).
fn remove_tree(map: &mut BTreeMap<String, Node>, path: &str, below: Option<usize>) {
    let prefix = format!("{path}/");
    let doomed: Vec<String> = map
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .filter(|(_, n)| below.is_none_or(|l| n.from < l))
        .map(|(k, _)| k.clone())
        .collect();
    for k in doomed {
        map.remove(&k);
    }
    if below.is_none() {
        map.remove(path);
    }
}

pub(crate) fn hostile(e: std::io::Error) -> BuildError {
    BuildError::Hostile(format!("a layer is not a valid tar stream: {e}"))
}

/// Pass 1: the merged metadata of `layers`, bottom first.
fn merged(layers: &[LayerOpen]) -> Result<BTreeMap<String, Node>, BuildError> {
    let mut map: BTreeMap<String, Node> = BTreeMap::new();
    for (li, layer) in layers.iter().enumerate() {
        let mut opaque = Vec::new();
        for Listed {
            index,
            path,
            what,
            mode,
            uid,
            gid,
            xattrs,
        } in layer.listing()?
        {
            let (dir, name) = match path.rsplit_once('/') {
                Some((d, n)) => (Some(d), n),
                None => (None, path.as_str()),
            };
            if name == ".wh..wh..opq" {
                opaque.push(dir.unwrap_or_default().to_string());
                continue;
            }
            if let Some(hidden) = name.strip_prefix(".wh.") {
                let target = dir.map_or_else(|| hidden.to_string(), |d| format!("{d}/{hidden}"));
                remove_tree(&mut map, &target, None);
                continue;
            }
            // A hardlink shares its target's inode: its metadata, not the link header's.
            let mut shared: Option<Node> = None;
            let kind = match what {
                What::Dir => Kind::Dir,
                What::File(size) => Kind::File { layer: li, index, size },
                What::Symlink(target) => Kind::Symlink(target),
                // The inode as the target holds it now: a later replacement of the target does
                // not change what this link holds.
                What::Link(target) => match map.get(&target) {
                    Some(n) if matches!(n.kind, Kind::File { .. }) => {
                        shared = Some(n.clone());
                        n.kind.clone()
                    }
                    _ => continue,
                },
                What::Fifo => Kind::Fifo,
                What::Whiteout => continue,
            };
            if kind != Kind::Dir {
                remove_tree(&mut map, &path, None);
            }
            let node = match shared {
                Some(target) => Node { from: li, ..target },
                None => Node {
                    kind,
                    mode,
                    uid,
                    gid,
                    from: li,
                    xattrs,
                },
            };
            map.insert(path, node);
        }
        for d in opaque {
            remove_tree(&mut map, &d, Some(li));
        }
    }
    Ok(map)
}

fn glob(pattern: &str) -> Result<GlobMatcher, BuildError> {
    GlobBuilder::new(pattern.trim_matches('/'))
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| BuildError::Plan(format!("the export exclude {pattern:?} is invalid: {e}")))
}

/// Pass 2: copies the data of `needed` (layer, index) entries into `spill`; returns their offsets.
fn spill(
    layers: &[LayerOpen],
    needed: &BTreeSet<(usize, usize)>,
    spill: &mut std::fs::File,
) -> Result<BTreeMap<(usize, usize), u64>, BuildError> {
    let mut offsets = BTreeMap::new();
    let mut at = 0u64;
    // Each layer with the last entry needed of it, past which nothing is read.
    let by_layer: BTreeMap<usize, usize> = needed.iter().copied().collect();
    for (li, last) in by_layer {
        let mut archive = tar::Archive::new(layers[li].open()?);
        for (index, entry) in archive.entries().map_err(hostile)?.enumerate().take(last + 1) {
            if !needed.contains(&(li, index)) {
                continue;
            }
            let mut entry = entry.map_err(hostile)?;
            let n = std::io::copy(&mut entry, spill).map_err(io("staging file data"))?;
            offsets.insert((li, index), at);
            at += n;
        }
    }
    Ok(offsets)
}

/// One flattened layer of the `exports` of `layers` (bottom first).
pub fn export_layer<W: Write>(
    layers: &[LayerOpen],
    spec: &ExportSpec,
    out: W,
) -> Result<(W, ExportSummary), BuildError> {
    let map = merged(layers)?;
    export_from(layers, &map, spec, None, None, None, out)
}

/// [`export_layer`], without what the merged view of `below` already holds: a file, symlink or
/// fifo with the same content and metadata at the same path.
pub fn export_layer_above<W: Write>(
    layers: &[LayerOpen],
    below: &[LayerOpen],
    spec: &ExportSpec,
    out: W,
) -> Result<(W, ExportSummary), BuildError> {
    let mut map = merged(layers)?;
    let under = merged(below)?;
    // The same apart from where the data is, which for files of one size is left to compare.
    let mut same = Vec::new();
    let mut files = Vec::new();
    for (path, n) in &map {
        let Some(u) = under.get(path) else { continue };
        if (n.mode, n.uid, n.gid, &n.xattrs) != (u.mode, u.uid, u.gid, &u.xattrs) {
            continue;
        }
        match (&n.kind, &u.kind) {
            (Kind::Dir, _) => {}
            (
                Kind::File { layer, index, size },
                Kind::File {
                    layer: ul,
                    index: ui,
                    size: us,
                },
            ) if size == us => files.push((path.clone(), (*layer, *index), (*ul, *ui))),
            (a, b) if a == b => same.push(path.clone()),
            _ => {}
        }
    }
    let ours = hashes(layers, &files.iter().map(|(_, id, _)| *id).collect())?;
    let theirs = hashes(below, &files.iter().map(|(_, _, id)| *id).collect())?;
    same.extend(
        files
            .into_iter()
            .filter(|(_, a, b)| ours[a] == theirs[b])
            .map(|(path, ..)| path),
    );
    for path in same {
        map.remove(&path);
    }
    export_from(layers, &map, spec, None, None, None, out)
}

/// The digests of the data of `wanted` (layer, index) entries.
fn hashes(
    layers: &[LayerOpen],
    wanted: &BTreeSet<(usize, usize)>,
) -> Result<BTreeMap<(usize, usize), Digest>, BuildError> {
    let mut out = BTreeMap::new();
    let by_layer: BTreeMap<usize, usize> = wanted.iter().copied().collect();
    for (li, last) in by_layer {
        let mut archive = tar::Archive::new(layers[li].open()?);
        for (index, entry) in archive.entries().map_err(hostile)?.enumerate().take(last + 1) {
            let mut entry = entry.map_err(hostile)?;
            if wanted.contains(&(li, index)) {
                let mut hasher = Hasher::new();
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = entry.read(&mut buf).map_err(hostile)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                out.insert((li, index), hasher.finish());
            }
        }
    }
    Ok(out)
}

/// What a `copy_from` step copies (spec §9.6 step 2).
pub struct CopySpec<'a> {
    /// Absolute paths in the source; with `globs`, a component with `*`, `?` or `[` makes a
    /// glob, each of whose matches is a path of its own.
    pub paths: &'a [String],
    pub globs: bool,
    /// A trailing `/` makes it a directory for single files.
    pub dest: &'a str,
    pub owner: Option<(u64, u64)>,
    pub mode: Option<u32>,
    /// The owner and permissions of the directories the copy makes because they are missing
    /// below.
    pub made_dirs: ((u64, u64), u32),
    pub epoch: u64,
    pub spill_dir: &'a Path,
    /// The filesystem the layer goes on.
    pub below: &'a Below,
}

/// Whether a path component is a glob (Go's `filepath.Match` syntax, as `COPY` takes).
fn is_wildcard(component: &str) -> bool {
    component.contains(['*', '?', '['])
}

/// The paths of `map` that `pattern` (absolute) matches, each component against one: the part
/// before the first glob component is resolved through symlinks, as a literal path is.
fn glob_matches(map: &BTreeMap<String, Node>, pattern: &str) -> Result<Vec<String>, BuildError> {
    let parts: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty()).collect();
    let first = parts.iter().position(|c| is_wildcard(c)).unwrap_or(parts.len());
    let Some(prefix) = resolve(map, &parts[..first].join("/")) else {
        return Ok(Vec::new());
    };
    let rest = &parts[first..];
    let matcher = GlobBuilder::new(&crate::inputs::go_glob(&rest.join("/")))
        .literal_separator(true)
        .build()
        .map_err(|e| BuildError::Plan(format!("copy_from: the path {pattern:?} is not a valid pattern: {e}")))?
        .compile_matcher();
    let under = |k: &str| -> Option<String> {
        if prefix.is_empty() {
            return Some(k.to_string());
        }
        k.strip_prefix(&prefix)?.strip_prefix('/').map(str::to_string)
    };
    Ok(map
        .keys()
        .filter_map(|k| under(k))
        .filter(|rel| rel.split('/').count() == rest.len() && matcher.is_match(rel))
        .map(|rel| {
            if prefix.is_empty() {
                rel
            } else {
                format!("{prefix}/{rel}")
            }
        })
        .collect())
}

/// One layer of `paths` from the merged view of `layers` at `dest`, as Docker's `COPY --from`
/// places them over the filesystem below: a directory's contents go into `dest`; a file becomes
/// `dest`, or lands inside it when `dest` ends in `/`, several paths are copied or `dest` is a
/// directory below; each match of a glob is a path of its own, and a glob may match nothing
/// (BuildKit's `AllowEmptyWildcard`), while a literal path must exist.
/// `dest` is resolved through the symlinks below. Directories that exist below keep their
/// metadata (the layer has no entry for them); missing ones are made with `made_dirs`, except
/// `dest` itself when a directory's contents go there, which takes that directory's metadata (as
/// BuildKit's copier creates it). A copied directory onto a non-directory below, or anything
/// else onto a directory below, is refused.
pub fn copy_layer<W: Write>(layers: &[LayerOpen], spec: &CopySpec, out: W) -> Result<(W, ExportSummary), BuildError> {
    let map = merged(layers)?;
    // (the name the path was asked by, its resolved path, whether it is a directory)
    let mut found = Vec::new();
    for p in spec.paths {
        let asked = if spec.globs && p.split('/').any(is_wildcard) {
            glob_matches(&map, p)?
        } else {
            vec![p.trim_matches('/').to_string()]
        };
        for a in asked {
            let missing = || BuildError::Plan(format!("copy_from: /{a} does not exist in the source"));
            // Symlinks on the way, the last one too, resolve in the source (as COPY --from does).
            let rel = resolve(&map, &a).ok_or_else(missing)?;
            let dir = rel.is_empty() || map.get(&rel).ok_or_else(missing)?.kind == Kind::Dir;
            let name = a.rsplit('/').next().unwrap_or(&a).to_string();
            found.push((name, rel, dir));
        }
    }
    // Symlinks below on the way to `dest` are followed, inside the image root: nothing is
    // written that would shadow a link.
    let dest = spec.below.resolve(spec.dest.trim_matches('/'))?;
    let into =
        spec.dest.ends_with('/') || found.len() > 1 || (!dest.is_empty() && spec.below.find(&dest) == Found::Dir);
    let exports: Vec<Export> = found
        .into_iter()
        .map(|(name, rel, dir)| {
            let to = if dir || !into {
                dest.clone()
            } else if dest.is_empty() {
                name
            } else {
                format!("{dest}/{name}")
            };
            Export {
                path: format!("/{rel}"),
                dest: format!("/{to}"),
                exclude: vec![],
            }
        })
        .collect();
    let export = ExportSpec {
        exports: &exports,
        epoch: spec.epoch,
        spill_dir: spec.spill_dir,
    };
    let place = Placement {
        below: spec.below,
        made_dirs: spec.made_dirs,
    };
    export_from(layers, &map, &export, spec.owner, spec.mode, Some(place), out)
}

/// Where a copy goes: over the filesystem `below`, making missing directories with `made_dirs`.
#[derive(Clone, Copy)]
struct Placement<'a> {
    below: &'a Below,
    made_dirs: ((u64, u64), u32),
}

/// `path` in the merged view with every symlink on the way resolved (40 at most); `None` for
/// a loop. `..` stops at the root.
fn resolve(map: &BTreeMap<String, Node>, path: &str) -> Option<String> {
    use std::collections::VecDeque;
    let split = |s: &str| -> VecDeque<String> { s.split('/').filter(|c| !c.is_empty()).map(String::from).collect() };
    let mut todo = split(path);
    let mut done: Vec<String> = Vec::new();
    let mut hops = 0;
    while let Some(c) = todo.pop_front() {
        match c.as_str() {
            "." => continue,
            ".." => {
                done.pop();
                continue;
            }
            _ => done.push(c),
        }
        if let Some(Node {
            kind: Kind::Symlink(target),
            ..
        }) = map.get(&done.join("/"))
        {
            hops += 1;
            if hops > 40 {
                return None;
            }
            done.pop();
            if target.starts_with('/') {
                done.clear();
            }
            let mut next = split(target);
            next.append(&mut todo);
            todo = next;
        }
    }
    Some(done.join("/"))
}

/// The selection of `spec` from `map` (the merged view of `layers`), with optional owner and
/// mode overrides, as one flattened layer: on its own, or placed over the filesystem below.
fn export_from<W: Write>(
    layers: &[LayerOpen],
    map: &BTreeMap<String, Node>,
    spec: &ExportSpec,
    owner: Option<(u64, u64)>,
    mode: Option<u32>,
    place: Option<Placement>,
    out: W,
) -> Result<(W, ExportSummary), BuildError> {
    // The output: path -> (source path, node).
    let mut chosen: BTreeMap<String, (String, Node)> = BTreeMap::new();
    for e in spec.exports {
        let src = e.path.trim_matches('/').to_string();
        let dst = e.dest.trim_matches('/').to_string();
        if !src.is_empty() && !map.contains_key(&src) {
            return Err(BuildError::Plan(format!(
                "the export path {} does not exist in the build",
                e.path
            )));
        }
        let excludes = e.exclude.iter().map(|p| glob(p)).collect::<Result<Vec<_>, _>>()?;
        let under = |k: &str| -> Option<String> {
            if src.is_empty() {
                return Some(k.to_string());
            }
            if k == src {
                return Some(String::new());
            }
            k.strip_prefix(&src)?.strip_prefix('/').map(str::to_string)
        };
        for (k, node) in map {
            let Some(rel) = under(k) else { continue };
            let excluded = !rel.is_empty()
                && excludes.iter().any(|m| {
                    rel.match_indices('/')
                        .map(|(i, _)| &rel[..i])
                        .chain(std::iter::once(rel.as_str()))
                        .any(|p| m.is_match(p))
                });
            if excluded {
                continue;
            }
            let out_path = match (dst.is_empty(), rel.is_empty()) {
                (_, true) => dst.clone(),
                (true, false) => rel.clone(),
                (false, false) => format!("{dst}/{rel}"),
            };
            if out_path.is_empty() {
                continue;
            }
            match chosen.get(&out_path) {
                // Two directories at one place merge, as COPY merges them.
                Some((_, prev)) if prev.kind == Kind::Dir && node.kind == Kind::Dir => continue,
                Some(_) => return Err(BuildError::Plan(format!("two exports write /{out_path}"))),
                None => {
                    chosen.insert(out_path.clone(), (k.clone(), node.clone()));
                }
            }
        }
    }
    // A path below an exported file or symlink cannot exist.
    for path in chosen.keys() {
        for (i, _) in path.match_indices('/') {
            if let Some((_, n)) = chosen.get(&path[..i])
                && n.kind != Kind::Dir
            {
                return Err(BuildError::Plan(format!(
                    "the exports put /{path} below /{}, which is not a directory",
                    &path[..i]
                )));
            }
        }
    }
    if let Some(Placement { below, .. }) = place {
        // What is copied replaces nothing that is not its kind (BuildKit's Dockerfile COPY never
        // sets alwaysReplaceExistingDestPaths), and a directory that exists below keeps its
        // metadata.
        for (path, (_, n)) in &chosen {
            match (n.kind == Kind::Dir, below.find_no_follow(path)) {
                (true, Found::Other) => {
                    return Err(BuildError::Plan(format!("cannot copy to non-directory: /{path}")));
                }
                (false, Found::Dir) => {
                    return Err(BuildError::Plan(format!(
                        "cannot replace to directory /{path} with file"
                    )));
                }
                _ => {}
            }
        }
        chosen.retain(|path, (_, n)| n.kind != Kind::Dir || below.find_no_follow(path) != Found::Dir);
    }
    // Missing parents of every exported path: root's 0755 ones on their own, or over the
    // filesystem below, those it does not have, made as the placement says.
    let ((uid, gid), made_mode) = place.map_or(((0, 0), 0o755), |p| p.made_dirs);
    let parents: Vec<String> = chosen
        .keys()
        .flat_map(|p| {
            p.match_indices('/')
                .map(|(i, _)| p[..i].to_string())
                .collect::<Vec<_>>()
        })
        .filter(|p| place.is_none_or(|pl| pl.below.find(p) != Found::Dir))
        .collect();
    for p in parents {
        chosen.entry(p).or_insert_with(|| {
            (
                String::new(),
                Node {
                    kind: Kind::Dir,
                    mode: made_mode,
                    uid,
                    gid,
                    from: 0,
                    xattrs: Vec::new(),
                },
            )
        });
    }
    // Exported paths sharing one inode's data: the first in path order holds the data, the
    // others are hardlinks to it, written after it.
    let mut holder: BTreeMap<(usize, usize), String> = BTreeMap::new();
    for (path, (_, n)) in &chosen {
        if let Kind::File { layer, index, .. } = n.kind {
            holder.entry((layer, index)).or_insert_with(|| path.clone());
        }
    }
    let needed: BTreeSet<(usize, usize)> = holder.keys().copied().collect();
    let mut staged = tempfile::tempfile_in(spec.spill_dir).map_err(io("creating the export spill file"))?;
    let offsets = spill(layers, &needed, &mut staged)?;

    let mut tar = TarWriter::new(out);
    let mut summary = ExportSummary { entries: 0, bytes: 0 };
    for (path, (src, n)) in &chosen {
        // Overrides apply to what was copied, never to the parents the layer creates for it.
        let copied = !src.is_empty();
        let symlink = matches!(n.kind, Kind::Symlink(_));
        let (uid, gid) = owner.filter(|_| copied).unwrap_or((n.uid, n.gid));
        let meta = Meta {
            mode: mode.filter(|_| !symlink && copied).unwrap_or(n.mode & 0o7777),
            uid,
            gid,
            mtime: spec.epoch,
        };
        summary.entries += 1;
        match &n.kind {
            Kind::Dir => tar.dir(path, &meta),
            Kind::Symlink(target) => tar.symlink(path, target, &meta),
            Kind::Fifo => tar.fifo(path, &meta),
            Kind::File { layer, index, size } => {
                let first = &holder[&(*layer, *index)];
                if first != path {
                    let (_, h) = &chosen[first];
                    let (uid, gid) = owner.unwrap_or((h.uid, h.gid));
                    let meta = Meta {
                        mode: mode.unwrap_or(h.mode & 0o7777),
                        uid,
                        gid,
                        mtime: spec.epoch,
                    };
                    tar.hardlink(path, first, &meta)
                } else {
                    let at = offsets[&(*layer, *index)];
                    staged.seek(SeekFrom::Start(at)).map_err(io("reading staged data"))?;
                    summary.bytes += size;
                    tar.pax_xattrs(&n.xattrs)
                        .and_then(|()| tar.file(path, &meta, *size, &mut (&staged).take(*size)))
                }
            }
        }
        .map_err(io(format!("writing /{path}")))?;
    }
    let out = tar.finish().map_err(io("finishing the export layer"))?;
    Ok((out, summary))
}

/// The size of `path` in the merged view of `layers`, when it is a regular file.
pub fn file_size(layers: &[LayerOpen], path: &str) -> Result<Option<u64>, BuildError> {
    Ok(match merged(layers)?.get(path.trim_matches('/')) {
        Some(Node {
            kind: Kind::File { size, .. },
            ..
        }) => Some(*size),
        _ => None,
    })
}

/// The content of `path` in the merged view of `layers`, when it is a regular file of at most
/// `cap` bytes.
pub fn read_file(layers: &[LayerOpen], path: &str, cap: u64) -> Result<Option<Vec<u8>>, BuildError> {
    let map = merged(layers)?;
    let Some(Node {
        kind: Kind::File { layer, index, size },
        ..
    }) = map.get(path.trim_matches('/'))
    else {
        return Ok(None);
    };
    if *size > cap {
        return Ok(None);
    }
    let mut archive = tar::Archive::new(layers[*layer].open()?);
    for (i, entry) in archive.entries().map_err(hostile)?.enumerate() {
        if i == *index {
            let mut data = Vec::new();
            entry
                .map_err(hostile)?
                .take(cap)
                .read_to_end(&mut data)
                .map_err(hostile)?;
            return Ok(Some(data));
        }
    }
    Ok(None)
}

/// What a path is in a merged view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    Missing,
    Dir,
    /// A file, a symlink loop, anything but a directory.
    Other,
}

/// What is at a path of which no component is a symlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Here {
    Missing,
    Dir,
    Symlink(String),
    Other,
}

/// The merged view of the layers below a step, asked what is at a path, with every symlink on
/// the way followed (as a `mkdir -p` or a copy into the image would).
pub struct Below {
    map: BTreeMap<String, Node>,
}

impl Below {
    /// Nothing below: every path but `/` is missing.
    pub fn empty() -> Self {
        Below { map: BTreeMap::new() }
    }

    /// The merged view of `layers`, bottom first.
    pub fn of(layers: &[LayerOpen]) -> Result<Self, BuildError> {
        Ok(Below { map: merged(layers)? })
    }

    /// What `path` (relative to `/`; a leading `/` is ignored) is.
    pub fn find(&self, path: &str) -> Found {
        match resolve(&self.map, path) {
            None => Found::Other,
            Some(r) if r.is_empty() => Found::Dir,
            Some(r) => match self.map.get(&r) {
                Some(Node { kind: Kind::Dir, .. }) => Found::Dir,
                Some(_) => Found::Other,
                None => Found::Missing,
            },
        }
    }

    /// `path` (relative to `/`) with every symlink on the way followed, inside the root: an
    /// absolute target starts again at `/` and `..` stops there, as in a chroot. Missing
    /// components are kept as they are.
    pub fn resolve(&self, path: &str) -> Result<String, BuildError> {
        resolve(&self.map, path).ok_or_else(|| BuildError::Plan(format!("a symlink loop below /{path}")))
    }

    /// What `path` itself is, its last component not followed (a symlink is `Other`); the
    /// symlinks on the way to it are followed, as [`Below::resolve`] follows them.
    pub fn find_no_follow(&self, path: &str) -> Found {
        let path = path.trim_matches('/');
        let (parent, name) = match path.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None if path.is_empty() => return Found::Dir,
            None => ("", path),
        };
        let Some(parent) = resolve(&self.map, parent) else {
            return Found::Other;
        };
        let at = if parent.is_empty() {
            name.to_string()
        } else {
            format!("{parent}/{name}")
        };
        match self.map.get(&at) {
            Some(Node { kind: Kind::Dir, .. }) => Found::Dir,
            Some(_) => Found::Other,
            None => Found::Missing,
        }
    }

    /// What is at `path` (relative to `/`), nothing followed.
    pub(crate) fn here(&self, path: &str) -> Here {
        match self.map.get(path).map(|n| &n.kind) {
            None => Here::Missing,
            Some(Kind::Dir) => Here::Dir,
            Some(Kind::Symlink(target)) => Here::Symlink(target.clone()),
            Some(_) => Here::Other,
        }
    }

    /// Whether anything lies under `path` (relative to `/`).
    pub(crate) fn holds_under(&self, path: &str) -> bool {
        let under = format!("{path}/");
        let next = self.map.range(under.clone()..).next();
        next.is_some_and(|(k, _)| k.starts_with(&under))
    }

    /// The first component of `path` (relative to `/`), walked one at a time without following
    /// anything, that is a symlink here, as `/a/b`; `None` when there is none.
    pub fn symlink_on(&self, path: &str) -> Option<String> {
        let mut at = String::new();
        for c in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            if c == ".." {
                at = at.rsplit_once('/').map_or(String::new(), |(p, _)| p.to_string());
                continue;
            }
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(c);
            match self.map.get(&at) {
                Some(Node {
                    kind: Kind::Symlink(_), ..
                }) => return Some(format!("/{at}")),
                Some(_) => {}
                // A directory no layer lists but a deeper entry implies (unpacking makes it):
                // keep walking while anything lies below it.
                None => {
                    let below = format!("{at}/");
                    if !self
                        .map
                        .range(below.clone()..)
                        .next()
                        .is_some_and(|(k, _)| k.starts_with(&below))
                    {
                        return None;
                    }
                }
            }
        }
        None
    }

    /// A view holding directories, and symlinks where a target is given, for tests.
    #[cfg(test)]
    pub(crate) fn with(entries: &[(&str, Option<&str>)]) -> Self {
        let map = entries
            .iter()
            .map(|(path, link)| {
                let kind = link.map_or(Kind::Dir, |t| Kind::Symlink(t.to_string()));
                let node = Node {
                    kind,
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    from: 0,
                    xattrs: Vec::new(),
                };
                (path.trim_matches('/').to_string(), node)
            })
            .collect();
        Below { map }
    }
}

#[cfg(test)]
mod tests {
    use kiln_erofs::testtar::{Opts, TarBuilder};
    use potter_plan::Export;

    use super::*;

    #[test]
    fn symlink_on_walks_without_following() {
        let below = Below::with(&[
            ("src", Some("/home/u/x")),
            ("app", None),
            ("app/link", Some("..")),
            ("usr", None),
        ]);
        assert_eq!(below.symlink_on("/src/go.mod").as_deref(), Some("/src"));
        assert_eq!(below.symlink_on("/src").as_deref(), Some("/src"));
        assert_eq!(below.symlink_on("/app/link/x").as_deref(), Some("/app/link"));
        assert_eq!(below.symlink_on("/app/./x/y"), None);
        assert_eq!(below.symlink_on("/usr/../src/x").as_deref(), Some("/src"));
        assert_eq!(below.symlink_on("/new/dir"), None);
        assert_eq!(below.symlink_on("/"), None);
        // A link whose parent no layer lists, as unpacking makes that parent a directory.
        let implied = Below::with(&[("src/link", Some("/home/u/x")), ("srcx", None)]);
        assert_eq!(implied.symlink_on("/src/link/go.mod").as_deref(), Some("/src/link"));
        assert_eq!(implied.symlink_on("/src/other/go.mod"), None);
        assert_eq!(implied.symlink_on("/sr/link"), None);
    }

    fn layer(bytes: Vec<u8>) -> LayerOpen<'static> {
        LayerOpen::new(move || Ok(Box::new(std::io::Cursor::new(bytes.clone())) as Box<dyn Read + Send>))
    }

    /// (path, type, mode, uid, data)
    type Out = Vec<(String, char, u32, u64, Vec<u8>)>;

    fn run(layers: &[LayerOpen], exports: &[(&str, &str, &[&str])]) -> Result<Out, BuildError> {
        let exports: Vec<Export> = exports
            .iter()
            .map(|(p, d, x)| Export {
                path: p.to_string(),
                dest: d.to_string(),
                exclude: x.iter().map(|s| s.to_string()).collect(),
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let spec = ExportSpec {
            exports: &exports,
            epoch: 0,
            spill_dir: dir.path(),
        };
        let (bytes, _) = export_layer(layers, &spec, Vec::new())?;
        let mut a = ::tar::Archive::new(bytes.as_slice());
        Ok(a.entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let h = e.header().clone();
                let kind = match h.entry_type() {
                    ::tar::EntryType::Directory => 'd',
                    ::tar::EntryType::Symlink => 'l',
                    ::tar::EntryType::Link => 'h',
                    ::tar::EntryType::Regular => 'f',
                    other => panic!("{other:?}"),
                };
                assert_eq!(h.mtime().unwrap(), 0);
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut e, &mut data).unwrap();
                (
                    e.path().unwrap().display().to_string(),
                    kind,
                    h.mode().unwrap(),
                    h.uid().unwrap(),
                    data,
                )
            })
            .collect())
    }

    fn export(layers: &[LayerOpen], exports: &[(&str, &str, &[&str])]) -> Out {
        run(layers, exports).unwrap()
    }

    fn paths(out: &Out) -> Vec<&str> {
        out.iter().map(|e| e.0.as_str()).collect()
    }

    #[test]
    fn whiteouts_and_opaque_dirs_hide_lower_entries() {
        let o = Opts::default();
        let mut l0 = TarBuilder::new();
        l0.dir("app", &o)
            .file("app/a", b"a", &o)
            .file("app/b", b"b", &o)
            .dir("app/d", &o)
            .file("app/d/old", b"o", &o);
        let mut l1 = TarBuilder::new();
        l1.whiteout("app/a").file("app/d/new", b"n", &o).opaque("app/d");
        let out = export(&[layer(l0.finish()), layer(l1.finish())], &[("/app", "/app", &[])]);
        assert_eq!(paths(&out), ["app", "app/b", "app/d", "app/d/new"]);
    }

    #[test]
    fn a_layer_above_another_leaves_out_what_that_one_holds() {
        let o = Opts::default();
        let mut whole = TarBuilder::new();
        whole
            .dir("bin", &o)
            .file("bin/same", b"same", &o)
            .file("bin/data", b"new!", &o)
            .file("bin/mode", b"mode", &o.clone().mode(0o700))
            .file("bin/more", b"more", &o)
            .symlink("bin/link", "same", &o)
            .symlink("bin/moved", "same", &o);
        let mut part = TarBuilder::new();
        part.dir("bin", &o)
            .file("bin/same", b"same", &o)
            .file("bin/data", b"old!", &o)
            .file("bin/mode", b"mode", &o)
            .symlink("bin/link", "same", &o)
            .symlink("bin/moved", "data", &o);
        let exports = [Export {
            path: "/".into(),
            dest: "/".into(),
            exclude: vec![],
        }];
        let dir = tempfile::tempdir().unwrap();
        let spec = ExportSpec {
            exports: &exports,
            epoch: 0,
            spill_dir: dir.path(),
        };
        let (bytes, _) =
            export_layer_above(&[layer(whole.finish())], &[layer(part.finish())], &spec, Vec::new()).unwrap();
        let mut names: Vec<String> = ::tar::Archive::new(bytes.as_slice())
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .filter(|p| p.starts_with("bin/"))
            .collect();
        names.sort();
        assert_eq!(names, ["bin/data", "bin/mode", "bin/more", "bin/moved"]);
    }

    #[test]
    fn export_remaps_excludes_and_normalises_mtime_only() {
        let o = Opts::default().uid(1000).gid(1000).mode(0o750).mtime(99);
        let mut l0 = TarBuilder::new();
        l0.dir("out", &o)
            .file("out/app", b"bin", &o)
            .dir("out/cache", &o)
            .file("out/cache/x", b"x", &o);
        let out = export(&[layer(l0.finish())], &[("/out", "/srv", &["cache"])]);
        assert_eq!(paths(&out), ["srv", "srv/app"]);
        let app = out.iter().find(|e| e.0 == "srv/app").unwrap();
        assert_eq!(
            (app.2 & 0o7777, app.3, app.4.as_slice()),
            (0o750, 1000, b"bin".as_slice())
        );
    }

    #[test]
    fn a_single_file_export_gets_its_parents() {
        let o = Opts::default();
        let mut l0 = TarBuilder::new();
        l0.dir("out", &o).file("out/app", b"bin", &o);
        let out = export(&[layer(l0.finish())], &[("/out/app", "/usr/local/bin/app", &[])]);
        assert_eq!(paths(&out), ["usr", "usr/local", "usr/local/bin", "usr/local/bin/app"]);
        assert_eq!(out[3].4, b"bin");
    }

    #[test]
    fn hardlinks_survive_inside_the_export_or_become_files() {
        let o = Opts::default();
        let mut l0 = TarBuilder::new();
        l0.dir("a", &o)
            .file("a/x", b"data", &o)
            .hardlink("a/y", "a/x")
            .dir("b", &o)
            .hardlink("b/z", "a/x");
        let bytes = l0.finish();
        let out = export(&[layer(bytes.clone())], &[("/b", "/b", &[])]);
        let z = out.iter().find(|e| e.0 == "b/z").unwrap();
        assert_eq!((z.1, z.4.as_slice()), ('f', b"data".as_slice()));
        let out = export(&[layer(bytes)], &[("/a", "/a", &[])]);
        assert_eq!(out.iter().find(|e| e.0 == "a/y").unwrap().1, 'h');
    }

    #[test]
    fn a_later_file_replaces_a_directory_and_its_subtree() {
        let o = Opts::default();
        let mut l0 = TarBuilder::new();
        l0.dir("app", &o).dir("app/x", &o).file("app/x/inner", b"i", &o);
        let mut l1 = TarBuilder::new();
        l1.file("app/x", b"file", &o);
        let out = export(&[layer(l0.finish()), layer(l1.finish())], &[("/app", "/app", &[])]);
        assert_eq!(paths(&out), ["app", "app/x"]);
    }

    /// (path, type, mode, uid, link target) of every entry, in stream order.
    fn headers(layers: &[LayerOpen], exports: &[(&str, &str, &[&str])]) -> Vec<(String, char, u32, u64, String)> {
        let exports: Vec<Export> = exports
            .iter()
            .map(|(p, d, x)| Export {
                path: p.to_string(),
                dest: d.to_string(),
                exclude: x.iter().map(|s| s.to_string()).collect(),
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let spec = ExportSpec {
            exports: &exports,
            epoch: 0,
            spill_dir: dir.path(),
        };
        let (bytes, _) = export_layer(layers, &spec, Vec::new()).unwrap();
        let mut a = ::tar::Archive::new(bytes.as_slice());
        a.entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let h = e.header();
                let kind = if h.entry_type() == ::tar::EntryType::Link {
                    'h'
                } else {
                    'x'
                };
                let link = e
                    .link_name()
                    .unwrap()
                    .map(|l| l.display().to_string())
                    .unwrap_or_default();
                (
                    e.path().unwrap().display().to_string(),
                    kind,
                    h.mode().unwrap(),
                    h.uid().unwrap(),
                    link,
                )
            })
            .collect()
    }

    #[test]
    fn a_hardlink_never_precedes_its_target_and_carries_its_metadata() {
        let exe = Opts::default().mode(0o755).uid(1000);
        let mut l0 = TarBuilder::new();
        // `perl` sorts before `perl5.36.0`, which holds the data in the source layer.
        l0.dir("usr", &exe)
            .file("usr/perl5.36.0", b"elf", &exe)
            .hardlink("usr/perl", "usr/perl5.36.0");
        let h = headers(&[layer(l0.finish())], &[("/usr", "/usr", &[])]);
        let mut seen = Vec::new();
        for (path, kind, mode, uid, link) in &h {
            if *kind == 'h' {
                assert!(
                    seen.contains(link),
                    "{path} links to {link} before it is written: {h:?}"
                );
            }
            if path != "usr" {
                assert_eq!((*mode & 0o7777, *uid), (0o755, 1000), "{path}: {h:?}");
            }
            seen.push(path.clone());
        }
        assert_eq!(h.iter().filter(|e| e.1 == 'h').count(), 1, "{h:?}");
    }

    #[test]
    fn a_hardlink_whose_target_was_replaced_keeps_the_old_data() {
        let o = Opts::default();
        let mut l0 = TarBuilder::new();
        l0.dir("d", &o).file("d/a", b"OLD", &o).hardlink("d/b", "d/a");
        let mut l1 = TarBuilder::new();
        l1.file("d/a", b"NEW", &o);
        let out = export(&[layer(l0.finish()), layer(l1.finish())], &[("/d", "/d", &[])]);
        let get = |p: &str| out.iter().find(|e| e.0 == p).unwrap().clone();
        assert_eq!((get("d/a").1, get("d/a").4), ('f', b"NEW".to_vec()));
        assert_eq!((get("d/b").1, get("d/b").4), ('f', b"OLD".to_vec()));
    }

    #[test]
    fn exports_nesting_under_a_file_are_plan_errors() {
        let o = Opts::default();
        let mut t = TarBuilder::new();
        t.file("f", b"x", &o).dir("d", &o).file("d/y", b"y", &o);
        let err = run(&[layer(t.finish())], &[("/f", "/x", &[]), ("/d/y", "/x/y", &[])]).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
    }

    fn copy(
        layers: &[LayerOpen],
        paths: &[&str],
        dest: &str,
        owner: Option<(u64, u64)>,
        mode: Option<u32>,
    ) -> Result<Out, BuildError> {
        copy_over(layers, paths, dest, owner, mode, &Below::empty())
    }

    /// [`copy`] over `below`, making missing directories with the owner and mode, as a
    /// Dockerfile's copy makes them (with neither, root's 0755 ones).
    fn copy_over(
        layers: &[LayerOpen],
        paths: &[&str],
        dest: &str,
        owner: Option<(u64, u64)>,
        mode: Option<u32>,
        below: &Below,
    ) -> Result<Out, BuildError> {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        let spec = CopySpec {
            paths: &paths,
            dest,
            owner,
            mode,
            globs: true,
            made_dirs: if below_is_empty(below) {
                ((0, 0), 0o755)
            } else {
                (owner.unwrap_or((0, 0)), mode.map_or(0o755, |m| m & 0o777))
            },
            epoch: 0,
            spill_dir: dir.path(),
            below,
        };
        let (bytes, _) = copy_layer(layers, &spec, Vec::new())?;
        let mut a = ::tar::Archive::new(bytes.as_slice());
        Ok(a.entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let h = e.header().clone();
                let kind = if h.entry_type() == ::tar::EntryType::Directory {
                    'd'
                } else {
                    'f'
                };
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut e, &mut data).unwrap();
                (
                    e.path().unwrap().display().to_string(),
                    kind,
                    h.mode().unwrap(),
                    h.uid().unwrap(),
                    data,
                )
            })
            .collect())
    }

    fn built() -> Vec<LayerOpen<'static>> {
        let o = Opts::default().mode(0o755).uid(1000).gid(1000);
        let mut t = TarBuilder::new();
        t.dir("app", &o)
            .dir("app/dist", &o)
            .file("app/dist/index.html", b"<h1>", &o)
            .dir("app/dist/js", &o)
            .file("app/dist/js/a.js", b"a", &o)
            .file("app/bin", b"elf", &o);
        vec![layer(t.finish())]
    }

    #[test]
    fn copying_a_directory_copies_its_contents_into_dest() {
        let out = copy(&built(), &["/app/dist"], "/srv/www", None, None).unwrap();
        assert_eq!(
            paths(&out),
            ["srv", "srv/www", "srv/www/index.html", "srv/www/js", "srv/www/js/a.js"]
        );
    }

    #[test]
    fn copying_a_file_lands_at_dest_or_inside_a_dest_directory() {
        let to_name = copy(&built(), &["/app/bin"], "/usr/local/bin/app", None, None).unwrap();
        assert!(paths(&to_name).contains(&"usr/local/bin/app"));
        let into_dir = copy(&built(), &["/app/bin"], "/usr/local/bin/", None, None).unwrap();
        assert!(paths(&into_dir).contains(&"usr/local/bin/bin"));
        let several = copy(&built(), &["/app/bin", "/app/dist"], "/opt", None, None).unwrap();
        assert!(
            paths(&several).contains(&"opt/bin") && paths(&several).contains(&"opt/index.html"),
            "{:?}",
            paths(&several)
        );
    }

    #[test]
    fn owner_and_mode_override_every_copied_entry() {
        let out = copy(&built(), &["/app/dist"], "/srv/www", Some((33, 33)), Some(0o640)).unwrap();
        let f = out.iter().find(|e| e.0 == "srv/www/index.html").unwrap();
        assert_eq!((f.2 & 0o7777, f.3), (0o640, 33));
        let kept = copy(&built(), &["/app/dist"], "/srv/www", None, None).unwrap();
        let f = kept.iter().find(|e| e.0 == "srv/www/index.html").unwrap();
        assert_eq!((f.2 & 0o7777, f.3), (0o755, 1000));
    }

    #[test]
    fn overrides_never_touch_the_parents_a_copy_creates() {
        let out = copy(
            &built(),
            &["/app/bin"],
            "/etc/conf.d/x.conf",
            Some((33, 33)),
            Some(0o640),
        )
        .unwrap();
        for parent in ["etc", "etc/conf.d"] {
            let p = out.iter().find(|e| e.0 == parent).unwrap();
            assert_eq!((p.2 & 0o7777, p.3), (0o755, 0), "{parent}");
        }
        let f = out.iter().find(|e| e.0 == "etc/conf.d/x.conf").unwrap();
        assert_eq!((f.2 & 0o7777, f.3), (0o640, 33));
    }

    #[test]
    fn symlinked_sources_resolve_and_the_root_can_be_copied() {
        let o = Opts::default().mode(0o755);
        let mut t = TarBuilder::new();
        t.dir("usr", &o)
            .dir("usr/lib", &o)
            .file("usr/lib/x", b"lib", &o)
            .symlink("lib", "usr/lib", &o)
            .dir("app", &o)
            .dir("app/real", &o)
            .file("app/real/f", b"f", &o)
            .symlink("app/cur", "real", &o);
        let layers = vec![layer(t.finish())];
        let via_dir = copy(&layers, &["/app/cur"], "/dst", None, None).unwrap();
        assert!(paths(&via_dir).contains(&"dst/f"), "{:?}", paths(&via_dir));
        let via_parent = copy(&layers, &["/lib/x"], "/opt/x", None, None).unwrap();
        assert_eq!(via_parent.iter().find(|e| e.0 == "opt/x").unwrap().4, b"lib");
        let root = copy(&layers, &["/"], "/snapshot", None, None).unwrap();
        assert!(paths(&root).contains(&"snapshot/usr/lib/x"), "{:?}", paths(&root));
    }

    fn below_is_empty(below: &Below) -> bool {
        below.map.is_empty()
    }

    fn libs() -> Vec<LayerOpen<'static>> {
        let o = Opts::default().mode(0o755);
        let mut t = TarBuilder::new();
        t.dir("out", &o)
            .file("out/a.so", b"a", &o)
            .file("out/b.so", b"b", &o)
            .file("out/c.txt", b"c", &o)
            .dir("out/sub", &o)
            .file("out/sub/d.so", b"d", &o)
            .dir("build", &o)
            .dir("build/x", &o)
            .file("build/x/app", b"x", &o)
            .dir("build/y", &o)
            .file("build/y/app", b"y", &o);
        vec![layer(t.finish())]
    }

    #[test]
    fn copy_from_globs() {
        let out = copy(&libs(), &["/out/*.so"], "/lib/", None, None).unwrap();
        assert_eq!(
            paths(&out),
            ["lib", "lib/a.so", "lib/b.so"],
            "a glob does not cross `/`"
        );
        // Several matches go inside `dest`, even without a trailing `/`.
        let out = copy(&libs(), &["/out/[ab].so"], "/lib", None, None).unwrap();
        assert_eq!(paths(&out), ["lib", "lib/a.so", "lib/b.so"]);
        // One match is a path of its own: a file becomes `dest`.
        let out = copy(&libs(), &["/out/a.*"], "/usr/lib/liba.so", None, None).unwrap();
        assert!(paths(&out).contains(&"usr/lib/liba.so"), "{:?}", paths(&out));
        // A glob in a middle component; a matched directory places its contents.
        let out = copy(&libs(), &["/o*/sub/d.so"], "/lib/", None, None).unwrap();
        assert_eq!(paths(&out), ["lib", "lib/d.so"]);
        let out = copy(&libs(), &["/build/?"], "/srv", None, None).unwrap_err();
        assert!(out.to_string().contains("two exports write /srv/app"), "{out}");
        // A glob that matches nothing copies nothing; a missing literal path fails.
        let out = copy(&libs(), &["/out/*.dll", "/out/a.so"], "/lib/", None, None).unwrap();
        assert_eq!(paths(&out), ["lib", "lib/a.so"]);
        assert!(copy(&libs(), &["/out/*.dll"], "/lib/", None, None).unwrap().is_empty());
        let err = copy(&libs(), &["/out/a.dll"], "/lib/", None, None).unwrap_err();
        assert!(matches!(err, BuildError::Plan(_)), "{err}");
    }

    #[test]
    fn copy_from_glob_braces_are_literal() {
        // Go's `filepath.Match` has no alternation: `{a,b}` is the text itself.
        let o = Opts::default().mode(0o755);
        let mut t = TarBuilder::new();
        t.dir("out", &o)
            .file("out/a.so", b"a", &o)
            .file("out/b.so", b"b", &o)
            .file("out/x{a,b}.so", b"x", &o);
        let layers = vec![layer(t.finish())];
        let out = copy(&layers, &["/out/*{a,b}.so"], "/lib/", None, None).unwrap();
        assert_eq!(paths(&out), ["lib", "lib/x{a,b}.so"]);
        let out = copy(&layers, &["/o*/{a,b}.so"], "/lib/", None, None).unwrap();
        assert!(out.is_empty(), "{:?}", paths(&out));
    }

    #[test]
    fn a_copy_over_the_filesystem_below_keeps_its_directories_and_follows_its_links() {
        let below = Below::with(&[
            ("usr", None),
            ("usr/lib", None),
            ("lib", Some("usr/lib")),
            ("srv", None),
        ]);
        let o = Opts::default().mode(0o700).uid(5);
        let mut t = TarBuilder::new();
        t.dir("dist", &o)
            .file("dist/index.html", b"<h1>", &o)
            .dir("dist/js", &o)
            .file("bin", b"elf", &o);
        let src = vec![layer(t.finish())];
        // Parents that exist below get no entry; `dest` is resolved through `/lib`.
        let out = copy_over(&src, &["/bin"], "/lib/app", Some((33, 33)), None, &below).unwrap();
        assert_eq!(paths(&out), ["usr/lib/app"]);
        // A file onto a directory below lands inside it.
        let out = copy_over(&src, &["/bin"], "/srv", None, None, &below).unwrap();
        assert_eq!(paths(&out), ["srv/bin"]);
        // A directory's contents into a directory below: `dest` keeps its metadata.
        let out = copy_over(&src, &["/dist"], "/srv", Some((33, 33)), None, &below).unwrap();
        assert_eq!(paths(&out), ["srv/index.html", "srv/js"]);
        // Missing parents are made with the step's owner and mode; a missing `dest` of a
        // directory's contents takes that directory's metadata, with the overrides.
        let out = copy_over(&src, &["/dist"], "/srv/www/site", Some((33, 33)), None, &below).unwrap();
        let get = |p: &str| out.iter().find(|e| e.0 == p).unwrap().clone();
        assert_eq!((get("srv/www").2 & 0o7777, get("srv/www").3), (0o755, 33));
        assert_eq!((get("srv/www/site").2 & 0o7777, get("srv/www/site").3), (0o700, 33));
        assert!(!paths(&out).contains(&"srv"), "{:?}", paths(&out));
        // What is copied replaces nothing that is not its kind.
        // A link at `dest` is followed, even to nothing; one inside it is not.
        let linked = Below::with(&[
            ("etc", None),
            ("etc/conf", Some("/nowhere")),
            ("etc/www", None),
            ("etc/www/js", Some("/x")),
        ]);
        let out = copy_over(&src, &["/dist"], "/etc/conf", None, None, &linked).unwrap();
        assert_eq!(paths(&out), ["nowhere", "nowhere/index.html", "nowhere/js"]);
        let err = copy_over(&src, &["/dist"], "/etc/www", None, None, &linked).unwrap_err();
        assert!(
            err.to_string().contains("cannot copy to non-directory: /etc/www/js"),
            "{err}"
        );
        let err = copy_over(
            &src,
            &["/bin"],
            "/x/",
            None,
            None,
            &Below::with(&[("x", None), ("x/bin", None)]),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("cannot replace to directory /x/bin with file"),
            "{err}"
        );
    }

    #[test]
    fn copying_a_missing_path_is_a_plan_error() {
        assert_eq!(copy(&built(), &["/nope"], "/x", None, None).unwrap_err().exit_code(), 2);
    }

    #[test]
    fn hostile_paths_are_refused() {
        let o = Opts::default();
        for bad in ["../x", "/etc/x", "a/../../x"] {
            let mut t = TarBuilder::new();
            t.file(bad, b"x", &o);
            let err = run(&[layer(t.finish())], &[("/a", "/a", &[])]).unwrap_err();
            assert!(matches!(err, BuildError::Hostile(_)), "{bad}: {err}");
        }
    }

    #[test]
    fn a_missing_export_path_and_colliding_exports_are_plan_errors() {
        let o = Opts::default();
        let mut t = TarBuilder::new();
        t.dir("a", &o).file("a/x", b"x", &o).dir("b", &o).file("b/x", b"y", &o);
        let bytes = t.finish();
        assert_eq!(
            run(&[layer(bytes.clone())], &[("/missing", "/m", &[])])
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            run(&[layer(bytes)], &[("/a", "/c", &[]), ("/b", "/c", &[])])
                .unwrap_err()
                .exit_code(),
            2
        );
    }

    #[test]
    fn a_layer_with_a_kept_listing_is_not_read_again_for_its_metadata() {
        let o = Opts::default();
        let mut t = TarBuilder::new();
        t.dir("etc", &o)
            .file("etc/hosts", b"h", &o)
            .hardlink("etc/link", "etc/hosts")
            .symlink("lib", "etc", &o);
        let bytes = t.finish();
        let dir = tempfile::tempdir().unwrap();
        let kept = |open: LayerOpen<'static>| LayerOpen {
            listing: Some(dir.path().join("layer")),
            ..open
        };
        let first = Below::of(&[kept(layer(bytes.clone()))]).unwrap();
        let unread = kept(LayerOpen::new(|| panic!("the layer was opened")));
        let second = Below::of(&[unread]).unwrap();
        assert_eq!(format!("{:?}", first.map), format!("{:?}", second.map));
        assert_eq!(second.find("lib/link"), Found::Other);
        // Data still comes from the layer.
        assert_eq!(read_file(&[kept(layer(bytes))], "etc/link", 9).unwrap().unwrap(), b"h");
    }

    #[test]
    fn read_file_sees_the_merged_view() {
        let o = Opts::default();
        let mut l0 = TarBuilder::new();
        l0.dir("etc", &o)
            .file("etc/passwd", b"root:x:0:0::/root:/bin/sh\n", &o)
            .file("etc/gone", b"g", &o);
        let mut l1 = TarBuilder::new();
        l1.file("etc/passwd", b"app:x:1000:1000::/home/app:/bin/sh\n", &o)
            .whiteout("etc/gone");
        let layers = [layer(l0.finish()), layer(l1.finish())];
        assert_eq!(
            read_file(&layers, "/etc/passwd", 1 << 20).unwrap().unwrap(),
            b"app:x:1000:1000::/home/app:/bin/sh\n"
        );
        assert_eq!(read_file(&layers, "/etc/gone", 1 << 20).unwrap(), None);
        assert_eq!(read_file(&layers, "/etc/passwd", 4).unwrap(), None, "over the cap");
    }
}

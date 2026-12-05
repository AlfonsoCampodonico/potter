//! Inputs layers (spec §9.2): the source files a step declares, as a deterministic layer.
//!
//! The walk holds a descriptor on each directory and opens every child relative to it with
//! `O_NOFOLLOW`, so nothing outside the target's root is ever reached, whatever a symlink or
//! a concurrent rename says. Symlinks are kept as symlinks. Under the tree layout they are
//! refused when their target leaves the root; under the docker layout they are copied as they
//! are, as `COPY` does (never followed).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};
use potter_plan::{IgnoreRules, InputsLayout};
use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, RawMode, fstat, openat, readlinkat, statat};

use crate::error::{BuildError, io};
use crate::tarball::{Meta, TarWriter};

/// Excluded wherever they appear as a path component (under potter's ignore rules).
pub const DEFAULT_EXCLUDES: [&str; 7] = [
    ".git",
    "node_modules",
    "vendor",
    "target",
    ".venv",
    "__pycache__",
    ".potter",
];

/// The largest `.potterignore` read.
const IGNORE_CAP: u64 = 1 << 20;

/// What to put in an inputs layer.
pub struct InputsSpec<'a> {
    /// The target's root on the host.
    pub root: &'a Path,
    /// Globs relative to the root; a pattern matching a directory takes its subtree. Under the
    /// docker layout, each is a `COPY` source: a path, or a wildcard matched one component at
    /// a time.
    pub include: &'a [String],
    /// Under potter's ignore rules, globs excluded for good; under docker's, `.dockerignore`
    /// lines (later ones win, `!` re-includes).
    pub exclude: &'a [String],
    /// Absolute path the files land under (or at, for one file under the docker layout).
    pub dest: &'a str,
    pub owner: (u64, u64),
    pub epoch: u64,
    pub layout: InputsLayout,
    pub ignore: IgnoreRules,
    /// Applied to every copied entry but symlinks, never to the directories placement creates.
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputsSummary {
    pub files: u64,
    pub bytes: u64,
}

fn glob(pattern: &str) -> Result<GlobMatcher, BuildError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| BuildError::Plan(format!("the pattern {pattern:?} is invalid: {e}")))
}

/// `rel` and each of its ancestors (`a`, `a/b`, `a/b/c` for `a/b/c`).
fn self_and_ancestors(rel: &str) -> impl Iterator<Item = &str> {
    rel.match_indices('/')
        .map(|(i, _)| &rel[..i])
        .chain(std::iter::once(rel))
}

fn matches(m: &GlobMatcher, rel: &str) -> bool {
    self_and_ancestors(rel).any(|p| m.is_match(p))
}

/// The permission bits of a raw `st_mode` (`u16` on macOS, `u32` on Linux).
#[allow(clippy::useless_conversion)]
fn perm(st_mode: RawMode) -> u32 {
    u32::from(st_mode) & 0o7777
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// `.dockerignore`-style lines: patterns relative to the root (a leading `/` is dropped),
/// comments and blank lines skipped, `!` re-including.
fn ignore_lines<'s>(lines: impl Iterator<Item = &'s str>) -> Result<Vec<(GlobMatcher, bool)>, BuildError> {
    let mut ignore = Vec::new();
    for line in lines.map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (negated, pattern) = match line.strip_prefix('!') {
            Some(p) => (true, p.trim()),
            None => (false, line),
        };
        let pattern = pattern.trim_start_matches('/').trim_end_matches('/');
        if !pattern.is_empty() {
            ignore.push((glob(pattern)?, negated));
        }
    }
    Ok(ignore)
}

/// Include and exclude rules. Potter's are the default excludes, `exclude` (for good), then
/// `.potterignore`; docker's are `exclude` alone, read as `.dockerignore`. Both ignore files
/// follow `.dockerignore`: later lines win, and `!` re-includes.
struct Rules {
    include: Vec<GlobMatcher>,
    /// Whether [`DEFAULT_EXCLUDES`] apply.
    defaults: bool,
    exclude: Vec<GlobMatcher>,
    ignore: Vec<(GlobMatcher, bool)>,
}

impl Rules {
    fn new(spec: &InputsSpec, potterignore: &str) -> Result<Self, BuildError> {
        let include = spec
            .include
            .iter()
            .map(|p| glob(p.trim_start_matches('/')))
            .collect::<Result<_, _>>()?;
        Ok(match spec.ignore {
            IgnoreRules::Potter => Self {
                include,
                defaults: true,
                exclude: spec
                    .exclude
                    .iter()
                    .map(|p| glob(p.trim_start_matches('/')))
                    .collect::<Result<_, _>>()?,
                ignore: ignore_lines(potterignore.lines())?,
            },
            IgnoreRules::Docker => Self {
                include,
                defaults: false,
                exclude: Vec::new(),
                ignore: ignore_lines(spec.exclude.iter().map(String::as_str))?,
            },
        })
    }

    fn included(&self, rel: &str) -> bool {
        self.include.iter().any(|m| matches(m, rel))
    }

    /// Excluded for good: nothing below can be re-included.
    fn excluded_for_good(&self, rel: &str) -> bool {
        (self.defaults && rel.split('/').any(|c| DEFAULT_EXCLUDES.contains(&c)))
            || self.exclude.iter().any(|m| matches(m, rel))
    }

    fn excluded(&self, rel: &str) -> bool {
        if self.excluded_for_good(rel) {
            return true;
        }
        let mut excluded = false;
        for (m, negated) in &self.ignore {
            if matches(m, rel) {
                excluded = !negated;
            }
        }
        excluded
    }

    /// Whether a directory's subtree can be skipped.
    fn prune(&self, rel: &str) -> bool {
        self.excluded_for_good(rel) || (!self.ignore.iter().any(|(_, n)| *n) && self.excluded(rel))
    }

    fn wanted(&self, rel: &str) -> bool {
        self.included(rel) && !self.excluded(rel)
    }
}

/// What an entry of the context is.
#[derive(Clone)]
enum Kind {
    Dir,
    /// The path relative to the root, re-opened when written.
    File {
        rel: String,
    },
    Symlink {
        target: String,
    },
}

/// An entry of the context, with its permission bits there.
struct Item {
    kind: Kind,
    mode: u32,
}

pub(crate) fn open_dir(dir: &OwnedFd, name: &str, rel: &str) -> Result<OwnedFd, BuildError> {
    openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| io(format!("opening {rel}"))(e.into()))
}

/// Opens the directory `rel` below `root` one component at a time, never following a symlink.
fn open_dir_beneath(root: &OwnedFd, rel: &str) -> Result<OwnedFd, BuildError> {
    let mut dir = open_dir(root, ".", rel)?;
    let mut here = String::new();
    for part in rel.split('/').filter(|c| !c.is_empty()) {
        here = join(&here, part);
        dir = open_dir(&dir, part, &here)?;
    }
    Ok(dir)
}

/// The names in `dir`, sorted bytewise.
pub(crate) fn names(dir: &OwnedFd, rel: &str) -> Result<Vec<String>, BuildError> {
    let listing = open_dir(dir, ".", rel)?;
    let mut out = Vec::new();
    for entry in Dir::new(listing).map_err(|e| io(format!("listing {rel}"))(e.into()))? {
        let entry = entry.map_err(|e| io(format!("listing {rel}"))(e.into()))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name =
            std::str::from_utf8(name).map_err(|_| BuildError::Plan(format!("{rel}: a file name is not UTF-8")))?;
        out.push(name.to_string());
    }
    out.sort();
    Ok(out)
}

/// Whether `target`, a symlink in directory `dir` (relative to the root), stays inside the root.
fn stays_inside(dir: &str, target: &str) -> bool {
    if target.starts_with('/') {
        return false;
    }
    let mut stack: Vec<&str> = dir.split('/').filter(|c| !c.is_empty()).collect();
    for c in target.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            c => stack.push(c),
        }
    }
    true
}

/// The symlink `name` in `dir`, which is `rel` relative to the root.
fn symlink(dir: &OwnedFd, name: &str, rel: &str) -> Result<String, BuildError> {
    let target = readlinkat(dir, name, Vec::new()).map_err(|e| io(format!("readlink {rel}"))(e.into()))?;
    Ok(target.to_string_lossy().into_owned())
}

struct Walk<'a> {
    rules: &'a Rules,
    /// Every entry not excluded is wanted (a docker source's subtree), not just included ones.
    all: bool,
    /// Symlinks leaving the root are kept (docker layout) instead of refused.
    escapes: bool,
    items: BTreeMap<String, Item>,
}

impl Walk<'_> {
    fn wanted(&self, rel: &str) -> bool {
        if self.all {
            !self.rules.excluded(rel)
        } else {
            self.rules.wanted(rel)
        }
    }

    fn walk(&mut self, dir: &OwnedFd, rel_dir: &str) -> Result<(), BuildError> {
        for name in names(dir, rel_dir)? {
            let rel = join(rel_dir, &name);
            let st = statat(dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| io(format!("stat {rel}"))(e.into()))?;
            let mode = perm(st.st_mode);
            match FileType::from_raw_mode(st.st_mode) {
                FileType::Directory => {
                    if self.rules.prune(&rel) {
                        continue;
                    }
                    if self.wanted(&rel) {
                        self.items.insert(rel.clone(), Item { kind: Kind::Dir, mode });
                    }
                    let child = open_dir(dir, &name, &rel)?;
                    self.walk(&child, &rel)?;
                }
                kind => {
                    if !self.wanted(&rel) {
                        continue;
                    }
                    let kind = match kind {
                        FileType::RegularFile => Kind::File { rel: rel.clone() },
                        FileType::Symlink => {
                            let target = symlink(dir, &name, &rel)?;
                            if !self.escapes && !stays_inside(rel_dir, &target) {
                                return Err(BuildError::SymlinkEscape { path: rel, target });
                            }
                            Kind::Symlink { target }
                        }
                        _ => return Err(BuildError::SpecialFile { path: rel }),
                    };
                    self.items.insert(rel, Item { kind, mode });
                }
            }
        }
        Ok(())
    }
}

/// Opens `rel` below `root` one component at a time, never following a symlink.
pub(crate) fn open_beneath(root: &OwnedFd, rel: &str) -> Result<OwnedFd, BuildError> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let file = parts.pop().unwrap_or_default();
    let mut dir: Option<OwnedFd> = None;
    for (i, part) in parts.iter().enumerate() {
        let here = parts[..=i].join("/");
        dir = Some(open_dir(dir.as_ref().unwrap_or(root), part, &here)?);
    }
    // Non-blocking: a FIFO swapped in for the file must not hang the build (the caller checks
    // the type with fstat).
    openat(
        dir.as_ref().unwrap_or(root),
        file,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| io(format!("opening {rel}"))(e.into()))
}

/// Reads the root's `.potterignore`, if it is a regular file.
fn potterignore(root: &OwnedFd) -> Result<String, BuildError> {
    let fd = match openat(
        root,
        ".potterignore",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(String::new()),
        Err(e) => return Err(BuildError::Plan(format!(".potterignore cannot be read: {e}"))),
    };
    let st = fstat(&fd).map_err(|e| io(".potterignore")(e.into()))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(BuildError::Plan(".potterignore must be a regular file".into()));
    }
    let mut text = String::new();
    std::fs::File::from(fd)
        .take(IGNORE_CAP)
        .read_to_string(&mut text)
        .map_err(io(".potterignore"))?;
    Ok(text)
}

/// An entry of the layer, keyed by its path in the layer.
struct Entry {
    kind: Kind,
    meta: Meta,
}

/// `path`'s missing ancestors in `layer`, as directories with `meta`.
fn add_parents(layer: &mut BTreeMap<String, Entry>, extra: Option<&str>, meta: Meta) {
    let parents: Vec<String> = layer
        .keys()
        .flat_map(|p| {
            p.match_indices('/')
                .map(|(i, _)| p[..i].to_string())
                .collect::<Vec<_>>()
        })
        .chain(extra.filter(|d| !d.is_empty()).map(str::to_string))
        .collect();
    for p in parents {
        layer.entry(p).or_insert(Entry { kind: Kind::Dir, meta });
    }
}

/// The tree layout: every included file at its path relative to the root, under `dest`.
fn tree_layer(
    spec: &InputsSpec,
    rules: &Rules,
    root: &OwnedFd,
    dest: &str,
) -> Result<BTreeMap<String, Entry>, BuildError> {
    let mut walk = Walk {
        rules,
        all: false,
        escapes: false,
        items: BTreeMap::new(),
    };
    walk.walk(root, "")?;
    let (uid, gid) = spec.owner;
    let meta = |mode| Meta {
        mode,
        uid,
        gid,
        mtime: spec.epoch,
    };
    let mut layer = BTreeMap::new();
    for (rel, item) in walk.items {
        let mode = match &item.kind {
            Kind::Symlink { .. } => 0o777,
            Kind::Dir => spec.mode.unwrap_or(0o755),
            Kind::File { .. } => spec.mode.unwrap_or(if item.mode & 0o111 != 0 { 0o755 } else { 0o644 }),
        };
        layer.insert(
            join(dest, &rel),
            Entry {
                kind: item.kind,
                meta: meta(mode),
            },
        );
    }
    add_parents(&mut layer, Some(dest), meta(0o755));
    Ok(layer)
}

/// Whether a `COPY` source component is a wildcard.
fn is_wildcard(component: &str) -> bool {
    component.contains(['*', '?', '[', '{'])
}

/// The entries the `COPY` source `pattern` names, relative to the root, with their raw
/// `st_mode`: a path, or a wildcard matched one component at a time. `.` is the root.
fn sources(root: &OwnedFd, pattern: &str, rules: &Rules) -> Result<Vec<(String, RawMode)>, BuildError> {
    let parts: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    if parts.is_empty() {
        return Ok(vec![(String::new(), FileType::Directory.as_raw_mode())]);
    }
    let mut dirs = vec![String::new()];
    let mut found = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let wildcard = if is_wildcard(part) { Some(glob(part)?) } else { None };
        let mut next = Vec::new();
        for dir_rel in &dirs {
            let dir = open_dir_beneath(root, dir_rel)?;
            let names = match &wildcard {
                Some(m) => names(&dir, dir_rel)?.into_iter().filter(|n| m.is_match(n)).collect(),
                None => vec![part.to_string()],
            };
            for name in names {
                let rel = join(dir_rel, &name);
                let st = match statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) => st,
                    Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => continue,
                    Err(e) => return Err(io(format!("stat {rel}"))(e.into())),
                };
                if last {
                    found.push((rel, st.st_mode));
                } else if FileType::from_raw_mode(st.st_mode) == FileType::Directory && !rules.prune(&rel) {
                    next.push(rel);
                }
            }
        }
        dirs = next;
    }
    Ok(found)
}

/// One `COPY` source that exists in the context.
enum Source {
    /// A file or symlink, placed by its name.
    Entry { rel: String, item: Item },
    /// A directory, whose contents are placed.
    Dir {
        rel: String,
        mode: u32,
        items: BTreeMap<String, Item>,
    },
}

/// The docker layout, as `COPY` places its sources: a file goes to `dest`, or inside it when
/// `dest` ends in `/` or there are several sources; a directory's contents go to `dest`; each
/// match of a wildcard is a source. A source the ignore rules leave out does not exist.
fn docker_layer(
    spec: &InputsSpec,
    rules: &Rules,
    root: &OwnedFd,
    dest: &str,
) -> Result<BTreeMap<String, Entry>, BuildError> {
    let mut found = Vec::new();
    for pattern in spec.include {
        let before = found.len();
        for (rel, st_mode) in sources(root, pattern, rules)? {
            let mode = perm(st_mode);
            match FileType::from_raw_mode(st_mode) {
                FileType::Directory => {
                    let mut walk = Walk {
                        rules,
                        all: true,
                        escapes: true,
                        items: BTreeMap::new(),
                    };
                    walk.walk(&open_dir_beneath(root, &rel)?, &rel)?;
                    if rel.is_empty() || !rules.excluded(&rel) || !walk.items.is_empty() {
                        // The context's root has no mode of its own in Docker's context.
                        let mode = if rel.is_empty() { 0o755 } else { mode };
                        found.push(Source::Dir {
                            rel,
                            mode,
                            items: walk.items,
                        });
                    }
                }
                _ if rules.excluded(&rel) => {}
                FileType::RegularFile => found.push(Source::Entry {
                    item: Item {
                        kind: Kind::File { rel: rel.clone() },
                        mode,
                    },
                    rel,
                }),
                FileType::Symlink => {
                    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
                    let target = symlink(&open_dir_beneath(root, dir)?, name, &rel)?;
                    found.push(Source::Entry {
                        item: Item {
                            kind: Kind::Symlink { target },
                            mode,
                        },
                        rel,
                    });
                }
                _ => return Err(BuildError::SpecialFile { path: rel }),
            }
        }
        if found.len() == before {
            return Err(BuildError::Plan(format!(
                "the source {pattern:?} matches nothing in the context (after its ignore rules)"
            )));
        }
    }

    let (uid, gid) = spec.owner;
    // What was copied gets the owner and the mode override.
    let copied = |item: &Item| {
        let mode = match item.kind {
            Kind::Symlink { .. } => 0o777,
            _ => spec.mode.unwrap_or(item.mode),
        };
        Meta {
            mode,
            uid,
            gid,
            mtime: spec.epoch,
        }
    };
    let into = spec.dest.ends_with('/') || found.len() > 1;
    let mut layer = BTreeMap::new();
    for source in found {
        match source {
            Source::Entry { rel, item } => {
                let to = if into {
                    join(dest, rel.rsplit('/').next().unwrap_or(&rel))
                } else {
                    dest.to_string()
                };
                let meta = copied(&item);
                layer.insert(to, Entry { kind: item.kind, meta });
            }
            Source::Dir { rel, mode, items } => {
                if !dest.is_empty() {
                    let meta = copied(&Item { kind: Kind::Dir, mode });
                    layer.insert(dest.to_string(), Entry { kind: Kind::Dir, meta });
                }
                for (path, item) in items {
                    let below = if rel.is_empty() {
                        path.as_str()
                    } else {
                        path.strip_prefix(&rel)
                            .and_then(|p| p.strip_prefix('/'))
                            .unwrap_or(&path)
                    };
                    let meta = copied(&item);
                    layer.insert(join(dest, below), Entry { kind: item.kind, meta });
                }
            }
        }
    }
    add_parents(&mut layer, None, Meta::root(0o755, spec.epoch));
    Ok(layer)
}

/// Writes the inputs layer `spec` describes to `out`.
pub fn build_inputs<W: Write>(spec: &InputsSpec, out: W) -> Result<(W, InputsSummary), BuildError> {
    let dest = spec.dest.trim_start_matches('/').trim_end_matches('/');
    if !spec.dest.starts_with('/') || dest.split('/').any(|c| c == "." || c == "..") {
        return Err(BuildError::Plan(format!(
            "the destination {:?} must be an absolute path without `.` or `..`",
            spec.dest
        )));
    }
    let root = rustix::fs::openat(
        CWD,
        spec.root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| io(format!("opening {}", spec.root.display()))(e.into()))?;
    let potterignore = match spec.ignore {
        IgnoreRules::Potter => potterignore(&root)?,
        IgnoreRules::Docker => String::new(),
    };
    let rules = Rules::new(spec, &potterignore)?;
    let layer = match spec.layout {
        InputsLayout::Tree => tree_layer(spec, &rules, &root, dest)?,
        InputsLayout::Docker => docker_layer(spec, &rules, &root, dest)?,
    };

    let mut tar = TarWriter::new(out);
    let mut summary = InputsSummary { files: 0, bytes: 0 };
    for (path, Entry { kind, meta }) in &layer {
        match kind {
            Kind::Dir => tar.dir(path, meta),
            Kind::Symlink { target } => tar.symlink(path, target, meta),
            Kind::File { rel } => {
                let fd = open_beneath(&root, rel)?;
                let st = fstat(&fd).map_err(|e| io(format!("stat {rel}"))(e.into()))?;
                if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                    return Err(BuildError::SpecialFile { path: rel.clone() });
                }
                let size = st.st_size as u64;
                summary.files += 1;
                summary.bytes += size;
                tar.file(path, meta, size, &mut std::fs::File::from(fd))
            }
        }
        .map_err(io(format!("writing {path}")))?;
    }
    let out = tar.finish().map_err(io("finishing the inputs layer"))?;
    Ok((out, summary))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        dir
    }

    /// (path, type, mode, uid, gid, mtime)
    fn entries(tar: &[u8]) -> Vec<(String, char, u32, u64, u64, u64)> {
        let mut a = ::tar::Archive::new(tar);
        a.entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let h = e.header();
                let kind = match h.entry_type() {
                    ::tar::EntryType::Directory => 'd',
                    ::tar::EntryType::Symlink => 'l',
                    ::tar::EntryType::Regular => 'f',
                    other => panic!("{other:?}"),
                };
                (
                    e.path().unwrap().display().to_string(),
                    kind,
                    h.mode().unwrap(),
                    h.uid().unwrap(),
                    h.gid().unwrap(),
                    h.mtime().unwrap(),
                )
            })
            .collect()
    }

    fn build(root: &Path, include: &[&str], exclude: &[&str]) -> Result<Vec<u8>, BuildError> {
        let include: Vec<String> = include.iter().map(|s| s.to_string()).collect();
        let exclude: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
        let spec = InputsSpec {
            root,
            include: &include,
            exclude: &exclude,
            dest: "/app",
            owner: (0, 0),
            epoch: 0,
            layout: InputsLayout::Tree,
            ignore: IgnoreRules::Potter,
            mode: None,
        };
        build_inputs(&spec, Vec::new()).map(|(v, _)| v)
    }

    fn files(tar: &[u8]) -> Vec<String> {
        entries(tar).into_iter().filter(|e| e.1 == 'f').map(|e| e.0).collect()
    }

    /// A `COPY`: docker layout and ignore rules, owned by 1000:1000.
    fn docker(
        root: &Path,
        include: &[&str],
        exclude: &[&str],
        dest: &str,
        mode: Option<u32>,
    ) -> Result<Vec<u8>, BuildError> {
        let include: Vec<String> = include.iter().map(|s| s.to_string()).collect();
        let exclude: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
        let spec = InputsSpec {
            root,
            include: &include,
            exclude: &exclude,
            dest,
            owner: (1000, 1000),
            epoch: 0,
            layout: InputsLayout::Docker,
            ignore: IgnoreRules::Docker,
            mode,
        };
        build_inputs(&spec, Vec::new()).map(|(v, _)| v)
    }

    /// (path, mode, uid, gid, kind) of every entry.
    fn listing(tar: &[u8]) -> Vec<(String, u32, u64, u64, char)> {
        entries(tar)
            .into_iter()
            .map(|(p, k, m, u, g, _)| (p, m & 0o7777, u, g, k))
            .collect()
    }

    fn e(path: &str, mode: u32, owner: u64, kind: char) -> (String, u32, u64, u64, char) {
        (path.to_string(), mode, owner, owner, kind)
    }

    /// `tree`, with every file's mode set to 0644.
    fn context(files: &[(&str, &str)]) -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let t = tree(files);
        for (p, _) in files {
            std::fs::set_permissions(t.path().join(p), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        t
    }

    #[test]
    fn docker_layout_file_to_file() {
        let t = context(&[("a.txt", "a"), ("b.txt", "b")]);
        assert_eq!(
            listing(&docker(t.path(), &["a.txt"], &[], "/x/b.txt", None).unwrap()),
            [e("x", 0o755, 0, 'd'), e("x/b.txt", 0o644, 1000, 'f')]
        );
    }

    #[test]
    fn docker_layout_file_into_dir() {
        let t = context(&[("a.txt", "a"), ("b.txt", "b")]);
        assert_eq!(
            listing(&docker(t.path(), &["a.txt"], &[], "/x/", None).unwrap()),
            [e("x", 0o755, 0, 'd'), e("x/a.txt", 0o644, 1000, 'f')]
        );
        assert_eq!(
            listing(&docker(t.path(), &["a.txt", "b.txt"], &[], "/x", None).unwrap()),
            [
                e("x", 0o755, 0, 'd'),
                e("x/a.txt", 0o644, 1000, 'f'),
                e("x/b.txt", 0o644, 1000, 'f')
            ]
        );
    }

    #[test]
    fn docker_layout_dir_contents() {
        use std::os::unix::fs::PermissionsExt;
        let t = context(&[("src/m/f", "f"), ("other", "o")]);
        for d in ["src", "src/m"] {
            std::fs::set_permissions(t.path().join(d), std::fs::Permissions::from_mode(0o750)).unwrap();
        }
        assert_eq!(
            listing(&docker(t.path(), &["src"], &[], "/app", None).unwrap()),
            [
                e("app", 0o750, 1000, 'd'),
                e("app/m", 0o750, 1000, 'd'),
                e("app/m/f", 0o644, 1000, 'f')
            ]
        );
        // `.` is the whole context.
        let f = files(&docker(t.path(), &["."], &[], "/app", None).unwrap());
        assert_eq!(f, ["app/other", "app/src/m/f"]);
    }

    #[test]
    fn docker_layout_wildcard() {
        let t = context(&[("a.json", "a"), ("b.json", "b"), ("c.txt", "c")]);
        assert_eq!(
            listing(&docker(t.path(), &["*.json"], &[], "/d", None).unwrap()),
            [
                e("d", 0o755, 0, 'd'),
                e("d/a.json", 0o644, 1000, 'f'),
                e("d/b.json", 0o644, 1000, 'f')
            ]
        );
        // One match of a wildcard is one source: it becomes `dest`.
        assert_eq!(files(&docker(t.path(), &["*.txt"], &[], "/d", None).unwrap()), ["d"]);
    }

    #[test]
    fn docker_layout_missing_source_is_an_error() {
        let t = context(&[("a.txt", "a")]);
        for missing in ["nope", "*.nope", "sub/nope"] {
            let err = docker(t.path(), &["a.txt", missing], &[], "/x/", None).unwrap_err();
            assert!(matches!(err, BuildError::Plan(_)), "{err}");
            assert_eq!(err.exit_code(), 2);
            assert!(err.to_string().contains(missing), "{err}");
        }
        // A source the ignore rules leave out does not exist either.
        let err = docker(t.path(), &["a.txt"], &["a.txt"], "/x/", None).unwrap_err();
        assert!(err.to_string().contains("a.txt"), "{err}");
    }

    #[test]
    fn docker_ignore_rules() {
        let t = context(&[
            ("vendor/x", "x"),
            ("a.md", "a"),
            ("README.md", "r"),
            (".potterignore", "vendor\nREADME.md\n"),
        ]);
        let f = files(&docker(t.path(), &["."], &["*.md", "!README.md"], "/app", None).unwrap());
        assert_eq!(f, ["app/.potterignore", "app/README.md", "app/vendor/x"]);
    }

    #[test]
    fn docker_ignore_reinclude_nested() {
        let t = context(&[("docs/keep/a/b", "b"), ("docs/drop", "d"), ("x", "x")]);
        let f = files(&docker(t.path(), &["."], &["docs", "!docs/keep/**"], "/app", None).unwrap());
        assert_eq!(f, ["app/docs/keep/a/b", "app/x"]);
        // The excluded directory still holds the re-included file, so it can be copied.
        let f = files(&docker(t.path(), &["docs"], &["docs", "!docs/keep/**"], "/app", None).unwrap());
        assert_eq!(f, ["app/keep/a/b"]);
    }

    #[test]
    fn mode_override() {
        let t = context(&[("src/m/f", "f"), ("src/g", "g")]);
        let l = listing(&docker(t.path(), &["src"], &[], "/a/b", Some(0o600)).unwrap());
        assert_eq!(
            l,
            [
                e("a", 0o755, 0, 'd'),
                e("a/b", 0o600, 1000, 'd'),
                e("a/b/g", 0o600, 1000, 'f'),
                e("a/b/m", 0o600, 1000, 'd'),
                e("a/b/m/f", 0o600, 1000, 'f')
            ]
        );
        // The tree layout applies it to what it copies, never to the directories it creates.
        let include = vec!["src".to_string()];
        let spec = InputsSpec {
            root: t.path(),
            include: &include,
            exclude: &[],
            dest: "/app",
            owner: (0, 0),
            epoch: 0,
            layout: InputsLayout::Tree,
            ignore: IgnoreRules::Potter,
            mode: Some(0o600),
        };
        let l = listing(&build_inputs(&spec, Vec::new()).unwrap().0);
        assert_eq!(
            l,
            [
                e("app", 0o755, 0, 'd'),
                e("app/src", 0o600, 0, 'd'),
                e("app/src/g", 0o600, 0, 'f'),
                e("app/src/m", 0o600, 0, 'd'),
                e("app/src/m/f", 0o600, 0, 'f')
            ]
        );
    }

    #[test]
    fn docker_layout_keeps_source_modes() {
        use std::os::unix::fs::PermissionsExt;
        let t = context(&[("run.sh", "#!/bin/sh"), ("key", "k")]);
        std::fs::set_permissions(t.path().join("run.sh"), std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::set_permissions(t.path().join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            listing(&docker(t.path(), &["run.sh", "key"], &[], "/bin/", None).unwrap()),
            [
                e("bin", 0o755, 0, 'd'),
                e("bin/key", 0o600, 1000, 'f'),
                e("bin/run.sh", 0o750, 1000, 'f')
            ]
        );
    }

    #[test]
    fn escaping_symlink_kept_under_docker() {
        let t = context(&[("x", "x")]);
        std::os::unix::fs::symlink("../../etc", t.path().join("l")).unwrap();
        let err = build(t.path(), &["**"], &[]).unwrap_err();
        assert!(matches!(err, BuildError::SymlinkEscape { .. }), "{err}");
        let tar = docker(t.path(), &["."], &[], "/app", None).unwrap();
        let ents = entries(&tar);
        let l = ents.iter().find(|e| e.0 == "app/l").unwrap();
        assert_eq!((l.1, l.3), ('l', 1000));
        let mut a = ::tar::Archive::new(tar.as_slice());
        let target = a
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| e.path().unwrap().to_str() == Some("app/l"))
            .unwrap()
            .link_name()
            .unwrap()
            .unwrap()
            .display()
            .to_string();
        assert_eq!(target, "../../etc");
    }

    #[test]
    fn the_layer_is_byte_identical_across_runs_and_mtimes() {
        let t = tree(&[("package.json", "{}"), ("src/index.js", "x"), ("src/lib/a.js", "y")]);
        let a = build(t.path(), &["**"], &[]).unwrap();
        filetime::set_file_mtime(
            t.path().join("src/index.js"),
            filetime::FileTime::from_unix_time(12345, 0),
        )
        .unwrap();
        let b = build(t.path(), &["**"], &[]).unwrap();
        assert_eq!(a, b);
        assert!(entries(&a).iter().all(|e| e.5 == 0));
        let paths: Vec<String> = entries(&a).into_iter().map(|e| e.0).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted, "entries are in path order");
    }

    #[test]
    fn includes_excludes_and_default_excludes() {
        let t = tree(&[
            ("package.json", "{}"),
            ("package-lock.json", "{}"),
            ("src/a.js", "x"),
            ("node_modules/x/i.js", "x"),
            ("sub/node_modules/y.js", "y"),
            (".git/HEAD", "r"),
            ("README.md", "r"),
        ]);
        assert_eq!(
            files(&build(t.path(), &["package.json", "package-lock.json"], &[]).unwrap()),
            ["app/package-lock.json", "app/package.json"]
        );
        assert_eq!(
            files(&build(t.path(), &["**"], &["*.md"]).unwrap()),
            ["app/package-lock.json", "app/package.json", "app/src/a.js"]
        );
        assert_eq!(
            files(&build(t.path(), &["src"], &[]).unwrap()),
            ["app/src/a.js"],
            "a directory includes its subtree"
        );
    }

    #[test]
    fn potterignore_negation_and_anchoring() {
        let t = tree(&[
            (".potterignore", "# comment\nlogs\n!logs/keep.log\n/tmp\n"),
            ("logs/a.log", "a"),
            ("logs/keep.log", "k"),
            ("tmp/x", "x"),
            ("src/tmp/y", "y"),
        ]);
        let f = files(&build(t.path(), &["**"], &[]).unwrap());
        assert!(
            f.contains(&"app/logs/keep.log".to_string()) && !f.contains(&"app/logs/a.log".to_string()),
            "{f:?}"
        );
        assert!(
            !f.contains(&"app/tmp/x".to_string()) && f.contains(&"app/src/tmp/y".to_string()),
            "{f:?}"
        );
    }

    #[test]
    fn modes_are_normalised_and_owner_applied() {
        use std::os::unix::fs::PermissionsExt;
        let t = tree(&[("run.sh", "#!/bin/sh"), ("data.txt", "d")]);
        std::fs::set_permissions(t.path().join("run.sh"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(t.path().join("data.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let include = vec!["**".to_string()];
        let spec = InputsSpec {
            root: t.path(),
            include: &include,
            exclude: &[],
            dest: "/app",
            owner: (33, 33),
            epoch: 7,
            layout: InputsLayout::Tree,
            ignore: IgnoreRules::Potter,
            mode: None,
        };
        let (tar, summary) = build_inputs(&spec, Vec::new()).unwrap();
        assert_eq!(summary.files, 2);
        let e = entries(&tar);
        let find = |p: &str| e.iter().find(|x| x.0 == p).unwrap().clone();
        assert_eq!(find("app/run.sh").2 & 0o7777, 0o755);
        assert_eq!(find("app/data.txt").2 & 0o7777, 0o644);
        assert_eq!(
            (find("app/data.txt").3, find("app/data.txt").4, find("app/data.txt").5),
            (33, 33, 7)
        );
        assert_eq!((find("app").1, find("app").2 & 0o7777, find("app").3), ('d', 0o755, 33));
    }

    #[test]
    fn escaping_symlinks_are_refused_and_inner_ones_kept() {
        let t = tree(&[("a/x", "x")]);
        std::os::unix::fs::symlink("../a/x", t.path().join("a/inner")).unwrap();
        let ok = build(t.path(), &["**"], &[]).unwrap();
        assert!(entries(&ok).iter().any(|e| e.0 == "app/a/inner" && e.1 == 'l'));
        for target in ["../../etc/passwd", "/etc/passwd", "../.."] {
            let t = tree(&[("x", "x")]);
            std::os::unix::fs::symlink(target, t.path().join("link")).unwrap();
            let err = build(t.path(), &["**"], &[]).unwrap_err();
            assert!(matches!(err, BuildError::SymlinkEscape { .. }), "{target}: {err}");
            assert_eq!(err.exit_code(), 2);
        }
    }

    #[test]
    fn a_symlinked_directory_is_not_descended_and_an_excluded_one_is_ignored() {
        let outside = tree(&[("secret", "s")]);
        let t = tree(&[("x", "x")]);
        std::os::unix::fs::symlink(outside.path(), t.path().join("dir")).unwrap();
        assert!(matches!(
            build(t.path(), &["**"], &[]),
            Err(BuildError::SymlinkEscape { .. })
        ));
        let f = files(&build(t.path(), &["x"], &[]).unwrap());
        assert_eq!(f, ["app/x"], "a symlink nobody includes is never looked at");
    }

    #[test]
    fn a_fifo_potterignore_fails_instead_of_hanging() {
        let t = tree(&[("x", "x")]);
        assert!(
            std::process::Command::new("mkfifo")
                .arg(t.path().join(".potterignore"))
                .status()
                .unwrap()
                .success()
        );
        let root = t.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(build(&root, &["**"], &[]).map(|_| ()).map_err(|e| e.exit_code()));
        });
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the build hung on a FIFO");
        assert_eq!(result, Err(2));
    }

    /// A fixed tree layout fixture: its tar's digest was computed before the docker layout
    /// existed, so the tree layout stays byte-identical.
    #[test]
    fn tree_layout_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let t = tree(&[
            (".potterignore", "logs\n!logs/keep.log\n"),
            ("package.json", "{}"),
            ("README.md", "r"),
            ("bin/run.sh", "#!/bin/sh\n"),
            ("src/index.js", "x"),
            ("src/lib/a.js", "y"),
            ("logs/a.log", "a"),
            ("logs/keep.log", "k"),
            ("node_modules/x/i.js", "x"),
        ]);
        for (p, mode) in [
            ("package.json", 0o644),
            ("README.md", 0o600),
            ("bin/run.sh", 0o700),
            ("src/index.js", 0o664),
            ("src/lib/a.js", 0o644),
            ("logs/a.log", 0o644),
            ("logs/keep.log", 0o640),
        ] {
            std::fs::set_permissions(t.path().join(p), std::fs::Permissions::from_mode(mode)).unwrap();
        }
        std::os::unix::fs::symlink("../src/index.js", t.path().join("bin/index")).unwrap();
        let include = vec!["**".to_string()];
        let exclude = vec!["*.md".to_string()];
        let spec = InputsSpec {
            root: t.path(),
            include: &include,
            exclude: &exclude,
            dest: "/srv/app",
            owner: (33, 33),
            epoch: 7,
            layout: InputsLayout::Tree,
            ignore: IgnoreRules::Potter,
            mode: None,
        };
        let (tar, _) = build_inputs(&spec, Vec::new()).unwrap();
        assert_eq!(
            kiln_store::Digest::of(&tar).to_string(),
            "sha256:b070d6b2c9755a0a434be5a19329d26470581008cc9352de66c1f4d6dfc5a068"
        );
    }

    #[test]
    fn special_files_are_refused_when_included() {
        let t = tree(&[("x", "x")]);
        let sock = std::os::unix::net::UnixListener::bind(t.path().join("sock")).unwrap();
        let err = build(t.path(), &["**"], &[]).unwrap_err();
        assert!(matches!(err, BuildError::SpecialFile { .. }), "{err}");
        assert!(build(t.path(), &["x"], &[]).is_ok());
        drop(sock);
    }
}

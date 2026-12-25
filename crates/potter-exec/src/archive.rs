//! `ADD <local archive>` (spec §6.3): the archive's entries placed over the filesystem below, as
//! BuildKit's `unpack` and moby's go-archive place them.
//!
//! An archive is found by its content, never by its name: gzip, bzip2, xz, zstd or no compression, around
//! something that starts with a valid tar entry. Anything else is copied as a file. The extraction is a
//! model, not a write to a disk: names, symlinks and hard links resolve inside the destination, as in
//! the chroot go-archive extracts in, so nothing an archive says reaches the host. An archive is a
//! tenant's file: its entries, its data and its header records are bounded.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::{BuildError, io};
use crate::inputs::{Entry, Kind};
use crate::merge::{Below, Here};
use crate::tarball::{Meta, TarWriter};
use crate::unpack::UnpackLimits;

/// The largest PAX header or GNU long name read.
const MAX_RECORD: u64 = 1 << 20;
/// The memory an xz stream may ask for (`xz -9` needs 65 MiB).
const XZ_MEMORY: u64 = 256 << 20;
/// The longest name or link target (Linux's `PATH_MAX`).
const MAX_PATH: usize = 4096;
/// The symlinks followed for one path.
const MAX_HOPS: usize = 40;

type Fallible<T> = Result<T, String>;

/// `file` decompressed as its first bytes say, by the magic numbers go-archive knows.
fn decompress<'a>(file: impl Read + 'a) -> std::io::Result<Box<dyn Read + 'a>> {
    let mut file = BufReader::new(file);
    let mut head = Vec::new();
    file.by_ref().take(8).read_to_end(&mut head)?;
    let skippable = head.len() == 8 && head[0] & 0xf0 == 0x50 && head[1..4] == [0x2a, 0x4d, 0x18];
    let all = BufReader::new(std::io::Cursor::new(head.clone()).chain(file));
    Ok(if head.starts_with(b"BZh") {
        Box::new(bzip2::bufread::MultiBzDecoder::new(all))
    } else if head.starts_with(&[0x1f, 0x8b, 0x08]) {
        Box::new(flate2::bufread::MultiGzDecoder::new(all))
    } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0]) {
        let stream = liblzma::stream::Stream::new_stream_decoder(XZ_MEMORY, liblzma::stream::CONCATENATED)
            .map_err(std::io::Error::other)?;
        Box::new(liblzma::bufread::XzDecoder::new_stream(all, stream))
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) || skippable {
        Box::new(zstd::Decoder::with_buffer(all)?)
    } else {
        Box::new(all)
    })
}

/// What a tar entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum What {
    /// A PAX global header: it changes nothing, but a file that starts with one is an archive.
    Global,
    Dir,
    File(u64),
    Symlink(String),
    /// A hard link to this name.
    Link(String),
    Fifo,
    Device {
        block: bool,
        major: u32,
        minor: u32,
    },
}

/// A tar entry, with the PAX and GNU records ahead of it applied.
#[derive(Debug)]
struct Member {
    name: String,
    what: What,
    mode: u32,
    uid: u64,
    gid: u64,
    /// `security.capability`: the one attribute BuildKit's layers keep.
    capability: Option<Vec<u8>>,
}

/// A header's numeric field as Go's `archive/tar` reads it: base-256 when its high bit is set, else
/// octal, blank for 0.
fn number(field: &[u8]) -> Fallible<u64> {
    let bad = || "a number in a tar header is not valid".to_string();
    if field[0] & 0x80 != 0 {
        if field[0] & 0x40 != 0 {
            return Err(bad());
        }
        return field.iter().enumerate().try_fold(0u64, |n, (i, &b)| {
            let b = if i == 0 { b & 0x7f } else { b };
            Ok(n.checked_mul(256).ok_or_else(bad)? | u64::from(b))
        });
    }
    let text = std::str::from_utf8(field).map_err(|_| bad())?;
    let text = text.trim_matches(['\0', ' ']);
    let text = text.split('\0').next().unwrap_or_default();
    if text.is_empty() {
        return Ok(0);
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    u64::from_str_radix(text, 8).map_err(|_| bad())
}

/// The records of a PAX header: `<length> <key>=<value>\n`, the length that of the whole record. The
/// values are bytes, newlines among them.
fn pax_records(mut data: &[u8]) -> Fallible<Vec<(String, Vec<u8>)>> {
    let bad = || "a PAX header is not valid".to_string();
    let mut out = Vec::new();
    while !data.is_empty() {
        let space = data.iter().position(|&b| b == b' ').ok_or_else(bad)?;
        let len: usize = std::str::from_utf8(&data[..space])
            .ok()
            .and_then(|n| n.parse().ok())
            .ok_or_else(bad)?;
        if len <= space + 1 || len > data.len() || data[len - 1] != b'\n' {
            return Err(bad());
        }
        let record = &data[space + 1..len - 1];
        let eq = record.iter().position(|&b| b == b'=').ok_or_else(bad)?;
        let key = std::str::from_utf8(&record[..eq]).map_err(|_| bad())?;
        out.push((key.to_string(), record[eq + 1..].to_vec()));
        data = &data[len..];
    }
    Ok(out)
}

fn text(bytes: Vec<u8>) -> Fallible<String> {
    let s = String::from_utf8(bytes)
        .map_err(|e| format!("the name {:?} is not UTF-8", String::from_utf8_lossy(e.as_bytes())))?;
    if s.contains('\0') || s.len() > MAX_PATH {
        return Err("a name is too long or holds a NUL".into());
    }
    Ok(s)
}

/// Calls `each` with every entry of the tar stream `reader`, up to `max` headers, until it returns false.
fn members(
    reader: impl Read,
    max: u64,
    each: &mut dyn FnMut(Member, &mut dyn Read) -> Result<bool, BuildError>,
) -> Result<(), BuildError> {
    let plan = BuildError::Plan;
    let tar_error = |e: std::io::Error| BuildError::Plan(format!("not a valid tar: {e}"));
    let mut archive = tar::Archive::new(reader);
    let mut pax: Vec<(String, Vec<u8>)> = Vec::new();
    let (mut long_name, mut long_link) = (None, None);
    let mut headers = 0u64;
    for entry in archive.entries().map_err(tar_error)?.raw(true) {
        let mut entry = entry.map_err(tar_error)?;
        headers += 1;
        if headers > max {
            return Err(plan(format!("more than {max} entries")));
        }
        let header = entry.header().clone();
        let kind = header.entry_type();
        let size = entry.size();
        let extension = kind.is_pax_local_extensions() || kind.is_gnu_longname() || kind.is_gnu_longlink();
        if extension || kind.is_pax_global_extensions() {
            if size > MAX_RECORD {
                return Err(plan(format!("a header record of {size} bytes")));
            }
            let mut data = Vec::new();
            entry.read_to_end(&mut data).map_err(tar_error)?;
            if data.len() as u64 != size {
                return Err(plan("a header record is cut short".into()));
            }
            if kind.is_pax_local_extensions() {
                pax = pax_records(&data).map_err(plan)?;
                continue;
            }
            if extension {
                data.truncate(data.iter().position(|&b| b == 0).unwrap_or(data.len()));
                let long = if kind.is_gnu_longname() {
                    &mut long_name
                } else {
                    &mut long_link
                };
                *long = Some(data);
                continue;
            }
            pax_records(&data).map_err(plan)?;
        }
        let mut data = Vec::new();
        std::mem::swap(&mut data, &mut pax);
        let member = member(&header, size, data, long_name.take(), long_link.take()).map_err(plan)?;
        if !each(member, &mut entry)? {
            break;
        }
    }
    Ok(())
}

fn member(
    header: &tar::Header,
    size: u64,
    pax: Vec<(String, Vec<u8>)>,
    long_name: Option<Vec<u8>>,
    long_link: Option<Vec<u8>>,
) -> Fallible<Member> {
    use tar::EntryType as T;
    let raw = header.as_bytes();
    let mut name = long_name.unwrap_or_else(|| header.path_bytes().into_owned());
    let mut link = long_link.or_else(|| header.link_name_bytes().map(|l| l.into_owned()));
    let (mut uid, mut gid) = (number(&raw[108..116])?, number(&raw[116..124])?);
    let mut capability = None;
    for (key, value) in pax {
        // An empty value leaves the header's.
        if value.is_empty() {
            continue;
        }
        let id = || {
            let id = std::str::from_utf8(&value).ok().and_then(|v| v.parse().ok());
            id.ok_or_else(|| format!("the PAX {key} is not a number"))
        };
        match key.as_str() {
            "path" => name = value,
            "linkpath" => link = Some(value),
            "uid" => uid = id()?,
            "gid" => gid = id()?,
            "size" if id()? != size => return Err("entries over 8 GiB are not supported".into()),
            "SCHILY.xattr.security.capability" => capability = Some(value),
            k if k.starts_with("GNU.sparse.") => return Err("sparse files are not supported".into()),
            _ => {}
        }
    }
    let name = text(name)?;
    let link = || text(link.unwrap_or_default());
    let device = |block| -> Fallible<What> {
        let id = |range| u32::try_from(number(&raw[range])?).map_err(|_| format!("{name}: a device number"));
        Ok(What::Device {
            block,
            major: id(329..337)?,
            minor: id(337..345)?,
        })
    };
    let what = match header.entry_type() {
        T::XGlobalHeader => What::Global,
        // An old tar's directory is a file whose name ends in a slash.
        T::Regular if raw[156] == 0 && name.ends_with('/') => What::Dir,
        T::Regular => What::File(size),
        T::Directory => What::Dir,
        T::Symlink => What::Symlink(link()?),
        T::Link => What::Link(link()?),
        T::Fifo => What::Fifo,
        T::Char => device(false)?,
        T::Block => device(true)?,
        T::GNUSparse => return Err(format!("{name}: sparse files are not supported")),
        other => return Err(format!("{name}: the tar entry type {other:?} is not supported")),
    };
    // Parsers disagree on whether data follows such an entry.
    if size != 0 && !matches!(what, What::File(_) | What::Global) {
        return Err(format!("{name}: an entry with data that cannot have any"));
    }
    Ok(Member {
        name,
        what,
        mode: (number(&raw[100..108])? & 0o7777) as u32,
        uid,
        gid,
        capability,
    })
}

/// Whether `file` is an archive `ADD` unpacks: what it decompresses to starts with a tar entry.
pub(crate) fn is_archive(file: impl Read) -> bool {
    let Ok(reader) = decompress(file) else {
        return false;
    };
    let mut found = false;
    // The records of a long name come first: a few headers at most.
    let read = members(reader, 8, &mut |_, _| {
        found = true;
        Ok(false)
    });
    read.is_ok() && found
}

/// The data and metadata hard links share.
#[derive(Debug, Clone)]
struct Inode {
    /// Where its data starts among the staged data.
    at: u64,
    size: u64,
    meta: Meta,
    capability: Option<Vec<u8>>,
}

/// What was unpacked besides the layer's entries: the files' data, staged in one file.
pub(crate) struct Staged {
    data: std::fs::File,
    written: u64,
    entries: u64,
    limits: UnpackLimits,
    inodes: Vec<Inode>,
    /// Where something below was removed: a directory made there later hides what is below it.
    removed: BTreeSet<String>,
    /// The first path written of each inode, which the others link to.
    holders: BTreeMap<usize, String>,
}

impl Staged {
    pub(crate) fn new(spill_dir: &Path) -> Result<Self, BuildError> {
        Ok(Self {
            data: tempfile::tempfile_in(spill_dir).map_err(io("creating the unpacked files' data"))?,
            written: 0,
            entries: 0,
            limits: UnpackLimits::default(),
            inodes: Vec::new(),
            removed: BTreeSet::new(),
            holders: BTreeMap::new(),
        })
    }

    /// Writes the file `inode` at `path`: its data the first time, then hard links to that.
    pub(crate) fn write<W: Write>(&mut self, tar: &mut TarWriter<W>, path: &str, inode: usize) -> std::io::Result<u64> {
        let Inode {
            at,
            size,
            meta,
            capability,
        } = &self.inodes[inode];
        if let Some(first) = self.holders.get(&inode) {
            return tar.hardlink(path, first, meta).map(|()| 0);
        }
        self.holders.insert(inode, path.to_string());
        self.data.seek(SeekFrom::Start(*at))?;
        let xattrs: Vec<_> = capability
            .iter()
            .map(|c| ("security.capability".to_string(), c.clone()))
            .collect();
        tar.xattr_file(path, meta, &xattrs, *size, &mut (&self.data).take(*size))?;
        Ok(*size)
    }

    /// Whether the directory at `path` replaces one below, whose contents it must hide.
    pub(crate) fn hides_below(&self, path: &str, below: &Below) -> bool {
        self.removed.contains(path) && below.holds_under(path)
    }
}

/// Where an archive goes.
pub(crate) struct Unpacking<'a> {
    pub below: &'a Below,
    /// Absolute, without the leading `/`; not resolved yet.
    pub dest: &'a str,
    /// The metadata of `dest` and of its parents, where they are missing.
    pub made: Meta,
    /// `--chown`: the owner of every entry, instead of the archive's.
    pub owner: Option<(u64, u64)>,
    pub epoch: u64,
}

/// Unpacks the archive `file` into `layer`, which holds what the step has placed so far.
pub(crate) fn unpack(
    file: impl Read,
    to: &Unpacking,
    layer: &mut BTreeMap<String, Entry>,
    staged: &mut Staged,
) -> Result<(), BuildError> {
    let mut view = View {
        below: to.below,
        layer,
        staged,
    };
    let root = view
        .directory("", to.dest, to.made)
        .map_err(|e| BuildError::Plan(format!("/{}: {e}", to.dest)))?;
    let reader = decompress(file).map_err(|e| BuildError::Plan(format!("cannot be decompressed: {e}")))?;
    let max = view.staged.limits.max_entries.saturating_sub(view.staged.entries);
    members(reader, max, &mut |m, data| {
        view.staged.entries += 1;
        let name = m.name.clone();
        view.place(&root, m, data, to).map_err(|e| match e {
            Failure::Archive(why) => BuildError::Plan(format!("{name}: {why}")),
            Failure::Staging(e) => io("staging the unpacked files' data")(e),
        })?;
        Ok(true)
    })
}

/// Why an entry was not placed.
enum Failure {
    Archive(String),
    Staging(std::io::Error),
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Failure::Archive(why)
    }
}

/// The filesystem as the step leaves it so far: the layer's entries over what is below.
struct View<'a> {
    below: &'a Below,
    layer: &'a mut BTreeMap<String, Entry>,
    staged: &'a mut Staged,
}

fn join(dir: &str, name: &str) -> String {
    match (dir.is_empty(), name.is_empty()) {
        (true, _) => name.to_string(),
        (_, true) => dir.to_string(),
        _ => format!("{dir}/{name}"),
    }
}

/// The components of `path`, cleaned as Go's `filepath.Clean` does; `..` stops at the top.
fn clean(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c.to_string()),
        }
    }
    out
}

impl View<'_> {
    /// What is at `path`, none of its components a symlink.
    fn here(&self, path: &str) -> Here {
        if path.is_empty() {
            return Here::Dir;
        }
        if let Some(e) = self.layer.get(path) {
            return match &e.kind {
                Kind::Dir => Here::Dir,
                Kind::Symlink { target } => Here::Symlink(target.clone()),
                _ => Here::Other,
            };
        }
        let removed = path
            .match_indices('/')
            .map(|(i, _)| &path[..i])
            .chain([path])
            .any(|p| self.staged.removed.contains(p));
        if removed { Here::Missing } else { self.below.here(path) }
    }

    /// The directory `path` below `root`, symlinks followed inside `root`, each missing directory made
    /// with `made`. A symlink to nowhere is an error, as it is for `mkdir -p`.
    fn directory(&mut self, root: &str, path: &str, made: Meta) -> Fallible<String> {
        let mut todo: VecDeque<(String, bool)> = clean(path).into_iter().map(|c| (c, false)).collect();
        let mut done: Vec<String> = Vec::new();
        let mut hops = 0;
        while let Some((c, linked)) = todo.pop_front() {
            if c == ".." {
                done.pop();
                continue;
            }
            done.push(c);
            let at = join(root, &done.join("/"));
            match self.here(&at) {
                Here::Dir => {}
                Here::Missing if linked => return Err(format!("/{at} does not exist, and a symlink leads there")),
                Here::Missing => {
                    self.layer.insert(at, Entry::new(Kind::Dir, made));
                }
                Here::Other => return Err(format!("/{at} is not a directory")),
                Here::Symlink(target) => {
                    hops += 1;
                    if hops > MAX_HOPS {
                        return Err(format!("too many symlinks at /{at}"));
                    }
                    done.pop();
                    if target.starts_with('/') {
                        done.clear();
                    }
                    for c in target.split('/').rev().filter(|c| !matches!(*c, "" | ".")) {
                        todo.push_front((c.to_string(), true));
                    }
                }
            }
        }
        Ok(join(root, &done.join("/")))
    }

    /// The path of `name` below `root`: its parent resolved, made root's 0755 when missing (go-archive's
    /// implied directories, which `--chown` does not reach), its last component not followed.
    fn locate(&mut self, root: &str, name: &[String], epoch: u64) -> Fallible<String> {
        let (last, parent) = name.split_last().ok_or("it names the destination itself")?;
        let parent = self.directory(root, &parent.join("/"), Meta::root(0o755, epoch))?;
        Ok(join(&parent, last))
    }

    /// Removes `path` and all it holds.
    fn remove(&mut self, path: &str) {
        self.layer.remove(path);
        let under = format!("{path}/");
        let doomed: Vec<String> = self
            .layer
            .range(under.clone()..)
            .take_while(|(k, _)| k.starts_with(&under))
            .map(|(k, _)| k.clone())
            .collect();
        for k in doomed {
            self.layer.remove(&k);
        }
        self.staged.removed.insert(path.to_string());
    }

    fn place(&mut self, root: &str, m: Member, data: &mut dyn Read, to: &Unpacking) -> Result<(), Failure> {
        if m.what == What::Global {
            return Ok(());
        }
        let name = clean(&m.name);
        if name.iter().any(|c| c.starts_with(".wh.")) {
            return Err("a layer cannot hold names that start with .wh.".to_string().into());
        }
        let (uid, gid) = to.owner.unwrap_or((m.uid, m.gid));
        if uid.max(gid) >= u64::from(u32::MAX) {
            return Err(format!("the owner {uid}:{gid} is out of range").into());
        }
        let meta = Meta {
            mode: m.mode,
            uid,
            gid,
            mtime: to.epoch,
        };
        if name.is_empty() {
            if m.what != What::Dir {
                return Err("only a directory can be the destination itself".to_string().into());
            }
            // `.` leaves the destination as it is; an absolute `/` sets its metadata (the image's root
            // has no entry in a layer).
            if m.name.starts_with('/') && !root.is_empty() {
                self.layer.insert(root.to_string(), Entry::new(Kind::Dir, meta));
            }
            return Ok(());
        }
        let path = self.locate(root, &name, to.epoch)?;
        let merge = m.what == What::Dir && self.here(&path) == Here::Dir;
        if !merge && self.here(&path) != Here::Missing {
            self.remove(&path);
        }
        let entry = match m.what {
            What::Global => return Ok(()),
            What::Dir => Entry::new(Kind::Dir, meta),
            What::Symlink(target) if target.is_empty() => {
                return Err("a symlink to nothing".to_string().into());
            }
            What::Symlink(target) => Entry::new(Kind::Symlink { target }, Meta { mode: 0o777, ..meta }),
            What::Fifo => Entry::new(Kind::Fifo, meta),
            What::Device { block, major, minor } => Entry::new(Kind::Device { block, major, minor }, meta),
            What::File(size) => {
                let room = self.staged.limits.max_bytes.saturating_sub(self.staged.written);
                if size > room {
                    return Err(format!("the archives hold more than {} bytes", self.staged.limits.max_bytes).into());
                }
                let at = self.staged.written;
                self.staged.written += self.stage(data, size)?;
                self.staged.inodes.push(Inode {
                    at,
                    size,
                    meta,
                    capability: m.capability,
                });
                let inode = self.staged.inodes.len() - 1;
                Entry::new(Kind::Staged { inode }, meta)
            }
            What::Link(target) => self.link(root, &target, meta, m.capability, to.epoch)?,
        };
        self.layer.insert(path, entry);
        Ok(())
    }

    /// Copies `size` bytes of `data` to the end of the staged data.
    fn stage(&mut self, data: &mut dyn Read, size: u64) -> Result<u64, Failure> {
        let mut buf = [0u8; 64 * 1024];
        let mut left = size;
        while left > 0 {
            let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = data
                .read(&mut buf[..want])
                .map_err(|e| Failure::Archive(format!("its data cannot be read: {e}")))?;
            if n == 0 {
                return Err("the archive ends inside it".to_string().into());
            }
            self.staged.data.write_all(&buf[..n]).map_err(Failure::Staging)?;
            left -= n as u64;
        }
        Ok(size)
    }

    /// A hard link to `target`: the entry there again, which takes the link's own metadata too.
    fn link(
        &mut self,
        root: &str,
        target: &str,
        meta: Meta,
        capability: Option<Vec<u8>>,
        epoch: u64,
    ) -> Fallible<Entry> {
        let to = self.locate(root, &clean(target), epoch)?;
        let Some(entry) = self.layer.get_mut(&to) else {
            return Err(match self.here(&to) {
                Here::Missing => format!("a hard link to {target}, which is not there"),
                _ => format!("a hard link to {target}, a file the archive does not hold, is not supported"),
            });
        };
        match &entry.kind {
            Kind::Dir => return Err(format!("a hard link to {target}, a directory")),
            Kind::File { .. } => return Err(format!("a hard link to {target}, a file copied from the context")),
            Kind::Staged { inode } => {
                let inode = &mut self.staged.inodes[*inode];
                inode.meta = meta;
                // Changing an owner drops the capability.
                inode.capability = capability;
            }
            Kind::Symlink { .. } => entry.meta = Meta { mode: 0o777, ..meta },
            Kind::Fifo | Kind::Device { .. } => entry.meta = meta,
        }
        Ok(entry.clone())
    }
}

#[cfg(test)]
mod tests {
    use potter_plan::{IgnoreRules, InputsLayout, Unpack};
    use tar::EntryType as T;

    use super::*;
    use crate::inputs::{InputsSpec, UnpackArchives, build_inputs};

    /// An archive under construction.
    struct Tar(tar::Builder<Vec<u8>>);

    impl Tar {
        fn new() -> Self {
            Self(tar::Builder::new(Vec::new()))
        }

        /// An entry owned by 7:8, its name and link written as they are.
        fn entry(mut self, kind: T, name: &str, link: &str, mode: u32, data: &[u8]) -> Self {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(kind);
            h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            h.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
            h.set_mode(mode);
            h.set_uid(7);
            h.set_gid(8);
            h.set_mtime(99);
            h.set_size(data.len() as u64);
            h.set_cksum();
            self.0.append(&h, data).unwrap();
            self
        }

        fn file(self, name: &str, data: &str) -> Self {
            self.entry(T::Regular, name, "", 0o640, data.as_bytes())
        }

        fn dir(self, name: &str, mode: u32) -> Self {
            self.entry(T::Directory, name, "", mode, b"")
        }

        fn symlink(self, name: &str, to: &str) -> Self {
            self.entry(T::Symlink, name, to, 0o777, b"")
        }

        fn link(self, name: &str, to: &str) -> Self {
            self.entry(T::Link, name, to, 0o600, b"")
        }

        fn pax(mut self, records: &[(&str, &[u8])]) -> Self {
            self.0.append_pax_extensions(records.iter().copied()).unwrap();
            self
        }

        fn done(self) -> Vec<u8> {
            self.0.into_inner().unwrap()
        }
    }

    struct Add<'a> {
        dest: &'a str,
        below: Below,
        owner: Unpack,
        mode: Option<u32>,
    }

    impl Default for Add<'_> {
        fn default() -> Self {
            Self {
                dest: "/d",
                below: Below::empty(),
                owner: Unpack::ArchiveOwner,
                mode: None,
            }
        }
    }

    impl Add<'_> {
        /// The layer of `ADD <sources> <dest>`, a line per entry: type, path, mode, owner, then the link
        /// or the data.
        fn run(&self, sources: &[&[u8]]) -> Result<Vec<String>, String> {
            let context = tempfile::tempdir().unwrap();
            let include: Vec<String> = (0..sources.len()).map(|i| format!("s{i}")).collect();
            for (name, data) in include.iter().zip(sources) {
                std::fs::write(context.path().join(name), data).unwrap();
            }
            let spec = InputsSpec {
                root: context.path(),
                include: &include,
                exclude: &[],
                dest: self.dest,
                owner: if self.owner == Unpack::StepOwner {
                    (5, 6)
                } else {
                    (0, 0)
                },
                epoch: 0,
                layout: InputsLayout::Docker,
                ignore: IgnoreRules::Docker,
                mode: self.mode,
                unpack: Some(UnpackArchives {
                    owner: self.owner,
                    spill_dir: context.path(),
                }),
                below: &self.below,
                literal: false,
            };
            let (tar, _) = build_inputs(&spec, Vec::new()).map_err(|e| {
                assert_eq!(e.exit_code(), 2, "{e}");
                e.to_string()
            })?;
            let mut lines = Vec::new();
            for entry in tar::Archive::new(tar.as_slice()).entries().unwrap() {
                let mut e = entry.unwrap();
                let mut data = String::new();
                e.read_to_string(&mut data).unwrap();
                let h = e.header();
                assert_eq!(h.mtime().unwrap(), 0);
                let kind = match h.entry_type() {
                    T::Regular => 'f',
                    T::Directory => 'd',
                    T::Symlink => 'l',
                    T::Link => 'h',
                    T::Fifo => 'p',
                    T::Char => 'c',
                    T::Block => 'b',
                    other => panic!("{other:?}"),
                };
                let to = match e.link_name_bytes() {
                    Some(l) => String::from_utf8(l.into_owned()).unwrap(),
                    None => data,
                };
                let path = e.path().unwrap().display().to_string();
                let (mode, uid, gid) = (h.mode().unwrap(), h.uid().unwrap(), h.gid().unwrap());
                lines.push(
                    format!("{kind} {} {mode:o} {uid}:{gid} {to}", path.trim_end_matches('/'))
                        .trim_end()
                        .to_string(),
                );
            }
            Ok(lines)
        }
    }

    fn add(archive: &[u8]) -> Result<Vec<String>, String> {
        Add::default().run(&[archive])
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn every_compression_unpacks_whatever_the_name() {
        let tar = Tar::new().file("a", "hello").done();
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        bz.write_all(&tar).unwrap();
        let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 1);
        xz.write_all(&tar).unwrap();
        let mut skippable = vec![0x51, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3];
        skippable.extend(zstd::encode_all(tar.as_slice(), 1).unwrap());
        // Two gzip members in a row, as `pigz` and `cat` make them.
        let (one, two) = tar.split_at(700);
        let archives = [
            tar.clone(),
            gzip(&tar),
            [gzip(one), gzip(two)].concat(),
            bz.finish().unwrap(),
            xz.finish().unwrap(),
            zstd::encode_all(tar.as_slice(), 1).unwrap(),
            skippable,
        ];
        for a in archives {
            assert_eq!(
                add(&a).unwrap(),
                ["d d 755 0:0", "f d/a 640 7:8 hello"],
                "{:?}",
                &a[..8]
            );
        }
    }

    #[test]
    fn anything_else_is_copied() {
        let text = gzip(b"not a tar");
        let zeros = [0u8; 2048];
        for data in [&b""[..], b"text", &text, &zeros, b"\x1f\x8b\x08", b"BZh9"] {
            if std::str::from_utf8(data).is_ok() {
                let lines = Add::default().run(&[data]).unwrap();
                assert_eq!(lines.len(), 1);
                assert!(lines[0].starts_with("f d 6"), "{lines:?}");
            }
            assert!(!is_archive(data));
        }
    }

    #[test]
    fn owners_modes_and_implied_directories() {
        let tar = Tar::new().file("x/y/f", "1").dir("e", 0o1777).done();
        let implied = [
            "d d 755 0:0",
            "d d/e 1777 7:8",
            "d d/x 755 0:0",
            "d d/x/y 755 0:0",
            "f d/x/y/f 640 7:8 1",
        ];
        assert_eq!(add(&tar).unwrap(), implied);
        let chown = Add {
            owner: Unpack::StepOwner,
            mode: Some(0o600),
            ..Add::default()
        };
        assert_eq!(
            chown.run(&[&tar]).unwrap(),
            [
                "d d 755 5:6",
                "d d/e 1777 5:6",
                "d d/x 755 0:0",
                "d d/x/y 755 0:0",
                "f d/x/y/f 640 5:6 1"
            ]
        );
    }

    #[test]
    fn names_stay_inside_the_destination() {
        let tar = Tar::new()
            .file("../../up", "1")
            .file("/abs", "2")
            .symlink("out", "/")
            .file("out/etc", "3")
            .symlink("rel", "../../..")
            .file("rel/deep/f", "4")
            .done();
        assert_eq!(
            add(&tar).unwrap(),
            [
                "d d 755 0:0",
                "f d/abs 640 7:8 2",
                "d d/deep 755 0:0",
                "f d/deep/f 640 7:8 4",
                "f d/etc 640 7:8 3",
                "l d/out 777 7:8 /",
                "l d/rel 777 7:8 ../../..",
                "f d/up 640 7:8 1",
            ]
        );
    }

    #[test]
    fn the_destination_itself() {
        // `.` leaves it alone, `/` does not.
        assert_eq!(add(&Tar::new().dir("./", 0o700).done()).unwrap(), ["d d 755 0:0"]);
        assert_eq!(add(&Tar::new().dir("/", 0o700).done()).unwrap(), ["d d 700 7:8"]);
        let e = add(&Tar::new().file(".", "x").done()).unwrap_err();
        assert!(e.contains("destination itself"), "{e}");
        // One below stays as it is; one through a symlink is followed.
        let at = Add {
            dest: "/s",
            below: Below::with(&[("/real", None), ("/s", Some("real"))]),
            ..Add::default()
        };
        assert_eq!(
            at.run(&[&Tar::new().file("f", "1").done()]).unwrap(),
            ["f real/f 640 7:8 1"]
        );
    }

    #[test]
    fn what_is_below_is_merged_or_replaced() {
        let below = || Below::with(&[("/d", None), ("/d/a", None), ("/d/a/b", None), ("/d/l", Some("a"))]);
        let at = Add {
            below: below(),
            ..Add::default()
        };
        // A directory over a directory merges; through the symlink the file lands in `a`.
        let merged = at.run(&[&Tar::new().dir("a", 0o711).file("l/f", "1").done()]);
        assert_eq!(merged.unwrap(), ["d d/a 711 7:8", "f d/a/f 640 7:8 1"]);
        // A directory replaces a symlink.
        assert_eq!(
            at.run(&[&Tar::new().dir("l", 0o711).done()]).unwrap(),
            ["d d/l 711 7:8"]
        );
        // A file over the directory, then a directory again: what was below is hidden.
        let again = at.run(&[&Tar::new().file("a", "1").dir("a", 0o711).file("a/n", "2").done()]);
        assert_eq!(
            again.unwrap(),
            ["d d/a 711 7:8", "f d/a/.wh..wh..opq 0 0:0", "f d/a/n 640 7:8 2"]
        );
    }

    #[test]
    fn hard_links_share_what_they_link_to() {
        let tar = Tar::new().file("b", "data").link("a", "b").link("c", "/a").done();
        assert_eq!(
            add(&tar).unwrap(),
            [
                "d d 755 0:0",
                "f d/a 600 7:8 data",
                "h d/b 600 7:8 d/a",
                "h d/c 600 7:8 d/a"
            ]
        );
        // The first name replaced: the others keep the data.
        let tar = Tar::new().file("b", "old").link("c", "b").file("b", "new").done();
        assert_eq!(
            add(&tar).unwrap(),
            ["d d 755 0:0", "f d/b 640 7:8 new", "f d/c 600 7:8 old"]
        );
        for (tar, why) in [
            (Tar::new().link("a", "gone").done(), "not there"),
            (Tar::new().dir("t", 0o755).link("a", "t").done(), "a directory"),
        ] {
            let e = add(&tar).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn devices_and_fifos() {
        let mut h = tar::Header::new_gnu();
        h.set_path("null").unwrap();
        h.set_entry_type(T::Char);
        h.set_mode(0o666);
        h.set_uid(0);
        h.set_gid(0);
        h.set_size(0);
        h.set_device_major(1).unwrap();
        h.set_device_minor(3).unwrap();
        h.set_cksum();
        let mut tar = Tar::new().entry(T::Fifo, "p", "", 0o600, b"");
        tar.0.append(&h, &b""[..]).unwrap();
        assert_eq!(
            add(&tar.done()).unwrap(),
            ["d d 755 0:0", "c d/null 666 0:0", "p d/p 600 7:8"]
        );
    }

    #[test]
    fn long_names_and_pax_records() {
        let long = format!("{}/f", "n".repeat(150));
        let mut tar = Tar::new();
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_mode(0o644);
        h.set_uid(1);
        h.set_gid(1);
        tar.0.append_data(&mut h, &long, &b"1"[..]).unwrap();
        let tar = tar
            .pax(&[("path", b"p"), ("uid", b"70000"), ("comment", b"a\nb")])
            .file("ignored", "2")
            .file("plain", "3")
            .done();
        assert_eq!(
            add(&tar).unwrap(),
            [
                "d d 755 0:0".to_string(),
                format!("d d/{} 755 0:0", "n".repeat(150)),
                format!("f d/{long} 644 1:1 1"),
                "f d/p 640 70000:8 2".into(),
                "f d/plain 640 7:8 3".into(),
            ]
        );
    }

    #[test]
    fn only_the_capability_attribute_is_kept() {
        let tar = Tar::new()
            .pax(&[
                ("SCHILY.xattr.security.capability", b"\x01\0\n\x02"),
                ("SCHILY.xattr.user.x", b"1"),
            ])
            .file("f", "1")
            .done();
        let context = tempfile::tempdir().unwrap();
        let mut staged = Staged::new(context.path()).unwrap();
        let mut layer = BTreeMap::new();
        let to = Unpacking {
            below: &Below::empty(),
            dest: "",
            made: Meta::root(0o755, 0),
            owner: None,
            epoch: 0,
        };
        unpack(tar.as_slice(), &to, &mut layer, &mut staged).unwrap();
        assert_eq!(staged.inodes[0].capability.as_deref(), Some(&b"\x01\0\n\x02"[..]));
        let mut out = TarWriter::new(Vec::new());
        staged.write(&mut out, "f", 0).unwrap();
        let out = out.finish().unwrap();
        assert!(!out.windows(6).any(|w| w == b"user.x"));
        members(out.as_slice(), 9, &mut |m, _| {
            assert_eq!(m.capability.as_deref(), Some(&b"\x01\0\n\x02"[..]));
            Ok(true)
        })
        .unwrap();
    }

    #[test]
    fn broken_and_unsupported_archives_are_refused() {
        let whole = Tar::new().file("a", "1").file("b", &"x".repeat(3000)).done();
        let cut = &whole[..2600];
        let loops = Tar::new().symlink("a", "b").symlink("b", "a").file("a/f", "1").done();
        let nowhere = Tar::new().symlink("a", "gone").file("a/f", "1").done();
        let through = Tar::new().file("a", "1").file("a/f", "1").done();
        let sparse = Tar::new().pax(&[("GNU.sparse.major", b"1")]).file("a", "1").done();
        let size = Tar::new().pax(&[("size", b"9")]).file("a", "1").done();
        for (tar, why) in [
            (cut, "unpacking s0"),
            (&loops, "too many symlinks"),
            (&nowhere, "does not exist"),
            (&through, "not a directory"),
            (&Tar::new().file("a/.wh.b", "").done(), ".wh."),
        ] {
            let e = add(tar).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        // Not valid from the first entry on: not an archive, so files.
        for tar in [&sparse, &size] {
            assert!(!is_archive(tar.as_slice()));
        }
        let later = [Tar::new().file("z", "1").done()[..1024].to_vec(), sparse].concat();
        assert!(add(&later).unwrap_err().contains("sparse"));
    }

    #[test]
    fn limits_hold_across_archives() {
        let tar = Tar::new().file("a", "12345").file("b", "12345").done();
        let dir = tempfile::tempdir().unwrap();
        let to = Unpacking {
            below: &Below::empty(),
            dest: "",
            made: Meta::root(0o755, 0),
            owner: None,
            epoch: 0,
        };
        let run = |limits| {
            let mut staged = Staged::new(dir.path()).unwrap();
            staged.limits = limits;
            let mut layer = BTreeMap::new();
            unpack(tar.as_slice(), &to, &mut layer, &mut staged).and_then(|()| {
                // The same again, over the first.
                unpack(tar.as_slice(), &to, &mut layer, &mut staged)
            })
        };
        let limits = |max_entries, max_bytes| UnpackLimits { max_entries, max_bytes };
        assert!(run(limits(4, 20)).is_ok());
        assert!(run(limits(3, 20)).unwrap_err().to_string().contains("entries"));
        assert!(
            run(limits(4, 19))
                .unwrap_err()
                .to_string()
                .contains("more than 19 bytes")
        );
    }

    #[test]
    fn archives_and_files_together() {
        let tar = Tar::new().dir("s1", 0o700).file("f", "1").done();
        let at = Add {
            dest: "/d/",
            ..Add::default()
        };
        let lines = at.run(&[&tar, b"plain"]).unwrap_err();
        assert!(lines.contains("s1"), "{lines}");
        let tar = Tar::new().file("f", "1").done();
        let lines = at.run(&[&tar, b"plain"]).unwrap();
        assert_eq!(lines[..2], ["d d 755 0:0", "f d/f 640 7:8 1"]);
        assert!(lines[2].starts_with("f d/s1 "), "{lines:?}");
    }
}

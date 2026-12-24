//! What a layer's tar holds, without its data: the metadata pass of a merged view.
//!
//! Listing a layer means decompressing all of it, and every `COPY`, named user and mount check asks
//! for a view of the whole stack. So the listing of a large layer is kept in `$POTTER_HOME/listings`,
//! and each layer is listed once, not once per question.
//!
//! A listing is kept under the digest of the layer's blob, which the store has verified, never under
//! its diff_id: that is only what an image's config claims, and an image could claim another's.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use kiln_store::Digest;
use serde::{Deserialize, Serialize};

use crate::error::BuildError;
use crate::merge::{hostile, normalise};

/// Part of a kept listing's file name: a change to what is listed changes it.
const VERSION: &str = "v1";
/// Layers with smaller blobs are listed every time: it is as fast as reading a kept listing.
const MIN_BLOB: u64 = 1 << 20;

/// One entry of a layer. Entries a merged view ignores (devices) are left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listed {
    /// Its position among the tar's entries.
    pub index: usize,
    /// Normalised: no `./`, no leading `/`, no `..`.
    pub path: String,
    pub what: What,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xattrs: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum What {
    Dir,
    File(u64),
    Symlink(String),
    /// A hardlink to this (normalised) path.
    Link(String),
    Fifo,
    /// A `.wh.` entry: its name says what it hides.
    Whiteout,
}

/// Lists the tar stream `layer`.
pub(crate) fn list(layer: impl Read) -> Result<Vec<Listed>, BuildError> {
    let mut archive = tar::Archive::new(layer);
    let mut out = Vec::new();
    for (index, entry) in archive.entries().map_err(hostile)?.enumerate() {
        let mut entry = entry.map_err(hostile)?;
        let Some(path) = normalise(&entry.path_bytes())? else {
            continue;
        };
        if path.rsplit('/').next().is_some_and(|name| name.starts_with(".wh.")) {
            out.push(Listed {
                index,
                path,
                what: What::Whiteout,
                mode: 0,
                uid: 0,
                gid: 0,
                xattrs: Vec::new(),
            });
            continue;
        }
        let h = entry.header();
        let (mode, uid, gid) = (
            h.mode().map_err(hostile)?,
            h.uid().map_err(hostile)?,
            h.gid().map_err(hostile)?,
        );
        let mut xattrs = Vec::new();
        if let Some(pax) = entry.pax_extensions().map_err(hostile)? {
            for ext in pax {
                let ext = ext.map_err(hostile)?;
                if let Some(name) = ext.key().ok().and_then(|k| k.strip_prefix("SCHILY.xattr.")) {
                    xattrs.push((name.to_string(), ext.value_bytes().to_vec()));
                }
            }
        }
        let what = match entry.header().entry_type() {
            tar::EntryType::Directory => What::Dir,
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse => {
                What::File(entry.size())
            }
            tar::EntryType::Symlink => {
                let target = entry.link_name_bytes().unwrap_or_default();
                What::Symlink(String::from_utf8_lossy(&target).into_owned())
            }
            tar::EntryType::Link => {
                let target = entry.link_name_bytes().unwrap_or_default();
                let Some(target) = normalise(&target)? else { continue };
                What::Link(target)
            }
            tar::EntryType::Fifo => What::Fifo,
            // Devices cannot be made in a user namespace and are never exported.
            _ => continue,
        };
        out.push(Listed {
            index,
            path,
            what,
            mode,
            uid,
            gid,
            xattrs,
        });
    }
    Ok(out)
}

/// Where the listing of the layer blob `digest`, `size` bytes long, is kept under `dir`; `None` for
/// one too small to be worth keeping.
pub(crate) fn kept_at(dir: &Path, digest: &Digest, size: u64) -> Option<PathBuf> {
    (size >= MIN_BLOB).then(|| dir.join(format!("{}.{VERSION}", digest.hex())))
}

/// The listing kept at `path`. One that is missing or unreadable is a miss.
pub(crate) fn load(path: &Path) -> Option<Vec<Listed>> {
    let bytes = zstd::decode_all(std::fs::File::open(path).ok()?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Keeps `listing` at `path`, atomically. Best effort: without it the layer is listed again.
pub(crate) fn save(path: &Path, listing: &[Listed]) {
    let write = || -> std::io::Result<()> {
        let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::Builder::new().prefix(".listing-").tempfile_in(dir)?;
        let mut z = zstd::Encoder::new(tmp.as_file_mut(), 1)?;
        z.write_all(&serde_json::to_vec(listing)?)?;
        z.finish()?;
        tmp.persist(path)?;
        Ok(())
    };
    let _ = write();
}

#[cfg(test)]
mod tests {
    use kiln_erofs::testtar::{Opts, TarBuilder};

    use super::*;

    #[test]
    fn a_kept_listing_reads_back_and_a_damaged_one_is_a_miss() {
        let o = Opts::default().mode(0o755);
        let mut t = TarBuilder::new();
        t.dir("a", &o)
            .file("a/f", b"data", &o)
            .symlink("a/l", "f", &o)
            .whiteout("a/gone");
        let listing = list(&t.finish()[..]).unwrap();
        assert_eq!(
            listing.iter().map(|l| l.path.as_str()).collect::<Vec<_>>(),
            ["a", "a/f", "a/l", "a/.wh.gone"]
        );
        assert_eq!(listing[1].what, What::File(4));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("listings/x.v1");
        assert_eq!(load(&path), None);
        save(&path, &listing);
        assert_eq!(load(&path), Some(listing));
        std::fs::write(&path, b"not zstd").unwrap();
        assert_eq!(load(&path), None);
    }

    #[test]
    fn only_large_layers_are_kept() {
        let d = Digest::of(b"x");
        assert_eq!(kept_at(Path::new("/l"), &d, MIN_BLOB - 1), None);
        assert!(kept_at(Path::new("/l"), &d, MIN_BLOB).is_some());
    }
}

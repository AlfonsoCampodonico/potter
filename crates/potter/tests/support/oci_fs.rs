//! An image's filesystem and config as text, to compare potter's Dockerfile builds with `docker buildx`'s
//! (`scripts/dockerfile-snapshot.sh` and `tests/dockerfile.rs` share this file).
//!
//! The filesystem manifest has one line per path, sorted by path, tab-separated:
//! `path kind mode uid:gid size sha256 link`, `kind` one of `f d l c b p`, `mode` four octal digits, and `-`
//! for the fields that do not apply. Mtimes are left out. The layers apply in order with their whiteouts;
//! a hard link reads as the file it links to.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use sha2::{Digest, Sha256};

/// One path of the merged filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: char,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    /// Regular files: the size and the sha256 of the content.
    pub content: Option<(u64, String)>,
    /// Symlinks: the target.
    pub link: Option<String>,
}

/// The merged filesystem, keyed by absolute path (`/` excluded).
pub type Tree = BTreeMap<String, Entry>;

const WHITEOUT: &str = ".wh.";
const OPAQUE: &str = ".wh..wh..opq";

/// `/a/b` for `a/b`, `./a/b/`, `/a/b`; `None` for the root.
fn normalise(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    (!parts.is_empty()).then(|| format!("/{}", parts.join("/")))
}

fn parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(p, _)| p).filter(|p| !p.is_empty())
}

/// Remove `path` and everything below it.
fn remove_tree(tree: &mut Tree, path: &str) {
    tree.remove(path);
    let prefix = format!("{path}/");
    let below: Vec<String> = tree
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .map(|(k, _)| k.clone())
        .collect();
    for k in below {
        tree.remove(&k);
    }
}

/// Directories a layer names a path under without listing them are made as a runtime would.
fn ensure_parents(tree: &mut Tree, path: &str) {
    let mut p = parent(path);
    while let Some(dir) = p {
        tree.entry(dir.to_string()).or_insert(Entry {
            kind: 'd',
            mode: 0o755,
            uid: 0,
            gid: 0,
            content: None,
            link: None,
        });
        p = parent(dir);
    }
}

/// Apply one uncompressed layer tar onto `tree`.
pub fn apply_layer(tree: &mut Tree, layer: impl Read) -> std::io::Result<()> {
    let mut archive = tar::Archive::new(layer);
    // Paths this layer has written: an opaque marker hides only the layers below.
    let mut added = BTreeSet::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let Some(path) = normalise(&raw) else { continue };
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", &path));
        if name == OPAQUE {
            let prefix = format!("{dir}/");
            let hidden: Vec<String> = tree
                .keys()
                .filter(|k| k.starts_with(&prefix) && !added.contains(*k))
                .cloned()
                .collect();
            for k in hidden {
                tree.remove(&k);
            }
            continue;
        }
        if let Some(gone) = name.strip_prefix(WHITEOUT) {
            remove_tree(tree, &format!("{dir}/{gone}"));
            continue;
        }
        let header = entry.header();
        let mode = header.mode()? & 0o7777;
        let (uid, gid) = (header.uid()?, header.gid()?);
        let kind = header.entry_type();
        let mut new = Entry {
            kind: 'f',
            mode,
            uid,
            gid,
            content: None,
            link: None,
        };
        use tar::EntryType as T;
        match kind {
            T::Directory => new.kind = 'd',
            T::Symlink => {
                new.kind = 'l';
                new.link = entry.link_name()?.map(|l| l.to_string_lossy().into_owned());
            }
            T::Link => {
                let target = entry
                    .link_name()?
                    .map(|l| l.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match normalise(&target).and_then(|t| tree.get(&t).cloned()) {
                    Some(e) => new = e,
                    None => {
                        return Err(std::io::Error::other(format!(
                            "{path}: a hard link to a missing {target}"
                        )));
                    }
                }
            }
            T::Char => new.kind = 'c',
            T::Block => new.kind = 'b',
            T::Fifo => new.kind = 'p',
            T::Regular | T::Continuous => {
                let mut hasher = Sha256::new();
                let size = std::io::copy(&mut entry, &mut hasher)?;
                new.content = Some((size, format!("{:x}", hasher.finalize())));
            }
            // pax and GNU long-name headers are folded into the entries by the tar crate; any other
            // type would leave the two sides' manifests silently short of the same path.
            other => {
                return Err(std::io::Error::other(format!(
                    "{path}: unsupported tar entry type {other:?}"
                )));
            }
        }
        match tree.get(&path) {
            Some(old) if old.kind == 'd' && new.kind == 'd' => {}
            Some(_) => remove_tree(tree, &path),
            None => {}
        }
        ensure_parents(tree, &path);
        tree.insert(path.clone(), new);
        added.insert(path);
    }
    Ok(())
}

/// A layer blob, decompressed by its media type.
pub fn decompress<'a>(media_type: &str, blob: impl Read + 'a) -> std::io::Result<Box<dyn Read + 'a>> {
    Ok(if media_type.ends_with("gzip") {
        Box::new(flate2::read::GzDecoder::new(blob))
    } else if media_type.ends_with("zstd") {
        Box::new(zstd::stream::read::Decoder::new(blob)?)
    } else if media_type.ends_with(".tar") || media_type.ends_with("tar") {
        Box::new(blob)
    } else {
        return Err(std::io::Error::other(format!("unknown layer media type {media_type}")));
    })
}

/// The manifest text of `tree`.
pub fn render(tree: &Tree) -> String {
    let mut out = String::new();
    for (path, e) in tree {
        let (size, sha) = match &e.content {
            Some((size, sha)) => (size.to_string(), sha.clone()),
            None => ("-".into(), "-".into()),
        };
        out.push_str(&format!(
            "{path}\t{}\t{:04o}\t{}:{}\t{size}\t{sha}\t{}\n",
            e.kind,
            e.mode,
            e.uid,
            e.gid,
            e.link.as_deref().unwrap_or("-")
        ));
    }
    out
}

/// The image's filesystem: every layer of `manifest` (an OCI image manifest) applied in order, each blob
/// opened by `blob(digest)`.
pub fn filesystem<R: Read>(
    manifest: &serde_json::Value,
    mut blob: impl FnMut(&str) -> std::io::Result<R>,
) -> std::io::Result<Tree> {
    let mut tree = Tree::new();
    let layers = manifest["layers"]
        .as_array()
        .ok_or_else(|| std::io::Error::other("a manifest without layers"))?;
    for layer in layers {
        let digest = layer["digest"].as_str().unwrap_or_default();
        let media_type = layer["mediaType"].as_str().unwrap_or_default();
        apply_layer(&mut tree, decompress(media_type, blob(digest)?)?)?;
    }
    Ok(tree)
}

/// The image config without the fields that differ between any two builds (`created`, `history`), or
/// that the filesystem manifest already covers (`rootfs`).
pub fn normalise_config(config: &serde_json::Value) -> serde_json::Value {
    let mut c = config.clone();
    if let Some(o) = c.as_object_mut() {
        for k in ["created", "history", "rootfs"] {
            o.remove(k);
        }
    }
    sorted(c)
}

/// `v` with every object's keys sorted, so that it prints the same whatever order it was read in.
fn sorted(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(o) => {
            let m: BTreeMap<String, serde_json::Value> = o.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            serde_json::Value::Object(m.into_iter().collect())
        }
        serde_json::Value::Array(a) => serde_json::Value::Array(a.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// `config` as the `expected.*.config.json` file holds it.
pub fn config_text(config: &serde_json::Value) -> String {
    let mut s = serde_json::to_string_pretty(&normalise_config(config)).unwrap_or_default();
    s.push('\n');
    s
}

/// The image manifest for `platform` (`os/arch`) in an OCI layout at `dir`, following image indexes and
/// skipping attestation manifests.
pub fn layout_manifest(dir: &std::path::Path, platform: &str) -> std::io::Result<serde_json::Value> {
    let read = |digest: &str| -> std::io::Result<serde_json::Value> {
        let hex = digest
            .strip_prefix("sha256:")
            .ok_or_else(|| std::io::Error::other(format!("digest {digest}")))?;
        let bytes = std::fs::read(dir.join("blobs/sha256").join(hex))?;
        serde_json::from_slice(&bytes).map_err(std::io::Error::other)
    };
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("index.json"))?).map_err(std::io::Error::other)?;
    let (os, arch) = platform
        .split_once('/')
        .ok_or_else(|| std::io::Error::other(format!("platform {platform}")))?;
    loop {
        if doc.get("layers").is_some() {
            return Ok(doc);
        }
        let manifests = doc["manifests"].as_array().cloned().unwrap_or_default();
        let pick = manifests
            .iter()
            .filter(|m| m["annotations"]["vnd.docker.reference.type"].is_null())
            .find(|m| {
                let p = &m["platform"];
                p.is_null() || (p["os"] == os && p["architecture"] == arch)
            })
            .ok_or_else(|| std::io::Error::other(format!("no {platform} manifest in {}", dir.display())))?;
        doc = read(pick["digest"].as_str().unwrap_or_default())?;
    }
}

/// The filesystem manifest and the config of the `platform` image in the OCI layout at `dir`.
pub fn layout_snapshot(dir: &std::path::Path, platform: &str) -> std::io::Result<(String, serde_json::Value)> {
    let manifest = layout_manifest(dir, platform)?;
    let blob_path = |digest: &str| dir.join("blobs/sha256").join(digest.trim_start_matches("sha256:"));
    let tree = filesystem(&manifest, |d| std::fs::File::open(blob_path(d)))?;
    let config_digest = manifest["config"]["digest"].as_str().unwrap_or_default();
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(blob_path(config_digest))?).map_err(std::io::Error::other)?;
    Ok((render(&tree), config))
}

//! Standard OCI output: the image as any container runtime takes it (`docker load`, containerd, a
//! registry), next to the kiln image a microVM boots.
//!
//! The store keeps built layers as plain tars, which is what kiln converts and steps unpack. Here
//! they are compressed, and the Docker config fields that kiln's types do not carry are added. The
//! result is one more manifest and config in the store; the layers' contents, and so their
//! diff_ids, are the same.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;

use kiln_image::types::LABEL_SERVICES;
use kiln_oci::media::{self, Compression, OCI_CONFIG, OCI_INDEX, OCI_MANIFEST};
use kiln_oci::{CONTAINERD_NAME, Descriptor, ImageIndex, ImageManifest, REF_NAME, canonical_json};
use kiln_registry::Reference;
use kiln_store::{Digest, Store};
use potter_cache::PotterHome;
use potter_plan::ImageConfig;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::assemble::ANN_CHAIN;
use crate::error::{BuildError, io};
use crate::launcher;

/// How built layers are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayerCompression {
    /// Smaller and faster to unpack; containerd 1.5, Docker 23 and Podman 3 or later read it.
    #[default]
    Zstd,
    /// For anything older. Layers that are zstd (the catalog's) are compressed again.
    Gzip,
}

// Fixed, like potter's other levels: the same layer always compresses to the same blob.
const ZSTD_LEVEL: i32 = 9;
const GZIP_LEVEL: u32 = 6;

impl LayerCompression {
    /// Names a kept result, with the level: another level is another blob.
    fn tag(self) -> String {
        match self {
            LayerCompression::Zstd => format!("zstd{ZSTD_LEVEL}"),
            LayerCompression::Gzip => format!("gzip{GZIP_LEVEL}"),
        }
    }

    fn media(self) -> Compression {
        match self {
            LayerCompression::Zstd => Compression::Zstd,
            LayerCompression::Gzip => Compression::Gzip,
        }
    }

    /// Whether a layer that is `now` has to be compressed. A base's layers are left as they were
    /// published, so that a registry and its clients still share them.
    fn applies(self, now: Compression) -> bool {
        now == Compression::None || (self == LayerCompression::Gzip && now == Compression::Zstd)
    }
}

fn infra(what: &str) -> impl Fn(&dyn std::fmt::Display) -> BuildError + '_ {
    move |e| BuildError::Infra(format!("{what}: {e}"))
}

/// `layer` compressed into `store`, from `home`'s record of an earlier time when its blob is still
/// there. The record is under the digest of the blob compressed, which the store verified.
fn compressed(
    store: &Store,
    home: &PotterHome,
    layer: &Descriptor,
    how: LayerCompression,
) -> Result<Descriptor, BuildError> {
    let failed = infra("compressing a layer");
    let now = media::layer_compression(&layer.media_type).map_err(|e| failed(&e))?;
    if !how.applies(now) {
        // Docker's gzip layers are OCI's under another name.
        return Ok(Descriptor::new(
            media::oci_layer_media_type(now),
            layer.digest.clone(),
            layer.size,
        ));
    }
    let record = home.compressed().join(format!("{}.{}", layer.digest.hex(), how.tag()));
    let kept = std::fs::read_to_string(&record)
        .ok()
        .and_then(|s| Digest::parse(s.trim()).ok())
        .filter(|d| store.has_blob(d));
    let digest = match kept {
        Some(d) => d,
        None => {
            let mut tar = crate::base::layer_reader(store, layer)?;
            let mut blob = store.tmp_blob().map_err(|e| failed(&e))?;
            compress(&mut tar, blob.file_mut(), how).map_err(io("compressing a layer"))?;
            let d = store.commit(blob).map_err(|e| failed(&e))?;
            // Best effort: without the record the layer is compressed again.
            let _ = std::fs::create_dir_all(home.compressed()).and_then(|()| {
                let mut tmp = tempfile::NamedTempFile::new_in(home.compressed())?;
                tmp.write_all(d.to_string().as_bytes())?;
                tmp.persist(&record)?;
                Ok(())
            });
            d
        }
    };
    let size = store.blob_size(&digest).map_err(|e| failed(&e))?;
    Ok(Descriptor::new(media::oci_layer_media_type(how.media()), digest, size))
}

fn compress(from: &mut dyn Read, to: &mut std::fs::File, how: LayerCompression) -> std::io::Result<()> {
    let to = std::io::BufWriter::new(to);
    let mut to = match how {
        LayerCompression::Zstd => {
            let mut z = zstd::Encoder::new(to, ZSTD_LEVEL)?;
            std::io::copy(from, &mut z)?;
            z.finish()?
        }
        LayerCompression::Gzip => {
            let mut z = flate2::write::GzEncoder::new(to, flate2::Compression::new(GZIP_LEVEL));
            std::io::copy(from, &mut z)?;
            z.finish()?
        }
    };
    to.flush()
}

/// Adds to the config JSON the Docker fields `image` sets and kiln-oci's types drop.
fn add_docker_fields(config: &mut Value, image: &ImageConfig) {
    let empty_set =
        |keys: Vec<String>| -> Value { keys.into_iter().map(|k| (k, json!({}))).collect::<Map<_, _>>().into() };
    let mut ports = image.exposed_ports.clone();
    if ports.is_empty() {
        ports.extend(image.port.map(|p| format!("{p}/tcp")));
    }
    let mut fields = Map::new();
    if !ports.is_empty() {
        fields.insert("ExposedPorts".into(), empty_set(ports));
    }
    if !image.volumes.is_empty() {
        fields.insert("Volumes".into(), empty_set(image.volumes.clone()));
    }
    if let Some(h) = &image.healthcheck {
        let mut check = Map::from_iter([("Test".to_string(), json!(h.test))]);
        for (key, ns) in [
            ("Interval", h.interval_ns),
            ("Timeout", h.timeout_ns),
            ("StartPeriod", h.start_period_ns),
            ("StartInterval", h.start_interval_ns),
            ("Retries", h.retries.map(u64::from)),
        ] {
            if let Some(ns) = ns {
                check.insert(key.into(), json!(ns));
            }
        }
        fields.insert("Healthcheck".into(), check.into());
    }
    if fields.is_empty() {
        return;
    }
    if let Some(top) = config.as_object_mut()
        && let Some(container) = top.entry("config").or_insert_with(|| json!({})).as_object_mut()
    {
        container.extend(fields);
    }
}

/// Has the config JSON start the image's services itself, as no container runtime reads kiln's
/// label: the entrypoint goes through [`launcher`], and the label goes, so that kiln given this image
/// runs it as any other container.
fn launch_services(config: &mut Value) {
    let Some(container) = config.get_mut("config").and_then(Value::as_object_mut) else {
        return;
    };
    let labels = container.get_mut("Labels").and_then(Value::as_object_mut);
    if labels.and_then(|l| l.remove(LABEL_SERVICES)).is_none() {
        return;
    }
    if let Some(entrypoint) = container.get_mut("Entrypoint").and_then(Value::as_array_mut) {
        entrypoint.insert(0, json!(launcher::PATH));
    }
}

/// The standard form of the built image whose OCI manifest is `built`, in `store`; returns its
/// manifest's digest. Layers are compressed side by side.
pub fn standard_image(
    store: &Store,
    home: &PotterHome,
    built: &Digest,
    image: &ImageConfig,
    how: LayerCompression,
) -> Result<Digest, BuildError> {
    let failed = infra("the OCI image");
    // kiln's GC must not collect the blobs while they are being written and read.
    let _lock = store.lock_shared().map_err(|e| failed(&e))?;
    let bytes = store.read_metadata(built).map_err(|e| failed(&e))?;
    let mut manifest: ImageManifest = serde_json::from_slice(&bytes).map_err(|e| failed(&e))?;

    let next = std::sync::atomic::AtomicUsize::new(0);
    let layers = &manifest.layers;
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(layers.len());
    let mut done: BTreeMap<usize, Descriptor> = BTreeMap::new();
    std::thread::scope(|s| -> Result<(), BuildError> {
        let threads: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| -> Result<Vec<(usize, Descriptor)>, BuildError> {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(layer) = layers.get(i) else { return Ok(out) };
                        out.push((i, compressed(store, home, layer, how)?));
                    }
                })
            })
            .collect();
        for t in threads {
            done.extend(t.join().expect("a compressing thread does not panic")?);
        }
        Ok(())
    })?;
    // The annotation that names layers of this manifest by digest follows them.
    if let Some(chain) = manifest.annotations.as_mut().and_then(|a| a.get_mut(ANN_CHAIN)) {
        for (i, new) in &done {
            *chain = chain.replace(&manifest.layers[*i].digest.to_string(), &new.digest.to_string());
        }
    }
    manifest.layers = done.into_values().collect();

    let bytes = store.read_metadata(&manifest.config.digest).map_err(|e| failed(&e))?;
    let mut config: Value = serde_json::from_slice(&bytes).map_err(|e| failed(&e))?;
    add_docker_fields(&mut config, image);
    launch_services(&mut config);
    let bytes = canonical_json(&config);
    let digest = store.put_bytes(&bytes).map_err(|e| failed(&e))?;
    manifest.config = Descriptor::new(OCI_CONFIG, digest, bytes.len() as u64);
    store.put_bytes(&canonical_json(&manifest)).map_err(|e| failed(&e))
}

const LAYOUT: &[u8] = br#"{"imageLayoutVersion":"1.0.0"}"#;

/// What a layout holds of one image: its index entry and every blob.
struct Contents {
    entry: Descriptor,
    manifest: ImageManifest,
    /// The full reference, when `name` is one.
    reference: Option<Reference>,
}

impl Contents {
    fn of(store: &Store, manifest: &Digest, name: &str) -> Result<Self, BuildError> {
        let failed = infra("the OCI image");
        let bytes = store.read_metadata(manifest).map_err(|e| failed(&e))?;
        let m: ImageManifest = serde_json::from_slice(&bytes).map_err(|e| failed(&e))?;
        let reference = Reference::parse(name).ok();
        let mut entry = Descriptor::new(OCI_MANIFEST, manifest.clone(), bytes.len() as u64);
        // As buildx writes them: containerd (and Docker on it) names the image by the first, tools
        // that select within a layout by the second.
        let mut names = BTreeMap::new();
        match &reference {
            Some(r) => {
                names.insert(CONTAINERD_NAME.to_string(), r.to_string());
                names.insert(REF_NAME.to_string(), r.tag().unwrap_or("latest").to_string());
            }
            None => {
                names.insert(REF_NAME.to_string(), name.to_string());
            }
        }
        entry.annotations = Some(names);
        Ok(Contents {
            entry,
            manifest: m,
            reference,
        })
    }

    /// The blobs, each once.
    fn blobs(&self) -> Vec<Digest> {
        let mut out: Vec<Digest> = Vec::new();
        for d in std::iter::once(&self.entry.digest)
            .chain([&self.manifest.config.digest])
            .chain(self.manifest.layers.iter().map(|l| &l.digest))
        {
            if !out.contains(d) {
                out.push(d.clone());
            }
        }
        out
    }

    /// The `manifest.json` of `docker save`, which a Docker without the containerd image store
    /// (and Podman) reads from an archive.
    fn docker_manifest(&self) -> Vec<u8> {
        let path = |d: &Digest| format!("blobs/sha256/{}", d.hex());
        let tags: Vec<String> = self
            .reference
            .iter()
            .map(|r| {
                let full = r.to_string();
                full.strip_prefix("docker.io/library/")
                    .or_else(|| full.strip_prefix("docker.io/"))
                    .unwrap_or(&full)
                    .to_string()
            })
            .collect();
        canonical_json(&json!([{
            "Config": path(&self.manifest.config.digest),
            "RepoTags": tags,
            "Layers": self.manifest.layers.iter().map(|l| path(&l.digest)).collect::<Vec<_>>(),
        }]))
    }
}

fn index(manifests: Vec<Descriptor>) -> Vec<u8> {
    canonical_json(&ImageIndex {
        schema_version: 2,
        media_type: Some(OCI_INDEX.into()),
        artifact_type: None,
        manifests,
        annotations: None,
    })
}

/// Writes the image `manifest`, named `name`, into the OCI layout directory `dir`: a new or empty
/// one, or an existing layout, where it replaces the image of the same name and keeps the others.
pub fn write_layout(store: &Store, manifest: &Digest, name: &str, dir: &Path) -> Result<(), BuildError> {
    let failed = infra("the OCI layout");
    let _lock = store.lock_shared().map_err(|e| failed(&e))?;
    let image = Contents::of(store, manifest, name)?;
    let layout = Layout::open(dir)?;
    for d in image.blobs() {
        layout.blob(&d, &mut store.open_blob(&d).map_err(|e| failed(&e))?)?;
    }
    layout.finish(vec![image.entry])
}

/// Adds the images of `archive`, a tar that [`write_archive`] wrote, to the OCI layout directory
/// `dir`, as [`write_layout`] does. Every blob is checked against its digest.
pub fn archive_to_layout(archive: impl Read, dir: &Path) -> Result<(), BuildError> {
    let failed = infra("the OCI archive");
    let layout = Layout::open(dir)?;
    let mut entries = None;
    let mut archive = tar::Archive::new(archive);
    for file in archive.entries().map_err(|e| failed(&e))? {
        let mut file = file.map_err(|e| failed(&e))?;
        let path = file.path().map_err(|e| failed(&e))?.display().to_string();
        if path == "index.json" {
            let index: ImageIndex =
                serde_json::from_reader(&mut file).map_err(|e| failed(&format!("its index.json: {e}")))?;
            entries = Some(index.manifests);
        } else if let Some(hex) = path.strip_prefix("blobs/sha256/").filter(|h| !h.is_empty()) {
            // Only a digest names a blob, so none can land outside the layout.
            let digest = Digest::parse(&format!("sha256:{hex}")).map_err(|e| failed(&e))?;
            layout.blob(&digest, &mut file)?;
        }
    }
    layout.finish(entries.ok_or_else(|| failed(&"it has no index.json"))?)
}

/// An OCI layout directory that images are being added to.
struct Layout<'a> {
    dir: &'a Path,
    /// What its index lists already.
    old: Vec<Descriptor>,
}

impl<'a> Layout<'a> {
    fn open(dir: &'a Path) -> Result<Self, BuildError> {
        let what = format!("the OCI layout {}", dir.display());
        let mut old = Vec::new();
        if dir.join("oci-layout").exists() {
            let bytes = std::fs::read(dir.join("index.json")).map_err(io(format!("reading {what}")))?;
            let index: ImageIndex = serde_json::from_slice(&bytes)
                .map_err(|e| BuildError::Plan(format!("{what}: its index.json is not an image index: {e}")))?;
            old = index.manifests;
        } else if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
            return Err(BuildError::Plan(format!("{what}: the directory holds something else")));
        }
        std::fs::create_dir_all(dir.join("blobs/sha256")).map_err(io(format!("creating {what}")))?;
        Ok(Layout { dir, old })
    }

    /// Every file lands whole, and only with the content `digest` names when there is one.
    fn place(&self, to: &str, from: &mut dyn Read, digest: Option<&Digest>) -> Result<(), BuildError> {
        let failed = || io(format!("writing the OCI layout {}", self.dir.display()));
        let mut tmp = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .tempfile_in(self.dir)
            .map_err(failed())?;
        let mut hashed = Hashed(&mut tmp, Sha256::new());
        std::io::copy(from, &mut hashed).map_err(failed())?;
        let hex: String = hashed.1.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if let Some(d) = digest.filter(|d| d.hex() != hex) {
            return Err(BuildError::Infra(format!("the image's blob {d} has other content")));
        }
        tmp.persist(self.dir.join(to)).map_err(|e| failed()(e.error))?;
        Ok(())
    }

    fn blob(&self, digest: &Digest, from: &mut dyn Read) -> Result<(), BuildError> {
        let to = format!("blobs/sha256/{}", digest.hex());
        if self.dir.join(&to).exists() {
            return Ok(());
        }
        self.place(&to, from, Some(digest))
    }

    /// Lists `new`, whose blobs are all there: the index comes last, so a reader never sees an image
    /// without its blobs.
    fn finish(self, new: Vec<Descriptor>) -> Result<(), BuildError> {
        let names = |d: &Descriptor| {
            (
                d.annotation(CONTAINERD_NAME).map(str::to_string),
                d.annotation(REF_NAME).map(str::to_string),
            )
        };
        let mut manifests = self.old.clone();
        manifests.retain(|o| new.iter().all(|n| names(o) != names(n)));
        manifests.extend(new);
        self.place("oci-layout", &mut &LAYOUT[..], None)?;
        self.place("index.json", &mut &index(manifests)[..], None)
    }
}

/// A writer that hashes what goes through it.
struct Hashed<W>(W, Sha256);

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.0.write(buf)?;
        self.1.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// Writes the image `manifest`, named `name`, to `out` as an archive that `docker load`,
/// `podman load`, `ctr image import` and `kiln convert` read: an OCI layout in a tar, with
/// `docker save`'s `manifest.json`. The same image gives the same bytes.
pub fn write_archive<W: Write>(store: &Store, manifest: &Digest, name: &str, out: W) -> Result<W, BuildError> {
    let failed = infra("the OCI archive");
    let _lock = store.lock_shared().map_err(|e| failed(&e))?;
    let image = Contents::of(store, manifest, name)?;
    let mut tar = tar::Builder::new(out);
    let mut add = |path: &str, size: u64, data: &mut dyn Read| -> Result<(), BuildError> {
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(if path.ends_with('/') {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        h.set_mode(if path.ends_with('/') { 0o755 } else { 0o644 });
        h.set_size(size);
        h.set_mtime(0);
        tar.append_data(&mut h, path, data)
            .map_err(io("writing the OCI archive"))
    };
    add("oci-layout", LAYOUT.len() as u64, &mut &LAYOUT[..])?;
    for (path, bytes) in [
        ("index.json", index(vec![image.entry.clone()])),
        ("manifest.json", image.docker_manifest()),
    ] {
        add(path, bytes.len() as u64, &mut &bytes[..])?;
    }
    add("blobs/", 0, &mut std::io::empty())?;
    add("blobs/sha256/", 0, &mut std::io::empty())?;
    for d in image.blobs() {
        let size = store.blob_size(&d).map_err(|e| failed(&e))?;
        let mut from = store.open_blob(&d).map_err(|e| failed(&e))?;
        add(&format!("blobs/sha256/{}", d.hex()), size, &mut from)?;
    }
    let mut out = tar.into_inner().map_err(io("writing the OCI archive"))?;
    out.flush().map_err(io("writing the OCI archive"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use kiln_erofs::testtar::{Opts, TarBuilder};
    use kiln_oci::{LocalSource, Platform, resolve_local};
    use potter_plan::Healthcheck;

    use super::*;

    struct World {
        _dir: tempfile::TempDir,
        store: Store,
        home: PotterHome,
        /// Two layers: a plain tar potter built and a zstd one, as the catalog's are.
        built: Digest,
        diff_ids: Vec<Digest>,
    }

    fn tar(path: &str, data: &[u8]) -> Vec<u8> {
        let mut t = TarBuilder::new();
        t.file(path, data, &Opts::default());
        t.finish()
    }

    fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("kiln")).unwrap();
        let home = PotterHome::open(dir.path().join("potter")).unwrap();
        let (base, app) = (tar("base", b"base"), tar("app", &[b'x'; 100_000]));
        let diff_ids = vec![Digest::of(&base), Digest::of(&app)];
        let zbase = zstd::encode_all(&base[..], 3).unwrap();
        let host = Platform::host();
        let config = canonical_json(&json!({
            "architecture": host.architecture, "os": host.os, "variant": host.variant,
            "config": {"Env": ["A=1"], "Entrypoint": ["/app"]},
            "rootfs": {"type": "layers", "diff_ids": diff_ids},
        }));
        let app_digest = store.put_bytes(&app).unwrap();
        let manifest = ImageManifest {
            schema_version: 2,
            media_type: Some(OCI_MANIFEST.into()),
            artifact_type: None,
            config: Descriptor::new(OCI_CONFIG, store.put_bytes(&config).unwrap(), config.len() as u64),
            layers: vec![
                Descriptor::new(
                    media::OCI_LAYER_ZSTD,
                    store.put_bytes(&zbase).unwrap(),
                    zbase.len() as u64,
                ),
                Descriptor::new(media::OCI_LAYER_TAR, app_digest.clone(), app.len() as u64),
            ],
            annotations: Some(BTreeMap::from([(ANN_CHAIN.to_string(), format!("[\"{app_digest}\"]"))])),
        };
        let built = store.put_bytes(&canonical_json(&manifest)).unwrap();
        World {
            _dir: dir,
            store,
            home,
            built,
            diff_ids,
        }
    }

    fn manifest(store: &Store, d: &Digest) -> ImageManifest {
        serde_json::from_slice(&store.read_metadata(d).unwrap()).unwrap()
    }

    fn unpacked(store: &Store, m: &ImageManifest) -> Vec<Digest> {
        m.layers
            .iter()
            .map(|l| {
                let mut raw = Vec::new();
                crate::base::layer_reader(store, l)
                    .unwrap()
                    .read_to_end(&mut raw)
                    .unwrap();
                Digest::of(&raw)
            })
            .collect()
    }

    #[test]
    fn built_layers_are_compressed_and_published_ones_are_kept() {
        let w = world();
        let before = manifest(&w.store, &w.built);
        let image = ImageConfig::new("/", "0:0");
        let out = standard_image(&w.store, &w.home, &w.built, &image, LayerCompression::Zstd).unwrap();
        let m = manifest(&w.store, &out);
        assert_eq!(m.layers[0], before.layers[0], "already compressed");
        assert_eq!(m.layers[1].media_type, media::OCI_LAYER_ZSTD);
        assert!(m.layers[1].size < before.layers[1].size / 10);
        assert_eq!(unpacked(&w.store, &m), w.diff_ids);
        assert_eq!(m.config, before.config, "nothing to add");
        assert_eq!(
            m.annotations.unwrap()[ANN_CHAIN],
            format!("[\"{}\"]", m.layers[1].digest),
            "the annotation names the layer it now has"
        );
        // The same again, with the record, without it, and with its blob collected.
        let again = || standard_image(&w.store, &w.home, &w.built, &image, LayerCompression::Zstd).unwrap();
        assert_eq!(again(), out);
        std::fs::remove_file(w.store.blob_path(&m.layers[1].digest)).unwrap();
        assert_eq!(again(), out);
        assert!(w.store.has_blob(&m.layers[1].digest));
        std::fs::remove_dir_all(w.home.compressed()).unwrap();
        assert_eq!(again(), out);
    }

    #[test]
    fn services_start_through_the_launcher() {
        let mut config =
            json!({"config": {"Entrypoint": ["nginx", "-c", "x"], "Labels": {"a": "b", "dev.kiln.services": "[]"}}});
        launch_services(&mut config);
        let launched =
            json!({"config": {"Entrypoint": ["/etc/potter/launch", "nginx", "-c", "x"], "Labels": {"a": "b"}}});
        assert_eq!(config, launched);
        launch_services(&mut config);
        assert_eq!(config, launched, "only an image with services");
    }

    #[test]
    fn gzip_leaves_no_zstd_layer() {
        let w = world();
        let image = ImageConfig::new("/", "0:0");
        let out = standard_image(&w.store, &w.home, &w.built, &image, LayerCompression::Gzip).unwrap();
        let m = manifest(&w.store, &out);
        assert!(m.layers.iter().all(|l| l.media_type == media::OCI_LAYER_GZIP));
        assert_eq!(unpacked(&w.store, &m), w.diff_ids);
    }

    #[test]
    fn the_config_has_the_docker_fields_kiln_drops() {
        let w = world();
        let config = |image: &ImageConfig| -> Value {
            let out = standard_image(&w.store, &w.home, &w.built, image, LayerCompression::Zstd).unwrap();
            let m = manifest(&w.store, &out);
            serde_json::from_slice(&w.store.read_metadata(&m.config.digest).unwrap()).unwrap()
        };
        let mut image = ImageConfig::new("/", "0:0");
        image.port = Some(8080);
        assert_eq!(config(&image)["config"]["ExposedPorts"], json!({"8080/tcp": {}}));
        image.exposed_ports = vec!["80/tcp".into(), "53/udp".into()];
        image.volumes = vec!["/data".into()];
        image.healthcheck = Some(Healthcheck {
            test: vec!["CMD".into(), "true".into()],
            interval_ns: Some(30_000_000_000),
            timeout_ns: None,
            start_period_ns: None,
            start_interval_ns: None,
            retries: Some(3),
        });
        let c = config(&image);
        assert_eq!(c["config"]["ExposedPorts"], json!({"53/udp": {}, "80/tcp": {}}));
        assert_eq!(c["config"]["Volumes"], json!({"/data": {}}));
        assert_eq!(
            c["config"]["Healthcheck"],
            json!({"Test": ["CMD", "true"], "Interval": 30_000_000_000u64, "Retries": 3})
        );
        assert_eq!(c["config"]["Entrypoint"], json!(["/app"]), "the rest is kept");
        assert_eq!(c["rootfs"]["diff_ids"], json!(w.diff_ids));
    }

    /// `source` read by kiln's own importer into a new store, which verifies every blob.
    fn read_back(source: LocalSource, name: &str) -> kiln_oci::ResolvedImage {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        resolve_local(&store, &source, Some(name), &[Platform::host()])
            .unwrap()
            .remove(0)
    }

    #[test]
    fn an_archive_reads_back_by_name_and_is_reproducible() {
        let w = world();
        let image = ImageConfig::new("/", "0:0");
        let d = standard_image(&w.store, &w.home, &w.built, &image, LayerCompression::Zstd).unwrap();
        let write = || write_archive(&w.store, &d, "acme/app:v1", Vec::new()).unwrap();
        let bytes = write();
        assert_eq!(bytes, write());
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &bytes).unwrap();
        let back = read_back(LocalSource::Archive(file.path().into()), "acme/app:v1");
        assert_eq!(back.manifest_digest, d);
        let mut docker = String::new();
        for e in tar::Archive::new(&bytes[..]).entries().unwrap() {
            let mut e = e.unwrap();
            if e.path().unwrap().to_str() == Some("manifest.json") {
                e.read_to_string(&mut docker).unwrap();
            }
        }
        let docker: Value = serde_json::from_str(&docker).unwrap();
        assert_eq!(docker[0]["RepoTags"], json!(["acme/app:v1"]));
        assert_eq!(docker[0]["Layers"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_layout_keeps_its_other_images_and_replaces_the_same_name() {
        let w = world();
        let dir = tempfile::tempdir().unwrap();
        let mut image = ImageConfig::new("/", "0:0");
        let make =
            |image: &ImageConfig| standard_image(&w.store, &w.home, &w.built, image, LayerCompression::Zstd).unwrap();
        let one = make(&image);
        image.port = Some(80);
        let two = make(&image);
        write_layout(&w.store, &one, "acme/a:v1", dir.path()).unwrap();
        write_layout(&w.store, &one, "acme/b:v1", dir.path()).unwrap();
        write_layout(&w.store, &two, "acme/a:v1", dir.path()).unwrap();
        let source = || LocalSource::detect(dir.path()).unwrap();
        assert_eq!(read_back(source(), "acme/a:v1").manifest_digest, two);
        assert_eq!(read_back(source(), "acme/b:v1").manifest_digest, one);
        // An archive goes in as the image itself does.
        let archive = write_archive(&w.store, &one, "acme/a:v1", Vec::new()).unwrap();
        archive_to_layout(&archive[..], dir.path()).unwrap();
        assert_eq!(read_back(source(), "acme/a:v1").manifest_digest, one);
        assert_eq!(read_back(source(), "acme/b:v1").manifest_digest, one);
        // A directory that is something else is left alone.
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("notes"), b"mine").unwrap();
        let err = write_layout(&w.store, &one, "a", other.path()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_archive_with_a_wrong_blob_adds_nothing_to_a_layout() {
        let archive = |path: &str| {
            let mut t = TarBuilder::new();
            t.file("index.json", &index(vec![]), &Opts::default());
            t.file(path, b"x", &Opts::default());
            t.finish()
        };
        for path in [
            format!("blobs/sha256/{}", "0".repeat(64)),
            "blobs/sha256/../../escaped".into(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            assert!(archive_to_layout(&archive(&path)[..], dir.path()).is_err(), "{path}");
            assert!(!dir.path().join("index.json").exists());
            assert!(!dir.path().join("escaped").exists());
        }
        let dir = tempfile::tempdir().unwrap();
        let e = archive_to_layout(&TarBuilder::new().finish()[..], dir.path()).unwrap_err();
        assert!(e.to_string().contains("no index.json"), "{e}");
    }
}

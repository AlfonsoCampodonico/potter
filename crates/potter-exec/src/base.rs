//! OCI bases (spec §15 P2): images resolved and fetched through kiln's registry client.

use std::collections::BTreeMap;
use std::io::Read;

use kiln_oci::media::{self, Compression};
use kiln_oci::{
    ContainerConfig, Descriptor, ImageConfig, ImageManifest, OciError, Platform, ResolvedImage, RootFs, canonical_json,
};
use kiln_registry::{Client, DockerConfig, Reference, RegistryError};
use kiln_store::{Digest, Store};

use crate::error::{BuildError, io};

/// A base image, resolved for one platform, with every layer in the store.
#[derive(Debug, Clone)]
pub struct BaseImage {
    pub resolved: ResolvedImage,
    /// The repository it came from.
    pub repository: String,
}

impl BaseImage {
    /// The image `manifest` already in `store`, with every layer there too; `repository` is
    /// the name it goes by.
    pub fn local(store: &Store, manifest: &Digest, repository: &str) -> Result<BaseImage, BuildError> {
        let infra = |e: &dyn std::fmt::Display| BuildError::Infra(format!("the local image {manifest}: {e}"));
        let bytes = store.read_metadata(manifest).map_err(|e| infra(&e))?;
        let m: ImageManifest = serde_json::from_slice(&bytes).map_err(|e| infra(&e))?;
        let bytes = store.read_metadata(&m.config.digest).map_err(|e| infra(&e))?;
        let config: ImageConfig = serde_json::from_slice(&bytes).map_err(|e| infra(&e))?;
        if let Some(l) = m.layers.iter().find(|l| !store.has_blob(&l.digest)) {
            return Err(infra(&format!("its layer {} is not in the store", l.digest)));
        }
        Ok(BaseImage {
            resolved: ResolvedImage {
                platform: Platform {
                    architecture: config.architecture.clone(),
                    os: config.os.clone(),
                    variant: config.variant.clone(),
                },
                manifest_digest: manifest.clone(),
                config_digest: m.config.digest.clone(),
                manifest: m,
                config,
                ref_name: None,
            },
            repository: repository.to_string(),
        })
    }

    /// The manifest digest (`sha256:...`): the chain's cache root.
    pub fn key_digest(&self) -> String {
        self.resolved.manifest_digest.to_string()
    }

    pub fn layers(&self) -> &[Descriptor] {
        &self.resolved.manifest.layers
    }

    /// The uncompressed digests of the layers, in order.
    pub fn diff_ids(&self) -> &[Digest] {
        &self.resolved.config.rootfs.diff_ids
    }

    fn container(&self) -> Option<&ContainerConfig> {
        self.resolved.config.config.as_ref()
    }

    /// The image's environment.
    pub fn env(&self) -> BTreeMap<String, String> {
        env_of(&self.resolved.config)
    }

    pub fn workdir(&self) -> Option<String> {
        self.container()
            .and_then(|c| c.working_dir.clone())
            .filter(|w| !w.is_empty())
    }

    pub fn user(&self) -> Option<String> {
        self.container().and_then(|c| c.user.clone()).filter(|u| !u.is_empty())
    }
}

/// The environment an OCI config sets.
pub fn env_of(config: &kiln_oci::ImageConfig) -> BTreeMap<String, String> {
    config
        .config
        .as_ref()
        .and_then(|c| c.env.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect()
}

/// The reserved reference of the empty base (`FROM scratch`).
pub const SCRATCH: &str = "scratch";

/// The empty base for `platform`: no layers and a config with nothing in it, stored so that it
/// can be read back like any image. No registry is asked.
fn scratch(store: &Store, platform: &Platform) -> Result<BaseImage, BuildError> {
    let infra = |e: &dyn std::fmt::Display| BuildError::Infra(format!("the scratch base: {e}"));
    let config = ImageConfig {
        architecture: platform.architecture.clone(),
        os: platform.os.clone(),
        variant: platform.variant.clone(),
        config: None,
        rootfs: RootFs {
            fs_type: "layers".into(),
            diff_ids: Vec::new(),
        },
    };
    let config_bytes = canonical_json(&config);
    let config_digest = store.put_bytes(&config_bytes).map_err(|e| infra(&e))?;
    let manifest = ImageManifest {
        schema_version: 2,
        media_type: Some(media::OCI_MANIFEST.into()),
        artifact_type: None,
        config: Descriptor::new(media::OCI_CONFIG, config_digest.clone(), config_bytes.len() as u64),
        layers: Vec::new(),
        annotations: None,
    };
    let manifest_digest = store.put_bytes(&canonical_json(&manifest)).map_err(|e| infra(&e))?;
    Ok(BaseImage {
        resolved: ResolvedImage {
            platform: platform.clone(),
            manifest_digest,
            manifest,
            config_digest,
            config,
            ref_name: None,
        },
        repository: SCRATCH.into(),
    })
}

/// The base images a registry has served to one tenant, by repository and digest. A pinned base
/// among them that the store still holds is used without asking the registry again. A store may be
/// shared by tenants, so holding an image's blobs is not enough: nothing would check that the
/// tenant may read it.
#[derive(Debug, Clone)]
pub struct KnownBases {
    dir: std::path::PathBuf,
}

impl KnownBases {
    pub fn of(home: &potter_cache::PotterHome, tenant: &potter_cache::Tenant) -> Self {
        KnownBases {
            dir: home.bases(tenant),
        }
    }

    fn path(&self, r: &Reference, digest: &Digest) -> std::path::PathBuf {
        let name = format!("{}/{}@{digest}", r.registry(), r.repository());
        self.dir.join(Digest::of(name.as_bytes()).hex())
    }

    /// Records that the registry served `digest` of `r`'s repository. Best effort: a base that is
    /// not recorded is asked for again.
    fn add(&self, r: &Reference, digest: &Digest) {
        let _ = std::fs::create_dir_all(&self.dir).and_then(|()| std::fs::write(self.path(r, digest), b""));
    }

    /// The image `r` pins, when the registry served it to this tenant before and the store holds
    /// its manifest and config. Anything out of order is a miss: the registry decides.
    fn resolve(&self, store: &Store, r: &Reference, platform: &Platform) -> Option<ResolvedImage> {
        let pinned = Digest::parse(&r.digest()?.to_string()).ok()?;
        if !self.path(r, &pinned).exists() {
            return None;
        }
        let bytes = store.read_metadata(&pinned).ok()?;
        let kind: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let (manifest_digest, bytes) = if kind.get("manifests").is_some() {
            let index: kiln_oci::ImageIndex = serde_json::from_slice(&bytes).ok()?;
            let d = index
                .manifests
                .iter()
                .filter(|m| m.annotation("vnd.docker.reference.type").is_none())
                .find(|m| m.platform.as_ref().is_some_and(|p| platform.matches(p)))?;
            (d.digest.clone(), store.read_metadata(&d.digest).ok()?)
        } else {
            (pinned, bytes)
        };
        let manifest: ImageManifest = serde_json::from_slice(&bytes).ok()?;
        let config: ImageConfig = serde_json::from_slice(&store.read_metadata(&manifest.config.digest).ok()?).ok()?;
        let found = Platform {
            architecture: config.architecture.clone(),
            os: config.os.clone(),
            variant: config.variant.clone(),
        };
        if !platform.matches(&found) || config.rootfs.diff_ids.len() != manifest.layers.len() {
            return None;
        }
        Some(ResolvedImage {
            platform: found,
            manifest_digest,
            config_digest: manifest.config.digest.clone(),
            manifest,
            config,
            ref_name: Some(r.to_string()),
        })
    }

    /// Records what `r` resolved to: the image, and the index it was pinned by, if any.
    fn served(&self, r: &Reference, image: &ResolvedImage) {
        self.add(r, &image.manifest_digest);
        if let Some(d) = r.digest().and_then(|d| Digest::parse(&d.to_string()).ok()) {
            self.add(r, &d);
        }
    }
}

/// Resolves `reference` (pinned to `digest` when given) for `platform` and fetches its layers
/// into `store`; [`SCRATCH`] is the empty base, with no registry asked. Plan mistakes (a bad reference, a pinned digest the registry does not have,
/// no image for the platform) exit 2; everything else about the registry exits 4.
pub fn resolve_base(
    store: &Store,
    reference: &str,
    digest: Option<&str>,
    platform: &Platform,
    auth: DockerConfig,
) -> Result<BaseImage, BuildError> {
    resolve_base_known(store, reference, digest, platform, auth, None)
}

/// [`resolve_base`], which asks no registry for a pinned base that is among `known` and whole in
/// the store.
pub fn resolve_base_known(
    store: &Store,
    reference: &str,
    digest: Option<&str>,
    platform: &Platform,
    auth: DockerConfig,
    known: Option<&KnownBases>,
) -> Result<BaseImage, BuildError> {
    let plan = |e: &dyn std::fmt::Display| BuildError::Plan(format!("the base {reference}: {e}"));
    let infra = |e: &dyn std::fmt::Display| BuildError::Infra(format!("the base {reference}: {e}"));
    if reference == SCRATCH {
        return match digest {
            None => scratch(store, platform),
            Some(_) => Err(plan(&"the empty base has no digest")),
        };
    }
    let mut r = Reference::parse(reference).map_err(|e| plan(&e))?;
    if let Some(d) = digest {
        Digest::parse(d).map_err(|e| plan(&e))?;
        let pinned = format!("{}/{}@{d}", r.registry(), r.repository());
        r = Reference::parse(&pinned).map_err(|e| plan(&e))?;
    }
    if let Some(resolved) = known.and_then(|k| k.resolve(store, &r, platform))
        && resolved.manifest.layers.iter().all(|l| store.has_blob(&l.digest))
    {
        return Ok(BaseImage {
            resolved,
            repository: r.repository().to_string(),
        });
    }
    let client = Client::new(r.registry(), auth).map_err(|e| infra(&e))?;
    let images =
        kiln_oci::resolve_registry(store, &client, &r, std::slice::from_ref(platform)).map_err(|e| match &e {
            OciError::MissingPlatform { .. } => plan(&e),
            OciError::Registry(RegistryError::NotFound { .. }) if digest.is_some() => {
                plan(&format!("the pinned digest is not in the registry ({e})"))
            }
            _ => infra(&e),
        })?;
    let resolved = images
        .into_iter()
        .next()
        .ok_or_else(|| plan(&format!("no image for {platform}")))?;
    let repository = r.repository().to_string();
    for layer in &resolved.manifest.layers {
        media::layer_compression(&layer.media_type).map_err(|e| plan(&e))?;
        client
            .fetch_blob(&repository, &layer.digest, layer.size, store)
            .map_err(|e| infra(&e))?;
    }
    if let Some(k) = known {
        k.served(&r, &resolved);
    }
    Ok(BaseImage { resolved, repository })
}

/// The manifest digest of `reference` for `platform` and its config, with both in `store` and no
/// layer fetched: what a Dockerfile plan needs of a base. [`SCRATCH`] is the empty base, with no
/// registry asked. Errors exit as [`resolve_base`]'s do.
pub fn resolve_config(
    store: &Store,
    reference: &str,
    platform: &Platform,
    auth: DockerConfig,
) -> Result<(String, ImageConfig), BuildError> {
    resolve_config_known(store, reference, platform, auth, None)
}

/// [`resolve_config`], which asks no registry for a pinned base that is among `known`.
pub fn resolve_config_known(
    store: &Store,
    reference: &str,
    platform: &Platform,
    auth: DockerConfig,
    known: Option<&KnownBases>,
) -> Result<(String, ImageConfig), BuildError> {
    let plan = |e: &dyn std::fmt::Display| BuildError::Plan(format!("the base {reference}: {e}"));
    let infra = |e: &dyn std::fmt::Display| BuildError::Infra(format!("the base {reference}: {e}"));
    if reference == SCRATCH {
        let base = scratch(store, platform)?;
        return Ok((base.key_digest(), base.resolved.config));
    }
    let r = Reference::parse(reference).map_err(|e| plan(&e))?;
    if let Some(resolved) = known.and_then(|k| k.resolve(store, &r, platform)) {
        return Ok((resolved.manifest_digest.to_string(), resolved.config));
    }
    let client = Client::new(r.registry(), auth).map_err(|e| infra(&e))?;
    let images =
        kiln_oci::resolve_registry(store, &client, &r, std::slice::from_ref(platform)).map_err(|e| match &e {
            OciError::MissingPlatform { .. } => plan(&e),
            _ => infra(&e),
        })?;
    let resolved = images
        .into_iter()
        .next()
        .ok_or_else(|| plan(&format!("no image for {platform}")))?;
    if let Some(k) = known {
        k.served(&r, &resolved);
    }
    Ok((resolved.manifest_digest.to_string(), resolved.config))
}

/// The config JSON of the image `manifest` (`sha256:...`), as stored: for the Docker fields
/// kiln-oci's [`ImageConfig`] does not carry (`ExposedPorts`, `Healthcheck`, `Volumes`, `OnBuild`).
pub fn stored_config(store: &Store, manifest: &str) -> Result<serde_json::Value, BuildError> {
    let infra = |e: &dyn std::fmt::Display| BuildError::Infra(format!("the image {manifest}: {e}"));
    let digest = Digest::parse(manifest).map_err(|e| infra(&e))?;
    let m: ImageManifest =
        serde_json::from_slice(&store.read_metadata(&digest).map_err(|e| infra(&e))?).map_err(|e| infra(&e))?;
    let bytes = store.read_metadata(&m.config.digest).map_err(|e| infra(&e))?;
    serde_json::from_slice(&bytes).map_err(|e| infra(&e))
}

/// The uncompressed tar stream of `layer`, a blob in `store`.
pub fn layer_reader(store: &Store, layer: &Descriptor) -> Result<Box<dyn Read + Send>, BuildError> {
    let compression = media::layer_compression(&layer.media_type)
        .map_err(|e| BuildError::Plan(format!("layer {}: {e}", layer.digest)))?;
    let file = store
        .open_blob(&layer.digest)
        .map_err(|e| BuildError::Infra(format!("layer {}: {e}", layer.digest)))?;
    decompress(file, compression).map_err(io(format!("reading layer {}", layer.digest)))
}

/// `blob` decompressed as `compression` says.
pub fn decompress(blob: impl Read + Send + 'static, compression: Compression) -> std::io::Result<Box<dyn Read + Send>> {
    let blob = std::io::BufReader::new(blob);
    Ok(match compression {
        Compression::None => Box::new(blob),
        Compression::Gzip => Box::new(flate2::read::MultiGzDecoder::new(blob)),
        Compression::Zstd => Box::new(zstd::Decoder::with_buffer(blob)?),
    })
}

#[cfg(test)]
mod tests {
    use kiln_oci::Platform;
    use kiln_registry::DockerConfig;
    use kiln_store::Store;

    use super::*;
    use crate::testing::registry_with_image;

    #[test]
    fn a_base_resolves_fetches_its_layers_and_reads_them_back() {
        let (reg, _dir) = registry_with_image("1", &[("bin/busybox", b"elf")], &["PATH=/bin", "A=1"], "/srv");
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let r = format!("{}/lib/busybox:1", reg.host());
        let base = resolve_base(&store, &r, None, &Platform::host(), DockerConfig::anonymous()).unwrap();
        assert!(base.key_digest().starts_with("sha256:"));
        assert_eq!(base.env().get("A").map(String::as_str), Some("1"));
        assert_eq!(base.workdir().as_deref(), Some("/srv"));
        assert_eq!(base.layers().len(), 1);
        assert!(store.has_blob(&base.layers()[0].digest));
        let mut tar = tar::Archive::new(layer_reader(&store, &base.layers()[0]).unwrap());
        let names: Vec<String> = tar
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        assert!(names.contains(&"bin/busybox".to_string()), "{names:?}");
    }

    #[test]
    fn a_pinned_digest_is_used_and_a_wrong_one_is_a_plan_error() {
        let (reg, _dir) = registry_with_image("1", &[("x", b"x")], &[], "/");
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let r = format!("{}/lib/busybox:1", reg.host());
        let base = resolve_base(&store, &r, None, &Platform::host(), DockerConfig::anonymous()).unwrap();
        let pinned = resolve_base(
            &store,
            &r,
            Some(&base.key_digest()),
            &Platform::host(),
            DockerConfig::anonymous(),
        )
        .unwrap();
        assert_eq!(pinned.key_digest(), base.key_digest());
        let wrong = format!("sha256:{}", "0".repeat(64));
        let err = resolve_base(&store, &r, Some(&wrong), &Platform::host(), DockerConfig::anonymous()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
    }

    #[test]
    fn a_known_pinned_base_asks_no_registry_and_only_for_its_tenant() {
        let (reg, _dir) = registry_with_image("1", &[("x", b"x")], &["A=1"], "/");
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("kiln")).unwrap();
        let home = potter_cache::PotterHome::open(dir.path().join("potter")).unwrap();
        let known = |t: &str| KnownBases::of(&home, &potter_cache::Tenant::new(t).unwrap());
        let host = Platform::host();
        let r = format!("{}/lib/busybox:1", reg.host());
        let resolve = |r: &str, digest: Option<&str>, tenant: &str| {
            resolve_base_known(
                &store,
                r,
                digest,
                &host,
                DockerConfig::anonymous(),
                Some(&known(tenant)),
            )
        };
        let base = resolve(&r, None, "a").unwrap();
        let digest = base.key_digest();
        let elsewhere = format!("{}/lib/other:1", reg.host());
        drop(reg);
        // The registry is gone: only what it served this tenant, from this repository, resolves.
        let again = resolve(&r, Some(&digest), "a").unwrap();
        assert_eq!((again.key_digest(), again.env()), (digest.clone(), base.env()));
        let pinned = format!("{r}@{digest}");
        let (d, _) =
            resolve_config_known(&store, &pinned, &host, DockerConfig::anonymous(), Some(&known("a"))).unwrap();
        assert_eq!(d, digest);
        assert_eq!(
            resolve(&r, None, "a").unwrap_err().exit_code(),
            4,
            "a tag is resolved again"
        );
        assert_eq!(
            resolve(&r, Some(&digest), "b").unwrap_err().exit_code(),
            4,
            "another tenant"
        );
        assert_eq!(
            resolve(&elsewhere, Some(&digest), "a").unwrap_err().exit_code(),
            4,
            "another repository"
        );
        std::fs::remove_file(store.blob_path(&base.layers()[0].digest)).unwrap();
        assert_eq!(
            resolve(&r, Some(&digest), "a").unwrap_err().exit_code(),
            4,
            "a layer is gone"
        );
    }

    #[test]
    fn a_config_resolves_without_fetching_layers() {
        let (reg, _dir) = registry_with_image("1", &[("bin/busybox", b"elf")], &["PATH=/bin", "A=1"], "/srv");
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let r = format!("{}/lib/busybox:1", reg.host());
        let (digest, config) = resolve_config(&store, &r, &Platform::host(), DockerConfig::anonymous()).unwrap();
        assert_eq!(env_of(&config).get("A").map(String::as_str), Some("1"));
        let raw = stored_config(&store, &digest).unwrap();
        assert_eq!(raw["config"]["WorkingDir"], "/srv");
        let m: ImageManifest =
            serde_json::from_slice(&store.read_metadata(&Digest::parse(&digest).unwrap()).unwrap()).unwrap();
        assert!(
            m.layers.iter().all(|l| !store.has_blob(&l.digest)),
            "no layer is fetched"
        );
        // The same digest a build resolves.
        let base = resolve_base(&store, &r, None, &Platform::host(), DockerConfig::anonymous()).unwrap();
        assert_eq!(base.key_digest(), digest);
        let other = Platform::parse("linux/s390x").unwrap();
        let err = resolve_config(&store, &r, &other, DockerConfig::anonymous()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let err = resolve_config(&store, "UPPER/Case::x", &Platform::host(), DockerConfig::anonymous()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
    }

    #[test]
    fn a_scratch_config_asks_no_registry() {
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let (digest, config) = resolve_config(&store, SCRATCH, &Platform::host(), DockerConfig::anonymous()).unwrap();
        assert!(config.config.is_none());
        assert!(stored_config(&store, &digest).is_ok());
    }

    #[test]
    fn scratch_is_empty_and_asks_no_registry() {
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let arm = Platform::parse("linux/arm64").unwrap();
        let base = resolve_base(&store, SCRATCH, None, &arm, DockerConfig::anonymous()).unwrap();
        assert!(base.layers().is_empty() && base.diff_ids().is_empty());
        assert!(base.env().is_empty());
        assert_eq!((base.workdir(), base.user()), (None, None));
        assert_eq!(base.resolved.config.architecture, "arm64");
        // Stored, so it reads back as a local image; the same for every build on the platform.
        let local = BaseImage::local(&store, &base.resolved.manifest_digest, SCRATCH).unwrap();
        assert_eq!(local.key_digest(), base.key_digest());
        let again = resolve_base(&store, SCRATCH, None, &arm, DockerConfig::anonymous()).unwrap();
        assert_eq!(again.key_digest(), base.key_digest());
        let pinned = format!("sha256:{}", "0".repeat(64));
        let err = resolve_base(&store, SCRATCH, Some(&pinned), &arm, DockerConfig::anonymous()).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
    }

    #[test]
    fn a_missing_platform_and_a_bad_reference_are_plan_errors() {
        let (reg, _dir) = registry_with_image("1", &[("x", b"x")], &[], "/");
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let r = format!("{}/lib/busybox:1", reg.host());
        let other = Platform::parse("linux/s390x").unwrap();
        assert_eq!(
            resolve_base(&store, &r, None, &other, DockerConfig::anonymous())
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            resolve_base(
                &store,
                "UPPER/Case::x",
                None,
                &Platform::host(),
                DockerConfig::anonymous()
            )
            .unwrap_err()
            .exit_code(),
            2
        );
    }
}

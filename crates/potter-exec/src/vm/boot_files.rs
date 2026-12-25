//! What a build VM boots: the kernel and kiln-init named by the user, or the ones kiln pins
//! (decision D11), fetched once by digest into the kiln store, where `kiln gc` keeps them.

use std::path::{Path, PathBuf};

use kiln_image::artifacts::{self, ArtifactKind, Fetcher, Pin};
use kiln_store::Store;

use crate::error::BuildError;

/// One boot file: a path the user gave, or a pinned artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootFile {
    Path(PathBuf),
    Pinned(Pin),
}

impl BootFile {
    /// `given`, or the kernel kiln pins for this machine.
    pub fn kernel(given: Option<PathBuf>) -> Result<Self, BuildError> {
        let arch = kiln_oci::Platform::host().architecture;
        let pin = artifacts::kernel_pin(artifacts::KERNEL_PROFILE, artifacts::KERNEL_VERSION, &arch);
        Self::given_or(given, pin, "kernel", "--kernel <path> or set POTTER_KERNEL", &arch)
    }

    /// `given`, or the kiln-init kiln pins for this machine. It speaks the build protocol of the
    /// kiln potter is built with: both come from the same kiln revision.
    pub fn init(given: Option<PathBuf>) -> Result<Self, BuildError> {
        let arch = kiln_oci::Platform::host().architecture;
        let pin = artifacts::init_pin(&arch);
        Self::given_or(
            given,
            pin,
            "kiln-init",
            "--kiln-init <path> or set POTTER_KILN_INIT",
            &arch,
        )
    }

    fn given_or(
        given: Option<PathBuf>,
        pin: Option<&Pin>,
        what: &str,
        flag: &str,
        arch: &str,
    ) -> Result<Self, BuildError> {
        match (given, pin) {
            (Some(path), _) => Ok(Self::Path(path)),
            (None, Some(pin)) => Ok(Self::Pinned(pin.clone())),
            (None, None) => Err(BuildError::Infra(format!(
                "no {what} is pinned for {arch}: pass {flag}, or pass --executor ns"
            ))),
        }
    }

    /// Refuses a given path that is not a file. Fetches nothing.
    pub fn check(&self, what: &str) -> Result<(), BuildError> {
        match self {
            Self::Path(path) => is_file(what, path),
            Self::Pinned(_) => Ok(()),
        }
    }

    /// The file to boot. A pinned one is fetched unless the store has it, after `note` is told
    /// what is about to be downloaded; its digest and size are verified by kiln.
    pub fn resolve(&self, store: &Store, fetcher: &dyn Fetcher, note: &dyn Fn(&str)) -> Result<PathBuf, BuildError> {
        let pin = match self {
            Self::Path(path) => return Ok(path.clone()),
            Self::Pinned(pin) => pin,
        };
        let infra = |e: kiln_image::ImageError| {
            let flag = match pin.kind {
                ArtifactKind::Kernel => "--kernel",
                ArtifactKind::Init => "--kiln-init",
            };
            BuildError::Infra(format!("{e} (pass {flag} <path> to boot a local one)"))
        };
        if !store.has_blob(&pin.digest().map_err(infra)?) {
            let mib = pin.size as f64 / f64::from(1 << 20);
            let what = match pin.kind {
                ArtifactKind::Kernel => "vmkit kernel",
                ArtifactKind::Init => "kiln-init",
            };
            note(&format!(
                "fetching the pinned {what} {} for {} ({mib:.1} MiB)",
                pin.version, pin.arch
            ));
        }
        let digest = artifacts::ensure(store, pin, fetcher).map_err(infra)?;
        Ok(store.blob_path(&digest))
    }
}

pub(crate) fn is_file(what: &str, path: &Path) -> Result<(), BuildError> {
    match path.is_file() {
        true => Ok(()),
        false => Err(BuildError::Infra(format!("{what} {} is not a file", path.display()))),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use kiln_image::artifacts::RegistryFetcher;
    use kiln_registry::DockerConfig;
    use kiln_registry::testregistry::{Config, TestRegistry};
    use kiln_store::Digest;

    use super::*;

    fn pin(reg: &TestRegistry, bytes: &[u8]) -> Pin {
        Pin {
            kind: ArtifactKind::Init,
            name: "kiln-init",
            version: "0.0.0-test",
            arch: "arm64",
            repository: format!("{}/kiln/kiln-init", reg.host()).leak(),
            digest: Digest::of(bytes).to_string().leak(),
            size: bytes.len() as u64,
        }
    }

    fn fetcher() -> RegistryFetcher {
        RegistryFetcher {
            config: DockerConfig::anonymous(),
        }
    }

    #[test]
    fn a_pinned_file_is_fetched_once_and_announced_once() {
        let reg = TestRegistry::start(Config::default());
        let bin = b"\x7fELF kiln-init".repeat(100);
        reg.put_blob(&bin);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let file = BootFile::Pinned(pin(&reg, &bin));
        let notes = RefCell::new(Vec::new());
        let note = |s: &str| notes.borrow_mut().push(s.to_string());
        for _ in 0..2 {
            let path = file.resolve(&store, &fetcher(), &note).unwrap();
            assert_eq!(std::fs::read(path).unwrap(), bin);
        }
        assert_eq!(reg.blob_requests("GET"), 1);
        assert_eq!(
            *notes.borrow(),
            ["fetching the pinned kiln-init 0.0.0-test for arm64 (0.0 MiB)"]
        );
    }

    #[test]
    fn a_pinned_file_the_registry_corrupts_is_refused_with_4_naming_the_flag() {
        let bin = b"the real kiln-init".to_vec();
        let reg = TestRegistry::start(Config {
            corrupt: Some(Digest::of(&bin)),
            ..Config::default()
        });
        reg.put_blob(&bin);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let e = BootFile::Pinned(pin(&reg, &bin))
            .resolve(&store, &fetcher(), &|_| {})
            .unwrap_err();
        assert_eq!(e.exit_code(), 4);
        assert!(e.to_string().contains("--kiln-init <path>"), "{e}");
        assert!(!store.has_blob(&Digest::of(&bin)));
    }

    #[test]
    fn a_given_path_wins_over_the_pin() {
        let given = PathBuf::from("/some/file");
        assert_eq!(
            BootFile::kernel(Some(given.clone())).unwrap(),
            BootFile::Path(given.clone())
        );
        assert_eq!(BootFile::init(Some(given.clone())).unwrap(), BootFile::Path(given));
    }

    /// Fails when a kiln bump brings a version whose kiln-init or kernel was never pinned.
    #[test]
    fn this_kiln_pins_both_files_for_both_architectures() {
        for arch in ["amd64", "arm64"] {
            assert!(artifacts::init_pin(arch).is_some(), "{arch}");
            assert!(
                artifacts::kernel_pin(artifacts::KERNEL_PROFILE, artifacts::KERNEL_VERSION, arch).is_some(),
                "{arch}"
            );
        }
    }

    #[test]
    fn an_architecture_without_a_pin_is_refused_naming_the_flag() {
        let e = BootFile::given_or(None, None, "kiln-init", "--kiln-init <path>", "riscv64").unwrap_err();
        assert_eq!(e.exit_code(), 4);
        assert!(e.to_string().contains("for riscv64: pass --kiln-init <path>"), "{e}");
    }
}

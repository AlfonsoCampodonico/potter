//! potter's build VM over kiln's build mode (`kiln_run::BuildVm`, Linux only). The mapping and
//! the error classes live in [`super::kiln_map`]; this file only wires them to kiln.

use std::sync::{Arc, Mutex};

use kiln_image::artifacts::RegistryFetcher;
use kiln_run::VmmKind;
use kiln_run::build as kb;
use kiln_store::Store;

use super::backend::{BuildBackend, BuildSpec, BuildVm, RunStep, StepOutcome, Stream, fixed_devices};
use super::boot_files::{BootFile, is_file};
use super::caches::CACHE_DISK_BYTES;
use super::kiln_map::{
    Mirror, VmConfig, boot_timeout, device_cap, kiln_spec, kiln_step, outcome, start_error, stream, vm_error,
    warm_build,
};
use super::{CPUS, MEMORY_MIB, OUTPUT_SIZE};
use crate::error::BuildError;

/// The cache disks a warm VM has room for.
const WARM_CACHES: usize = 3;
/// The most layer disks a warm VM has room for: Firecracker allows fewer on x86_64, and far more
/// on aarch64, where every one of them would cost boot time.
const WARM_LAYERS: usize = 24;

/// A VM that booted before its build was known, for the first VM the build needs. It holds
/// nothing of any build until then, and serves one build only.
pub struct WarmBuildVm {
    vm: Mutex<Option<kiln_run::WarmVm>>,
    layers: usize,
}

impl WarmBuildVm {
    /// Boots it with `cfg`. The builds' files must be on `store`'s filesystem.
    pub fn boot(store: &Store, cfg: &VmConfig) -> Result<Self, BuildError> {
        let layers = devices(cfg.vmm)?
            .saturating_sub(fixed_devices(true) + WARM_CACHES)
            .min(WARM_LAYERS);
        let warm = kb::WarmSpec {
            vmm: cfg.vmm,
            kernel: cfg.kernel.clone(),
            init: cfg.init.clone(),
            layer_slots: layers,
            cache_slots: WARM_CACHES,
            cache_disk_bytes: CACHE_DISK_BYTES,
            output_size: OUTPUT_SIZE,
            memory_mib: MEMORY_MIB,
            cpus: CPUS as u8,
            scratch_bytes: cfg.scratch_bytes,
            boot_timeout: cfg.boot_timeout.unwrap_or_else(|| boot_timeout(MEMORY_MIB)),
        };
        let vm = kiln_run::WarmVm::boot(store, &warm).map_err(start_error)?;
        Ok(Self {
            vm: Mutex::new(Some(vm)),
            layers,
        })
    }

    /// Whether the VM is there and no build has taken it.
    pub fn alive(&self) -> bool {
        let mut vm = self.vm.lock().unwrap_or_else(|e| e.into_inner());
        vm.as_mut().is_some_and(|vm| vm.alive())
    }

    /// The VM, if it is still there and can be what `spec` asks for.
    fn take(&self, spec: &BuildSpec) -> Option<kiln_run::WarmVm> {
        let fits = spec.layers.len() <= self.layers
            && spec.cache_disks.len() <= WARM_CACHES
            && (spec.memory_mib, spec.cpus, spec.output_size) == (MEMORY_MIB, CPUS, OUTPUT_SIZE);
        if !fits {
            return None;
        }
        let mut vm = self.vm.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        vm.alive().then_some(vm)
    }
}

/// Boots build VMs from `cfg`'s kernel, kiln-init and VMM over `store`.
pub struct KilnBackend {
    store: Store,
    cfg: VmConfig,
    devices: usize,
    warm: Option<Arc<WarmBuildVm>>,
}

impl KilnBackend {
    /// Checks the kernel and kiln-init are files and the VMM can be found, before any VM.
    pub fn new(store: &Store, cfg: VmConfig) -> Result<Self, BuildError> {
        for (what, path) in [("the kernel", &cfg.kernel), ("kiln-init", &cfg.init)] {
            is_file(what, path)?;
        }
        let devices = devices(cfg.vmm)?;
        Ok(Self {
            store: store.clone(),
            cfg,
            devices,
            warm: None,
        })
    }

    /// Takes `warm` for the first VM that it fits; the others boot as they are needed.
    pub fn with_warm(mut self, warm: Option<Arc<WarmBuildVm>>) -> Self {
        self.warm = warm;
        self
    }

    pub fn config(&self) -> &VmConfig {
        &self.cfg
    }

    /// Like [`KilnBackend::new`], with the pinned files fetched when they are needed: last, so
    /// that a wrong path or a missing VMM costs no download. `note` hears of each download.
    pub fn with_boot_files(
        store: &Store,
        vmm: VmmKind,
        kernel: &BootFile,
        init: &BootFile,
        note: &dyn Fn(&str),
    ) -> Result<Self, BuildError> {
        kernel.check("the kernel")?;
        init.check("kiln-init")?;
        let devices = devices(vmm)?;
        let fetcher = RegistryFetcher::from_env();
        let kernel = kernel.resolve(store, &fetcher, note)?;
        let init = init.resolve(store, &fetcher, note)?;
        Ok(Self {
            store: store.clone(),
            cfg: VmConfig::new(vmm, kernel, init),
            devices,
            warm: None,
        })
    }
}

/// The devices `vmm` offers a build VM, or why it can't be found.
fn devices(vmm: VmmKind) -> Result<usize, BuildError> {
    let found = kiln_run::backend(vmm)
        .discover()
        .map_err(|e| BuildError::Infra(format!("VM builds need {}: {e}", vmm.name())))?;
    Ok(device_cap(found.capabilities().available_devices()))
}

impl BuildBackend for KilnBackend {
    fn max_devices(&self) -> usize {
        self.devices
    }

    fn layer_room(&self, mounts: usize) -> Option<usize> {
        let warm = self.warm.as_ref().filter(|w| mounts <= WARM_CACHES && w.alive())?;
        Some(warm.layers)
    }

    fn start(&self, spec: BuildSpec) -> Result<Box<dyn BuildVm>, BuildError> {
        let kspec = kiln_spec(&spec, &self.cfg)?;
        let warm = self.warm.as_ref().and_then(|w| w.take(&spec));
        let given = warm.and_then(|vm| match vm.start(&warm_build(&kspec)) {
            Ok(vm) => Some(vm),
            Err(e) => {
                eprintln!("warning: the warm VM could not take the build, booting another: {e}");
                None
            }
        });
        let vm = match given {
            Some(vm) => vm,
            None => kiln_run::BuildVm::start(&self.store, kspec.clone()).map_err(start_error)?,
        };
        Ok(Box::new(KilnVm {
            vm,
            spec: kspec,
            mirror: Mirror::default(),
        }))
    }
}

struct KilnVm {
    vm: kiln_run::BuildVm,
    spec: kb::BuildSpec,
    mirror: Mirror,
}

impl BuildVm for KilnVm {
    fn run_step(&mut self, step: RunStep, sink: &mut dyn FnMut(Stream, &[u8])) -> Result<StepOutcome, BuildError> {
        let k = kiln_step(&step);
        self.mirror.check(&self.spec, &k)?;
        let o = self
            .vm
            .run_step(k.clone(), &mut |s, b| sink(stream(s), b))
            .map_err(vm_error)?;
        self.mirror.record(&k, &o);
        Ok(outcome(o))
    }

    fn finish(self: Box<Self>) -> Result<(), BuildError> {
        // `chain::end_session` says what failed: kiln's error is passed on as it is.
        self.vm.finish().map_err(|e| BuildError::Infra(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_kernel_or_kiln_init_is_refused_with_4_before_any_vmm_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").unwrap();
        let missing = dir.path().join("missing");
        for (kernel, init, says) in [(&missing, &file, "the kernel"), (&file, &missing, "kiln-init")] {
            let cfg = VmConfig::new(VmmKind::Firecracker, kernel.clone(), init.clone());
            let e = KilnBackend::new(&store, cfg).err().unwrap();
            assert_eq!(e.exit_code(), 4);
            assert!(e.to_string().contains(says), "{e}");
        }
    }
}

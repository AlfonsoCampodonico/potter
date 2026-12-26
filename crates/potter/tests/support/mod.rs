//! Fixtures for the tests that need Linux namespaces: skipped without `VMKIT_SANDBOX` (a built
//! `vmkit-sandbox` that may create user namespaces), `newuidmap` and a subordinate id range.
#![allow(dead_code)]

pub mod catalog;

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use kiln_oci::{Descriptor, media};
use kiln_store::Store;
use potter_cache::PotterHome;
use potter_exec::BuildError;
use potter_exec::sandboxed::SandboxCtx;

pub struct Ctx {
    pub dir: tempfile::TempDir,
    pub store: Store,
    pub home: PotterHome,
    pub sandbox: SandboxCtx,
    pub subuid_start: u32,
}

/// The caller's first subordinate uid.
fn subuid_start() -> u32 {
    let uid = std::fs::metadata("/proc/self").unwrap().uid();
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap();
    let name = passwd
        .lines()
        .find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.get(2) == Some(&uid.to_string().as_str())).then(|| f[0].to_string())
        })
        .unwrap();
    std::fs::read_to_string("/etc/subuid")
        .unwrap()
        .lines()
        .find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f[0] == name || f[0] == uid.to_string()).then(|| f[1].parse().unwrap())
        })
        .unwrap()
}

impl Drop for Ctx {
    /// Unpacked layers and step leftovers belong to subordinate ids: only the sandbox can
    /// remove them, and the temporary directory would otherwise keep them.
    fn drop(&mut self) {
        let _ = self.sandbox.remove(self.home.root());
    }
}

impl Ctx {
    pub fn new() -> Option<Self> {
        if std::env::var_os("VMKIT_SANDBOX").is_none() {
            assert!(
                std::env::var_os("POTTER_REQUIRE_SANDBOX_TESTS").is_none_or(|v| v != "1"),
                "POTTER_REQUIRE_SANDBOX_TESTS is set but VMKIT_SANDBOX is not"
            );
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("kiln")).unwrap();
        let home = PotterHome::open(dir.path().join("potter")).unwrap();
        let sandbox = SandboxCtx {
            potter: PathBuf::from(env!("CARGO_BIN_EXE_potter")),
            runs: home.runs(),
            allow: vec![],
        };
        Some(Self {
            dir,
            store,
            home,
            sandbox,
            subuid_start: subuid_start(),
        })
    }

    /// Stores `tar` as an uncompressed layer blob.
    pub fn layer(&self, tar: &[u8]) -> Descriptor {
        let digest = self.store.put_bytes(tar).unwrap();
        Descriptor::new(media::OCI_LAYER_TAR, digest, tar.len() as u64)
    }

    pub fn unpack(&self, tar: &[u8]) -> Result<PathBuf, BuildError> {
        potter_exec::unpack::ensure_unpacked(&self.sandbox, &self.store, &self.layer(tar), &self.home)
    }
}

/// A busybox root: the host's static busybox and its applets, `/etc/passwd` with root and `app`
/// (1000, home `/home/app`), and the usual directories.
pub fn busybox_root() -> Vec<u8> {
    busybox_root_with_motd(b"hello\n")
}

/// [`busybox_root`] with `motd` as `/etc/motd`: a patched build of the same root.
pub fn busybox_root_with_motd(motd: &[u8]) -> Vec<u8> {
    busybox_root_with(motd, &[])
}

/// The busybox root for VM builds: [`busybox_root`] plus the `unshare`, `wget` and `nslookup`
/// applets the VM tests run.
pub fn vm_busybox_root() -> Vec<u8> {
    busybox_root_with(b"hello\n", &["unshare", "wget", "nslookup"])
}

/// [`busybox_root_with_motd`] with `extra` applets besides the usual ones.
fn busybox_root_with(motd: &[u8], extra: &[&str]) -> Vec<u8> {
    use kiln_erofs::testtar::{Opts, TarBuilder};
    let dir = Opts::default().mode(0o755);
    let file = Opts::default().mode(0o644);
    let mut t = TarBuilder::new();
    for d in ["bin", "etc", "proc", "sys", "dev", "root", "home"] {
        t.dir(d, &dir);
    }
    t.dir("tmp", &Opts::default().mode(0o1777));
    t.dir("home/app", &Opts::default().mode(0o755).uid(1000).gid(1000));
    let busybox = std::fs::read("/usr/bin/busybox").expect("busybox-static at /usr/bin/busybox");
    t.file("bin/busybox", &busybox, &Opts::default().mode(0o755));
    for applet in [
        "sh", "mkdir", "echo", "rm", "id", "pwd", "test", "sleep", "cat", "ls", "touch", "chown", "wc", "env", "printf",
    ]
    .iter()
    .chain(extra)
    {
        t.symlink(&format!("bin/{applet}"), "busybox", &dir);
    }
    t.file(
        "etc/passwd",
        b"root:x:0:0::/root:/bin/sh\napp:x:1000:1000::/home/app:/bin/sh\n",
        &file,
    );
    t.file("etc/group", b"root:x:0:\napp:x:1000:\n", &file);
    t.file("etc/motd", motd, &file);
    t.finish()
}

/// The busybox root as an image on kiln's in-process registry; returns the reference.
pub fn serve_busybox() -> (kiln_registry::testregistry::TestRegistry, tempfile::TempDir, String) {
    serve_root(busybox_root())
}

/// [`vm_busybox_root`] on kiln's in-process registry, as [`serve_busybox`].
pub fn serve_vm_busybox() -> (kiln_registry::testregistry::TestRegistry, tempfile::TempDir, String) {
    serve_root(vm_busybox_root())
}

/// `root` as a one-layer image on kiln's in-process registry; returns the reference.
fn serve_root(root: Vec<u8>) -> (kiln_registry::testregistry::TestRegistry, tempfile::TempDir, String) {
    use kiln_oci::testlayout::{LayoutBuilder, TestLayer};
    let dir = tempfile::tempdir().unwrap();
    let mut layout = LayoutBuilder::new(dir.path());
    let config = kiln_oci::ContainerConfig {
        env: Some(vec!["PATH=/bin".into()]),
        ..Default::default()
    };
    let image = layout.image(&kiln_oci::Platform::host(), &[TestLayer::tar(root)], config);
    layout.add(image, Some("1"));
    let path = layout.finish();
    let reg = kiln_registry::testregistry::TestRegistry::serve_layout(&path, Default::default());
    let reference = format!("{}/lib/busybox:1", reg.host());
    (reg, dir, reference)
}

/// A step's progress: its chain, its name and its state.
pub type StepEvent = (String, String, potter_exec::chain::StepState);

/// A step's run: where its upper and run directory are.
pub struct Ran {
    pub outcome: potter_exec::ns::StepOutcome,
    pub upper: PathBuf,
    pub run: PathBuf,
    pub lines: Vec<String>,
}

impl Ctx {
    /// A target over `base` with `steps`, rooted at the repository.
    pub fn target(&self, base: &str, steps: Vec<potter_plan::Step>) -> potter_plan::Target {
        let base = potter_plan::Base::Oci {
            reference: base.into(),
            digest: None,
        };
        potter_plan::Target {
            name: "app".into(),
            root: ".".into(),
            platform: None,
            provider: "none".into(),
            stages: Default::default(),
            build: potter_plan::Chain {
                base: base.clone(),
                steps,
            },
            image: potter_plan::Image {
                base,
                runtime_steps: vec![],
                export: vec![],
                files: vec![],
                config: potter_plan::ImageConfig::new("/", "0:0"),
                processes: Default::default(),
                services: Default::default(),
                max_layers: None,
            },
        }
    }

    /// Runs `target`'s chain from `repo`.
    pub fn chain(
        &self,
        target: &potter_plan::Target,
        repo: &Path,
    ) -> Result<potter_exec::chain::ChainState, BuildError> {
        let tenant = potter_cache::Tenant::local();
        let index = self.home.index(&tenant).unwrap();
        let mut progress = |_: potter_exec::chain::Progress| {};
        let mut ctx = potter_exec::chain::BuildCtx {
            store: &self.store,
            home: &self.home,
            tenant: &tenant,
            index: &index,
            sandbox: &self.sandbox,
            platform: kiln_oci::Platform::host(),
            no_cache: false,
            auth: kiln_registry::DockerConfig::anonymous(),
            executor: potter_cache::ExecutorClass::Ns,
            backend: None,
            secrets: &Default::default(),
            tenant_key: [7u8; 32],
            cache_from: None,
            cache_to: None,
            deps: Default::default(),
            stages: Default::default(),
            catalog: None,
            sched: Default::default(),
            progress: &mut progress,
        };
        potter_exec::chain::run_chain(&mut ctx, target, repo)
    }

    /// Builds `target` into the kiln store.
    pub fn build(
        &self,
        target: &potter_plan::Target,
        repo: &Path,
        tags: &[String],
    ) -> Result<potter_exec::assemble::Built, BuildError> {
        let tenant = potter_cache::Tenant::local();
        let index = self.home.index(&tenant).unwrap();
        let mut progress = |_: potter_exec::chain::Progress| {};
        let mut ctx = potter_exec::chain::BuildCtx {
            store: &self.store,
            home: &self.home,
            tenant: &tenant,
            index: &index,
            sandbox: &self.sandbox,
            platform: kiln_oci::Platform::host(),
            no_cache: false,
            auth: kiln_registry::DockerConfig::anonymous(),
            executor: potter_cache::ExecutorClass::Ns,
            backend: None,
            secrets: &Default::default(),
            tenant_key: [7u8; 32],
            cache_from: None,
            cache_to: None,
            deps: Default::default(),
            stages: Default::default(),
            catalog: None,
            sched: Default::default(),
            progress: &mut progress,
        };
        potter_exec::assemble::build_target(&mut ctx, target, repo, tags)
    }

    /// Runs `target`'s chain with `secrets`, collecting the streamed log lines.
    pub fn chain_with_secrets(
        &self,
        target: &potter_plan::Target,
        repo: &Path,
        secrets: &[(&str, &[u8])],
    ) -> (Result<potter_exec::chain::ChainState, BuildError>, Vec<String>) {
        let tenant = potter_cache::Tenant::local();
        let index = self.home.index(&tenant).unwrap();
        let secrets: std::collections::BTreeMap<String, Vec<u8>> =
            secrets.iter().map(|(k, v)| (k.to_string(), v.to_vec())).collect();
        let mut lines = Vec::new();
        let mut progress = |p: potter_exec::chain::Progress| {
            if let potter_exec::chain::Progress::Log { line, .. } = p {
                lines.push(line);
            }
        };
        let mut ctx = potter_exec::chain::BuildCtx {
            store: &self.store,
            home: &self.home,
            tenant: &tenant,
            index: &index,
            sandbox: &self.sandbox,
            platform: kiln_oci::Platform::host(),
            no_cache: false,
            auth: kiln_registry::DockerConfig::anonymous(),
            executor: potter_cache::ExecutorClass::Ns,
            backend: None,
            secrets: &secrets,
            tenant_key: [7u8; 32],
            cache_from: None,
            cache_to: None,
            deps: Default::default(),
            stages: Default::default(),
            catalog: None,
            sched: Default::default(),
            progress: &mut progress,
        };
        let r = potter_exec::chain::run_chain(&mut ctx, target, repo);
        drop(ctx);
        (r, lines)
    }

    /// Runs `target`'s chain, collecting the step progress events.
    pub fn chain_events(
        &self,
        target: &potter_plan::Target,
        repo: &Path,
    ) -> (Result<potter_exec::chain::ChainState, BuildError>, Vec<StepEvent>) {
        let tenant = potter_cache::Tenant::local();
        let index = self.home.index(&tenant).unwrap();
        let mut events = Vec::new();
        let mut progress = |p: potter_exec::chain::Progress| {
            if let potter_exec::chain::Progress::Step { target, step, state } = p {
                events.push((target, step, state));
            }
        };
        let mut ctx = potter_exec::chain::BuildCtx {
            store: &self.store,
            home: &self.home,
            tenant: &tenant,
            index: &index,
            sandbox: &self.sandbox,
            platform: kiln_oci::Platform::host(),
            no_cache: false,
            auth: kiln_registry::DockerConfig::anonymous(),
            executor: potter_cache::ExecutorClass::Ns,
            backend: None,
            secrets: &Default::default(),
            tenant_key: [7u8; 32],
            cache_from: None,
            cache_to: None,
            deps: Default::default(),
            stages: Default::default(),
            catalog: None,
            sched: Default::default(),
            progress: &mut progress,
        };
        let r = potter_exec::chain::run_chain(&mut ctx, target, repo);
        drop(ctx);
        (r, events)
    }

    pub fn index_entries(&self) -> usize {
        std::fs::read_dir(self.home.root().join("cache/local/index")).map_or(0, |d| d.count())
    }

    /// The paths in a layer blob.
    pub fn layer_paths(&self, layer: &potter_exec::chain::LayerRef) -> Vec<String> {
        let blob = self.store.open_blob(&layer.descriptor.digest).unwrap();
        tar::Archive::new(blob)
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect()
    }

    /// The unpacked busybox root.
    pub fn busybox_lower(&self) -> PathBuf {
        self.unpack(&busybox_root()).unwrap()
    }

    /// `script` in `workdir` as `uid:gid` over `lower`, with `HOME` from the fixture's passwd.
    pub fn run(&self, lower: &Path, script: &str, workdir: &str, ids: (u32, u32), timeout: std::time::Duration) -> Ran {
        let runs = tempfile::Builder::new()
            .prefix("step-")
            .tempdir_in(self.home.runs())
            .unwrap()
            .keep();
        for d in ["upper", "work", "run"] {
            std::fs::create_dir_all(runs.join(d)).unwrap();
        }
        let home = if ids.0 == 1000 { "/home/app" } else { "/root" };
        let mut lines = Vec::new();
        let mut log = |l: &str| lines.push(l.to_string());
        let outcome = potter_exec::ns::run_step(potter_exec::ns::StepRun {
            lowers: vec![lower.to_path_buf()],
            upper: runs.join("upper"),
            work: runs.join("work"),
            args: potter_exec::ns::wrap(&potter_plan::Command::shell(script), workdir),
            env: [
                ("PATH".to_string(), "/bin".to_string()),
                ("HOME".to_string(), home.to_string()),
            ]
            .into(),
            user: vmkit::sandbox::User {
                uid: ids.0,
                gid: ids.1,
                groups: vec![],
            },
            network: false,
            allow: vec![],
            cache_mounts: vec![],
            secrets: vec![],
            binds: vec![],
            timeout,
            cancel: &std::sync::atomic::AtomicBool::new(false),
            run_dir: runs.join("run"),
            keep_whole: vec![],
            log: &mut log,
        })
        .unwrap();
        Ran {
            outcome,
            upper: runs.join("upper"),
            run: runs.join("run"),
            lines,
        }
    }

    /// Seals a step's upper and lists the diff's (path, type).
    pub fn seal(&self, ran: &Ran) -> Result<Vec<(String, char)>, BuildError> {
        let (digest, _) = potter_exec::seal::seal_in_sandbox(&self.sandbox, &ran.upper, &ran.run, &self.store, &[])?;
        let blob = self.store.open_blob(&digest).unwrap();
        let mut a = tar::Archive::new(blob);
        Ok(a.entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let kind = match e.header().entry_type() {
                    tar::EntryType::Directory => 'd',
                    tar::EntryType::Symlink => 'l',
                    tar::EntryType::Link => 'h',
                    tar::EntryType::Regular => 'f',
                    _ => '?',
                };
                (e.path().unwrap().display().to_string(), kind)
            })
            .collect())
    }
}

pub fn xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; 256];
    let n = rustix::fs::lgetxattr(path, name, &mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

/// What a VM build needs besides the sandbox helper: vmkit's kernel and a static kiln-init.
pub struct VmEnv {
    pub kernel: PathBuf,
    pub init: PathBuf,
}

/// `POTTER_TEST_KERNEL` and `POTTER_TEST_KILN_INIT`; `None` (the VM tests skip) when either is
/// unset, unless `POTTER_REQUIRE_VM_TESTS=1`.
pub fn vm_env() -> Option<&'static VmEnv> {
    static ENV: std::sync::OnceLock<Option<VmEnv>> = std::sync::OnceLock::new();
    ENV.get_or_init(|| {
        let kernel = std::env::var_os("POTTER_TEST_KERNEL");
        let init = std::env::var_os("POTTER_TEST_KILN_INIT");
        match (kernel, init) {
            (Some(kernel), Some(init)) => Some(VmEnv {
                kernel: kernel.into(),
                init: init.into(),
            }),
            _ => {
                assert!(
                    std::env::var_os("POTTER_REQUIRE_VM_TESTS").is_none_or(|v| v != "1"),
                    "POTTER_REQUIRE_VM_TESTS is set but POTTER_TEST_KERNEL/POTTER_TEST_KILN_INIT are not"
                );
                None
            }
        }
    })
    .as_ref()
}

/// A backend that counts the VMs it boots.
pub struct Counting<'a> {
    pub inner: &'a dyn potter_exec::vm::backend::BuildBackend,
    pub boots: std::sync::atomic::AtomicUsize,
}

impl<'a> Counting<'a> {
    pub fn new(inner: &'a dyn potter_exec::vm::backend::BuildBackend) -> Self {
        Self {
            inner,
            boots: Default::default(),
        }
    }
}

impl potter_exec::vm::backend::BuildBackend for Counting<'_> {
    fn max_devices(&self) -> usize {
        self.inner.max_devices()
    }

    fn start(
        &self,
        spec: potter_exec::vm::backend::BuildSpec,
    ) -> Result<Box<dyn potter_exec::vm::backend::BuildVm>, BuildError> {
        self.boots.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.start(spec)
    }
}

impl Ctx {
    /// Runs `target`'s chain in build VMs from `backend`, collecting log and warning lines.
    pub fn vm_chain(
        &self,
        target: &potter_plan::Target,
        repo: &Path,
        backend: &dyn potter_exec::vm::backend::BuildBackend,
    ) -> (Result<potter_exec::chain::ChainState, BuildError>, Vec<String>) {
        self.vm_chain_with(target, repo, backend, false, &[])
    }

    /// [`Ctx::vm_chain`] with `--no-cache` and build secrets.
    pub fn vm_chain_with(
        &self,
        target: &potter_plan::Target,
        repo: &Path,
        backend: &dyn potter_exec::vm::backend::BuildBackend,
        no_cache: bool,
        secrets: &[(&str, &[u8])],
    ) -> (Result<potter_exec::chain::ChainState, BuildError>, Vec<String>) {
        let tenant = potter_cache::Tenant::local();
        let index = self.home.index(&tenant).unwrap();
        let secrets: std::collections::BTreeMap<String, Vec<u8>> =
            secrets.iter().map(|(k, v)| (k.to_string(), v.to_vec())).collect();
        let mut lines = Vec::new();
        let mut progress = |p: potter_exec::chain::Progress| match p {
            potter_exec::chain::Progress::Log { line, .. } => lines.push(line),
            potter_exec::chain::Progress::Warning(w) => lines.push(format!("warning: {w}")),
            potter_exec::chain::Progress::Step { .. } => {}
        };
        let mut ctx = potter_exec::chain::BuildCtx {
            store: &self.store,
            home: &self.home,
            tenant: &tenant,
            index: &index,
            sandbox: &self.sandbox,
            platform: kiln_oci::Platform::host(),
            no_cache,
            auth: kiln_registry::DockerConfig::anonymous(),
            executor: potter_cache::ExecutorClass::Vm,
            backend: Some(backend),
            secrets: &secrets,
            tenant_key: [7u8; 32],
            cache_from: None,
            cache_to: None,
            deps: Default::default(),
            stages: Default::default(),
            catalog: None,
            sched: Default::default(),
            progress: &mut progress,
        };
        let r = potter_exec::chain::run_chain(&mut ctx, target, repo);
        drop(ctx);
        (r, lines)
    }
}

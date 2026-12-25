//! VM builds end to end (spec §9.3): kiln build-mode microVMs on KVM. Skipped without
//! `POTTER_TEST_KERNEL` and `POTTER_TEST_KILN_INIT` (and the sandbox helper); `scripts/vm-tests.sh`
//! builds kiln-init from the pinned kiln and runs them. `POTTER_TEST_VMM` picks the VMM
//! (default: Firecracker), `POTTER_TEST_VM_MEMORY_MIB` the memory of the chain tests' VMs, and
//! `POTTER_TEST_NETWORK=1` adds the egress test and the one that fetches the pinned files.
#![cfg(target_os = "linux")]

mod support;

use std::ffi::OsStr;
use std::path::Path;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use potter_exec::BuildError;
use potter_exec::vm::backend::{BuildBackend, BuildSpec, BuildVm};
use potter_exec::vm::kiln_backend::{KilnBackend, WarmBuildVm};
use potter_exec::vm::kiln_map::VmConfig;
use support::{Counting, Ctx, VmEnv};

fn vmm() -> kiln_run::VmmKind {
    std::env::var("POTTER_TEST_VMM")
        .ok()
        .map_or(kiln_run::VmmKind::Firecracker, |v| v.parse().unwrap())
}

/// The sandbox, the kernel and kiln-init, or `None` (the test skips).
fn setup() -> Option<(Ctx, &'static VmEnv)> {
    let env = support::vm_env()?;
    Some((Ctx::new()?, env))
}

/// A `KilnBackend` whose VMs get `POTTER_TEST_VM_MEMORY_MIB` instead of potter's 4096 MiB when
/// it is set: under nested virtualization (the Lima VM on Apple silicon) a guest's boot time grows
/// with its memory (the boot timeout, `kiln_map::boot_timeout`, scales with it).
struct TestBackend {
    inner: KilnBackend,
    memory_mib: Option<u32>,
}

impl BuildBackend for TestBackend {
    fn max_devices(&self) -> usize {
        self.inner.max_devices()
    }

    fn start(&self, mut spec: BuildSpec) -> Result<Box<dyn BuildVm>, BuildError> {
        if let Some(m) = self.memory_mib {
            spec.memory_mib = m;
        }
        self.inner.start(spec)
    }
}

fn backend(ctx: &Ctx, env: &VmEnv) -> TestBackend {
    let cfg = VmConfig::new(vmm(), env.kernel.clone(), env.init.clone());
    TestBackend {
        inner: KilnBackend::new(&ctx.store, cfg).unwrap(),
        memory_mib: std::env::var("POTTER_TEST_VM_MEMORY_MIB")
            .ok()
            .map(|v| v.parse().unwrap()),
    }
}

fn run(name: &str, script: &str) -> potter_plan::Step {
    potter_plan::Step::Run {
        name: name.into(),
        command: potter_plan::Command::shell(script),
        env: Default::default(),
        workdir: "/".into(),
        user: "0:0".into(),
        network: false,
        cache_mounts: vec![],
        secrets: vec![],
        binds: vec![],
        timeout_secs: None,
    }
}

fn with_network(mut step: potter_plan::Step, on: bool) -> potter_plan::Step {
    if let potter_plan::Step::Run { network, .. } = &mut step {
        *network = on;
    }
    step
}

fn repo() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// `potter build --executor vm` on `repo` with the test kernel and kiln-init.
fn build(ctx: &Ctx, env: &VmEnv, repo: &Path) -> (i32, String, String) {
    let files = [
        "--kernel".as_ref(),
        env.kernel.as_os_str(),
        "--kiln-init".as_ref(),
        env.init.as_os_str(),
    ];
    build_with(ctx, repo, &files)
}

/// `potter build --executor vm` on `repo`, with `extra` flags.
fn build_with(ctx: &Ctx, repo: &Path, extra: &[&OsStr]) -> (i32, String, String) {
    let out = Command::cargo_bin("potter")
        .unwrap()
        .args(["build", "--executor", "vm", "--vmm", vmm().name()])
        .args(extra)
        .arg(repo)
        .env("KILN_HOME", ctx.store.root())
        .env("POTTER_HOME", ctx.home.root())
        .env_remove("POTTER_KERNEL")
        .env_remove("POTTER_KILN_INIT")
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The index entries' JSON texts.
fn index_entries(ctx: &Ctx) -> Vec<String> {
    std::fs::read_dir(ctx.home.root().join("cache/local/index"))
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect()
}

/// A step layer's entries: (path, mtime).
fn layer_entries(ctx: &Ctx, layer: &potter_exec::chain::LayerRef) -> Vec<(String, u64)> {
    let blob = ctx.store.open_blob(&layer.descriptor.digest).unwrap();
    tar::Archive::new(blob)
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.path().unwrap().display().to_string(), e.header().mtime().unwrap())
        })
        .collect()
}

/// Goes through the CLI, so its VMs boot with potter's real 4096 MiB (`POTTER_TEST_VM_MEMORY_MIB`
/// doesn't reach them): under nested virtualization that boot takes 50 to 125 s, inside the
/// 180 s `kiln_map::boot_timeout(4096)`.
#[test]
fn potter_build_in_a_vm_makes_an_image_and_then_hits_its_vm_entries() {
    let Some((ctx, env)) = setup() else { return };
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    std::fs::write(
        repo.path().join("potter.toml"),
        format!(
            r#"[target.app]
provider = "none"

[target.app.base]
oci = "{base}"

[target.app.steps.one]
run = "mkdir -p /app && echo one > /app/one"
network = false

[target.app.steps.two]
run = "cat /app/one > /app/two"
network = false

[target.app.process.web]
cmd = ["/bin/cat", "/app/two"]
"#
        ),
    )
    .unwrap();
    let (code, stdout, stderr) = build(&ctx, env, repo.path());
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("potter/app:latest sha256:"), "{stdout}");
    assert!(stdout.contains("(executed 2, cached 0)"), "{stdout}");
    assert!(stderr.contains("[app] one: running"), "{stderr}");
    assert!(stderr.contains("[app] two: running"), "{stderr}");
    let digest = kiln_image::resolve_name(&ctx.store, "potter/app:latest").unwrap();
    let loaded = kiln_image::load(&ctx.store, &digest).unwrap();
    assert_eq!(loaded.entries[0].1.config.process.entrypoint, ["/bin/cat", "/app/two"]);
    // Every entry the build wrote is vm-class (P3): an ns build never reads it.
    let entries = index_entries(&ctx);
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries.iter().all(|e| e.contains(r#""class":"vm""#)), "{entries:?}");

    let (code, stdout, stderr) = build(&ctx, env, repo.path());
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("(executed 0, cached 2)"), "{stdout}");
    assert!(stderr.contains("[app] one: cached"), "{stderr}");
    assert!(stderr.contains("[app] two: cached"), "{stderr}");
}

#[test]
fn two_vm_builds_seal_identical_layers() {
    let Some((ctx, env)) = setup() else { return };
    let backend = backend(&ctx, env);
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let target = ctx.target(
        &base,
        vec![
            run(
                "tree",
                "mkdir -p /app/d/e && echo a > /app/d/f && touch /app/t && ln -s f /app/d/l",
            ),
            run("more", "echo b >> /app/d/f && rm /app/t && mkdir /root/x"),
        ],
    );
    let (first, lines) = ctx.vm_chain_with(&target, repo.path(), &backend, true, &[]);
    let first = first.unwrap_or_else(|e| panic!("{e}: {lines:?}"));
    let (second, lines) = ctx.vm_chain_with(&target, repo.path(), &backend, true, &[]);
    let second = second.unwrap_or_else(|e| panic!("{e}: {lines:?}"));
    assert_eq!((first.executed, second.executed), (2, 2));
    let digests = |s: &potter_exec::chain::ChainState| -> Vec<String> {
        s.layers.iter().map(|l| l.descriptor.digest.to_string()).collect()
    };
    assert_eq!(digests(&first), digests(&second));
    // Without SOURCE_DATE_EPOCH the clamp is 0 (D6): no entry carries the guest's clock.
    let epoch = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .map_or(0, |v| v.parse::<u64>().unwrap());
    let step_layers = &first.layers[first.layers.len() - 2..];
    for layer in step_layers {
        let entries = layer_entries(&ctx, layer);
        assert!(!entries.is_empty());
        for (path, mtime) in &entries {
            if std::env::var_os("SOURCE_DATE_EPOCH").is_none() {
                assert_eq!(*mtime, 0, "{path}");
            } else {
                assert!(*mtime <= epoch, "{path}: {mtime}");
            }
        }
    }
}

#[test]
fn a_cache_mount_persists_between_vm_builds() {
    let Some((ctx, env)) = setup() else { return };
    let backend = backend(&ctx, env);
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let mut step = run(
        "count",
        "n=$(cat /root/.c/n 2>/dev/null || echo 0); echo $((n+1)) > /root/.c/n; echo count=$((n+1))",
    );
    if let potter_plan::Step::Run { cache_mounts, .. } = &mut step {
        // Spelled as Dockerfiles write it: cleaned before it reaches kiln (D10).
        cache_mounts.push(potter_plan::CacheMount {
            id: "c".into(),
            target: "/root//.c/".into(),
            sharing: Default::default(),
        });
    }
    let target = ctx.target(&base, vec![step]);
    for want in ["count=1", "count=2"] {
        let (state, lines) = ctx.vm_chain_with(&target, repo.path(), &backend, true, &[]);
        let state = state.unwrap_or_else(|e| panic!("{e}: {lines:?}"));
        assert!(lines.iter().any(|l| l == want), "{want}: {lines:?}");
        let paths: Vec<String> = layer_entries(&ctx, state.layers.last().unwrap())
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert!(
            !paths.iter().any(|p| p.trim_end_matches('/') == "root/.c/n"),
            "{paths:?}"
        );
    }
}

/// The egress test reaches example.com (or `POTTER_TEST_EGRESS_HOST`): it is opt-in, as build.rs's
/// network tests are, and passes without running anything unless POTTER_TEST_NETWORK=1.
fn network() -> bool {
    std::env::var_os("POTTER_TEST_NETWORK").is_some_and(|v| v == "1")
}

/// Opt-in: skipped silently (it returns before booting anything) without POTTER_TEST_NETWORK=1.
#[test]
fn egress_opens_only_for_steps_that_ask_in_one_vm() {
    if !network() {
        return;
    }
    let Some((ctx, env)) = setup() else { return };
    // A host that serves plain HTTP; POTTER_TEST_EGRESS_HOST overrides it where example.com
    // doesn't resolve.
    let host = std::env::var("POTTER_TEST_EGRESS_HOST").unwrap_or_else(|_| "example.com".into());
    let inner = backend(&ctx, env);
    let backend = Counting::new(&inner);
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let target = ctx.target(
        &base,
        vec![
            with_network(run("a", &format!("! nslookup {host}")), false),
            // Bounded (busybox waits 900 s by default), and not quiet: a failure says whether the
            // name resolved and to what, or the reply never came.
            with_network(run("b", &format!("wget -T 30 -O /dev/null http://{host}")), true),
            with_network(run("c", &format!("! wget -q -T 5 -O /dev/null http://{host}")), false),
        ],
    );
    let (state, lines) = ctx.vm_chain(&target, repo.path(), &backend);
    let state = state.unwrap_or_else(|e| panic!("{e}: {lines:?}"));
    assert_eq!(state.executed, 3);
    assert_eq!(
        backend.boots.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "one VM for the whole chain (D1)"
    );
}

/// The published kernel and kiln-init, as users get them: no `--kernel`, no `--kiln-init`. Opt-in
/// like the egress test, for it downloads both from ghcr.io.
#[test]
fn a_build_without_boot_flags_fetches_the_pinned_files_once() {
    if !network() {
        return;
    }
    let Some((ctx, _)) = setup() else { return };
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let write = |text: &str| {
        std::fs::write(
            repo.path().join("potter.toml"),
            format!(
                r#"[target.app]
provider = "none"

[target.app.base]
oci = "{base}"

[target.app.steps.one]
run = "mkdir -p /app && echo {text} > /app/one"
network = false

[target.app.process.web]
cmd = ["/bin/cat", "/app/one"]
"#
            ),
        )
        .unwrap();
    };
    write("one");
    let (code, stdout, stderr) = build_with(&ctx, repo.path(), &[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("(executed 1, cached 0)"), "{stdout}");
    assert!(stderr.contains("fetching the pinned vmkit kernel"), "{stderr}");
    assert!(stderr.contains("fetching the pinned kiln-init"), "{stderr}");
    // Another step to run, so another VM: this one boots from the store.
    write("two");
    let (code, stdout, stderr) = build_with(&ctx, repo.path(), &[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("(executed 1, cached 0)"), "{stdout}");
    assert!(!stderr.contains("fetching the pinned"), "{stderr}");
}

#[test]
fn a_failing_step_and_a_setup_failure_report_their_tails() {
    let Some((ctx, env)) = setup() else { return };
    let backend = backend(&ctx, env);
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let target = ctx.target(&base, vec![run("bad", "echo out; echo err >&2; exit 3")]);
    let (state, lines) = ctx.vm_chain(&target, repo.path(), &backend);
    let err = state.unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}: {lines:?}");
    match &err {
        BuildError::StepFailed { status, tail, .. } => {
            assert_eq!(status, "exit status: 3", "{err}");
            assert!(tail.iter().any(|l| l == "out"), "{tail:?}");
            assert!(tail.iter().any(|l| l == "err"), "{tail:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(ctx.index_entries(), 0);

    // A secret under a regular file: kiln-init can't mount it and ends the step with 125 (D15).
    let mut step = run("setup", "echo must-not-run");
    if let potter_plan::Step::Run { secrets, .. } = &mut step {
        secrets.push(potter_plan::SecretRef {
            id: "tok".into(),
            target: "/etc/passwd/x".into(),
        });
    }
    let target = ctx.target(&base, vec![step]);
    let (state, lines) = ctx.vm_chain_with(&target, repo.path(), &backend, false, &[("tok", b"x")]);
    let err = state.unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}: {lines:?}");
    assert!(
        err.to_string()
            .contains("exit status: 125 (kiln-init could not set the step up)"),
        "{err}"
    );
    assert!(!lines.iter().any(|l| l == "must-not-run"), "{lines:?}");
}

#[test]
fn a_timed_out_step_fails_within_its_bound() {
    let Some((ctx, env)) = setup() else { return };
    let backend = backend(&ctx, env);
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let mut step = run("slow", "sleep 600");
    if let potter_plan::Step::Run { timeout_secs, .. } = &mut step {
        *timeout_secs = Some(2);
    }
    let target = ctx.target(&base, vec![step]);
    let started = Instant::now();
    let (state, lines) = ctx.vm_chain(&target, repo.path(), &backend);
    let elapsed = started.elapsed();
    let err = state.unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}: {lines:?}");
    assert!(err.to_string().contains("timed out after 2s"), "{err}");
    // The timeout, kiln's STEP_GRACE and KILL_WAIT, and the boot.
    let memory = backend.memory_mib.unwrap_or(potter_exec::vm::MEMORY_MIB);
    let bound = Duration::from_secs(2 + 10 + 5) + potter_exec::vm::kiln_map::boot_timeout(memory);
    assert!(elapsed < bound, "{elapsed:?}");
}

#[test]
fn secrets_reach_the_step_and_never_the_layer() {
    let Some((ctx, env)) = setup() else { return };
    let backend = backend(&ctx, env);
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let mut step = run(
        "use",
        r#"mkdir -p /app && test "$(cat /run/secrets/tok)" = kiln-secret-p4b && echo ok > /app/ok"#,
    );
    if let potter_plan::Step::Run { secrets, .. } = &mut step {
        secrets.push(potter_plan::SecretRef {
            id: "tok".into(),
            target: "/run/secrets/tok".into(),
        });
    }
    let target = ctx.target(&base, vec![step]);
    let secret: &[u8] = b"kiln-secret-p4b";
    let (state, lines) = ctx.vm_chain_with(&target, repo.path(), &backend, false, &[("tok", secret)]);
    let state = state.unwrap_or_else(|e| panic!("{e}: {lines:?}"));
    let layer = state.layers.last().unwrap();
    let paths: Vec<String> = layer_entries(&ctx, layer).into_iter().map(|(p, _)| p).collect();
    assert!(paths.iter().any(|p| p == "app/ok"), "{paths:?}");
    // No stored step layer holds the secret's bytes.
    for layer in &state.layers[1..] {
        let blob = std::fs::read(ctx.store.blob_path(&layer.descriptor.digest)).unwrap();
        assert!(!blob.windows(secret.len()).any(|w| w == secret));
    }
}

#[test]
fn user_namespaces_are_refused_in_a_step() {
    let Some((ctx, env)) = setup() else { return };
    let backend = backend(&ctx, env);
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let target = ctx.target(&base, vec![run("userns", "unshare -U true")]);
    let (state, lines) = ctx.vm_chain(&target, repo.path(), &backend);
    let err = state.unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}: {lines:?}");
    match &err {
        // busybox's own error, not a missing applet (127).
        BuildError::StepFailed { status, tail, .. } => {
            assert!(!tail.is_empty(), "{err}");
            assert_ne!(status, "exit status: 127", "{tail:?}");
        }
        other => panic!("{other:?}"),
    }
}

/// A warm VM is given a build with everything one can bring, and the next build boots its own.
#[test]
fn a_warm_vm_builds_what_a_cold_one_does() {
    let Some((ctx, env)) = setup() else { return };
    if vmm() != kiln_run::VmmKind::Firecracker {
        return;
    }
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    let mut step = run(
        "use",
        r#"mkdir /app && test "$(cat /run/secrets/tok)" = kiln-secret-warm
        n=$(cat /root/.c/n 2>/dev/null || echo 0); echo $((n+1)) > /root/.c/n; echo count=$((n+1))"#,
    );
    if let potter_plan::Step::Run {
        cache_mounts, secrets, ..
    } = &mut step
    {
        cache_mounts.push(potter_plan::CacheMount {
            id: "c".into(),
            target: "/root/.c".into(),
            sharing: Default::default(),
        });
        secrets.push(potter_plan::SecretRef {
            id: "tok".into(),
            target: "/run/secrets/tok".into(),
        });
    }
    // More layers than a warm VM on x86_64 has slots for, so its bottom ones are squashed.
    let mut steps: Vec<_> = (0..12)
        .map(|i| run(&format!("l{i}"), &format!("echo {i} > /l{i}")))
        .collect();
    let (state, lines) = ctx.vm_chain_with(
        &ctx.target(&base, steps.clone()),
        repo.path(),
        &backend(&ctx, env),
        false,
        &[],
    );
    state.unwrap_or_else(|e| panic!("{e}: {lines:?}"));
    steps.push(step);
    steps.push(run("more", "cat /l0 /l11 > /app/all"));
    let target = ctx.target(&base, steps);
    let secret = [("tok", &b"kiln-secret-warm"[..])];

    let cfg = VmConfig::new(vmm(), env.kernel.clone(), env.init.clone());
    let warm = std::sync::Arc::new(WarmBuildVm::boot(&ctx.store, &cfg).unwrap());
    assert!(warm.alive());
    let backend = KilnBackend::new(&ctx.store, cfg).unwrap().with_warm(Some(warm.clone()));
    let mut built = Vec::new();
    for want in ["count=1", "count=2"] {
        // The second build runs every step again.
        let (state, lines) = ctx.vm_chain_with(&target, repo.path(), &backend, want == "count=2", &secret);
        let state = state.unwrap_or_else(|e| panic!("{e}: {lines:?}"));
        assert!(lines.iter().any(|l| l == want), "{want}: {lines:?}");
        assert!(!warm.alive(), "the first build takes the VM");
        built.push(
            state
                .layers
                .iter()
                .map(|l| l.descriptor.digest.to_string())
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(built[0], built[1]);
}

/// Every process below `pid`, by its command name.
fn below(pid: u32) -> Vec<(u32, String)> {
    let all: Vec<(u32, u32, String)> = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|p| {
            let pid = p.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(p.path().join("stat")).ok()?;
            let (name, rest) = stat.rsplit_once(") ")?;
            let parent = rest.split(' ').nth(1)?.parse().ok()?;
            Some((pid, parent, name.split_once('(')?.1.to_string()))
        })
        .collect();
    let mut out = vec![(pid, String::new())];
    let mut i = 0;
    while i < out.len() {
        let of = out[i].0;
        out.extend(all.iter().filter(|p| p.1 == of).map(|p| (p.0, p.2.clone())));
        i += 1;
    }
    out.split_off(1)
}

/// What each VMM below `pid` holds of memory, in MiB. vmkit's sandbox runs it as `/vmm`.
fn vmms(pid: u32) -> Vec<u64> {
    let rss = |pid: u32| {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
        Some(line.trim().split(' ').next()?.parse::<u64>().ok()? / 1024)
    };
    (below(pid).iter().filter(|p| p.1 == "vmm"))
        .filter_map(|p| rss(p.0))
        .collect()
}

/// `potter serve --warm-vms 1`: each build takes a VM that waits, and none is used twice. Prints what
/// that saves and what a waiting VM costs, past the test harness's capture.
#[test]
fn the_daemon_builds_on_warm_vms() {
    use sha2::Digest as _;
    use std::io::{BufRead as _, BufReader, Write as _};
    let Some((ctx, env)) = setup() else { return };
    if vmm() != kiln_run::VmmKind::Firecracker {
        return;
    }
    let (_reg, _dir, base) = support::serve_vm_busybox();
    let repo = repo();
    std::fs::write(
        repo.path().join("Dockerfile"),
        // A step that would see what a build before it left in the VM.
        format!("FROM {base}\nRUN test ! -e /tmp/seen && test ! -e /seen && touch /tmp/seen /seen\n"),
    )
    .unwrap();
    let potter = env!("CARGO_BIN_EXE_potter");
    let mut took = Vec::new();
    let mut idle = 0;
    for warm in [false, true] {
        let dir = tempfile::tempdir_in(ctx.home.root()).unwrap();
        let token: String = sha2::Sha256::digest("t").iter().map(|b| format!("{b:02x}")).collect();
        let tenants = dir.path().join("tenants.toml");
        std::fs::write(&tenants, format!("[tenant.a]\ntoken_sha256 = \"{token}\"\n")).unwrap();
        let mut daemon = std::process::Command::new(potter)
            .args(["serve", "--listen=127.0.0.1:0", "--tenants"])
            .arg(&tenants)
            .arg("--state")
            .arg(dir.path().join("state"))
            .arg(format!("--warm-vms={}", u8::from(warm)))
            .args(["--", "--executor=vm", "--vmm=firecracker", "--kernel"])
            .arg(&env.kernel)
            .arg("--kiln-init")
            .arg(&env.init)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, log) = std::sync::mpsc::channel();
        let err = BufReader::new(daemon.stderr.take().unwrap());
        std::thread::spawn(move || {
            for l in err.lines().map_while(Result::ok) {
                eprintln!("daemon: {l}");
                let _ = tx.send(l);
            }
        });
        let until = |what: &str| loop {
            let l = log
                .recv_timeout(Duration::from_secs(120))
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            if l.contains(what) {
                return l;
            }
        };
        let url = until("listening on ").replace("listening on ", "");
        let build = |i: usize| {
            let start = Instant::now();
            let out = std::process::Command::new(potter)
                .args(["build", "--remote", &url, "--no-cache", "-f"])
                .arg(repo.path().join("Dockerfile"))
                .arg(format!("--output=oci-archive={}", dir.path().join("i.tar").display()))
                .arg(repo.path())
                .env("POTTER_TOKEN", "t")
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{err}");
            assert!(!err.contains("warning: the warm VM"), "{err}");
            let started = until("started for a");
            assert_eq!(started.contains("on a warm VM"), warm, "build {i}: {started}");
            start.elapsed().as_millis()
        };
        let mut times = Vec::new();
        for i in 0..4 {
            if warm {
                until("one booted in");
                idle = vmms(daemon.id())
                    .into_iter()
                    .max()
                    .unwrap_or_else(|| panic!("no VMM waits: {:?}", below(daemon.id())));
            }
            times.push(build(i));
        }
        if warm {
            until("one booted in");
        }
        let left = below(daemon.id());
        // SAFETY: a plain system call, on a child that has not been waited for.
        unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
        assert!(daemon.wait().unwrap().success());
        let there = |p: &(u32, String)| Path::new(&format!("/proc/{}", p.0)).exists();
        let stopped = Instant::now();
        while left.iter().any(there) {
            assert!(stopped.elapsed() < Duration::from_secs(10), "{left:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        // The first build also converts the base.
        times.remove(0);
        took.push(times);
    }
    let text = format!(
        "\nwarm-vms: builds took {:?} ms cold and {:?} ms warm; a waiting VM holds {idle} MiB\n",
        took[0], took[1]
    );
    std::io::stderr().write_all(text.as_bytes()).unwrap();
}

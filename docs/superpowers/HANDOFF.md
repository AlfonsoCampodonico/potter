# potter: session handoff

**State (2026-10-05):**
- The design spec is at `docs/superpowers/specs/2026-10-04-potter-design.md`, rev 1.3. **The user approved it on 2026-10-05.** Rev 1.3 added rebase (§16), supply chain (§17), platform integration (§18) and the catalog patch cadence.
- **kiln-shim draft:** it belongs in the **kiln** repo; don't edit kiln from here.
  - Decisions D1–D4 were confirmed by the user on 2026-10-05: nested virtualization on C8i first; one VM per pod with one container; a 1 GiB default; CNI plus a fixed deny list.
- `docs/superpowers/ROADMAP.md` is the proposed replacement for `playground/ROADMAP.md` (the three-repo consolidation). It still needs copying over: `cp docs/superpowers/ROADMAP.md ../ROADMAP.md`, run from the potter repo root.

**P1a is implemented** (2026-10-06) on branch `p1a-plan-core`:
- Plan: `docs/superpowers/plans/2026-10-05-potter-p1a-plan-core.md`. Spec rev 1.4.
- Four crates: potter-plan, potter-detect, potter-config and the potter CLI.
- 167 tests, clippy clean. A fresh whole-branch review found 1 Critical and 3 Important issues, all fixed with regression tests.

**Next steps, in order:**
1. ~~The user reviews the spec.~~ Done; approved.
2. ~~P1a plan and implementation.~~ Done. Merging `p1a-plan-core` is the user's call.
3. ~~P1b~~ Done (2026-10-06):
   - the Python, Ruby, Go and Rust detectors;
   - `export` for detected targets;
   - zero-config monorepo targets (spec rev 1.6).
   - Plan: `docs/superpowers/plans/2026-10-06-potter-p1b-detectors.md`.
4. Next: **P2**, first images via `NsExecutor`. It needs the kiln `services` PR and vmkit's generalised sandbox (see the upstream table below).

**Deferred minor findings from the P1a review** (fix in P1b/P2):
- yarn.lock flavour detection swallows read errors and over-cap files, and should read a bounded prefix.
- Some user errors exit 4 instead of 2 (a file given as PATH, an unreadable subdirectory).
- Top-level JSON that isn't an object (composer.json, package.json) should be refused, naming the file.
- Composer exact and `<=X.Y` constraints resolve to whole lines; P3 must carry the VersionSet so it picks a satisfying patch.
- The NoProvider hint can suggest invalid TOML for odd directory names.
- The Static out-dir error points at the wrong key.
- `port` vs `php.port` conflicts are silent; explicit plans ignore `php.port`, `runtime`, `php` and `node` keys.
- Invalid names in `runtime.extensions` are dropped silently.
- `--json` is not terminal-safe; a bun `module`/`main` starting with `-` becomes a flag.
- A PHP docroot of `.` exposes composer files and `vendor/`; add nginx denies.
- The composer parser accepts two operators in a row.
- JS deps inputs omit pnpm `patches/`, `.yarn/patches` and workspace manifests. **P2 must add these.**
- There is no provider-level test with a composer.lock over 4 MiB.
- Replacing Laravel's web process still ships the nginx and php-fpm layers and their configs.
- **P2 must re-check `Target.root` for symlinks** and must not trust the plan.

**Upstream follow-ups this design creates.** Raise each in the owning repo's session. Don't edit kiln or vmkit from a potter session.

| Repo | Change | Needed by |
|---|---|---|
| kiln | kiln-proto + kiln-init `services` (spec §4) | potter P2 (PHP web images) |
| kiln | Spec: cancel the rev 2.7 native RUN-free Dockerfile backend. M3c becomes backend dispatch, with `--builder auto` trying potter, then BuildKit, then Podman/Buildah. Update the `kiln-build-backends` memory | Before M3c planning |
| kiln | kiln-proto `Config.mode = Build`, the build-mode messages, kiln-init build mode (spec §9.3) | potter P4 |
| vmkit | A generalised `sandbox` that runs any process, with nested userns; tap-less `net` for a bare netns (spec §4, §9.4) | potter P2 |
| kiln | A typed guest-violation error from `BuildVm::run_step` (today potter matches message text, `kiln_map::GUEST_VIOLATIONS`) | potter P4b |
| vmkit | Inbound port publishing in `net` (`pasta -t`) | Standalone `kiln run` (not used under the shim) |
| kiln | kiln-proto exec (`ExecStart`/`ExecExited`, `proc` on stdio, signal and window messages), `Stats`/`OomKill`, `FileUpdate` | kiln-shim S1 |
| kiln | Layer media type and erofs profile accepted by containerd 2.3's native EROFS layers | kiln-shim S2 |
| vmkit | `supports_memory_hotplug` capability (virtio-mem on Cloud Hypervisor), vCPU hotplug | kiln-shim S4 |

**Decisions taken with the user** (don't re-ask):
- Input model: a plan IR, with detectors, `potter.toml` and Dockerfiles as frontends.
- All languages are in v1: PHP/Laravel, Node, Bun, Deno, Python, Ruby, Go, Rust. So are the Dockerfile frontend and the rootless namespace executor.
- Default executor: one microVM per target chain. `NsExecutor` is built on vmkit's sandbox, and the trust ordering means VM builds never consume ns cache entries.
- Turborepo-like features in v1: enforced input-precise hashing, a remote OCI cache scoped per tenant, monorepo/multi-target builds, persistent cache mounts.
- Runtimes: a signed catalog of composable erofs layers on Debian stable minimal.
- PHP web runtime: nginx + php-fpm as kiln-init `services`. There is no FrankenPHP default and no potter-run supervisor.
- Process shape: a library plus a CLI; the daemon is milestone P7.
- A separate repo, depending on kiln crates and vmkit pinned by git rev.
- Names stay potter, kiln and vmkit. Pottery codenames are used for internal pieces only: greenware (plan IR), glaze (catalog), wheel (daemon), sagger, sherd, raku and slip (in kiln and vmkit).
- Consolidation: three repos only. The separate sandbox, snapshot-registry, host-agent, ingress and log-shipper projects are dropped (see ROADMAP).

**Related context:**
- The kiln spec is in `../kiln/docs/superpowers/specs/2026-09-30-kiln-design.md`. Rev 2.7 is on branch `docs/m3a-plan-spec-2.6`.
- kiln M3a is in progress on branch `m3a-guest`.
- vmkit is in `../vmkit`.
- Commits carry no attribution trailers (a user preference).

**Deferred minor findings from the P1b review** (spec rev 1.6 work):
- A Go root `package main` plus `cmd/app` collide on `/out/app`. Go and Rust names starting with `.` or `-` pass `safe_name`.
- Main or binary names that fail `is_name` are dropped from processes without a decision.
- Python `-e .` and local-path requirement lines install before the source is copied. The glued form `-rbase.txt` is not followed. A `-r ../base.txt` that stays inside the root is still refused.
- Django with `manage.py` outside the target root gets an error that doesn't name `manage.py`. Pipfile `[requires] python_version` is not consulted.
- A Gemfile with a multi-argument `ruby ">= 3.2", "< 4"` reads only the first argument. `.ruby-version` `ruby-3.3.6@gemset` is an error.
- TOML parse errors echo the whole offending line; truncate `reason`.
- `export` accepts `/` and `./data`; `/app/../etc` fails later as an anonymous plan error. Normalise, and reject at the key.
- Discovery can overlap `apps` with `apps/web` when `apps/` has its own manifest.
- **P3:** exact patch pins (`ruby "3.3.6"`, PEP 440 `==3.12`, `.python-version` `3.12.4` with `UV_PYTHON_DOWNLOADS=never`) need catalog patch resolution. `rust-toolchain.toml` components and profile vs rustup in the catalog layer.

**P2a (2026-10-06):** the build engine, on branch `p2-first-images`. Plan: `docs/superpowers/plans/2026-10-06-potter-p2a-engine.md`.
- `potter build --executor ns` builds plans with OCI bases into `$KILN_HOME`.
- It needs vmkit's generalised sandbox: vmkit PR #6, branch `sandbox-exec`, pinned at dbea230. Repin to the merge commit once merged.
- Next is **P2b**: the stopgap catalog→upstream image mapping for detected targets (PHP extensions, composer, node, nginx), plus `services` once kiln-init starts them.

**From the kiln session (2026-10-06), for P2b and later:**
- **Omega minimal-API images:**
  - The app reads `SERVER_HOST`/`SERVER_PORT` (default 127.0.0.1:8000), not `PORT`. The Laravel/Omega detector should set `SERVER_HOST=0.0.0.0` and `SERVER_PORT=<the plan's port>`.
  - Omega's trusted-hosts check returns 400 unless the Host matches `APP_URL`. A hosting platform sets it; for local `kiln run`, pass `-e APP_URL=...`.
  - Omega's `/up` skips global middleware and stays 200 while real routes fail. Health checks should hit a real route.
- **kiln M3b-2:** adds `kiln run --net -p [IP:]HOST:GUEST` (default bind 127.0.0.1). Without a network, resolv.conf gets `nameserver 127.0.0.1`.
- **kiln spec rev 2.8:** the guest sends `Hello` first. potter §9.3 build mode must follow that order (fix in P4).
- **kiln M3c:** owns `kiln build --builder potter` dispatch. potter P5a supplies the Dockerfile frontend; the CLI contract is `docs/kiln-build.md`.

**P2a final review (2026-10-06):** 2 Critical and 7 Important findings, all fixed with regression tests. The Critical ones were seal hardlink order and link-header metadata. The Important ones included export hardlinks, kiln ingest before caching, exclusive cache mounts, stale-run sweeping and unpack caps. CI is green on ubuntu, macOS and the sandbox job.

Deferred:
- The 2 h build timeout.
- Bounding a step's upper while it runs.
- Cache-mount size caps.
- The merge's in-memory entry map.
- `SOURCE_DATE_EPOCH` doesn't reach `__seal`.
- A full miss and a partial hit present different lowers: the sealed upper vs the unpacked layer.
- `--tag` is checked only after the build.
- Export isn't cached (§9.6 key).
- The default tag lacks `:<git-short-sha>`.
- A concurrent `tenant_key` can be read half-written (unused).
- Named-user lookups re-read every layer.
- A step gets no supplementary groups.

**2026-10-07:** vmkit PR #6 is merged. potter pins vmkit `main` at c4363a2: #6 plus #7, which only changes the kernels workflow. P2a merges to potter main.

**P2b (2026-10-11):** detected targets build through a stopgap catalog (`potter-exec/src/stopgap.rs`). Plan: `docs/superpowers/plans/2026-10-07-potter-p2b-stopgap.md`.
- **Bases:** catalog bases are lowered onto upstream Debian trixie images.
  - Build chains use the full images (with compilers); run bases use slim ones.
  - Install steps cover PHP extensions (install-php-extensions), composer (with unzip and git), uv, poetry and pipenv, node beside php/ruby/python, bun beside php/ruby, nginx, and a busybox `static-server` shim.
- **`apt` steps** run unpinned; the snapshot stays in the cache key through the environment.
- **The image's run base** is its own cached chain (`<target>:run`).
- **Verified in Lima against Docker Hub** (`POTTER_TEST_NETWORK=1`): Go, Flask and Node detected projects; composer dist installs; native gems.
- **Still refused:**
  - `services`, until kiln M3d lands; then write the `dev.kiln.services` label and pin kiln.
  - Octane roadrunner and frankenphp.
  - `copy_from`, secrets and stage bases.
- **Deferred minors:**
  - bun and deno versions are ignored;
  - floating installer URLs must be pinned before a remote cache (P6);
  - the executed/cached counts leave out the run chain;
  - an OCI image base equal to the build base is resolved twice;
  - the export-empty path takes its env differently from the run chain;
  - `php-fpm` without `php` is dropped silently;
  - the network tests assert little;
  - `lower()` trusts input that callers validated.

**P6a (2026-10-11):** remote cache, target graph and `copy_from`, `--affected`, build secrets, `--progress json`. Plan: `docs/superpowers/plans/2026-10-11-potter-p6a-cache-graph.md`. After review, everything Critical and Important is fixed.

Deferred minors:
- **JSON events:**
  - Under `--affected`, a dependency gets `unchanged` and then `target_built`.
  - `pushed` comes before `sealed`.
  - `cache_hit` doesn't say local or remote.
  - Failures before the build loop emit no JSON `error`.
- **Remote cache:**
  - A scheme in `--cache-*` exits 4, not 2.
  - `CacheConfig` refuses unknown fields.
  - Blobs that fail validation stay until gc.
- **`--affected`:**
  - `git archive` is buffered whole and isn't limited to the path.
  - False positives: LFS, submodules, export attributes, untracked files (it compares the worktree, not HEAD, with the ref).
  - Unchanged targets don't show their last image ref.
- **Next:** P6b (SBOM, provenance, signing, `potter verify`, build Jobs).

**P6b (2026-10-11):** supply chain and build Jobs. Plan: `docs/superpowers/plans/2026-10-11-potter-p6b-supply-chain.md`.
- New crate `potter-supply`: lockfile parsers (12 formats, bounded), SPDX 2.3 SBOM, SLSA v1 provenance, sigstore bundle v0.3 signing and verification (P-256).
- `potter-exec`: `publish` (image push and referrers, tag-schema fallback), `attest` (assembly from host-side evidence only, and `verify`), per-layer build records (`Built.steps`, `Built.bases`, `Built.manifest_digest`), manifest annotations (`dev.potter.port`, `dev.potter.process.<name>`, `dev.potter.target`).
- CLI: `--output registry=`, `--sign-key`, `--builder-id`, `--tenant-key-file`, `potter verify`, `potter key generate`.
- Not yet: KMS signing (`kms://` refused, exit 2), keyless signing, attestations for store-only builds, the catalog index digest in provenance (P3).

**From the kiln session (2026-10-11):**
- kiln build mode is kiln milestone M3e, owned by the kiln session; potter P4a codes against a local `BuildBackend` trait and P4b swaps in `kiln_run::build` at M3e's merge rev. Don't write kiln code from potter.
- Services (M3d) is validated and its plan is being written. potter's side doesn't change: set `ContainerConfig.labels["dev.kiln.services"]` (the agreed JSON) and call `convert_resolved`; `kiln_image::types::services_from_label` and `validate_services` fail early. Images with services get config `schemaVersion: 2`; stop runs in reverse start order; TCP readiness probes 127.0.0.1, so services listen on loopback or 0.0.0.0. Pin the rev the kiln session sends after M3d merges (M3b-2 merges first).
- vmkit kernels 6.18.54 are published: `ghcr.io/alfonsocampodonico/vmkit-kernels/base:6.18.54-{aarch64,x86_64}`.

**P4a (2026-10-11):** the potter side of the VM executor, on branch `p4a-vm-executor`. Plan: `docs/superpowers/plans/2026-10-11-potter-p4a-vm-executor.md`; ledger rulings in its SDD workspace.
- `potter-exec/src/vm/`: `backend.rs` (`BuildBackend`/`BuildVm`, `BuildSpec`, `RunStep`, `Secret`, `Stream`, `StepOutcome`, `Exit`, `fixed_devices`), `ingest.rs` (`OutputDisk::take`: P4 host-side checks of every guest report, including trailing bytes after the archive), `disks.rs` (erofs per layer, verified against its diff id while converting and cached under `CACHE_VERSION-<diff id>`; `plan_disks` device budget; `squashed` via `kiln_erofs::squash`), `fake.rs` (scripted VM, feature `testing`), `mod.rs` (`Session`, `Lines`).
- A VM boots at a miss with every disk attached (no hotplug): the prefix (bottom layers squashed when over budget), then the layers of the chain's later inputs and copies, built ahead, as many as fit. A step's `lowers_added` names the boot disks (indices into `BuildSpec.layers`) to stack before it. Inputs owned by a user name are not built ahead (an earlier step may create the user); reaching one, or a layer that didn't fit, ends the VM and the next `Run` boots a new one from the extended prefix.
- A VM has network for all its steps or none: a `Run` step whose `network` differs from the VM's gets a new VM. `BuildSpec.network` is exact; the NIC counts toward the fixed devices only then (4 + NIC).
- Trust ordering (§8.4, P3): the class is in every `Run` key; `ExecutorClass::lookup_order` makes vm builds look up vm keys only and ns builds fall back to vm. Host-built steps key with a fixed class so ns builds can follow vm chains.
- Not yet: cache mounts in vm builds (refused, exit 2 — need ext4 mount disks from M3e); the real backend. `--executor vm` exits 4 naming kiln M3e.
- **P4b** is done: see the P4b section below.
- **M3e prototype signatures** (kiln session, 2026-10-11; kiln branch `m3e-proto` d549c36). **Superseded by kiln 72c8257** (merged build mode, kiln-proto version 3), which P4b pins; kept for history:
  - `kiln_run::build::BuildVm` is a concrete type (Linux only): `start(&Store, BuildSpec)`, `run_step(&mut self, RunStep, &mut dyn FnMut(Stream, &[u8])) -> Result<StepOutcome>`, `output_path()`, `run_dir()`, `finish(self)`; Drop kills the VM and removes its run/scratch dirs. The adapter wraps it in potter's `BuildVm` trait.
  - `max_devices(&dyn Vmm, network) -> usize` already subtracts the fixed devices (4, +1 NIC). potter's `BuildBackend::max_devices()` is the VMM total (potter subtracts `fixed_devices(network)` itself), so the adapter returns `kiln max_devices(vmm, false) + FIXED_DEVICES`. Don't subtract twice.
  - kiln's `BuildSpec` adds `vmm`, `kernel`, `init` (static kiln-init), `scratch_bytes`, `boot_timeout`, and (coming) `source_date_epoch: Option<u64>` that clamps diff mtimes; `cpus` is `u8`. `RunStep` is potter's contract verbatim (`Command` maps to `kiln_proto::Command::{Argv, Shell}`).
  - `run_step` `Err` = the VM is gone; `Exit::TimedOut` also kills the VM. Either way boot a new VM for any further work (today both fail the build, which is fine).
  - About 230 overlay lowers per VM (root layers + `lowers_added` + one sealed upper per step); past that `run_step` refuses. P4b must count lowers per VM and restart from the current prefix before the cap, as for the device budget.
  - Sealed `len` is a multiple of 4 KiB including zero padding after the tar EOF (matches potter's check); `id`/hex shape checked by kiln, range not (potter does).
  - Overlay copy-ups of mount-point parents (e.g. `/root` for a cache at `/root/.cache`) appear in diffs, as with BuildKit.
  - Secrets are 0400 owned by the step's uid:gid; each `RunStep` must fit one 64 KiB frame (~44 KiB of secrets), kiln refuses more before sending.
  - Coming in real M3e: a minimal `/dev` without block devices in steps (potter still hashes each diff before the next step), and per-step egress via vmkit `Vm::set_egress`. Order: kiln M3b-2, then M3d (services), then M3e.

**P4b (2026-11-21):** the VM executor on kiln's merged build mode, on branch `p4b-kiln-build`. Plan: `docs/superpowers/plans/2026-11-21-potter-p4b-kiln-backend.md`; ledger in `.superpowers/sdd/2026-11-21-potter-p4b-kiln-backend/`. Spec rev 1.8 (§9.3).
- **Pins:** every kiln crate at 9b041dd (`9b041dd00e09d4be6de7330bfd08d14451736354`, kiln-proto version 3), every vmkit dependency at ca9bf09 (the rev kiln pins). `Cargo.lock` holds one `vmkit`.
- **Code:** `potter-exec/src/vm/kiln_map.rs` (the mapping and error classes, cross-platform), `kiln_backend.rs` (`KilnBackend` over `kiln_run::BuildVm`, Linux), `caches.rs` (ext4 cache disks), the fake following kiln's rules; CLI `--executor vm` with `--kernel`, `--kiln-init`, `--vmm` (`POTTER_KERNEL`, `POTTER_KILN_INIT`, `POTTER_VMM`).
- **Decisions** (full text in the plan):
  - D1: one VM per chain segment, egress opened and closed per step (`RunStep.egress`); the NIC exists only when a step in the segment needs it.
  - D2: potter counts lowers (`root + stacked + sealed`) and boots a new VM before kiln's 230; kiln's `TooManyLowers` is a potter bug, exit 4.
  - D3: pre-send refusals are classified by potter through `BuildSpec::proto_step`: exit 2 naming the step; every `run_step` error after that means the VM is gone.
  - D4: guest protocol violations are exit 3, matched on kiln's message text (`GUEST_VIOLATIONS`); other post-send errors are 4.
  - D5: `finish()` failing after a successful chain is a warning; after a failure it is ignored.
  - D6: `source_date_epoch` is always `Some(SOURCE_DATE_EPOCH or 0)`, so hosts seal identical bytes.
  - D7: persistent cache disks at `$POTTER_HOME/vm-mounts/<tenant>/<id>.ext4`, `flock`ed; a busy one becomes an empty scratch disk with a warning.
  - D8: a cache disk is discarded when its VM dies abnormally (a `run_step` error or a timeout); a dirty marker also catches a killed potter.
  - D9: cache disks attach at boot for the whole segment (8 GiB, no hotplug); an id or target conflict ends the segment.
  - D10: mount and secret targets are cleaned before kiln (`clean_target`); cache keys keep the raw strings.
  - D11: kernel, kiln-init and VMM come from flags or the environment; no auto-fetch yet.
  - D12: still no default executor: `potter build` without `--executor` exits 4 naming both.
  - D13: Firecracker is the default VMM (Cloud Hypervisor 53 stalls under nested virtualization on aarch64).
  - D14: `max_devices()` is the VMM's available devices, capped at 128 + the fixed devices; potter subtracts the fixed devices itself.
  - D15: exit 125 with a `kiln-init: ` line reports `(kiln-init could not set the step up)`.
  - D16: every `BuildVm::start` error is exit 4 (`the build VM did not start: …`).
- **KVM end-to-end suite:** `crates/potter/tests/vm.rs` (8 tests: CLI build and vm-class cache hits, identical layers across `--no-cache` builds with mtimes 0, a persistent cache mount, per-step egress in one VM, failing and 125 setup-failure tails, the timeout bound, secrets kept out of layers, user namespaces refused). It skips without `POTTER_TEST_KERNEL` and `POTTER_TEST_KILN_INIT`; `POTTER_REQUIRE_VM_TESTS=1` makes that a failure. `scripts/vm-tests.sh <kernel>` builds a static kiln-init and `vmkit-sandbox` from the pinned checkouts and runs `vm.rs` plus potter-exec's tests; `POTTER_TEST_NETWORK=1` adds the egress test, `POTTER_TEST_VMM=cloud-hypervisor` switches VMM.
  - Lima (aarch64, nested KVM): the target directory must match the installed glob profile `/home/*/target-*/debug/vmkit-sandbox`, and the test scratch is best kept off the 7.8 GB `/tmp` tmpfs:
    `limactl shell vmkit -- sg kvm -c 'cd <worktree> && PATH=$HOME/bin:$PATH CARGO_TARGET_DIR=$HOME/target-p4b9 CARGO_INCREMENTAL=0 TMPDIR=$HOME/tmp-p4b9 POTTER_TEST_VM_MEMORY_MIB=512 POTTER_TEST_NETWORK=1 POTTER_TEST_EGRESS_HOST=captive.apple.com scripts/vm-tests.sh /Users/alfonso/Github/Personal/playground/vmkit/out/vmlinux-6.18.54-aarch64 -- --test-threads=1'`
  - **Lima boot time grows with guest memory** (Firecracker, aarch64 nested on Apple silicon), measured 2026-11-22 on one test: 512 MiB about 3 s; 2048 MiB about 37 s; 3072 MiB past the then-fixed 60 s boot timeout; 4096 MiB (potter's fixed size) about 50 s alone, past 60 s next to another VM, and about 125 s with the timeout raised to 300 s. The VMM's RSS stays around 180 MB with its vCPU busy, so the guest spends boot CPU in proportion to its memory. kiln's own build tests boot 512 MiB guests, which is why they never saw it. `POTTER_TEST_VM_MEMORY_MIB` lowers the memory of the `vm_chain` tests' VMs; the CLI test always boots the real 4096 MiB. The final review made the boot timeout scale with memory (`kiln_map::boot_timeout`: max(60 s, 45 s per GiB), 180 s at 4096 MiB), so that boot fits; still run with `--test-threads=1` in Lima.
  - **x86_64 KVM at 4096 MiB is unmeasured:** watch the first `vm-x86_64` CI run's boot times; a boot timeout there is this issue, not a kiln bug.
  - example.com did not resolve on this Mac or in Lima on 2026-11-22 (SERVFAIL upstream), so the egress test was run with `POTTER_TEST_EGRESS_HOST=captive.apple.com` (any host serving plain HTTP 200).
  - CI: job `vm-x86_64` in `.github/workflows/ci.yml` (Firecracker on ubuntu-24.04 with KVM, vmkit's kernel built and cached per vmkit rev, as kiln's `boot-x86_64`). It runs the egress test (`POTTER_TEST_NETWORK=1`, `POTTER_TEST_EGRESS_HOST=captive.apple.com`) and, on failure, uploads kiln's kept run directories (console and VMM logs) as the `vm-x86_64-logs` artifact.
- **Follow-ups for kiln** (its own session):
  - A typed guest-violation error from `BuildVm::run_step` (D4). Until then a guest can pick exit 3 or 4 through `InitFailed` text that contains a matched phrase, and through console output that kiln appends as the console tail to an error potter classifies by text (`GUEST_VIOLATIONS` matches anywhere in the message).
  - Pin a kernel and publish a kiln-init, by digest, so potter can fetch both and make `vm` the default executor (D11, D12).
  - A `max_devices` that reports the VMM's raw available devices; potter reads `capabilities().available_devices()` and caps it itself (D14), because kiln's `max_devices(vmm, net)` already subtracts the fixed devices.
- **Follow-ups for potter:**
  - `services`: kiln 72c8257 includes M3d, so the refusal in `check_supported` can go; a milestone of its own.
  - Cache disks: size flags, and gc of `vm-mounts/`.
  - VM memory: fixed at 4096 MiB (`vm::MEMORY_MIB`); the boot timeout now scales with it (`kiln_map::boot_timeout`). `--step-mem` / `--step-cpus` (spec §10) for VM builds are still to do.
  - Boot time scaling with memory (measured 2026-12-24): the cause is not `CONFIG_DEFERRED_STRUCT_PAGE_INIT`, which made no difference on aarch64 and is already on for x86_64. Under nested virtualization the guest runs slowly when its memory is backed by scattered 4 KiB pages. With transparent huge pages set to `always` in the Lima VM, a 4096 MiB Firecracker guest boots in 1.6 to 2.0 s instead of 29 to 33 s. vmkit's and kiln's Lima templates now set it; an existing VM needs `echo always > /sys/kernel/mm/transparent_hugepage/enabled` as root after each start. The 45 s per GiB stays, for hosts without the setting.
  - Minor findings deferred from the task reviews and the final review, still open (checked against the code after the final fix wave; fixed there: the boot timeout, the line cap, the double shutdown prefix, cache disks after a failed shutdown or a panic, the step name in every error class, the spec's teardown text, the single kernel path, the network-only key test, the `--tag` check order):
    - `caches.rs`: a failed delete in `discard` still lets drop remove the dirty marker (keep the marker unless the delete succeeded); a reset deletes the disk before checking what the marker is (reset order); `create_dir_all` follows a symlink at the `vm-mounts` root.
    - `Session::run`: a pre-send `TooManyLowers` (exit 4, a potter bug) marks the session failed, so its persistent cache disks are discarded though the VM never ran the step.
    - Plan validation accepts `.` and `..` as cache ids; both executors refuse them at run time (exit 2), not at plan time.
    - `clean_target`: a secret target `/x/.` is accepted while `/x/` is refused (the trailing-slash rule is textual).
    - `KilnVm::run_step` runs `Mirror::check` before kiln sees that a timed-out VM is dead (unreachable today: the chain stops at a timeout); `KilnBackend::new`'s "is not a file" message is misleading for an unreadable or missing path.
    - Tests: `Mirror::record`'s carry-over across steps isn't exercised through the fake; rename the kiln_backend test "… before any vmm lookup", which claims what it can't prove; the rebase `--executor vm` dry-run test only covers a missing image; D4 needs a hostile-guest e2e that pins the guest-violation strings, which today are hand-written, not produced by kiln.
  - Accepted, not follow-ups: CI's egress test depends on an external host (`POTTER_TEST_EGRESS_HOST=captive.apple.com`).

**P5a (2026-12-06):** the Dockerfile frontend, `potter plan|build -f`. Design: `docs/superpowers/specs/2026-12-05-potter-p5a-dockerfile-design.md`; plan: `docs/superpowers/plans/2026-12-05-potter-p5a-dockerfile.md`. Spec rev 1.9 (§5.1, §6.3, §11, §14, §15) says what shipped; where it and the design doc differ, rev 1.9 and the list below win.
- **Code:** new crate `potter-dockerfile` (lexer, parser, `bases`, `lower`; pure, depends only on `potter-plan`). `crates/potter/src/dockerfile.rs` resolves the bases, reads the Dockerfile and `.dockerignore` and runs lowering; `potter-exec` gained stage chains, `docker`-layout inputs, `Write`, bind mounts and the new image config fields. `docs/plan-format.md` documents the IR additions.
- **Tests:** unit tests per lowering rule and refusal; `crates/potter/tests/dockerfile.rs` builds the six fixtures in `fixtures/dockerfile/` and compares them with their buildx snapshots; `scripts/vm-tests.sh` runs the same on `vm`. CI sets `POTTER_REQUIRE_DOCKERFILE_TESTS=1`.
- **Decisions:**
  - Bases resolve at plan time (the user's decision), so planning a Dockerfile needs the registry.
  - BuildKit parity wins over the design doc: scratch and base default `PATH` and workdir; secrets optional unless `required=true`; `RUN` heredocs with an interpreter; `MAINTAINER` ignored with a warning; BuildKit v0.34 variable modifiers; a wildcard `COPY` or `COPY --from` that matches nothing copies nothing; context bind sources are literal; `COPY` into an existing directory places inside it and keeps existing parents' metadata.
  - An unsupplied optional secret is dropped at plan time. `potter plan -f` takes no `--secret`, so it always drops them, and its plan hash can differ from `potter build -f --secret`.
  - `--affected` with `-f` is exit 2.
  - A plan-validation error from a Dockerfile plan is exit 2 prefixed `Dockerfile: `, with no line number yet.
  - `RUN` as `USER <uid>` (no group) runs with that uid's primary gid from the image's `/etc/passwd`, else gid 0, as runc does. A `COPY --chown=<uid>` owner keeps gid = uid (BuildKit's).
  - `.dockerignore`: `<Dockerfile>.dockerignore` beside the Dockerfile wins over `<context>/.dockerignore`. Both must be regular files, and a symlink must stay inside the context (or the Dockerfile's directory). A Dockerfile inside the context must resolve inside it; it is inside when its path as written lies under the context as written or under the canonical context, or when its canonical directory lies under the canonical context, so a symlinked spelling of either path can't loosen that. A `-f` outside the context is allowed, as in Docker.
  - Image config: ENTRYPOINT, CMD and LABEL are written. `ExposedPorts`, `Healthcheck`, `Volumes` and `ArgsEscaped` are not, because kiln-oci's `ContainerConfig` lacks them (`assemble::UNSUPPORTED_CONFIG_FIELDS`); the CLI warns for EXPOSE, HEALTHCHECK and VOLUME. Dockerfile images (provider `dockerfile`) omit an empty `User` and empty `Labels`, as buildx does; detected and `potter.toml` images are unchanged.
  - Steps run with umask 0022 on every target (BuildKit's). Cache entries built earlier under a caller umask other than 022 are reused as they are, so a user with another umask can get a stale-mode hit. To clear them, build once with `potter build --no-cache` (it reruns every step and overwrites each step's entry), or delete `$POTTER_HOME/cache/<tenant>/index/` (tenant `local` by default). A remote cache (`--cache-from`) can still serve old entries.
  - Security: a cache, secret or bind target (and `/etc/resolv.conf` for a networked `ns` step) whose path passes through a symlink in the filesystem below is exit 2, because vmkit resolves mount targets with `root.join` before `pivot_root`. Bind sources never mount a link, nested mounts attach parent first, and mount points are made and removed relative to a directory fd.
  - **Known limit** from that refusal: the error reads `step <name>: the <cache mount|secret|bind|resolv.conf> target <path> passes through the symlink <link> in the filesystem below the step, which the sandbox would follow on the host` (exit 2). It hits every networked `RUN` on `ns` over an image whose `/etc/resolv.conf` (or `/etc`) is a symlink, such as systemd-based images with a stub resolver, and cache or bind mounts under links such as `/var/run`. vmkit resolving mount targets inside the root (`openat2` with `RESOLVE_IN_ROOT`, below) lifts it.
  - `vm`: a build with `RUN --mount=type=bind` is exit 2 (kiln's build mode has no read-only step disks), so `node-bind` is built on `ns` only. Docker inputs, `Write` steps and stage or image copies aren't built ahead inside a VM segment, so each after a `RUN` costs an extra boot.
  - `CopySource::Target` (a `potter.toml` `copy_from`) keeps its old placement, with no parent-metadata preservation.
  - The end-to-end test reads the image from the kiln store; there is no `--output oci-layout=`.
- **Follow-ups for kiln** (its own session):
  - Read-only step disks in build mode. That unblocks `RUN --mount=type=bind` on `vm` and node-bind sources.
  - Host-built layers in the middle of a segment (Docker inputs, `Write` and stage copies ahead of a VM's later steps).
  - `ContainerConfig` fields `ExposedPorts`, `Healthcheck`, `Volumes` and `ArgsEscaped` in kiln-oci, then drop `UNSUPPORTED_CONFIG_FIELDS`.
- **Follow-ups for vmkit:**
  - Resolve mount targets inside the root (`openat2` with `RESOLVE_IN_ROOT`), so potter's symlink refusals can be lifted. Today an image whose `/etc/resolv.conf` is a systemd stub symlink can't run networked `ns` steps.
  - A child-only umask hook in `spawn`; potter now saves and restores the process umask around the spawn under a mutex.
- **Follow-ups for potter:**
  - **First:** keep one `Below` per chain and fold each new layer into it. Today `Below::of` (`merge.rs`) re-reads every layer below for each `COPY`, `WORKDIR`, write, stage copy and `RUN` miss, so a 20-instruction Dockerfile on a 1 GB base decompresses that base about 20 times even on a full cache hit.
  - `CopySource::Target` parent metadata.
  - Git and URL `ADD` sources (P10 still forbids them).
  - Keep the proxy build args out of cache keys.
  - Per-instruction Dockerfile line numbers for plan-validation errors.
  - `--output oci-layout=DIR`.
  - uid and gid of stage and image bind sources on `ns`.
  - Deferred minors from the P5a reviews:
    - Exec-form `RUN ["/bin/tool"]` goes through `/bin/sh`, so it fails (exit 1) on scratch or distroless stages that buildx runs.
    - A base whose `StopSignal` is `SIGRTMIN+3`, or with odd inherited env keys, fails plan validation with no `FROM` line.
    - Multi-source `COPY` to a destination without a trailing `/` is accepted (buildx errors); "several sources" is counted after wildcard expansion.
    - `--mount` fields are split on `,`, not as CSV, and `required` handling depends on field order.
    - `read_bounded` checks then opens (TOCTOU); `-f dir/` and an unreadable file exit 4, not 2.
    - EXPOSE, HEALTHCHECK and VOLUME warnings also fire when the field is only inherited from the base.
    - A wildcard `COPY` that matches nothing copies nothing with no warning; globs don't follow symlinked directories (`dirlink/*.txt` matches nothing); an excluded link name pointing at a directory is still copied.
    - `RUN` ignores the user's supplementary groups.
    - Git refs (`github.com/a/b.git#ref`) are treated as local paths (they fail as missing sources; nothing is fetched).
    - The proxy build args enter `RUN` env and the cache key.
    - Stage and image binds on `ns` keep modes but not uid/gid; a wrong-kind inner mount point exits 4, not 2; the "mount point in a file" message misleads; a shared cache has a window between plan and mount.
    - Hard-link failures in a bind exit 4; binds are materialised on every build.
    - Sockets and FIFOs under `COPY .` are hard errors (buildx skips them).
    - `sources()` has no `..` guard of its own for hand-written plans (validation and `clean` guard it today).
    - `Bind.exclude` is accepted on stage and image binds; a healthcheck's shape is checked on its first element only.
    - Unknown `UNSUPPORTED_CONFIG_FIELDS` entries always warn; secret logic is duplicated between the CLI and lowering; `stored_config` re-reads the manifest.
    - `Base::Stage` is stored in the rebase run chain for a catalog base under a stage (rebase of Dockerfile images is not promised).
    - Refactors: COPY source resolution written twice, `heredoc_name` duplicated.
    - Test hygiene: rename `cmd_only_keeps_base_entrypoint_rule`, add an entrypoint-only test, `render`'s write summary is untested, the dockerfile e2e test does not compare the root `/` entry, `dump_bases` uses `#[path]`.
    - CI: Lima boot timeouts, Docker Hub anonymous rate limits (consider a pull-through mirror), the 60-minute job limit, amd64 snapshots first checked in CI.
- **Regenerating snapshots:** `scripts/dockerfile-snapshot.sh fixtures/dockerfile/<name>` writes `expected.linux-{amd64,arm64}.fs` and `.config.json`. It needs Docker with buildx, an OCI-exporting builder (the docker-container driver, or Docker Desktop's containerd store) and binfmt emulation for the platform that isn't the host's. `cargo run -p potter --example dump_bases -- fixtures/dockerfile/<name>/Dockerfile [os/arch]` rewrites `bases.json`, the offline lowering input, from the registry. Bases are pinned by digest in the Dockerfiles; re-pin them and regenerate both together. Anonymous Docker Hub pulls are rate limited, which can fail the network-dependent tests in CI.

**P5b (2026-12-25):** the Dockerfile proof. Spec rev 1.10 says what shipped.
- **Code:** `crates/potter-exec/src/archive.rs` reads an archive's entries and places them, with BuildKit's rules, below `ADD`'s destination; `crates/potter-dockerfile/src/syntax.rs` is a port of BuildKit v0.35.2's parser.
- **Tests:** `crates/potter-dockerfile/tests/corpus.rs` runs BuildKit's parser test files. `POTTER_TEST_BUILDX=1` makes `crates/potter/tests/dockerfile.rs` build each fixture with buildx in the same run. `scripts/fuzz.sh [seconds] [target…]` fuzzes; a crash becomes a unit test.
- **Moving to another BuildKit release:** change the image in `ci.yml` and copy its test files (`crates/potter-dockerfile/tests/buildkit/README.md`) together.
- **Follow-ups:**
  - Docker's own embedded BuildKit refuses archives whose entries leave the destination; BuildKit v0.35.2 in a container clamps them to it, and so does potter. The fixture avoids those cases; unit tests cover them.
  - `unpack.rs` fails on an image layer whose `security.capability` value holds a newline byte, because the `tar` crate splits pax records at newlines.

## PHP on the catalog, and PHP web images (2026-12)

- **Landed:** the layers `php`, `php-fpm`, `php-ext-{intl,gd,redis}`, `composer` and `nginx`, unpacked from Debian's packages; services in images (`dev.kiln.services`, supervised by kiln-init) and the launcher that stands in for kiln-init in ordinary containers (`potter-exec/src/launcher.rs`); PHP and Laravel images as 65532:65532.
- **One line.** 8.4, Debian's. Another line, or an extension without a layer, builds on the official PHP image through the stopgap, with a note.
- **Deferred:** PHP 8.5; swoole, imagick and memcached layers; RoadRunner and FrankenPHP; services that are ready on a TCP port in the launcher.

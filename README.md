# potter

potter builds [kiln](https://github.com/AlfonsoCampodonico/kiln) microVM images from source. It
detects PHP/Laravel, Node, Bun, Deno, static-site, Python, Ruby, Go and Rust projects (or reads an
explicit `potter.toml`), turns what it finds into a canonical build plan, runs that plan step by step
in an isolated executor, caches every step under a key of exactly what it declared, and assembles the
result into a kiln image of erofs layers. It exists so that a repository can become a bootable
microVM image without a Dockerfile, with input-precise caching and a supply-chain record of how the
image was made. Detection only parses files; it never runs your code.

## Status

| Area | State |
|---|---|
| Detection and planning (`potter detect`, `potter plan`) | Works on Linux and macOS. 10 providers: `php`, `laravel`, `node`, `bun`, `deno`, `static`, `python`, `ruby`, `go`, `rust` |
| `potter.toml` overrides, explicit plans, zero-config monorepo targets | Works |
| `potter build --executor ns` (rootless Linux namespaces) | Works, Linux only |
| Detected targets (catalog bases) | PHP, Laravel, Node, Bun, Deno, Python, Ruby, Go, Rust and static targets build on potter's signed runtime catalog, one line per runtime ([docs/catalog.md](docs/catalog.md)). A PHP line or extension the catalog does not have builds on the official PHP image from Docker Hub instead, and says so (`potter-exec/src/stopgap.rs`) |
| Remote cache, target graph and `copy`, `--affected`, build secrets, `--progress json` | Works |
| Layer budget and composite base | Works for every executor |
| `potter rebase` (a patched base without a rebuild) | Works, Linux only (runtime steps re-run with `--executor ns` or `--executor vm`). Local store only: a rebased image isn't pushed with attestations yet |
| `--output oci-archive=` and `oci-layout=` | Works. Standard, compressed OCI images for `docker load`, containerd and Kubernetes; needs one target, like `registry=` |
| `--output registry=`, SBOM, provenance, signing, `potter verify` | Works. KMS keys (`kms://`) are refused; there is no transparency log or keyless signing |
| `--executor vm` (one microVM per target chain) | Works on Linux with KVM and Firecracker or Cloud Hypervisor |
| PHP web images (nginx + php-fpm) | Work: as kiln-init `services` in a microVM, through a small launcher in an ordinary container ([PHP and Laravel images](#php-and-laravel-images)) |
| Octane on RoadRunner or FrankenPHP, and PHP extensions neither the catalog nor potter's install steps know | Refused, by name |
| Dockerfile frontend (`potter plan -f`, `potter build -f`) | Works on `ns` and `vm`, with refusals named by line (exit 2). `ADD` unpacks local archives; `RUN --mount=type=bind` is refused on `vm`. CI compares every fixture with a buildx build of the same run |
| `potter catalog ls`, `resolve`, `verify`, `affected` | Works. The catalog is built and published by CI (`.github/workflows/catalog.yml`) |
| Builds in Kubernetes | Works in an unprivileged pod with its own user namespace: `deploy/Dockerfile`, `deploy/job.yaml` and [docs/kubernetes.md](docs/kubernetes.md) |
| Build daemon (`potter serve`, `potter build --remote`) | Works: a queue, tenants with their own token, cache and limits, streamed progress, TLS, build secrets; pushes the image or sends it back ([docs/daemon.md](docs/daemon.md)); VMs booted ahead of their builds (`--warm-vms`, Firecracker) |

`potter build` refuses unsupported parts of a plan by name, with the milestone that ships them
(exit 2).

## Quick start

Build the CLI and look at what it would do with one of the test fixtures. This part works on Linux
and macOS and needs no network.

```sh
cargo build --release
./target/release/potter detect fixtures/go-api
./target/release/potter plan fixtures/go-api --explain
./target/release/potter plan fixtures/monorepo-targets
./target/release/potter plan fixtures/go-api --json
```

`potter detect fixtures/go-api` prints the claims and the chosen provider:

```text
provider   kind       refines  evidence
go         backend    -        go.mod
chosen: go
```

Building an image needs Linux, vmkit's sandbox helper and the prerequisites listed under
[Building](#building):

```sh
export VMKIT_SANDBOX=/usr/local/bin/vmkit-sandbox
./target/release/potter build fixtures/go-api --executor ns
kiln run --kernel PATH --allow-custom-kernel potter/app:latest
```

`--kernel` is needed because potter's images carry no kernel layer. `kiln build` with potter as its builder adds the
kernel kiln pins ([docs/kiln-build.md](docs/kiln-build.md)).

Or build a standard container image, with no kiln or microVM needed to run it:

```sh
./target/release/potter build fixtures/go-api --executor ns --target app --output oci-archive=- | docker load
docker run potter/app:latest
```

The image is written to the kiln store (`$KILN_HOME`) and tagged `potter/<target>:latest`
(`--tag` overrides it for a single `--target`). There is no default executor: without
`--executor`, `potter build` exits 4 and says why.

## Concepts

- **Plan.** The canonical `potter.plan/v1` document (RFC 8785 JSON) that every frontend produces and
  the engine executes. It has one entry per target; see [docs/plan-format.md](docs/plan-format.md)
  and the JSON Schema in [docs/schema/potter.plan.v1.json](docs/schema/potter.plan.v1.json).
- **Targets.** A target is one image: a build root, a provider, a build chain (a base plus ordered
  steps: `inputs`, `run`, `copy_from`, `apt`, `meta`) and an image description (run base, `export`
  paths, generated files, config, processes, services). A repository has the implicit `app` target,
  the `[target.<name>]` tables of its `potter.toml`, or, when the root matches no provider, one
  discovered target per directory with its own manifest (top level, `apps/*`, `services/*`).
- **Detectors.** Each provider inspects the files of a build root and either claims it, with
  evidence, or not. A selection step resolves overlapping claims (Laravel refines PHP; a PHP backend
  absorbs asset-only JS; ambiguous roots are an error that asks for `provider = ...`). The chosen
  provider builds the target, then `potter.toml` keys are merged over it, and every decision is
  recorded so `potter plan --explain` can show where it came from.
- **Cache.** A step's key is a SHA-256 chain over its parent's key, the step itself, its inputs
  digest, its effective environment, a tenant-keyed HMAC of its secrets, the platform, the executor
  class and potter's major version. Source files that no `inputs` step includes are invisible to
  every step, so changing them rebuilds nothing. The local index lives in `$POTTER_HOME`; an optional
  remote cache stores entries as OCI artifacts per tenant.
- **Layer budget.** Every layer is a virtio-blk disk in the microVM, so an image has at most
  `max_layers` layers (default 10, range 3-128). Over the budget, the base image's layers merge into
  one composite first, then the lowest step layers. See [docs/layer-budget.md](docs/layer-budget.md).
- **Image user.** Detected apps run as `nonroot` (65532:65532) and read their files, which belong to
  root. See [Image user](#image-user).

## Architecture

### Crates

```mermaid
flowchart TD
    cli["potter (CLI)"]
    config["potter-config<br/>potter.toml, discovery, merge"]
    detect["potter-detect<br/>providers, claims, versions"]
    plan["potter-plan<br/>plan IR, canonical JSON, validation"]
    exec["potter-exec<br/>chain driver, executors, assembly, publish"]
    cache["potter-cache<br/>keys, local index, tenants"]
    supply["potter-supply<br/>lockfiles, SBOM, provenance, signing"]
    kiln["kiln crates<br/>oci, registry, store, image, erofs"]
    vmkit["vmkit<br/>sandbox"]

    cli --> config
    cli --> exec
    cli --> supply
    config --> detect
    config --> plan
    detect --> plan
    exec --> cache
    exec --> plan
    exec --> supply
    exec --> kiln
    exec --> vmkit
    cache --> plan
    supply --> detect
```

*The workspace crates and their dependencies; kiln and vmkit are pinned by git revision.*

### Planning

```mermaid
flowchart LR
    toml["potter.toml<br/>(optional)"] --> targets["Targets:<br/>declared, discovered or app"]
    repo["Repository files"] --> targets
    targets --> mode{"provider = none?"}
    mode -- yes --> explicit["Explicit target<br/>from potter.toml"]
    mode -- no --> claims["Every provider<br/>claims or passes"]
    claims --> select["Select one provider<br/>(or forced by provider =)"]
    select --> build["Provider builds the target<br/>and records decisions"]
    build --> merge["Merge potter.toml<br/>overrides"]
    explicit --> validate["Validate"]
    merge --> validate
    validate --> out["potter.plan/v1"]
```

*How a repository becomes a plan: detectors and `potter.toml` are both frontends to the same IR.*

### Building

```mermaid
flowchart LR
    plan["Plan"] --> order["Order targets<br/>(copy sources first)"]
    order --> keys["Key each step<br/>from the base down"]
    keys --> hit{"Local or<br/>remote hit?"}
    hit -- yes --> reuse["Reuse the layer"]
    hit -- no --> run["Run the step"]
    run --> ns["ns executor:<br/>vmkit sandbox"]
    run --> vm["vm executor:<br/>build microVM"]
    ns --> seal["Seal the diff<br/>into a layer"]
    vm --> seal
    reuse --> assemble["Assemble: run base,<br/>export, files, config"]
    seal --> assemble
    assemble --> budget["Apply the<br/>layer budget"]
    budget --> image["kiln image<br/>in KILN_HOME"]
```

*The build pipeline: only cache misses run, and both executors hand their layers to the same assembly.*

`potter build --executor ns` runs `run` steps in rootless Linux namespaces through vmkit's sandbox.
Each step gets an overlay of its base and earlier layers, a nested user namespace with no capability
over its network namespace, and seccomp. A step has no network unless the plan gives it one
(`network = true`), and then only through vmkit's egress policy, which refuses private addresses;
`--allow-egress <host|CIDR>` opens one, such as a package mirror's
([docs/kubernetes.md](docs/kubernetes.md#a-private-package-mirror)). Each step's diff is sealed into a
layer and recorded in the cache.

The image is the run base, the `export` paths, and the generated files, converted by kiln. Every
manifest carries the plan's labels and the annotations `dev.potter.port`, `dev.potter.process.<name>`
and `dev.potter.target` (the target's canonical hash).

Requirements for the namespace executor (Linux only):
- `newuidmap`/`newgidmap` (the `uidmap` package);
- a range of at least 65536 ids in `/etc/subuid` and `/etc/subgid`;
- `pasta`, `nft` and `ip`;
- vmkit's `vmkit-sandbox` helper (`$VMKIT_SANDBOX`, next to `potter`, or on `PATH`), with its
  AppArmor profile where Ubuntu restricts user namespaces.

The VM executor (`--executor vm`) runs steps in kiln's build mode. It boots one microVM per chain
segment with every layer attached as an erofs disk, and opens the network per step: a VM boots with a
NIC when any of its steps needs network, and egress is closed again for the steps that do not. The
executor class is part of every `run` step's key: VM builds look up VM entries only, while namespace
builds may reuse VM entries. Cache mounts are 8 GiB ext4 disks under `$POTTER_HOME/vm-mounts/<tenant>/`,
attached for the whole segment.

Requirements for the VM executor (Linux with KVM only):
- access to `/dev/kvm`;
- a VMM: Firecracker (the default) or Cloud Hypervisor (`--vmm cloud-hypervisor`, `$POTTER_VMM`), found
  through `$VMKIT_FIRECRACKER` / `$VMKIT_CLOUD_HYPERVISOR` or on `PATH`;
- vmkit's `vmkit-sandbox` helper and its AppArmor profile, as for the namespace executor;
- `pasta` and `nft` for steps with `network = true`;
- access to ghcr.io for the first build: potter fetches the vmkit kernel and the kiln-init that its
  kiln pins, by digest, into `$KILN_HOME`, and later builds use those copies. To boot others, or to
  build without that access, pass `--kernel` (`$POTTER_KERNEL`) and `--kiln-init` (`$POTTER_KILN_INIT`,
  a static binary speaking protocol version 3).

#### What a VM build step can't do

A step runs under kiln's step isolation, which is stricter than `docker build`:
- no `CAP_MKNOD`, so no device nodes;
- `/dev` is read-only with only `null`, `zero`, `full`, `random`, `urandom`, `tty`, `ptmx`, the `fd`,
  `stdin`, `stdout` and `stderr` links, and the `pts` and `shm` directories (no loop, fuse or block
  devices), and mounts are `nodev`;
- `/proc` is a writable clone of init's, except that `/proc/sys`, `/proc/sysrq-trigger`, `/proc/irq`,
  `/proc/bus` and `/proc/fs` are read-only (`sysctl -w` fails) and `kcore`, `keys`, `timer_list`,
  `sched_debug`, `acpi`, `scsi`, `latency_stats` and `timer_stats` are masked where present;
- `/sys` is read-only;
- no user namespaces: `unshare -U`, rootless podman or buildah and bubblewrap fail, and so does Chrome's
  sandbox (pass `--no-sandbox` to headless Chrome in build steps);
- only `user.*` (not `user.overlay.*`) and `security.capability` extended attributes reach a layer;
- exit 125 with a `kiln-init:` line means the step's own setup failed (a secret, cache or `/etc`
  target the image makes impossible), not the command.

`$POTTER_HOME` (default `~/.local/share/potter`) holds the cache index (`cache/<tenant>/index/`), the
pinned bases a registry has served each tenant (`cache/<tenant>/bases/`: these are not asked for again),
what each large layer holds (`listings/`), compressed layers' digests (`compressed/`),
unpacked layers (`unpacked/`), cache mounts (`mounts/<tenant>/`), VM cache disks (`vm-mounts/<tenant>/`) and tenant keys. Layer
blobs live in `$KILN_HOME`.

### Layer budget

```mermaid
flowchart TD
    start["Stack of n layers,<br/>b from the base,<br/>budget N"] --> fits{"n <= N?"}
    fits -- yes --> keep["Keep every layer"]
    fits -- no --> base["Merge the whole base<br/>into one composite"]
    base --> enough{"Fits now?"}
    enough -- yes --> done["Composite + steps"]
    enough -- no --> steps["Also merge the lowest<br/>step layers above the run base<br/>into one of their own"]
    steps --> done
```

*The composite policy: merging the base first keeps the composite shared by every image on that base,
and no merge crosses the run base, so every image stays rebaseable.*

Set the budget with `[target.<name>.image] max_layers` or `--max-layers` (3-128). The practical
ceiling is the VMM's device count: 13 layers for Firecracker on x86_64 with a network (potter warns
above it), 26 for Cloud Hypervisor, 88 for Firecracker on aarch64. potter steers kiln's own squash
and refuses the image (exit 4) if kiln merges a different number of layers than chosen.

### Image user

A detected app runs as `65532:65532` (`nonroot`, with the home `/home/nonroot`), by number so that
Kubernetes accepts it under `runAsNonRoot`. Its files belong to root and it can only read them, apart
from what its framework writes: Laravel `storage` and `bootstrap/cache`, Next.js `.next`, Rails `db`,
`log`, `storage` and `tmp`, Deno `.deno`. An app that writes elsewhere in its own directory, for example a SQLite file or uploads,
names the paths in `potter.toml`:

```toml
[target.app.image]
writable = ["data"]    # in the image, relative to its workdir, or absolute; created when missing
user = "1000:1000"     # another user; "root" for how images were before
```

- A target whose port is below 1024 runs as root unless `user` says otherwise. A PHP one's php-fpm
  workers then run as `www-data`, which owns the writable paths.
- Explicit plans (`provider = "none"`) run as root unless they set `user`. Dockerfile targets run as
  the Dockerfile says.

`potter plan --explain` shows the user and where it came from. The image has a small Debian: `sh` is
dash, the usual tools are busybox's, and there is no bash or apt. An explicit plan that needs those
in its image adds `os-full` to `run_catalog`.

### PHP and Laravel images

The `web` process of a PHP image is nginx on port 8080, with php-fpm behind it on a socket. php-fpm is
a *service* of that process: it starts first, nginx starts once the socket is there, and when either
exits the image stops.

- **In a kiln microVM**, kiln-init runs the services, from the image's `dev.kiln.services` label.
- **In an ordinary container** (`--output`: Docker, containerd, Kubernetes), the entrypoint is
  `/etc/potter/launch`, a shell script potter writes that does the same, passes the stop signal on and
  exits with the status of the process that ended.

A Laravel image also has the processes `worker` (`php artisan queue:work`, or Horizon) and `scheduler`
(`php artisan schedule:work`). Run them from the same image by replacing the entrypoint, which starts
neither nginx nor php-fpm:

```yaml
containers:
  - name: worker
    image: registry.example/app
    command: ["php", "artisan", "queue:work"]
```

The sockets, pid files and temporary files of nginx and php-fpm are in `/tmp`, so with a read-only root
filesystem mount something writable there and on Laravel's `storage`. Set `APP_KEY` and the rest of the
configuration in the environment: a `.env` file is not needed. `PHP_FPM_MAX_CHILDREN` (16) is the most
requests PHP serves at once. `[target.app.php] nginx_conf` and `fpm_pool` replace the two configurations;
the pool must listen on `/tmp/php-fpm.sock`.

### Cache and supply chain

```mermaid
flowchart LR
    subgraph build["potter build"]
        step["Step key"] --> local["Local index"]
        local -- miss --> remote["--cache-from"]
        remote -- miss --> run["Run and seal"]
        run --> push["--cache-to"]
    end
    subgraph publish["--output registry=ref"]
        img["Push image"] --> sbom["SPDX 2.3 SBOM<br/>(lockfiles in inputs)"]
        img --> prov["SLSA v1 provenance<br/>(plan hash, bases, layers)"]
        img --> sig["Signature over<br/>the manifest"]
    end
    build --> publish
    sbom --> verify["potter verify --key"]
    prov --> verify
    sig --> verify
    verify --> digest["repository@digest<br/>to deploy"]
```

*Remote cache lookups and publication; attestations are OCI referrers that `potter verify` checks.*

- **Remote cache:** `--cache-to <registry>[/<prefix>]` publishes every step of a chain (local hits
  too), and `--cache-from` looks up local misses there. `POTTER_REMOTE_CACHE` sets both. Entries live
  under `<prefix>/<tenant>/cache`, so tenants share nothing. Pulled layers are digest-verified and
  checked the way kiln ingests layers. A cache failure is a warning, never a failed build.
- **Graph:** targets build after the targets they copy from. A `potter.toml` step can be
  `copy = { from = "web", paths = ["/app/dist"], dest = "/srv/www", owner = "33:33" }` instead of
  `run`; it follows the placement rules of `COPY --from`.
- **`--affected <git-ref>`:** builds only the targets whose plan or inputs changed since the ref, plus
  what they copy from. The rest are reported `unchanged`.
- **Secrets:** `--secret id=<id>,src=<file>`, used by steps that list `secrets = ["<id>"]`. Each is
  mounted read-only at `/run/secrets/<id>` for that step only, never reaches a layer, enters the cache
  key as a tenant-keyed HMAC, and is redacted from logs (best effort).
- **Standard OCI output:** every `--output` writes an ordinary OCI image. The layers potter built are
  compressed (`--compression zstd`, or `gzip` for runtimes older than containerd 1.5, Docker 23 or
  Podman 3), a base's layers stay as they were published, and the config has the fields the kiln image
  cannot carry (`ExposedPorts`, `Healthcheck`, `Volumes`). `oci-archive=<file>` is a tar for
  `docker load`, `podman load` and `ctr image import` (`-` is stdout); `oci-layout=<dir>` is a layout
  directory, where the other images already in it are kept.
- **Publishing:** `--output registry=<ref>` (with exactly one `--target`) pushes the image and
  attaches an SPDX 2.3 SBOM, SLSA v1 provenance and, with `--sign-key`, a signature. The SBOM lists the
  base images, catalog layers and the packages of the lockfiles in the target's declared inputs
  (12 formats); nothing is guessed or scanned. Referrers are listed under the tag
  `sha256-<image digest hex>` (the OCI referrers tag schema), so any registry serves them.
- **Signing:** `--sign-key <pem>` signs all three as sigstore bundles (v0.3, ECDSA P-256). Without it
  the statements are attached unsigned and `potter verify` fails.
- **Verifying:** `potter verify <ref> --key <pub>` checks every attestation against the key, the image
  digest and the repository being verified (`--expect-tenant` and `--expect-builder` add those). It
  exits 3 when any check fails. Its last line is `<repository>@<digest>`: deploy that, not the tag.

## Command reference

```mermaid
flowchart LR
    potter["potter"] --> detect["detect PATH"]
    potter --> plan["plan PATH"]
    potter --> build["build PATH --executor ns|vm"]
    potter --> rebase["rebase IMAGE --executor ns|vm"]
    potter --> verify["verify IMAGE --key PUB"]
    potter --> key["key generate DIR"]
    detect -.-> plan
    plan -.-> build
    key -.-> build
    build -.-> rebase
    build -.-> verify
```

*The CLI commands in the order a typical workflow uses them.*

| Command | What it does |
|---|---|
| `potter detect [PATH]` | Lists each provider's claim on `PATH` with its evidence, and the chosen one |
| `potter plan [PATH] [--target T] [--json \| --explain] [--max-layers N]` | Prints the plan; `--json` prints canonical `potter.plan/v1`; `--explain` shows where every decision came from |
| `potter build [PATH] --executor ns\|vm [options]` | Builds images into `$KILN_HOME` (see below) |
| `potter build -f Dockerfile [--stage S] [--build-arg K=V]... PATH --executor ns\|vm` | Builds a Dockerfile with `PATH` as the context, instead of detecting; `potter plan -f` prints its plan. Resolves the base images through the registry |
| `potter rebase IMAGE --executor ns\|vm [--base REF] [--tag NAME] [--json]` | Swaps a built image's run base for a patched one without rebuilding it, or refuses with the reason ([docs/rebase.md](docs/rebase.md)) |
| `potter verify IMAGE --key PUB [--expect-tenant T] [--expect-builder B]` | Checks a pushed image's SBOM, provenance and signature |
| `potter key generate DIR` | Writes `DIR/potter.key` (0600, PKCS#8 P-256) and `DIR/potter.pub` |

`potter build` options:

| Option | Meaning |
|---|---|
| `--executor ns\|vm` | Required. `vm` boots the pinned kernel and kiln-init unless `--kernel` or `--kiln-init` (`$POTTER_KERNEL`, `$POTTER_KILN_INIT`) name others; `--vmm firecracker\|cloud-hypervisor` picks the VMM (default `firecracker`) |
| `--target T` | Only build these targets (repeatable; default all) |
| `--tag REF` | Tag the image (default `potter/<target>:latest`); needs exactly one `--target` |
| `--tenant ID` | Whose cache this build uses (default `local`) |
| `--tenant-key-file F` | The tenant's 32-byte cache key, raw or hex (default: kept in `$POTTER_HOME`) |
| `--no-cache` | Run every step, ignoring the cache |
| `--jobs N` | How many of a target's stages build at once (default: the CPUs, or half of them with `--executor vm`) |
| `--cache-from`, `--cache-to` | Remote cache `<registry>[/<prefix>]` (default `$POTTER_REMOTE_CACHE`) |
| `--affected REF` | Only build targets that changed since a git ref |
| `--secret id=ID,src=FILE` | A build secret for steps that mount it |
| `--max-layers N` | Layer budget for every target (3-128), over `potter.toml` |
| `--progress auto\|plain\|json` | `json`: one event per line on stdout ([event schema](docs/plan-format.md#progress-events---progress-json-spec-11)) |
| `--output registry=REF` | Push the image with its attestations; needs exactly one `--target` |
| `--output oci-archive=FILE`, `--output oci-layout=DIR` | Write a standard OCI image to a tar (`-` is stdout) or a layout directory; `--output` is repeatable and needs exactly one `--target` |
| `--compression zstd\|gzip` | How `--output` compresses the layers potter built (default `zstd`) |
| `--sign-key PEM` | Sign the pushed image and attestations; needs `--output` |
| `--builder-id ID`, `--source-revision REV` | Recorded in provenance (defaults: `https://potter.dev/builder/local`, the checkout's `HEAD`) |

### Exit codes

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | a build step failed, the build output exceeded its limits, or a rebase was refused |
| 2 | usage, config, plan or detection error (including a missing path, and features a later milestone ships) |
| 3 | a sandbox violation (a hostile layer or step output), or a failed `potter verify` |
| 4 | infrastructure: I/O, the registry, a missing prerequisite, no executor chosen |

## How potter relates to kiln and vmkit

potter is one of three projects. The dependency direction is potter -> kiln -> vmkit; nothing depends
upward.

| Project | Role |
|---|---|
| [vmkit](https://github.com/AlfonsoCampodonico/vmkit) | microVM toolkit: Firecracker and Cloud Hypervisor behind one trait, the unprivileged sandbox, networking |
| [kiln](https://github.com/AlfonsoCampodonico/kiln) | The image format (erofs layers plus init), OCI conversion, the store and registry client, and `kiln run` |
| potter | Source to kiln image: detection, the plan, executors, cache and supply chain |

potter uses kiln's crates (`kiln-oci`, `kiln-registry`, `kiln-store`, `kiln-image`, `kiln-erofs`) to
resolve bases, store blobs, push and pull, and convert the assembled OCI image into a kiln image. It
uses vmkit's sandbox to run namespace-executor steps. Both are pinned by git revision in
`crates/*/Cargo.toml`.

## Testing

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

- Detector tests live in `crates/potter-detect/tests/`; planning tests snapshot the plan of each
  sample project under `fixtures/` with insta (`crates/potter-config/tests/snapshots/`; review
  changes with `cargo insta review`).
- `potter rebase` through kiln's real conversion and rebase: `crates/potter-exec/tests/rebase.rs`
  (no namespaces needed), and end to end in `crates/potter/tests/rebase.rs`.
- End-to-end namespace builds (`crates/potter/tests/sandboxed.rs`, `build.rs`, `rebase.rs`) skip without
  `VMKIT_SANDBOX`; set `POTTER_REQUIRE_SANDBOX_TESTS=1` to make a missing sandbox fail instead.
- Builds of detected projects from real upstream images run only with `POTTER_TEST_NETWORK=1`.
- Layer-budget timings: `cargo test --release -p potter-exec --test layer_budget -- --ignored --nocapture timings`.

CI ([.github/workflows/ci.yml](.github/workflows/ci.yml)) runs fmt, clippy and tests on Ubuntu and
macOS, plus a sandbox job that builds vmkit's sandbox helper at the pinned revision and runs the
end-to-end builds, and a job that builds projects with [deploy/job.yaml](deploy/job.yaml) on k3s.

## Repository layout

```text
crates/
  potter/          CLI (main.rs, render.rs) and end-to-end tests
  potter-plan/     plan IR, canonical JSON, hashing, validation, layer budget limits
  potter-detect/   providers, claim selection, version parsing
  potter-config/   potter.toml, target discovery, overrides, planning pipeline
  potter-cache/    cache keys, local index, tenants
  potter-exec/     chain driver, namespace and VM executors, assembly, remote cache, publish, attest
  potter-supply/   lockfile parsers, SBOM, provenance, sigstore signing
docs/              user docs, plan schema, design spec and plans
fixtures/          sample projects used by the tests
```

## Documentation

See [docs/README.md](docs/README.md) for the full index.

- [Plan format](docs/plan-format.md): the plan, `potter.toml` keys, cache keys, remote cache entries,
  progress events, annotations, attestations
- [Layer budget](docs/layer-budget.md): the device ceiling, composite policy and measurements
- [Plan JSON Schema](docs/schema/potter.plan.v1.json)
- [Design spec](docs/superpowers/specs/2026-10-04-potter-design.md)
- [Roadmap](docs/superpowers/ROADMAP.md) and [handoff notes](docs/superpowers/HANDOFF.md)
- [Implementation plans](docs/superpowers/plans/)

## License

Apache-2.0. See [LICENSE](LICENSE).

# potter P5a: the Dockerfile frontend — design

**Status:** draft for approval, 2026-12-05. Extends the potter design spec (`2026-10-04-potter-design.md`, rev 1.8) §6.3; this document becomes spec rev 1.9 once approved.

## Intent

`potter build -f Dockerfile .` builds real-world Dockerfiles into kiln images, on both executors, with the filesystem `docker buildx` would produce. potter is the only Dockerfile implementation in the project family (spec §2): kiln's own Dockerfile backend is cancelled, and `kiln build --builder potter` will delegate to this frontend. P5 is the last feature milestone before the daemon (P7).

P5 is split in two so working Dockerfile builds merge sooner:

- **P5a (this document):** parser, lowering, the IR and executor changes lowering needs, the CLI, six fixtures checked against committed buildx snapshots.
- **P5b (later):** a live `docker buildx` oracle job in CI, the BuildKit parser test corpus, `cargo-fuzz` on the lexer and parser, `ADD <local archive>`, and the handoff of the CLI contract to kiln's session for `--builder potter`. P5b adds proof and edge cases, not new design.

## Goals

- Parse the Dockerfile syntax spec §6.3 lists: the `# syntax=` directive (default syntax only), `# escape=`, line continuations, heredocs (`<<EOF`, `<<-EOF`, quoted delimiters), JSON and shell forms, ARG/ENV expansion (`$v`, `${v}`, `${v:-x}`, `${v:+x}`, `${v-x}`, `${v+x}`), global ARGs before the first FROM, and `.dockerignore`.
- Lower every instruction a common Dockerfile uses: `FROM` (with `AS`, `--platform`), `ARG`, `ENV`, `RUN` (with `--mount=type=cache|secret|bind`, `--network=none|default`), `COPY` (context, `--from=<stage|image>`, `--chown`, `--chmod`, `--link`, `--exclude`, heredoc sources), `ADD` of local non-archive files (same as `COPY`), `WORKDIR`, `USER`, `SHELL`, `LABEL`, `EXPOSE`, `ENTRYPOINT`, `CMD`, `STOPSIGNAL`, `HEALTHCHECK`, `VOLUME`.
- Multi-stage builds: only stages the chosen stage needs (through `FROM <stage>`, `COPY --from` and bind mounts) are built, as in BuildKit.
- The image is the chosen stage's whole filesystem, with a Docker-compatible image config (base config inherited, then the stage's instructions).
- Both executors (`ns` and `vm`) run Dockerfile builds.
- Six fixtures in CI, each checked against a committed snapshot of the buildx-exported filesystem.

## Non-goals (P5a)

- The live buildx oracle, the BuildKit corpus and fuzzing (P5b).
- `ADD <local archive>` extraction (P5b; refused in P5a with exit 2 naming P5b).
- `kiln build --builder potter` (kiln's session, after P5b hands over the contract).
- Dockerfile targets in `potter.toml` or picked up by detection. A Dockerfile builds only through `-f`; detection keeps ignoring Dockerfiles, so existing repos build exactly as before.
- Cross-platform builds. `--platform` is accepted only when it equals the build's platform.
- `ONBUILD` in the Dockerfile itself (refused), BuildKit frontends other than the default syntax, `RUN --security=insecure`, `RUN --mount=type=tmpfs` (refused; tmpfs could follow in P5b).

## Anti-goals

- A Dockerfile must never make the host fetch a URL, clone a repository, reach an SSH agent, or read a file outside the build context (spec P8, P10). Every such form is refused at plan time with exit 2 and the Dockerfile line.
- A Dockerfile build must not change how detected or `potter.toml` targets build, or their cache keys. All IR additions default to today's behaviour.
- No silent divergence from Docker: what potter can't do the way Docker does, it refuses with a message naming the line.

## Constraints

- The plan IR (`potter.plan/v1`) stays one schema. New fields are optional with defaults equal to today's behaviour, so existing plans hash identically.
- **Bases resolve at plan time (decided by Alfonso).** `potter plan -f` and `potter build -f` resolve every `FROM <image>` and `COPY --from=<image>` to a digest and fetch its image config (a few KB, cached under `$POTTER_HOME`), as spec §6.3 already says. The plan carries the digests, so its hash pins the exact bases. Planning a Dockerfile therefore needs the registry, as `docker build` does; detected and `potter.toml` targets stay offline.
- Lowering is pure given those configs: Dockerfile text, `.dockerignore`, build args, the stage name and the resolved base configs go in, a plan comes out. It reads no files and makes no requests itself (P9); the CLI fetches the configs first.
- Exit codes and error classes as spec §11/§12; every repo-derived string is sanitised in diagnostics.
- New crate `potter-dockerfile` (spec §4) depends only on `potter-plan`.

## Approaches

Considered for the overall shape:

1. **All of P5 at once.** Matches the spec, but the largest milestone since P4 with nothing merging for a long time.
2. **P5a/P5b split (picked by Alfonso).** Working builds merge first; the live oracle, corpus and fuzzing follow without changing behaviour.
3. **Single-stage slice for kiln first.** Fastest unblock for kiln, but multi-stage is the common case and the lowering would be redone.

Considered for where the base image's config comes from (it's needed at plan time for `ENV PATH=…:$PATH`, a relative `WORKDIR`, or a relative `COPY` dest):

1. **Resolve `FROM` at plan time (picked by Alfonso).** As spec §6.3 says; lowering stays pure over the fetched configs; planning needs the registry.
2. **Expand at build time.** Offline planning, but template semantics in Meta, Inputs and cache keys, and a printed plan that doesn't show what runs.
3. **Refuse those forms.** Rejects a large share of real Dockerfiles.

Considered for how stages appear in the plan:

1. **Named stage chains inside a target (picked).** `Target.stages: {name: Chain}`; `Base::Stage` and `CopySource::Stage` name them. This is what spec §5.1/§6.3 describes, and it reuses the target-graph ordering `copy_from` already has.
2. **Each stage as a hidden target.** No IR change, but stages would leak into `--target`, `--affected`, image output and progress as if they were images.

Also considered: writing the frontend in Limen as a pure plan-emitting program. Rejected by Alfonso in favour of Rust: a second toolchain for potter and kiln, and a plan crossing a process boundary.

## Design

### 1. Crate `potter-dockerfile`

- `parse(text) -> Dockerfile`: a lexer and parser producing instructions with their line numbers, flags, and arguments in JSON or shell form; heredocs attached to the instruction that opens them. Parse errors are exit 2 with the line.
- `bases(&Dockerfile, &LowerOptions) -> Vec<String>`: the image references lowering needs (after ARG expansion in `FROM`), for the CLI to resolve.
- `lower(&Dockerfile, &LowerOptions, &BaseConfigs) -> Result<Target>`: `LowerOptions { name, root, build_args, stage: Option<String>, platform, dockerignore: Option<String> }`; `BaseConfigs` maps each reference to its digest and OCI config (`Env`, `WorkingDir`, `User`, `Entrypoint`, `Cmd`, `ExposedPorts`, `Labels`, `StopSignal`, `Healthcheck`, `Volumes`, `OnBuild`).
- Because the base config is known, lowering tracks the full stage state itself: every `Run` gets its explicit `workdir`, `user` and complete `env` (base env, then ENV, then the step's ARGs), a relative `WORKDIR` or `COPY` dest resolves against the real working directory, and `$PATH`-style references expand against the base's values.
- Variable expansion follows BuildKit: ARG scope per stage, global ARGs only visible in `FROM` unless redeclared, ENV persisting within a stage, predefined ARGs (`TARGETPLATFORM`, `TARGETOS`, `TARGETARCH`, `TARGETVARIANT`, `BUILDPLATFORM`, `BUILDOS`, `BUILDARCH`, the proxy ARGs) set from the build platform. A `--build-arg` that no ARG declares is a warning, as in Docker.
- Lowering never reads files other than its inputs.

### 2. IR changes (`potter-plan`)

All additive, defaults keep today's plans byte-identical.

- **`Target.stages: BTreeMap<String, Chain>`** (default empty, omitted when empty). `Base::Stage { name }` and `CopySource::Stage(name)` refer to these, within the same target. Unnamed Dockerfile stages are named by index (`"0"`, `"1"`, …); named ones by their lowercased name. Validation: names match the step-name rule, every reference resolves, no cycles, and a stage name doesn't collide with an index name.
- **`Step::Inputs`** gains:
  - `layout: tree | docker` (default `tree`, today's behaviour). `docker` places sources the way `COPY` does: a file goes to `dest` (or inside it when `dest` ends in `/` or there are several sources); a directory's *contents* go to `dest`; a wildcard's matches are each placed as their own source. Sources are paths or globs relative to the context root.
  - `ignore: potter | docker` (default `potter`, today's default excludes plus `.potterignore`). With `docker`, there are no default excludes and no `.potterignore`; `exclude` holds the `.dockerignore` patterns (with `!` and `.dockerignore` matching rules) followed by the instruction's `--exclude` patterns. Lowering copies the `.dockerignore` patterns into the plan, so a printed plan builds on its own and the patterns feed the plan hash and `--affected`. `COPY vendor/ …` works as in Docker. Context `Bind` mounts apply the same patterns.
  - `mode: Option<u32>` (`--chmod`), applied to every copied entry, as `CopyFrom.mode` does.
  - `owner` accepts names (`user`, `user:group`), resolved against the stage's `/etc/passwd` and `/etc/group` at build time, as `Run.user` already is.
  - Under `layout: docker`, a symlink whose target leaves the root is copied as a symlink (never followed), as Docker does. It is still refused under `tree`.
- **`Step::CopyFrom`** gains globs in `paths` (matched in the source filesystem), names in `owner`, and sources from an image: `CopySource::Image { reference, digest? }` for `COPY --from=<image>`, resolved like `Base::Oci`.
- **`Step::Run`** gains `binds: [Bind { from: context | stage(name) | image, source, target }]`, read-only, visible to that step only. `workdir` and `user` stay required: lowering fills them from the stage state it tracks.
- **`Step::Meta`** is unchanged in meaning (env into the chain env). Lowering emits it for `ENV`, so later steps' keys chain through it; `WORKDIR` additionally emits a step that creates the directory, as Docker does (the builder picks how: a `Write` of an empty directory is enough).
- **`Step::Write { name, files: [GeneratedFile], owner }`**: a host-built layer of inline files, for `COPY <<EOF /path`.
- **`ImageConfig`** gains optional `entrypoint`, `cmd`, `exposed_ports`, `healthcheck` and `volumes`. Lowering fills the whole `ImageConfig` from the chosen stage's final state (base config, then the stage's instructions), and leaves `processes` empty. When `entrypoint` or `cmd` is set, the OCI config's `Entrypoint` and `Cmd` come from them instead of from a process. Config `Labels` include `config.labels` (today they go only to manifest annotations; for Dockerfile images they go to both). Dockerfile images use the whole-chain image path that exists today (no `export`, `image.base == build.base`).
- The OCI config must match buildx's in meaning, not bytes: same env set, same entrypoint, cmd, workdir, user, labels, ports, stop signal, healthcheck and volumes. Env is a `BTreeMap`, so order differs; that's accepted. What kiln's conversion keeps from those is kiln's contract, unchanged here.

### 3. Lowering rules

- Each stage becomes a chain: `FROM <image>` → `Base::Oci` with the digest resolved at plan time; `FROM <stage>` → `Base::Stage`; `FROM scratch` → an empty base (`Base::Oci` with a reserved `scratch` reference that the executor treats as no layers and an empty config).
- The chosen stage (`--stage`, else the last) is the target's `build` chain; its ancestors and `COPY --from`/bind sources are `stages`. Stages nothing reaches are dropped, as BuildKit skips them.
- `RUN` → `Run` with the stage's current `workdir` and `user`, and its env plus the expanded ARGs in `env` (ARGs are not persisted to the image). Shell form → `Command::Shell`, or `Command::Argv([...shell, script])` after a `SHELL`. Heredoc `RUN <<EOF` → the heredoc as the script (or as a file run by the named interpreter for `RUN <<EOF python3`).
- `--mount=type=cache` → `CacheMount` (`id` defaults to the target path, normalised to a valid id; `sharing=shared|private|locked` are all treated as `exclusive`, with a warning for `shared`); `type=secret` → `SecretRef` (`required=false` allowed when the secret isn't supplied: the mount is skipped); `type=bind` → `Bind`; `type=ssh`, `type=tmpfs` → refused.
- `COPY <src>… <dest>` → `Inputs { layout: docker, ignore: docker, include: srcs, dest, owner, mode, exclude }`; a relative `dest` is joined to the current WORKDIR at plan time. `--link` is accepted and has no effect (every potter layer is already independent of the layers below). `COPY --from` → `CopyFrom`. `ADD <local non-archive>` → as `COPY`. `ADD` of a URL or git source → refused (P10). `ADD` of a local archive → refused in P5a, naming P5b.
- `ENV`, `WORKDIR`, `USER`, `LABEL`, `EXPOSE`, `ENTRYPOINT`, `CMD`, `STOPSIGNAL`, `HEALTHCHECK`, `VOLUME` → `Meta`. `WORKDIR` also creates the directory, as Docker does (see `Meta` above).
- `ONBUILD` → refused. A base image whose config carries `OnBuild` triggers is refused at build time (spec §6.3).
- `MAINTAINER` → a `maintainer` label, as Docker does.
- The target is named by `--target` when given, else `app`. Its `root` is the context path, `provider` is `dockerfile`.

### 4. Executor changes (`potter-exec`)

- Stage chains execute like build chains; the existing graph orders them before the steps that use them, and each stage's result is cached and reused across targets in the same build.
- `Base::Stage` stacks the named stage's layers and config; `CopySource::Stage` reads its merged view (the same code as `CopySource::Target`).
- `Inputs` with `layout: docker` / `ignore: docker`; `Write` steps; name owners on `Inputs` and `CopyFrom` (an owner name means the VM executor ends the segment before the step, as it already does).
- `Bind` mounts: on `ns`, a read-only bind of a host-built directory (context sources) or the stage's merged view; on `vm`, a read-only ext4 disk built from the same source with `mkfs.ext4 -d`, attached as a step mount (kiln's `StepMount.read_only`), counted in the device budget.
- Image assembly writes the new `ImageConfig` fields into the OCI config.
- `Base::Oci` with a digest from the plan is used as is (no re-resolution at build time).

### 5. CLI

- `potter plan` and `potter build` take `-f <Dockerfile>`, `--stage <name>` and repeated `--build-arg K=V` (and `--build-arg K` to take it from the environment, as Docker does). `PATH` is the build context.
- With `-f`, the Dockerfile is the only target; `potter.toml` and detection are not consulted. `--stage` or `--build-arg` without `-f` is exit 2.
- `.dockerignore` is read from the context root (or `<Dockerfile>.dockerignore` beside the Dockerfile, which wins, as BuildKit does).
- `potter detect` and `--affected` are unchanged; `--affected` with `-f` treats the Dockerfile and `.dockerignore` as inputs of the target.

### 6. Fixtures and snapshot checks

- `fixtures/dockerfile/<name>/`, six fixtures: the four spec §14.1 names (a multi-stage Go build, a Laravel Dockerfile with `--mount=type=cache`, a heredoc-heavy file, one with secrets), plus a Node build using `RUN --mount=type=bind` and a static binary on `FROM scratch`. (The spec's "Dockerfiles already in the detector fixtures" don't exist; these two replace them.)
- `scripts/dockerfile-snapshot.sh <fixture>` builds the fixture with `docker buildx --output type=oci` and writes `expected.fs` (one line per path with type, mode, uid:gid, size, SHA-256 and link target, sorted) and `expected.config.json` (the normalised image config). Snapshots are generated in this milestone and committed.
- A Linux CI test builds each fixture with potter (`ns`; `vm` in the KVM job), writes the same files, and compares. Tolerated: mtimes; permission bits of context files beyond the exec bits (git only tracks the exec bit, so a checkout's other bits follow its umask; this tolerance is new and is recorded in spec §14.3). As built, potter keeps the context's raw modes, as buildx does, rather than normalising them to 0644/0755 (spec §9.2), so layer digests depend on the checkout's modes. Ownership is compared exactly: a `COPY` without `--chown` lowers to owner `0:0`, as Docker does, so `--chown` and name owners are checked by the snapshots.
- Base images in the fixtures are pinned by digest so snapshots stay valid.

### 7. Docs

- Spec rev 1.9: §5.1 IR additions, §6.3 lowering detail, §11 CLI flags, §14.3 tolerance.
- `docs/plan-format.md`: the new fields and step.
- HANDOFF.md: P5a section; P5b scope.

## Left to the builder

- Internal structure of the lexer and parser, error message wording (within the "name the line" rule).
- How the chain-state struct is shaped and how `Meta` fields fold into it.
- Exact naming normalisation for cache ids derived from a target path.
- Where a `RUN <<EOF python3` heredoc's script file goes, and step naming.
- Test organisation, as long as each lowering rule and each refusal has a test.

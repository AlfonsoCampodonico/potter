# potter plan format (`potter.plan/v1`)

A plan is what `potter plan --json` prints and what `potter build` executes. The JSON Schema is
[`docs/schema/potter.plan.v1.json`](schema/potter.plan.v1.json), generated from the Rust types and
checked in CI.

## Canonical form and hashing

- Plans are serialised as RFC 8785 (JCS) canonical JSON: object keys are sorted by UTF-16 code
  units, there is no insignificant whitespace, and strings are escaped as ECMAScript does.
  Floats are rejected.
- A node's hash is SHA-256 over its canonical bytes, written `sha256:<hex>`.
- A step's hash, used for cache keys, ignores its `name` and `timeout_secs`.
- The plan hash ignores every `timeout_secs`.

## Shape

- `targets[]`: `name`, `root` (relative to the repo), `provider`, `stages?` (named chains),
  `build` (a chain), and `image`.
- `build.base`, one of:
  - `{kind: "catalog", layers: [{name, version?}]}`: layers of the signed catalog by name and line,
    resolved to digests at build time ([catalog.md](catalog.md)). A base that names a PHP layer
    the catalog does not have is lowered through the stopgap instead;
  - `{kind: "oci", reference, digest?}`;
  - `{kind: "stage", name}`: the final state of `stages.<name>` of the same target.
- `build.steps[]`, internally tagged by `kind`:
  - `inputs` `{name, include[], exclude[], dest, owner, layout?, ignore?, mode?, unpack?}`: a host-built
    layer of exactly the globbed source files. A step only ever sees the inputs declared by
    itself and its ancestors.
  - `run` `{name, command: {argv: […]} | {shell: "…"}, env, workdir, user, network, cache_mounts[], secrets[], binds[]?, timeout_secs?}`.
  - `copy_from` `{name, from: {stage: name} | {target: name} | {image: {reference, digest?}}, paths[], dest, owner, mode?}`.
  - `apt` `{name, packages[], snapshot}` and `meta`.
  - `write` `{name, dirs[], files[{path, content, mode, name_in_dir?}], owner}`.
- `image`:
  - `base`;
  - `runtime_steps[]` (apt only);
  - `export[]` `{path, dest, exclude[]}`, read from the build chain's final state;
  - `files[]` `{path, content, mode}`;
  - `config` `{env, workdir, user, labels, port?, stop_signal?, entrypoint?, cmd?, exposed_ports?, healthcheck?, volumes?}`;
  - `processes` `{name: {command[], workdir?, env}}`;
  - `services` `{process: [{name, command[], ready: {unix: path} | {tcp: port} | "none", stop_signal}]}`;
  - `max_layers?`: the layer budget, 3-128. When it's absent the budget is 10, and the key is left
    out of the canonical form, so the hash doesn't change. See [layer-budget.md](layer-budget.md).

- An owner (`inputs`, `copy_from` and `write`) is `uid:gid`, `uid`, `name`, `name:group`,
  `uid:group` or `name:gid`. Names follow the rules of a `run` step's `user`
  (`[a-z_][a-z0-9_-]{0,31}`) and resolve against the chain's `/etc/passwd` and `/etc/group` at
  build time; ids go up to 2^31-1.

## Dockerfile additions

Each of these is additive: at its default it is left out of the plan, so plans that don't use it
serialise and hash as before.

| Field | Default | Meaning |
|---|---|---|
| `targets[].stages` `{name: chain}` | empty | Chains that `{kind: "stage", name}` bases, `copy_from` `{stage: name}` and `run` binds `{stage: name}` refer to, within the same target. Names match the step-name rule; unnamed Dockerfile stages are named by index (`"0"`, `"1"`, …), named ones by their lowercased name. Every reference must resolve, and the stages may not form a cycle. |
| `inputs.layout` | `tree` | `tree` keeps each file's path relative to the target root. `docker` places sources the way `COPY` does: a file goes to `dest` (or inside it when `dest` ends in `/` or there are several sources), a directory's contents go to `dest`, and each match of a wildcard is placed as its own source. Sources are paths or globs relative to the context root. Under `docker`, a symlink whose target leaves the root is copied as a symlink, never followed; `tree` still refuses it. |
| `inputs.ignore` | `potter` | `potter` applies the default excludes and `.potterignore`, then `exclude`. `docker` applies no default excludes and no `.potterignore`: `exclude` holds the `.dockerignore` patterns (with `!` and `.dockerignore` matching rules), then the instruction's `--exclude` patterns. The patterns live in the plan, so a printed plan builds on its own and they feed the plan hash and `--affected`. |
| `inputs.mode` | none | `COPY --chmod`: applied to every copied entry, as `copy_from.mode` is. At most `0o7777`. |
| `inputs.unpack` | none | `ADD`, `docker` layout only: a source file that is a tar archive by its content (plain, gzip, bzip2, xz or zstd, whatever its name) is unpacked into `dest`, which is then always a directory; any other source is copied as without `unpack`. `archive_owner` keeps the owners the archive names, `step_owner` (`ADD --chown`) gives every entry the step's `owner`. `mode` does not apply to the entries. |
| `copy_from.from` `{image: {reference, digest?}}` | — | `COPY --from=<image>`, resolved like an `oci` base. |
| `run.binds[]` `{from, source, target, exclude[]?}` | empty | Read-only mounts visible to that step only (`RUN --mount=type=bind`). `from` is `"context"` (`source` relative to the target root, without `..`; `exclude` holds the `.dockerignore` patterns, matched with its rules), `{stage: name}` or `{image: {reference, digest?}}` (`source` absolute in that filesystem). `target` is absolute. |
| `write` step | — | A host-built layer of directories (`dirs`, absolute) and inline files (`files`, absolute paths, modes at most `0o7777`), for `COPY <<EOF /path` and the directory `WORKDIR` creates. A file whose `path` is a directory below goes inside it as `name_in_dir` (`COPY <<EOF /etc` puts `/etc/EOF`); without `name_in_dir` that is a plan error, never a replaced directory. |
| `config.entrypoint`, `config.cmd` | none | When either is set, the OCI config's `Entrypoint` and `Cmd` come from them instead of from a process. |
| `config.exposed_ports[]` | empty | `"<port>/<tcp\|udp\|sctp>"`, port 1-65535. |
| `config.healthcheck` `{test[], interval_ns?, timeout_ns?, start_period_ns?, start_interval_ns?, retries?}` | none | The OCI healthcheck. `test` starts with `NONE`, `CMD` or `CMD-SHELL`; durations are nanoseconds. |
| `config.volumes[]` | empty | Absolute paths. |
| `config.workdir`, `config.user` | required | May be the empty string: a Dockerfile image with no `WORKDIR` or `USER` anywhere, which leaves them to the runtime's defaults. A non-empty `workdir` is still absolute. |

## potter.toml

| Key | Meaning |
|---|---|
| `[target.<name>]` `root`, `provider`, `port` | Build root (relative); force a provider (`php`, `laravel`, `node`, `bun`, `deno`, `static`, `python`, `ruby`, `go`, `rust`, or `none` for an explicit plan); listen port. |
| `[target.<name>.runtime]` `php`, `node`, `bun`, `deno`, `python`, `ruby`, `go`, `rust`, `extensions` | Version lines and extra PHP extensions. Always wins over detection; a line the catalog does not have is refused at plan time (exit 2). |
| `[target.<name>.php]` `nginx_conf`, `fpm_pool`, `octane_server`, `port` | Replace the generated configs (repo-relative files; the pool must listen on `/tmp/php-fpm.sock`); pick the Octane server; port alias. |
| `[target.<name>.node]` `package_manager` | `npm`, `pnpm`, `yarn` or `bun`; its lockfile must exist. pnpm and yarn are installed from npm at the version in package.json (`packageManager`, whose hash is checked, or `devEngines.packageManager`), else at one that reads the lockfile's format. They are not in the image: `start` runs with `node --run`, and yarn's Plug'n'Play is replaced by `node_modules`. |
| `[target.<name>.python]` `package_manager`; `[target.<name>.python.django]` `collectstatic` | `uv`, `poetry`, `pipenv` or `pip` (its lockfile must exist); turn Django's `collectstatic` step off. |
| `[target.<name>.steps.<step>]` `run`, `inputs`, `skip`, `after`, `network`, `cache`, `secrets` | Override a detected step; with `after`, insert a new one. `cache` ids mount at `/cache/<id>`; `secrets` ids (from `potter build --secret`) mount read-only at `/run/secrets/<id>`. |
| `[target.<name>.steps.<step>]` `copy = { from, paths, dest, owner?, mode? }` | Instead of `run` (explicit plans): copy paths out of another target's build, with the placement rules of `COPY --from`. |
| `[target.<name>.process.<process>]` `cmd` | Replace a process (drops its services). |
| `[target.<name>.build]` `commands` | Appended build steps `user-build-<n>`. |
| `[target.<name>.deploy]` `commands` | A `deploy` process the platform runs once before rollout. |
| `[target.<name>]` `export` | Extra paths in the image: relative to the target root (copied under the image workdir, e.g. `/out/data` for Go/Rust) or absolute. Explicit plans default to `/app`. |
| `[target.<name>.base]` `catalog`/`oci`, `run_catalog`/`run_oci` | Explicit plans only. |
| `[target.<name>.image]` `max_layers` | The most layers the image may have: 3-128, default 10. Over it, the bottom layers merge into one composite, the base's first, never across the run base's top. `potter build --max-layers` overrides it for every target. Above 13 (Firecracker on x86_64), potter warns. See [layer-budget.md](layer-budget.md). |
| `[target.<name>.image]` `user` | The user the image runs as, a name or an id, optionally with `:group`. Detected targets default to `65532:65532`, ports below 1024 to `root`, explicit plans to `root`. |
| `[target.<name>.image]` `writable` | Paths in the image that belong to that user, relative to the workdir or absolute, on top of those the framework writes. Created when missing. An `image-permissions` step at the end of the build sets them, and makes the other files readable by all. |
| `discover` (top level) | `false` turns off zero-config monorepo targets (directories with their own manifest when the root has none). Declared `[target.*]` entries otherwise merge over discovered ones. |
| `[apt]` `build`, `runtime`, `snapshot` | Debian packages from a pinned snapshot.debian.org date. |

`potter plan --explain` prints where every decision came from: what a detector found (with its
evidence), a potter.toml key, or a default.

## Cache keys (spec §8.1)

A chain's root key is `SHA-256("potter.cache/v1/base" ‖ len ‖ base manifest digest)`. Each step's key is SHA-256 over `"potter.cache/v1"`, then each of these fields as an 8-byte big-endian length followed by its bytes:

1. the parent key (the previous step's, or the root);
2. the step hash (the JCS of the step without `name` and `timeout_secs`);
3. the inputs digest (an `inputs` step's layer, `sha256:…`, else empty);
4. the SHA-256 of the JCS of the effective environment when the step runs (the base image's `Env`, then `meta` steps, then the step's own `env`);
5. the secrets HMAC (empty when the step mounts no secrets; see below);
6. the platform (`linux/arm64`);
7. the executor class (`ns` or `vm`);
8. the potter major version (`1`).

The local index (`$POTTER_HOME/cache/<tenant>/index/<key-hex>`) maps a key to `{"layer": "sha256:…" | null, "class": "ns" | "vm", "created": <unix seconds>, "potter": "<version>"}`. A layer is an uncompressed OCI tar blob in `$KILN_HOME`; an entry whose blob is gone is a miss.

## Secrets in keys (spec §5.4)

A step's secrets field (item 5 above) is `HMAC-SHA256(tenant_key, id ‖ 0x00 ‖ value)` for each secret it mounts, concatenated in id order. The tenant key is 32 random bytes in `$POTTER_HOME/tenants/<tenant>/key`. The values themselves never enter a key, a layer or the index.

## Remote cache entries (spec §8.3)

An entry is an OCI image manifest tagged `<key-hex>` in the repository `<prefix>/<tenant>/cache` of the cache registry.
- `artifactType` is `application/vnd.potter.cache.v1+json`.
- Its config, of type `application/vnd.potter.cache.config.v1+json`, is `{"class": "ns" | "vm", "potter": "<version>", "parent": "<parent key hex>"}`.
- Its one layer (none for steps without a layer) is the step's uncompressed tar, `application/vnd.oci.image.layer.v1.tar`.

On pull, blobs are digest-verified, and the layer must pass kiln's layer ingest before it is used.

## Progress events (`--progress json`, spec §11)

One JSON object per line on stdout, with `event` set to one of:

| `event` | Fields | Meaning |
|---|---|---|
| `step_start` | `target`, `step` | A step starts running. |
| `cache_hit` | `target`, `step` | A step was found in the local or remote cache. |
| `sealed` | `target`, `step`, `secs` | A step finished, and its diff is a layer. |
| `pushed` | `target`, `step` | A step's entry reached the remote cache. |
| `failed` | `target`, `step` | A step failed. |
| `log` | `target`, `step`, `line` | One line of step output, unmodified except secret redaction. |
| `warning` | `message` | |
| `unchanged` | `target` | `--affected` skipped the target. |
| `target_built` | `target`, `reference`, `digest`, `executed`, `cached`, `layers`, `max_layers`, `composite`, `app_composite` | `layers` is the kiln image's layer count; `composite` is how many bottom run base layers were merged into one, and `app_composite` how many of the lowest layers above the run base (0: none). |
| `error`, `hostile` | `target`, `message`, `exit` | The build failed. `hostile` is a sandbox violation (exit 3). |
| `written` | `target`, `to`, `digest` | `--output oci-archive=` or `oci-layout=` wrote the image to the path `to` (`digest` is its OCI manifest). |
| `published` | `target`, `reference`, `digest`, `referrers` | `--output` pushed the image (`digest` is its OCI manifest) and attached the attestations. |

A run base's steps report under the target name `<target>:run`.

## Image annotations (spec §5.1, §18)

Every image manifest potter writes carries:

- the plan's `labels`;
- `dev.potter.port`: the listen port, when the plan has one;
- `dev.potter.process.<name>`: each process's command as a JSON array;
- `dev.potter.target`: the canonical hash (hex) of the target that built it;
- `dev.potter.run_chain`: the image's run base and runtime steps (canonical JSON), which `potter rebase` re-runs on a new base;
- `dev.potter.max_layers`: the layer budget it was built with, which a rebase keeps.

An image whose run base is a composite of catalog layers (spec §16, [catalog.md](catalog.md)) also carries the following. Images on OCI or stopgap bases carry none of them.

- `dev.potter.catalog.layers`: the catalog layer digests behind the run base, bottom first (JSON array);
- `dev.potter.catalog.constraints`: one `name@line` per requested layer (JSON array);
- `dev.potter.catalog.index`: the digest of the index they resolved against;
- `dev.potter.chain`: the layers above the run base that a rebase keeps (JSON array). With `export`, they are the runtime steps' layers, the export layer, then the generated-files layer when the image has `files`. Without it, they are every layer above the base, the files layer last. The init layer is not listed: kiln adds it after the manifest is written, and a rebase stacks the current one;
- `dev.potter.sonames.needed`: the `DT_NEEDED` sonames of the ELF files in the export layer, or in every layer above the base when there is no export (JSON array). It is left out, with a warning, when the scan hits a cap: an ELF file over 256 MiB, more than 4 GiB of ELF files, more than 100 000 ELF files, an ELF file that does not parse, or a tar entry other than a regular file, directory, symlink or hard link (a sparse file or a device, say).

The image config inherits its run base's labels. The kiln image records its run base (kiln's `base` record), converted as a kiln image of its own; see [rebase.md](rebase.md). A composite run base's own manifest carries `dev.potter.catalog.layers` too, naming the layers it is made of. A rebased image keeps the source manifest it was built from, so a rebase reads the layers an image is on now from its run base.

## Attestations (spec §17)

Each is an OCI image manifest with `subject` set to the image, an empty config (`application/vnd.oci.empty.v1+json`), one layer holding the attestation, and the annotation `dev.potter.attestation` = `sbom`, `provenance` or `signature`. The referrers tag schema index at `sha256-<hex>` lists them; potter replaces its own kinds there and keeps every other descriptor.

- **Signed** (`--sign-key`): `artifactType` and layer type `application/vnd.dev.sigstore.bundle.v0.3+json`.
  - `sbom`, `provenance`: a DSSE envelope (`payloadType` `application/vnd.in-toto+json`) around an in-toto v1 statement whose subject is the image digest. Predicate types `https://spdx.dev/Document/v2.3` (the SPDX 2.3 document) and `https://slsa.dev/provenance/v1`.
  - `signature`: a `messageSignature` over the image manifest bytes (ECDSA P-256, SHA-256).
  - `verificationMaterial.publicKey.hint` is the base64 SHA-256 of the public key's SPKI DER; `tlogEntries` is empty (no transparency log in v1).
- **Unsigned**: `artifactType` `application/vnd.in-toto+json`, the statement itself; no `signature` referrer.

A composite catalog base is never listed as a base image. The provenance names `internalParameters.catalogIndex`, and each catalog layer is a resolved dependency `{name, digest, annotations: {version, executor}}`. `internalParameters.executor` is `ns` when any layer, a step's or a catalog layer's, is not VM-built (P12), `vm` when all are, and `host` when potter built every layer itself. The SBOM lists one package per catalog layer in the image (the run base's; build-only layers such as `build-tools` are in the provenance alone), from the index: `versionInfo` is the version, `downloadLocation` the upstream source, and `licenseConcluded` the licence.

## Exit codes

`potter plan` and `potter detect`: 0 success · 2 usage, config, plan or detection error (including a
missing path) · 4 other I/O errors. `potter build` and `potter verify` also use 1 and 3; see the
[README](../README.md#exit-codes).

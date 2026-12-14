# potter P5a: the Dockerfile frontend Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `potter plan -f Dockerfile` and `potter build -f Dockerfile` lower real-world Dockerfiles onto the plan IR and build them on both executors, with the filesystem and image config `docker buildx` produces, checked against committed snapshots of six fixtures.

**Architecture:** A new pure crate `potter-dockerfile` parses a Dockerfile and lowers it onto `potter-plan` types, given the base images' configs that the CLI resolves from the registry first. The IR gains named stage chains in a target, Docker-style COPY placement on `Inputs`, read-only bind mounts on `Run`, a `Write` step, image sources for `CopyFrom`, and Docker image-config fields; every addition defaults to today's behaviour. `potter-exec` executes stage chains through the same chain machinery targets use, and the CLI gains `-f`, `--stage` and `--build-arg`.

**Tech Stack:** Rust 2024; `potter-plan` (serde, schemars, globset); `potter-exec` over kiln crates at rev `72c82570e6306c9ec2d60ae0473065110a8889d2` (`kiln_oci`, `kiln_registry`, `kiln_store`); `mkfs.ext4 -d` for VM bind disks; `docker buildx` (developer machine only) for snapshots.

**Spec:** `docs/superpowers/specs/2026-12-05-potter-p5a-dockerfile-design.md` (the P5a design, approved 2026-12-05), which extends `docs/superpowers/specs/2026-10-04-potter-design.md` rev 1.8 §5.1, §6.3, §9.2, §11, §14.1, §14.3. Read both.

## Global Constraints

- **Additive IR.** `potter.plan/v1` stays the schema id. Every new field has `#[serde(default, skip_serializing_if = …)]` equal to today's behaviour, so every existing plan serialises and hashes byte-identically. `deny_unknown_fields` stays on every struct.
- **Lowering is pure (P9).** `potter-dockerfile` depends only on `potter-plan` (plus parsing helpers such as `serde_json` for JSON-form arguments). It reads no files and makes no requests; the CLI passes in the Dockerfile text, the `.dockerignore` text, build args and resolved base configs.
- **Bases resolve at plan time.** `potter plan -f` and `potter build -f` resolve every `FROM <image>`, `COPY --from=<image>` and `RUN --mount=type=bind,from=<image>` to a manifest digest and fetch the image config. Detected and `potter.toml` targets keep resolving at build time and planning offline.
- **Refusals (P8, P10) are exit 2 at plan time and name the Dockerfile line** as `Dockerfile:<line>: <message>`: `ADD <url>`, `ADD <git>`, `RUN --mount=type=ssh`, `RUN --mount=type=tmpfs`, `RUN --security=…`, `ONBUILD`, `# syntax=` other than `docker/dockerfile` (any `:1`, `:1.x` tag, or none), `--platform` different from the build platform, and `ADD <local archive>` ("needs P5b"). A base image whose config has `OnBuild` triggers is exit 2 naming the `FROM` line.
- **Exit codes (spec §11):** 1 a step failed, 2 usage, plan or Dockerfile errors, 3 sandbox or protocol violations, 4 infrastructure (registry unreachable, KVM, mkfs missing).
- **Sanitise** every repo-derived string in diagnostics with `potter_plan::sanitize` (as today). Step logs pass through unmodified.
- **Detected and `potter.toml` targets are unchanged:** their plans, plan hashes, cache keys and image configs. Task 1 and Task 8 each carry a test that pins this.
- **Formatting and lints:** `rustfmt.toml` `max_width = 120`. CI runs `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all` on ubuntu-24.04 and macos-15. Linux-only code is `#[cfg(target_os = "linux")]`; the parser, lowering and IR must build and test on macOS.
- **No unwrap/expect on values a Dockerfile, the context, a registry or the guest controls.** Return `LowerError` / `BuildError`. Tests may unwrap.
- **Commits:** plain conventional messages (`feat(dockerfile): …`, `feat(plan): …`, `feat(exec): …`, `test: …`, `docs: …`). No `Co-Authored-By`, no "Generated with" lines. Don't push.
- **Names:** lowered step names and stage names match `[a-z0-9._-]{1,64}` (spec §5.3). Unnamed stages are `"0"`, `"1"`, …; named stages are their lowercased name.
- **Default COPY owner is `0:0`** (Docker's), and ownership is compared exactly against buildx.

## Review Focus

1. **A COPY source that matches nothing:** Docker fails the build ("no source files were specified" / "failed to compute cache key: … not found") for both a literal and a wildcard source. potter must fail with exit 2 naming the step and the source, not silently produce an empty layer. Test in Task 5 (`docker_layout_missing_source_is_an_error`).
2. **`.dockerignore` interplay:** a pattern that excludes a file a `COPY` names explicitly drops it (Docker does), `!` re-includes work at any depth, and a `.dockerignore` that excludes the Dockerfile itself doesn't break planning. Tests in Task 4 (`dockerignore_patterns_go_into_every_copy`) and Task 5 (`docker_ignore_reinclude_nested`).
3. **CRLF Dockerfiles and a BOM:** Dockerfiles written on Windows have `\r\n` and sometimes a UTF-8 BOM; BuildKit accepts both. Test in Task 2 (`crlf_and_bom_parse_like_lf`).
4. **An ARG in `FROM` with no default and no `--build-arg`:** expands to an empty or partial reference; potter must report exit 2 at the `FROM` line ("the base image reference is empty after expanding ARGs"), not a registry error. Test in Task 4 (`from_with_unset_arg_is_a_plan_error`).
5. **Stage names in mixed case and stage references by index:** `FROM golang AS Builder` with `COPY --from=builder` and `COPY --from=0` both resolve; a stage that references a later stage, or itself, is exit 2. Test in Task 4 (`stage_references_by_name_case_and_index`).

---

## File Structure

- `crates/potter-plan/src/ir.rs` — IR additions (Task 1).
- `crates/potter-plan/src/validate.rs` — validation of the additions (Task 1).
- `docs/plan-format.md`, `schema/` — the published format and JSON schema (Task 1).
- `crates/potter-dockerfile/` (new crate):
  - `src/lib.rs` — public API: `parse`, `bases`, `lower`, types re-exported.
  - `src/syntax.rs` — lexer and parser: directives, escape, continuations, heredocs, instructions and flags (Task 2).
  - `src/expand.rs` — word expansion and ARG/ENV scoping (Task 3).
  - `src/lower.rs` — stages, instructions → IR, image config, refusals (Task 4).
  - `src/error.rs` — `ParseError`, `LowerError` with line numbers and exit codes.
- `crates/potter-exec/src/chain.rs`, `graph.rs`, `base.rs` — stage chains, scratch, image sources, plan-time config resolution (Task 6, Task 9).
- `crates/potter-exec/src/inputs.rs` — Docker layout, docker ignore, mode, name owners (Task 5).
- `crates/potter-exec/src/write.rs` (new) — `Write` step layers (Task 5).
- `crates/potter-exec/src/merge.rs` — CopyFrom globs (Task 6).
- `crates/potter-exec/src/binds.rs` (new) — bind mount sources for ns and vm (Task 7).
- `crates/potter-exec/src/assemble.rs` — Docker image-config fields (Task 8).
- `crates/potter/src/dockerfile.rs` (new), `crates/potter/src/main.rs` — CLI (Task 9).
- `fixtures/dockerfile/<name>/`, `scripts/dockerfile-snapshot.sh`, `crates/potter/tests/dockerfile.rs`, `.github/workflows/ci.yml` — fixtures and snapshot checks (Task 10).
- Spec rev 1.9, `docs/superpowers/HANDOFF.md` (Task 11).

---

### Task 1: IR additions and validation

**Files:**
- Modify: `crates/potter-plan/src/ir.rs`, `crates/potter-plan/src/validate.rs`, `crates/potter-plan/src/testing.rs` (builders for tests), `docs/plan-format.md`, the committed JSON schema under `schema/` (regenerated the way the repo already does it, see `crates/potter-plan/src/schema.rs`).
- Test: `crates/potter-plan/src/validate.rs` (unit tests), `crates/potter-plan/tests/` if the crate has integration tests for hashing, else `canon.rs` tests.

**Interfaces:**
- Produces (all `pub`, serde snake_case, `JsonSchema`):
  - `Target.stages: BTreeMap<String, Chain>` (default empty, skipped when empty).
  - `enum InputsLayout { Tree, Docker }` (default `Tree`) and `enum IgnoreRules { Potter, Docker }` (default `Potter`); `Step::Inputs` gains `layout: InputsLayout`, `ignore: IgnoreRules`, `mode: Option<u32>` (all skipped at default).
  - `CopySource::Image { reference: String, digest: Option<String> }` alongside `Stage(String)` and `Target(String)`.
  - `struct Bind { from: BindSource, source: String, target: String, exclude: Vec<String> }`, `enum BindSource { Context, Stage(String), Image { reference: String, digest: Option<String> } }`; `Step::Run` gains `binds: Vec<Bind>` (default empty).
  - `Step::Write { name: String, dirs: Vec<String>, files: Vec<GeneratedFile>, owner: String }`, kind `"write"`.
  - `struct Healthcheck { test: Vec<String>, interval_ns: Option<u64>, timeout_ns: Option<u64>, start_period_ns: Option<u64>, start_interval_ns: Option<u64>, retries: Option<u32> }`.
  - `ImageConfig` gains `entrypoint: Option<Vec<String>>`, `cmd: Option<Vec<String>>`, `exposed_ports: Vec<String>` (each `"<port>/<tcp|udp|sctp>"`), `healthcheck: Option<Healthcheck>`, `volumes: Vec<String>`.
  - Owners (`Inputs.owner`, `CopyFrom.owner`, `Write.owner`) accept `uid:gid`, `uid`, `name`, `name:group`, `uid:group`, `name:gid` — the same character rules as `Run.user` names.
- Consumes: nothing new.

- [ ] **Step 1: Write the failing tests** in `validate.rs` tests:
  - `existing_plans_hash_unchanged`: for each existing snapshot plan under `crates/potter-detect` / `potter-config` test fixtures that the repo already snapshots (use one detector plan and one explicit plan), the canonical JSON after a serde round-trip through the new types equals the old bytes and `plan_hash` is unchanged. Hard-code the two expected hashes computed on `main` before this task.
  - `stage_references_must_resolve`: `Base::Stage { name: "nope" }` in `build` → `Err` mentioning `nope`; `CopySource::Stage("nope")` → `Err`; `BindSource::Stage("nope")` → `Err`.
  - `stage_cycles_are_refused`: stages `a` based on `b`, `b` based on `a` → `Err` containing `cycle`; the build chain copying from a stage based on itself → `Err`.
  - `stage_names_follow_step_name_rule`: `stages` key `"Builder"` → `Err`; `"builder"`, `"0"` → `Ok`.
  - `write_step_paths_are_absolute`: `Write { dirs: ["app"] }` → `Err`; `files[0].path = "/etc/../x"` → `Err`; `Write { dirs: ["/app"], files: [], owner: "0:0" }` → `Ok`.
  - `name_owners_are_accepted`: `Inputs.owner` of `"node"`, `"node:node"`, `"1000:staff"` → `Ok`; `"a b"`, `"x:y:z"`, `""` → `Err`.
  - `inputs_mode_is_bounded`: `mode: Some(0o7777)` → `Ok`; `Some(0o10000)` → `Err`.
  - `exposed_ports_shape`: `"80/tcp"`, `"53/udp"` → `Ok`; `"80"`, `"http/tcp"`, `"70000/tcp"` → `Err`.
  - `image_config_workdir_and_user_may_be_empty`: `ImageConfig { workdir: "", user: "" }` → `Ok` (a Dockerfile image with no WORKDIR/USER anywhere); `workdir: "rel"` → `Err`.
  - `bind_targets_and_sources`: `Bind.target` relative → `Err`; `BindSource::Context` with `source: "../x"` → `Err`.
  - `copy_from_image_digest_shape`: `CopySource::Image` with digest `"sha256:abc"` (wrong length) → `Err`.

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p potter-plan`
Expected: compile errors for the new types and fields.

- [ ] **Step 3: Implement the types in `ir.rs` and the checks in `validate.rs`**

Extend `Step::name()`/`kind()` for `Write`. Validation walks `build`, every `stages` chain and `image.runtime_steps`; `Base::Stage`, `CopySource::Stage` and `BindSource::Stage` must name a key of the same target's `stages`; detect cycles over the graph whose edges are "chain uses stage X" (base, copy source or bind source), including the build chain as a node. `Inputs.mode` and `Write` file modes ≤ `0o7777`. Reuse the existing path and glob validators for every new path and glob.

- [ ] **Step 4: Regenerate the schema and update `docs/plan-format.md`** with a short section per addition (field, default, meaning), copying the meanings from the design doc §2.

- [ ] **Step 5: Run the tests**

Run: `cargo test -p potter-plan && cargo test --all`
Expected: all pass; the schema snapshot test (if any) passes with the regenerated file.

- [ ] **Step 6: Commit** — `feat(plan): stages, docker COPY placement, binds, write steps and image config fields`

---

### Task 2: Dockerfile lexer and parser

**Files:**
- Create: `crates/potter-dockerfile/Cargo.toml`, `src/lib.rs`, `src/syntax.rs`, `src/error.rs`
- Test: `crates/potter-dockerfile/src/syntax.rs` (unit tests)

**Interfaces:**
- Produces:
  - `pub fn parse(text: &str) -> Result<Dockerfile, ParseError>`
  - `pub struct Dockerfile { pub escape: char, pub syntax: Option<String>, pub instructions: Vec<Instruction> }`
  - `pub struct Instruction { pub line: usize, pub keyword: Keyword, pub flags: Vec<Flag>, pub args: Args, pub heredocs: Vec<Heredoc>, pub original: String }`
  - `pub enum Keyword { From, Arg, Env, Run, Copy, Add, Workdir, User, Shell, Label, Expose, Entrypoint, Cmd, Stopsignal, Healthcheck, Volume, Onbuild, Maintainer }`
  - `pub struct Flag { pub name: String, pub value: Option<String> }` (repeated flags such as `--mount` keep order)
  - `pub enum Args { Json(Vec<String>), Shell(String), Words(Vec<String>) }` — `Json` for a valid JSON string array, `Shell` for RUN/CMD/ENTRYPOINT/SHELL/HEALTHCHECK CMD text, `Words` for the rest (unexpanded; Task 3 expands).
  - `pub struct Heredoc { pub delimiter: String, pub content: String, pub expand: bool, pub strip_tabs: bool }`
  - `pub struct ParseError { pub line: usize, pub message: String }` with `exit_code() == 2`.

- [ ] **Step 1: Write the failing tests** (each asserts the parsed `Instruction` fields):
  - `directives_before_first_instruction`: `# syntax=docker/dockerfile:1\n# escape=\`\nFROM x` → `syntax == Some("docker/dockerfile:1")`, `escape == '`'`; a directive after a comment line that isn't a directive is a plain comment.
  - `line_continuations_and_comments_inside`: `RUN a \\\n  # c\n  b` → `Args::Shell("a   b")` per BuildKit (comment lines inside a continuation are dropped), `line == 1`.
  - `escape_backtick_continuation`: with `# escape=\``, `RUN a \`\n b` continues.
  - `json_and_shell_forms`: `CMD ["a","b"]` → `Json`; `CMD [a, b]` (invalid JSON) → `Shell("[a, b]")`.
  - `flags_parse_in_order`: `COPY --from=build --chown=1:2 a b` → flags `[("from","build"),("chown","1:2")]`, words `["a","b"]`; `RUN --mount=type=cache,target=/x --mount=type=secret,id=s cmd` → two `mount` flags in order; `RUN --network=none true`.
  - `heredocs`: `RUN <<EOF\necho hi\nEOF` → `Heredoc { delimiter: "EOF", content: "echo hi\n", expand: true, strip_tabs: false }`; `<<-EOT` strips leading tabs; `<<"EOF"` and `<<'EOF'` → `expand: false`; `COPY <<a.txt <<b.txt /dst/` with two bodies → two heredocs in order; `RUN <<EOF python3` keeps `python3` in the args.
  - `crlf_and_bom_parse_like_lf`: the same Dockerfile with `\r\n` line endings and a leading `\u{feff}` parses to the same instructions as with `\n`.
  - `unknown_instruction_is_an_error`: `FROMM x` → `ParseError { line: 1, .. }` containing `unknown instruction`.
  - `unterminated_heredoc_is_an_error`: names the opening line.
  - `empty_continuation_lines`: blank lines inside a continuation are skipped (BuildKit warns, accepts).
  - `keywords_are_case_insensitive`: `from x` → `Keyword::From`.

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p potter-dockerfile`
Expected: compile errors.

- [ ] **Step 3: Implement `syntax.rs`**

A line-oriented lexer following BuildKit's `parser.Parse`: strip a BOM, normalise `\r\n`, read directives only before the first non-comment line, join continuations (escape char at end of line, ignoring trailing whitespace), drop comment lines within continuations, split keyword and the rest, parse leading `--flag[=value]` words for instructions that take flags (FROM, RUN, COPY, ADD, HEALTHCHECK), detect JSON form with `serde_json::from_str::<Vec<String>>`, then collect heredoc bodies for each `<<[-]["']?WORD["']?` token in order. `original` keeps the joined source line for messages.

- [ ] **Step 4: Run the tests** — `cargo test -p potter-dockerfile` → PASS.

- [ ] **Step 5: Commit** — `feat(dockerfile): lexer and parser`

---

### Task 3: Word expansion and ARG scoping

**Files:**
- Create: `crates/potter-dockerfile/src/expand.rs`
- Test: same file

**Interfaces:**
- Produces:
  - `pub(crate) struct Vars { … }` with `fn get(&self, name: &str) -> Option<&str>`.
  - `pub(crate) fn expand(word: &str, vars: &Vars, escape: char) -> Result<String, String>` — one word, BuildKit `shell.Lex.ProcessWord` semantics.
  - `pub(crate) fn expand_words(text: &str, vars: &Vars, escape: char) -> Result<Vec<String>, String>` — split on unquoted whitespace, honouring quotes and the escape char, as BuildKit's `ProcessWords`.
  - `pub(crate) fn predefined(platform: &str) -> BTreeMap<String, String>` — `TARGETPLATFORM`, `TARGETOS`, `TARGETARCH`, `TARGETVARIANT`, `BUILDPLATFORM`, `BUILDOS`, `BUILDARCH`, `BUILDVARIANT` from `"linux/amd64"` / `"linux/arm64"` (variant `""` for amd64, `"v8"` only when the platform string carries it).

- [ ] **Step 1: Write the failing tests:**
  - `simple_and_braced`: with `A=1`: `$A` → `1`, `${A}` → `1`, `x${A}y` → `x1y`, `$B` → `` (unset expands to empty).
  - `modifiers`: `A=1`, `E=""`, `U` unset: `${A:-d}`→`1`, `${E:-d}`→`d`, `${U:-d}`→`d`, `${E-d}`→``, `${U-d}`→`d`, `${A:+r}`→`r`, `${E:+r}`→``, `${E+r}`→`r`, `${U+r}`→``; nested `${U:-${A}}` → `1`.
  - `quotes_and_escapes`: `'$A'` → `$A`; `"$A"` → `1`; `\$A` → `$A`; with escape `` ` ``: `` `$A `` → `$A`.
  - `unsupported_modifier_is_an_error`: `${A:?x}` and `${A/x/y}` → `Err` naming the form (BuildKit 1.x default syntax rejects them outside labs).
  - `words_split`: `a "b c" d\ e` → `["a","b c","d e"]`.
  - `predefined_args`: `predefined("linux/arm64")["TARGETARCH"] == "arm64"`, `["TARGETOS"] == "linux"`, `["BUILDPLATFORM"] == "linux/arm64"`.

- [ ] **Step 2: Run to verify failure** — `cargo test -p potter-dockerfile expand` → compile errors.

- [ ] **Step 3: Implement `expand.rs`** as a small character scanner (no regex), mirroring BuildKit's `shell/lex.go` for the forms above.

- [ ] **Step 4: Run** — PASS.

- [ ] **Step 5: Commit** — `feat(dockerfile): word expansion`

---

### Task 4: Lowering

**Files:**
- Create: `crates/potter-dockerfile/src/lower.rs`
- Modify: `crates/potter-dockerfile/src/lib.rs`, `src/error.rs`
- Test: `crates/potter-dockerfile/src/lower.rs` unit tests and `crates/potter-dockerfile/tests/lower.rs` (insta snapshots of whole plans, as the detector crates do)

**Interfaces:**
- Consumes: `parse`, `Dockerfile`, `Instruction` (Task 2); `expand`, `expand_words`, `predefined` (Task 3); the Task 1 IR.
- Produces:
  - `pub struct LowerOptions { pub name: String, pub root: String, pub build_args: BTreeMap<String, String>, pub stage: Option<String>, pub platform: String, pub dockerignore: Option<String> }`
  - `pub struct BaseConfig { pub digest: String, pub env: Vec<(String, String)>, pub workdir: Option<String>, pub user: Option<String>, pub entrypoint: Option<Vec<String>>, pub cmd: Option<Vec<String>>, pub exposed_ports: Vec<String>, pub labels: BTreeMap<String, String>, pub stop_signal: Option<String>, pub healthcheck: Option<potter_plan::Healthcheck>, pub volumes: Vec<String>, pub onbuild: Vec<String> }`
  - `pub type BaseConfigs = BTreeMap<String, BaseConfig>` keyed by the expanded image reference exactly as written after expansion.
  - `pub fn bases(df: &Dockerfile, opts: &LowerOptions) -> Result<Vec<(usize, String)>, LowerError>` — `(line, reference)` for every image the chosen stage needs (FROM, `COPY --from=<image>`, bind `from=<image>`), excluding stages and `scratch`, deduplicated, in first-use order.
  - `pub fn lower(df: &Dockerfile, opts: &LowerOptions, bases: &BaseConfigs) -> Result<Lowered, LowerError>`, `pub struct Lowered { pub target: potter_plan::Target, pub warnings: Vec<String> }`.
  - `pub struct LowerError { pub line: Option<usize>, pub message: String }`, `exit_code() == 2`, `Display` = `Dockerfile:<line>: <message>`.

Lowering rules are the design doc §3 verbatim; the decisions below settle what it leaves open:

- Stage state: `env: Vec<(String,String)>` (insertion order; later duplicates replace in place), `workdir` (from base; `Run.workdir` uses `/` when it is empty), `user` (from base; `Run.user` uses `"0"` when it is empty), `shell` (default `["/bin/sh","-c"]`), `args` in scope, and config fields (labels, entrypoint, cmd, ports, stop signal, healthcheck, volumes). `FROM <stage>` copies that stage's final state; `FROM <image>` seeds from `BaseConfig`; `FROM scratch` seeds empty with `env` = `PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin` only inside RUN (BuildKit's default PATH; not written to the config).
- `ENTRYPOINT` resets `cmd` to `None` unless a later `CMD` sets it (Docker rule). Shell-form `ENTRYPOINT`/`CMD` become `shell + [text]`.
- `ENV` emits `Step::Meta { env }` with the complete new values, after expansion against the state.
- `WORKDIR p` sets `workdir` (relative joins the current one, then cleaned) and emits `Step::Write { dirs: [workdir], files: [], owner: <current user> }`.
- `RUN`: `Step::Run { command, env: state env + ARGs in scope, workdir, user, network, cache_mounts, secrets, binds }`. Shell form → `Command::Shell(text)` when `shell` is the default, else `Command::Argv(shell + [text])`. Heredoc RUN: the body (expanded unless quoted) is the script; with an interpreter word after `<<EOF` (`RUN <<EOF python3`), the command is `Command::Shell("<interpreter…> <<'<D>'\n<body>\n<D>\n")` with a delimiter `<D>` not present in the body (`POTTER_HEREDOC`, then `_1`, `_2`, …): the script reaches the interpreter on stdin and never lands in a layer. (BuildKit passes a file path instead; the difference is only visible to a script that reads its own stdin, a documented P5a difference.)
- Mounts: `type=cache` → `CacheMount { id: id or the cleaned target with `/` → `-` and leading `-` stripped, truncated to 64, target }`; `sharing=shared` adds a warning; `type=secret` → `SecretRef { id (default: basename of target), target (default `/run/secrets/<id>`) }`; `required=false` is recorded so the CLI skips it when unsupplied (`SecretRef` gets no new field: the CLI drops the ref from the plan when the secret isn't supplied and `required=false`); `type=bind` → `Bind { from: Context | Stage | Image, source (default `.` / `/`), target, exclude: dockerignore patterns for Context }`; `rw=true` on a bind → exit 2 ("read-write bind mounts are not supported").
- `COPY`/`ADD` sources: an `http://`, `https://` or `git@` source, or `ADD --checksum`, `ADD --keep-git-dir` → refused (P10). `ADD` of a local source whose name ends in `.tar`, `.tar.gz`, `.tgz`, `.tar.bz2`, `.tar.xz`, `.tar.zst` → refused naming P5b (Docker sniffs content; P5a refuses by name and documents that a renamed archive is copied as a file, a known P5a difference). `--exclude` patterns append to the dockerignore patterns in `exclude`. `--parents` → refused (labs syntax).
- `COPY <<name dest`: a `Step::Write` with the heredoc files (mode 0644, path `dest/name` or `dest` per Docker's rule for a single source).
- `LABEL`, `EXPOSE` (default protocol `tcp`), `STOPSIGNAL`, `HEALTHCHECK` (durations parsed `30s`, `1m30s`, `500ms` → ns; `HEALTHCHECK NONE` → `test: ["NONE"]`), `VOLUME` (JSON or words) update config only, no step.
- `USER u[:g]` sets `user` (Run `user` takes it as is).
- The image: `Image { base: build.base.clone(), runtime_steps: [], export: [], files: [], config: ImageConfig { env: state env as BTreeMap, workdir (empty when neither base nor Dockerfile set one, as buildx writes it), user (likewise), labels: base labels + LABELs, port: None, stop_signal, entrypoint, cmd, exposed_ports, healthcheck, volumes }, processes: {}, services: {}, max_layers: None }`.
- Unreachable stages are dropped; stage keys are only those reached from the chosen stage.

- [ ] **Step 1: Write the failing tests** (unit tests build a `BaseConfigs` by hand; `golang` has `env [("PATH","/usr/local/go/bin:/usr/bin"),("GOPATH","/go")]`, `workdir Some("/go")`):
  - `env_path_extends_base`: `FROM golang\nENV PATH=/x:$PATH\nRUN true` → the Run's `env["PATH"] == "/x:/usr/local/go/bin:/usr/bin"` and `image.config.env["PATH"]` the same.
  - `relative_workdir_and_copy_dest_use_base_workdir`: `FROM golang\nWORKDIR src\nCOPY a.go .` → the Run/Inputs `dest == "/go/src/"`, a `Write { dirs: ["/go/src"] }` precedes it.
  - `multi_stage_go`: `FROM golang AS build\n…\nFROM scratch\nCOPY --from=build /out/app /app\nENTRYPOINT ["/app"]` → `target.stages` has exactly `"build"`; the build chain's base is `Oci { reference: "scratch", digest: None }`; its step is `CopyFrom { from: Stage("build"), paths: ["/out/app"], dest: "/app", owner: "0:0" }`; `image.config.entrypoint == Some(["/app"])`, `cmd == None`.
  - `stage_references_by_name_case_and_index`: `FROM alpine AS Builder` + `COPY --from=builder …` and `COPY --from=0 …` both resolve to `Stage("builder")`; `FROM alpine AS a\nCOPY --from=b /x /x\nFROM alpine AS b` → `LowerError` at line 2 ("stage b is defined after this one").
  - `unreachable_stages_are_dropped`: three stages, the last uses only the first → `stages` has only the first.
  - `stage_option_selects`: `opts.stage = Some("build")` makes `build` the build chain; an unknown name → `LowerError { line: None, … }` listing the stage names.
  - `args_scope`: global `ARG V=1` before FROM is usable in `FROM img:$V` but not in RUN unless redeclared with `ARG V`; `--build-arg V=2` overrides; a RUN after `ARG X=3` has `env["X"] == "3"` and the image config has no `X`; an undeclared `--build-arg` produces a warning containing its name.
  - `from_with_unset_arg_is_a_plan_error`: `ARG IMG\nFROM $IMG` → `LowerError { line: Some(2), … }` containing `empty`.
  - `run_mounts`: `RUN --mount=type=cache,target=/root/.cache/go-build go build` → `CacheMount { id: "root-.cache-go-build", target: "/root/.cache/go-build" }`; `--mount=type=secret,id=npm,target=/root/.npmrc` → `SecretRef { id: "npm", target: "/root/.npmrc" }`; `--mount=type=bind,source=go.mod,target=go.mod` → `Bind { from: Context, source: "go.mod", target: "/go/go.mod" }` (relative target joins workdir); `--network=none` → `network: false`.
  - `refusals_name_the_line`: each of `ADD https://x/y /y`, `ADD git@github.com:a/b /b`, `RUN --mount=type=ssh true`, `RUN --mount=type=tmpfs,target=/t true`, `ONBUILD RUN x`, `ADD a.tar.gz /`, `FROM --platform=linux/s390x alpine`, `# syntax=example/frontend\nFROM x` → `LowerError` whose `Display` starts with `Dockerfile:<its line>:`; the archive one contains `P5b`.
  - `onbuild_base_is_refused`: a `BaseConfig` with `onbuild: ["RUN x"]` → error at the FROM line.
  - `shell_instruction`: `SHELL ["bash","-eo","pipefail","-c"]\nRUN a | b` → `Command::Argv(["bash","-eo","pipefail","-c","a | b"])`.
  - `entrypoint_resets_cmd`: base `cmd: Some(["sh"])`; `ENTRYPOINT ["x"]` → `cmd == None`; then `CMD ["y"]` → `Some(["y"])`.
  - `config_fields`: `EXPOSE 80 53/udp`, `STOPSIGNAL SIGQUIT`, `HEALTHCHECK --interval=30s --retries=3 CMD curl -f x`, `VOLUME /data`, `LABEL a=b`, `USER node` → `exposed_ports == ["53/udp","80/tcp"]`, `stop_signal == Some("SIGQUIT")`, `healthcheck.test == ["CMD-SHELL","curl -f x"]`, `interval_ns == Some(30_000_000_000)`, `retries == Some(3)`, `volumes == ["/data"]`, `labels["a"] == "b"`, `user == "node"`.
  - `dockerignore_patterns_go_into_every_copy`: `opts.dockerignore = Some("node_modules\n!keep\n*.md")`, `COPY . . ` with `--exclude=tests` → `Inputs { layout: Docker, ignore: Docker, exclude: ["node_modules","!keep","*.md","tests"] }`; a `.dockerignore` listing `Dockerfile` still lowers.
  - `heredoc_run_and_copy`: `RUN <<EOF\nset -e\necho $HOME\nEOF` → `Command::Shell("set -e\necho $HOME\n")` (the shell expands `$HOME` at run time; potter does not); `COPY <<conf /etc/app.conf\nx=1\nconf` → `Write { files: [{ path: "/etc/app.conf", content: "x=1\n", mode: 0o644 }] }`.
  - `bases_lists_images_once`: a Dockerfile using `golang` in two stages plus `COPY --from=nginx:1` → `bases()` == `[(1,"golang"),(5,"nginx:1")]` (lines as written).
  - `lowered_plans_validate`: every plan from the tests above passes `potter_plan::validate`.
  - insta snapshots: the canonical plan of each `fixtures/dockerfile/*/Dockerfile` (Task 10 adds them; add this test then, reading `BaseConfigs` from a committed `bases.json` beside each fixture so the test stays offline).

- [ ] **Step 2: Run to verify failure** — `cargo test -p potter-dockerfile` → compile errors.

- [ ] **Step 3: Implement `lower.rs`** following the rules above.

- [ ] **Step 4: Run** — `cargo test -p potter-dockerfile` → PASS.

- [ ] **Step 5: Commit** — `feat(dockerfile): lower Dockerfiles onto the plan`

---

### Task 5: Docker COPY placement, ignore rules, modes, name owners and Write steps

**Files:**
- Modify: `crates/potter-exec/src/inputs.rs`, `crates/potter-exec/src/chain.rs` (owner resolution, dispatch of `Write`)
- Create: `crates/potter-exec/src/write.rs`
- Test: unit tests in `inputs.rs` and `write.rs`

**Interfaces:**
- Consumes: Task 1 IR.
- Produces:
  - `InputsSpec` gains `layout: InputsLayout`, `ignore: IgnoreRules`, `mode: Option<u32>`; `owner` stays `(u64, u64)` (names are resolved by the chain before calling, with the existing passwd/group lookup used for `Run.user`).
  - `pub fn build_write<W: Write>(dirs: &[String], files: &[GeneratedFile], owner: (u64, u64), epoch: u64, out: W) -> Result<W, BuildError>` in `write.rs`, producing a deterministic tar like `build_inputs`.

- [ ] **Step 1: Write the failing tests** (a temp context dir; assert the tar's entries as `(path, mode, uid, gid, kind)` lists):
  - `docker_layout_file_to_file`: `include ["a.txt"]`, `dest "/x/b.txt"` → one entry `/x/b.txt`.
  - `docker_layout_file_into_dir`: `dest "/x/"` → `/x/a.txt`; two sources `a.txt`, `b.txt` with `dest "/x"` → `/x/a.txt`, `/x/b.txt`.
  - `docker_layout_dir_contents`: `include ["src"]` with `src/m/f`, `dest "/app"` → `/app/m/f` (not `/app/src/m/f`).
  - `docker_layout_wildcard`: `include ["*.json"]` with `a.json`, `b.json`, `c.txt` → `/d/a.json`, `/d/b.json`.
  - `docker_layout_missing_source_is_an_error`: `include ["nope"]` → `BuildError::Plan` (exit 2) naming `nope`; `include ["*.nope"]` → the same.
  - `docker_ignore_rules`: with `ignore: Docker`, `exclude ["*.md","!README.md"]`, files `vendor/x`, `a.md`, `README.md` → `vendor/x` and `README.md` present, `a.md` absent; `.potterignore` in the context is not read.
  - `docker_ignore_reinclude_nested`: `exclude ["docs","!docs/keep/**"]` keeps `docs/keep/a/b`.
  - `tree_layout_unchanged`: the existing inputs tests still pass and a `Tree`/`Potter` spec produces byte-identical tar to before (hash a fixed fixture tar computed on `main`).
  - `mode_override`: `mode Some(0o600)` → every file entry `0o600`; directories created by placement keep `0o755`.
  - `escaping_symlink_kept_under_docker`: a symlink `l -> ../../etc` is refused under `Tree` (as today) and emitted as a symlink entry under `Docker`.
  - `write_step_layer`: `build_write(["/app"], [{path:"/etc/a.conf",content:"x",mode:0o644}], (1000,1000), 0, …)` → entries `/app` (dir, 0755, 1000:1000), `/etc` (dir, 0755, 0:0, created parent), `/etc/a.conf` (0644, 1000:1000); two runs give identical bytes.
  - In `chain.rs` tests: `name_owner_resolves_from_stage_passwd`: a base whose `/etc/passwd` has `node:x:1000:1000` and `/etc/group` has `node:x:1000:` → `Inputs.owner "node:node"` produces entries owned by 1000:1000; an unknown name → `BuildError::Plan` naming the step; on the vm executor, a name owner ends the segment (the existing `buildable_ahead` rule) — assert with the fake backend that a new VM boots before the step.

- [ ] **Step 2: Run to verify failure** — `cargo test -p potter-exec inputs write` → compile errors / failures.

- [ ] **Step 3: Implement.** Docker placement: for each include, find matches (a literal path or the glob's matches, relative to root); for each match, a file goes to `dest` when there is exactly one source match and `dest` doesn't end in `/`, else to `dest/<basename>`; a directory's subtree goes under `dest` relative to that directory. Ignore rules: `Docker` drops `DEFAULT_EXCLUDES` and `.potterignore`, using `exclude` with the existing `.dockerignore`-semantics matcher. Owner names: resolve in `chain.rs` before building, against the merged view of the layers below the step (the same lookup `Run.user` uses).

- [ ] **Step 4: Run** — `cargo test -p potter-exec` → PASS.

- [ ] **Step 5: Commit** — `feat(exec): docker COPY placement, ignore rules, modes, name owners and write steps`

---

### Task 6: Stage chains, scratch bases, image sources and CopyFrom globs

**Files:**
- Modify: `crates/potter-exec/src/chain.rs` (remove the P5 refusals in `check_base`/`check_steps`; run stages), `graph.rs` (stage order), `base.rs` (scratch, image sources), `merge.rs` (globs in `paths`)
- Test: unit tests in `chain.rs`, `graph.rs`, `merge.rs`; `crates/potter-exec/tests/` an ns integration test gated like the existing sandboxed tests

**Interfaces:**
- Consumes: Task 1 IR, Task 5.
- Produces:
  - `pub fn stage_order(target: &Target) -> Result<Vec<String>, BuildError>` in `graph.rs`: the stages reachable from `target.build`, dependencies first.
  - `BuildCtx.stages: BTreeMap<(String, String), ChainState>` keyed by `(target name, stage name)`, filled before the build chain runs.
  - `Base::Oci { reference: "scratch", digest: None }` resolves to no layers and an empty config without a registry call.
  - `CopySource::Image` and `BindSource::Image` resolve through `resolve_base` (layers fetched into the store) and read through the merged view.

- [ ] **Step 1: Write the failing tests:**
  - `stage_order_reachable_first`: stages `a`, `b` (base `a`), `c` (unused); build copies from `b` → `["a","b"]`.
  - `stage_base_stacks_layers` (fake executor or ns integration): a stage writing `/x` and a build chain `Base::Stage` on it running `test -f /x` succeeds; the build chain's layers start with the stage's layers.
  - `copy_from_stage_reads_merged_view`: `CopyFrom { from: Stage("s"), paths: ["/out/app"], dest: "/app" }` places the file; a whiteout in the stage's later layer hides a file earlier layers had.
  - `stage_results_are_cached`: building the same plan twice reports every step of every stage as a cache hit the second time (assert on `Progress` events).
  - `scratch_base_has_no_layers`: a target on scratch with one `Write` step produces exactly one layer and the image config has no `Env` from any base.
  - `copy_from_image`: `CopyFrom { from: Image { reference: <a test registry image>, digest }, … }` — use the repo's existing local-registry test support if there is one (`crates/potter-exec/tests/common/`); else a fake store-backed image as the existing base tests do.
  - `copy_from_globs`: `paths: ["/out/*.so"]` with two matches and `dest "/lib/"` → both under `/lib/`; no match → `BuildError::Plan`.
  - The removed refusals' tests (`chain.rs` around the existing "stage" assertions, `graph.rs::cycles_unknown_targets_and_stages_are_refused`) are updated: unknown stages still fail validation (exit 2), stages themselves now build.

- [ ] **Step 2: Run to verify failure** — `cargo test -p potter-exec` → failures.

- [ ] **Step 3: Implement.** `build_target` runs `stage_order` stages through the same `run_steps` with `what = "stage <name> of target <t>"`, stores each `ChainState` in `ctx.stages`, and resolves `Base::Stage` and `CopySource::Stage` from there exactly as `CopySource::Target` resolves from `ctx.deps`. Cache keys for stage chains are those `run_steps` already computes (a stage chain is a chain).

- [ ] **Step 4: Run** — `cargo test --all` → PASS; on Linux also the sandboxed suite as CI runs it.

- [ ] **Step 5: Commit** — `feat(exec): build stage chains, scratch bases and image copy sources`

---

### Task 7: Read-only bind mounts

**Files:**
- Create: `crates/potter-exec/src/binds.rs`
- Modify: `crates/potter-exec/src/ns.rs` (mount), `crates/potter-exec/src/vm/mod.rs`, `vm/kiln_map.rs` (step mounts, device budget), `chain.rs` (key material)
- Test: unit tests in `binds.rs`, `vm` fake tests, the ns sandboxed suite, `crates/potter/tests/vm.rs` (one KVM test)

**Interfaces:**
- Consumes: Task 1 `Bind`, Task 5 (context matching with ignore rules), Task 6 (stage/image merged views).
- Produces:
  - `pub(crate) enum BindTree { Dir(PathBuf) }` and `pub(crate) fn materialise(bind: &Bind, ctx: &BuildCtx, root: &Path, at: &Path) -> Result<BindTree, BuildError>`: a host directory holding the bind's source (context files after ignore rules; or the stage/image subtree via the merged view), bounded by the existing unpack limits.
  - `pub(crate) fn ext4_from_dir(dir: &Path, out: &Path) -> Result<(), BuildError>`: `mkfs.ext4 -q -d <dir> -O ^has_journal <out> <size>` with size = `max(16 MiB, 1.25 × tree bytes rounded up to 1 MiB)`; `mkfs.ext4` missing → exit 4 naming it.
  - Cache key: the step key includes, per bind, the target and a digest of the materialised tree (sorted path, mode, uid, gid, size, content SHA-256), so a change in a bound file reruns the step.

- [ ] **Step 1: Write the failing tests:**
  - `context_bind_respects_ignore`: a context bind `source "."` with `exclude ["secret.txt"]` materialises without `secret.txt`.
  - `bind_digest_changes_with_content`: editing one bound file changes the step key; editing an unbound file doesn't.
  - ns (sandboxed suite): `RUN --mount=type=bind,source=go.mod,target=/src/go.mod cat /src/go.mod` sees the file, `touch /src/go.mod` fails (read-only), and the sealed layer has no `/src/go.mod`.
  - vm fake: a step with one bind gets one `StepMount { read_only: true }` and the segment's device count includes it; when binds exhaust the budget the segment ends before that step (existing budget rule).
  - vm KVM (`crates/potter/tests/vm.rs`, skipped without the KVM env as the others): the same read-only bind assertion as ns.

- [ ] **Step 2: Run to verify failure.**

- [ ] **Step 3: Implement.** ns: bind-mount the materialised directory read-only at the target inside the step's mount namespace (alongside cache mounts). vm: build the ext4 in the VM's run directory, attach it at boot as a disk for the segment (like cache disks, no hotplug), and pass it in that step's `mounts` only.

- [ ] **Step 4: Run** — `cargo test --all`; on Linux the sandboxed suite; the KVM suite in Lima per the HANDOFF command.

- [ ] **Step 5: Commit** — `feat(exec): read-only bind mounts on both executors`

---

### Task 8: Docker image-config fields

**Files:**
- Modify: `crates/potter-exec/src/assemble.rs` (`image_config`)
- Test: unit tests in `assemble.rs`

**Interfaces:**
- Consumes: Task 1 `ImageConfig` fields.
- Produces: `image_config` writes `Entrypoint` / `Cmd` from `config.entrypoint` / `config.cmd` when either is `Some` (the default-process rule applies only when both are `None`), `ExposedPorts`, `Healthcheck` (OCI/Docker shape: `Test`, `Interval`, `Timeout`, `StartPeriod`, `StartInterval`, `Retries`), `Volumes`, and, when `image.processes` is empty, config `Labels` = base labels + `config.labels`. If `kiln_oci::ImageConfig` lacks a field (`Healthcheck`, `ExposedPorts`, `Volumes`), record that gap in the HANDOFF as a kiln follow-up and skip that field; the snapshot's `expected.config.json` comparison in Task 10 then excludes exactly those fields, listed in one constant `UNSUPPORTED_CONFIG_FIELDS` in the test.

- [ ] **Step 1: Write the failing tests:**
  - `dockerfile_config_fields`: an image with `entrypoint ["/app"]`, `cmd ["serve"]`, `exposed_ports ["80/tcp"]`, `labels {a: b}`, no processes → config `Entrypoint == ["/app"]`, `Cmd == ["serve"]`, `ExposedPorts` has `80/tcp`, `Labels["a"] == "b"`.
  - `detected_image_config_unchanged`: the config JSON for an image built from an existing detector fixture plan (one with processes) is byte-identical to the value on `main` (hard-code it).
  - `cmd_only_keeps_base_entrypoint_rule`: `cmd Some(["x"])`, `entrypoint None` → `Entrypoint` absent (lowering already copied the base's entrypoint into `entrypoint` when it applies), `Cmd == ["x"]`.

- [ ] **Step 2–4:** run (fail), implement, run (pass) — `cargo test -p potter-exec assemble`.

- [ ] **Step 5: Commit** — `feat(exec): docker image config fields`

---

### Task 9: CLI — `-f`, `--stage`, `--build-arg`, plan-time base resolution

**Files:**
- Create: `crates/potter/src/dockerfile.rs`
- Modify: `crates/potter/src/main.rs` (flags on `plan` and `build`), `crates/potter-exec/src/base.rs` (config-only resolution), `crates/potter/Cargo.toml` (depend on `potter-dockerfile`), workspace `Cargo.toml` if needed
- Test: `crates/potter/tests/cli.rs` (no network) and `crates/potter/tests/dockerfile.rs` (network-gated, Task 10)

**Interfaces:**
- Consumes: `potter_dockerfile::{parse, bases, lower, LowerOptions, BaseConfig, BaseConfigs}`; `potter_exec::base`.
- Produces:
  - `pub fn resolve_config(store: &Store, reference: &str, platform: &Platform, auth: DockerConfig) -> Result<(String, kiln_oci::ImageConfig), BuildError>` in `base.rs`: the manifest digest for the platform and its config, without fetching layers. Same error classes as `resolve_base`.
  - `pub fn plan_dockerfile(args: &DockerfileArgs, store: &Store, platform: &Platform, auth: DockerConfig) -> Result<(Plan, Vec<String>), CliError>` in `dockerfile.rs` (plan, warnings): reads the Dockerfile (bounded 1 MiB) and `.dockerignore` (`<Dockerfile>.dockerignore` beside it wins over `<context>/.dockerignore`, bounded 1 MiB), calls `parse`, `bases`, `resolve_config` per reference, converts each config to `BaseConfig`, calls `lower`, wraps the target in `Plan::new`, and validates.
  - `DockerfileArgs { file: PathBuf, context: PathBuf, stage: Option<String>, build_args: Vec<String>, target: Option<String>, secrets: Vec<String> }`.
- Decision: `--affected` with `-f` is exit 2 ("--affected compares targets of a repository; a Dockerfile build has one target"). This replaces the design doc's §5 line on `--affected` (one target makes it moot); Task 11 records it in the spec.

- [ ] **Step 1: Write the failing tests** in `cli.rs` (no network: use a Dockerfile `FROM scratch` only, which needs no registry):
  - `plan_dockerfile_scratch`: `potter plan -f <tmp>/Dockerfile <tmp> --json` with `FROM scratch\nCOPY a /a\nCMD ["/a"]` → exit 0, JSON has one target named `app`, `provider == "dockerfile"`, an `Inputs` step with `layout == "docker"`.
  - `target_name_flag`: `--target web` names it `web`.
  - `stage_without_file_is_usage_error`: `potter plan --stage x .` → exit 2 mentioning `-f`; same for `--build-arg`.
  - `affected_with_file_is_usage_error` → exit 2.
  - `build_arg_from_env`: `--build-arg V` with `V=7` in the env and `ARG V\nFROM scratch\nLABEL v=$V` → the plan's label `v == "7"`.
  - `dockerignore_beside_dockerfile_wins`: both files present → the plan's excludes come from `Dockerfile.dockerignore`.
  - `dockerfile_errors_name_the_line`: `FROM scratch\nADD https://x/y /y` → exit 2, stderr contains `Dockerfile:2:`.
  - `oversized_dockerfile_refused`: 2 MiB file → exit 2.
  - `unsupplied_optional_secret_is_dropped`: `RUN --mount=type=secret,id=s,required=false true` without `--secret` → the plan's Run has no secret; with `required=true` (default) and no `--secret` → `potter build` exit 2 naming `s` (existing rule).

- [ ] **Step 2: Run to verify failure** — `cargo test -p potter --test cli` → failures.

- [ ] **Step 3: Implement.** `plan` and `build` take `-f/--file`, `--stage`, repeated `--build-arg`. With `-f`, skip `plan_repo` entirely; everything after planning (validation, `build`, outputs, signing, progress) is the existing path. The base config cache is the existing content store under `$POTTER_HOME` (config blobs by digest); tag → digest resolution hits the registry each plan, as `docker build` does.

- [ ] **Step 4: Run** — `cargo test --all` → PASS.

- [ ] **Step 5: Commit** — `feat(cli): build Dockerfiles with -f, --stage and --build-arg`

---

### Task 10: Fixtures, snapshots and CI

**Files:**
- Create: `fixtures/dockerfile/{go-multistage,laravel-cache,heredocs,secrets,node-bind,scratch-static}/` each with `Dockerfile`, context files, `bases.json` (the `BaseConfigs` for the offline lowering snapshot in Task 4), `expected.linux-amd64.fs`, `expected.linux-arm64.fs`, `expected.linux-amd64.config.json`, `expected.linux-arm64.config.json`
- Create: `scripts/dockerfile-snapshot.sh`, `crates/potter/tests/dockerfile.rs`
- Modify: `.github/workflows/ci.yml` (run `dockerfile.rs` in the `sandbox` job and, with `--executor vm`, in `vm-x86_64`), `crates/potter-dockerfile/tests/lower.rs` (the insta snapshots from Task 4)

**Interfaces:**
- Consumes: the CLI from Task 9.
- Produces: `scripts/dockerfile-snapshot.sh <fixture-dir> [platform…]` (default both platforms) writes the `expected.*` files; `crates/potter/tests/dockerfile.rs` with one test per fixture.

Fixture rules (so buildx and potter can agree byte for byte): every base pinned by digest in `FROM`; no package-manager steps that write logs or timestamps (`apt-get`, `apk add`); Go built with `-trimpath -ldflags=-buildid=`; Node with `npm ci --no-audit --no-fund` and a committed lockfile; Composer with `--no-scripts` and a committed lockfile. Content per fixture:
- `go-multistage`: `golang` build stage with a cache mount for `/root/.cache/go-build`, `FROM scratch` final with `COPY --from`, `ENTRYPOINT`.
- `laravel-cache`: `composer` stage with `--mount=type=cache,target=/tmp/cache`, `php:8.4-cli` final, `COPY --chown=www-data:www-data`, `WORKDIR /var/www`, `EXPOSE 8000`, `CMD`.
- `heredocs`: `RUN <<EOF` (multi-line shell), `RUN <<EOF python3` on a python base, `COPY <<a.conf <<b.conf /etc/app/`, `<<-` tab stripping.
- `secrets`: `RUN --mount=type=secret,id=token cat /run/secrets/token > /dev/null && echo ok > /ok`; the test passes `--secret id=token,src=…` and asserts the secret's bytes appear in no layer.
- `node-bind`: `RUN --mount=type=bind,source=package.json,target=package.json --mount=type=bind,source=package-lock.json,target=package-lock.json --mount=type=cache,target=/root/.npm npm ci`, then `COPY . .`, `USER node`.
- `scratch-static`: `FROM scratch`, `COPY --chmod=0755 bin /bin`, `LABEL`, `STOPSIGNAL`, `HEALTHCHECK`, `VOLUME`.

Manifest line format (one per path, sorted by path, `\t`-separated): `path kind mode uid:gid size sha256 link` with `kind` in `f d l c b p`, `mode` octal 4 digits, `-` for fields that don't apply. Comparison tolerances: mtimes are not in the manifest; context-file modes are compared as `exec bit only` for entries a `COPY` placed from the context without `--chmod` (the test knows those paths from the plan's `Inputs` steps); everything else exact. Config comparison: parse both JSONs, compare `Env` as a set, every other field exactly, skipping `UNSUPPORTED_CONFIG_FIELDS` from Task 8, `created`, `history` and `rootfs`.

- [ ] **Step 1: Write the fixtures and the script.** The script runs `docker buildx build --platform <p> --output type=oci,dest=<tmp>.tar <fixture>` (secrets fixture: `--secret id=token,src=<fixture>/token.txt`), unpacks the OCI layout, applies the layers in order with whiteouts into a temp tree, writes the manifest and the normalised config. Requires Docker with buildx and binfmt for the non-native platform; it prints what it ran.

- [ ] **Step 2: Generate and commit the snapshots** on the developer machine: `scripts/dockerfile-snapshot.sh fixtures/dockerfile/<name>` for all six. (Docker is unreachable from the sandbox; this step needs the user's permission prompt.) Also write each `bases.json` with `potter plan -f` resolution output (add a hidden `--dump-bases` flag only if needed; otherwise a small `cargo run --example` in `potter-dockerfile` is fine — builder's call).

- [ ] **Step 3: Write `crates/potter/tests/dockerfile.rs`:** per fixture, `potter build -f … --executor <POTTER_TEST_EXECUTOR or ns> --output oci-layout=<tmp>`, build the same manifest and config from the output, compare with the platform's `expected.*` files under the tolerances above; skip (with a printed reason) off Linux, without network, or without the executor's prerequisites, as the existing suites do; `POTTER_REQUIRE_DOCKERFILE_TESTS=1` turns a skip into a failure. Plus `secrets_not_in_layers`: grep every layer blob of the secrets fixture's output for the token bytes → absent.

- [ ] **Step 4: Run locally in Lima (arm64, ns and vm) and add the CI steps.** `sandbox` job: `POTTER_REQUIRE_DOCKERFILE_TESTS=1 cargo test -p potter --test dockerfile`. `vm-x86_64` job: the same with `POTTER_TEST_EXECUTOR=vm`.

Run: in Lima, `limactl shell vmkit -- sg kvm -c 'cd <worktree> && CARGO_TARGET_DIR=$HOME/target-p5a POTTER_TEST_EXECUTOR=ns cargo test -p potter --test dockerfile -- --test-threads=1'`, then the same with `vm` and the kernel/kiln-init env from `scripts/vm-tests.sh`.
Expected: 7 passed (six fixtures plus `secrets_not_in_layers`) for each executor. Any mismatch is a real difference: fix potter (Tasks 4–8), never the snapshot, unless the buildx side is non-deterministic, in which case fix the fixture.

- [ ] **Step 5: Commit** — `test: dockerfile fixtures checked against buildx snapshots`

---

### Task 11: Docs

**Files:**
- Modify: `docs/superpowers/specs/2026-10-04-potter-design.md` (rev 1.9: revision-history line; §5.1 IR additions; §6.3 lowering detail, plan-time bases, P5a refusals; §11 `-f`, `--stage`, `--build-arg`, `--affected` with `-f` refused; §14.1 the six fixtures; §14.3 the mode tolerance and the snapshot check; §15 P5 split into P5a/P5b), `docs/superpowers/HANDOFF.md` (a P5a section: what shipped, decisions, kiln follow-ups found in Task 8, P5b scope from the design doc, how to regenerate snapshots), `README.md` (one usage line for `potter build -f`).

- [ ] **Step 1: Write the doc changes** — copy decisions from the design doc and this plan; don't restate code.
- [ ] **Step 2: Check** — `cargo test --all` (doc tests, schema tests) still pass; links resolve.
- [ ] **Step 3: Commit** — `docs: P5a in the spec (rev 1.9), handoff and readme`

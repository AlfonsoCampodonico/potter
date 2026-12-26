//! Dockerfile builds end to end, checked against `docker buildx` (design §10): `potter build -f` must
//! produce the filesystem and the config buildx produces for each fixture in `fixtures/dockerfile`.
//!
//! With `POTTER_TEST_BUILDX=1` (CI) buildx builds the same context in the same test run, and nothing is
//! relaxed. Without it, the fixture's snapshot of an earlier buildx build stands in
//! (`scripts/dockerfile-snapshot.sh`), for machines and executors without Docker.
//!
//! Linux only, and the bases come from Docker Hub: the builds skip without `POTTER_TEST_NETWORK=1` or
//! without the executor's prerequisites (`POTTER_TEST_EXECUTOR`, `ns` by default: `VMKIT_SANDBOX`; `vm`:
//! also `POTTER_TEST_KERNEL` and `POTTER_TEST_KILN_INIT`, as `scripts/vm-tests.sh` sets them).
//! `POTTER_REQUIRE_DOCKERFILE_TESTS=1` turns a skip into a failure.
//!
//! Comparison: the filesystem manifests line for line, except that, against a snapshot, an entry a `COPY`
//! placed from the context without `--chmod` compares only its exec bits (a checkout's modes follow the umask); the configs
//! field for field, `Env` as a set, leaving out `created`, `history`, `rootfs` and the fields kiln-oci cannot
//! write yet (`potter_exec::assemble::UNSUPPORTED_CONFIG_FIELDS`).
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[path = "support/oci_fs.rs"]
mod oci_fs;

#[cfg(target_os = "linux")]
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

fn fixture_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/dockerfile")
        .join(name)
}

/// This machine's platform as the `expected.<os>-<arch>.*` files name it.
fn platform() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "linux-amd64",
        "aarch64" => "linux-arm64",
        other => panic!("no buildx snapshots for {other}"),
    }
}

fn required() -> bool {
    std::env::var_os("POTTER_REQUIRE_DOCKERFILE_TESTS").is_some_and(|v| v == "1")
}

/// Print why a build test skips; fail instead under `POTTER_REQUIRE_DOCKERFILE_TESTS=1`.
fn skip(why: &str) {
    assert!(!required(), "POTTER_REQUIRE_DOCKERFILE_TESTS=1, but {why}");
    eprintln!("skipped: {why}");
}

/// Which executor builds the fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Executor {
    Ns,
    Vm,
}

fn executor() -> Executor {
    match std::env::var("POTTER_TEST_EXECUTOR").as_deref() {
        Err(_) | Ok("ns") => Executor::Ns,
        Ok("vm") => Executor::Vm,
        Ok(other) => panic!("POTTER_TEST_EXECUTOR={other}: expected ns or vm"),
    }
}

/// The filesystem manifest as `path -> the other fields`.
fn manifest_lines(text: &str) -> BTreeMap<String, Vec<String>> {
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut fields = l.split('\t').map(str::to_string);
            let path = fields.next().unwrap_or_default();
            (path, fields.collect())
        })
        .collect()
}

/// `mode` (four octal digits) reduced to its exec bits.
fn exec_bits(mode: &str) -> String {
    u32::from_str_radix(mode, 8).map_or_else(|_| mode.to_string(), |m| format!("{:03o}", m & 0o111))
}

/// The differences between two filesystem manifests, the paths in `relaxed` compared on their exec bits
/// only; empty when they agree.
fn compare_fs(expected: &str, actual: &str, relaxed: &BTreeSet<String>) -> Vec<String> {
    let (e, a) = (manifest_lines(expected), manifest_lines(actual));
    let mut out = Vec::new();
    for path in e.keys().chain(a.keys()).collect::<BTreeSet<_>>() {
        match (e.get(path), a.get(path)) {
            (Some(x), None) => out.push(format!("- {path}\t{}", x.join("\t"))),
            (None, Some(y)) => out.push(format!("+ {path}\t{}", y.join("\t"))),
            (Some(x), Some(y)) => {
                let relax = |f: &[String]| -> Vec<String> {
                    let mut f = f.to_vec();
                    if relaxed.contains(path.as_str()) && f.len() > 1 {
                        f[1] = exec_bits(&f[1]);
                    }
                    f
                };
                if relax(x) != relax(y) {
                    out.push(format!("- {path}\t{}", x.join("\t")));
                    out.push(format!("+ {path}\t{}", y.join("\t")));
                }
            }
            (None, None) => {}
        }
    }
    out
}

/// `config` without what the comparison leaves out, and its `Env` as a set.
fn comparable_config(config: &Value) -> (Value, BTreeSet<String>) {
    let mut c = oci_fs::normalise_config(config);
    let mut env = BTreeSet::new();
    if let Some(inner) = c.get_mut("config").and_then(Value::as_object_mut) {
        for field in potter_exec::assemble::UNSUPPORTED_CONFIG_FIELDS {
            inner.remove(*field);
        }
        if let Some(Value::Array(e)) = inner.remove("Env") {
            env = e.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
        }
    }
    (c, env)
}

/// The differences between two image configs; empty when they agree.
fn compare_config(expected: &Value, actual: &Value) -> Vec<String> {
    let ((e, e_env), (a, a_env)) = (comparable_config(expected), comparable_config(actual));
    let mut out = Vec::new();
    for kv in e_env.difference(&a_env) {
        out.push(format!("- Env {kv}"));
    }
    for kv in a_env.difference(&e_env) {
        out.push(format!("+ Env {kv}"));
    }
    if e != a {
        out.push(format!(
            "- {}\n+ {}",
            serde_json::to_string(&e).unwrap(),
            serde_json::to_string(&a).unwrap()
        ));
    }
    out
}

/// Every path a `COPY` from the context without `--chmod` places in the image's own chain (the plan's
/// `inputs` steps without a mode): each source's files under its destination, as Docker copies them (a
/// directory's contents into the destination, which takes the directory's mode; a file into a
/// destination ending in `/`, or as the destination). `context` is the build context.
fn context_paths(plan: &Value, context: &Path) -> BTreeSet<String> {
    fn walk(dir: &Path, at: &str, out: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = format!("{at}/{}", entry.file_name().to_str().unwrap());
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &path, out);
            }
            out.insert(path);
        }
    }
    let mut out = BTreeSet::new();
    let inputs = plan["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|t| t["build"]["steps"].as_array().into_iter().flatten())
        .filter(|s| s["kind"] == "inputs" && s["mode"].is_null());
    for step in inputs {
        let dest = step["dest"].as_str().unwrap();
        let dir = dest.trim_end_matches('/');
        for source in step["include"].as_array().unwrap() {
            let source = source.as_str().unwrap();
            assert!(
                !source.contains(['*', '?', '[']),
                "{source}: wildcard sources are not mapped; name the files"
            );
            let src = context.join(source);
            if src.is_dir() {
                if !dir.is_empty() {
                    out.insert(dir.to_string());
                }
                walk(&src, dir, &mut out);
            } else if dest.ends_with('/') {
                let name = src.file_name().unwrap().to_str().unwrap();
                out.insert(format!("{dir}/{name}"));
            } else {
                out.insert(dir.to_string());
            }
        }
    }
    out
}

#[test]
fn comparison_relaxes_context_modes_to_exec_bits_only() {
    let expected = "/app\td\t0755\t0:0\t-\t-\t-\n/app/a\tf\t0644\t0:0\t1\tx\t-\n/etc/x\tf\t0644\t0:0\t1\ty\t-\n";
    let umask = "/app\td\t0775\t0:0\t-\t-\t-\n/app/a\tf\t0664\t0:0\t1\tx\t-\n/etc/x\tf\t0644\t0:0\t1\ty\t-\n";
    let relaxed: BTreeSet<String> = ["/app".to_string(), "/app/a".to_string()].into();
    assert!(compare_fs(expected, umask, &relaxed).is_empty());
    let exec = umask.replace("0664", "0775");
    assert_eq!(compare_fs(expected, &exec, &relaxed).len(), 2);
    let elsewhere = expected.replace("/etc/x\tf\t0644", "/etc/x\tf\t0664");
    assert_eq!(compare_fs(expected, &elsewhere, &relaxed).len(), 2);
    let only_a: BTreeSet<String> = ["/app/a".to_string()].into();
    assert_eq!(compare_fs(expected, umask, &only_a).len(), 2, "/app is not relaxed");
    assert_eq!(compare_fs(expected, umask, &BTreeSet::new()).len(), 4);
    assert_eq!(compare_fs(expected, "", &BTreeSet::new()).len(), 3);
}

#[test]
fn context_paths_are_the_copied_files_under_their_destination() {
    let ctx = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ctx.path().join("public/css")).unwrap();
    std::fs::write(ctx.path().join("public/index.php"), "").unwrap();
    std::fs::write(ctx.path().join("public/css/a.css"), "").unwrap();
    std::fs::write(ctx.path().join("a.txt"), "").unwrap();
    let inputs = |include: &[&str], dest: &str| serde_json::json!({"kind": "inputs", "include": include, "dest": dest});
    let plan = |steps: Vec<Value>| serde_json::json!({"targets": [{"build": {"steps": steps}}]});
    let paths = |steps| context_paths(&plan(steps), ctx.path()).into_iter().collect::<Vec<_>>();
    assert_eq!(
        paths(vec![inputs(&["public"], "/var/www/public")]),
        [
            "/var/www/public",
            "/var/www/public/css",
            "/var/www/public/css/a.css",
            "/var/www/public/index.php"
        ]
    );
    assert_eq!(paths(vec![inputs(&["a.txt"], "/app/")]), ["/app/a.txt"]);
    assert_eq!(paths(vec![inputs(&["a.txt"], "/etc/b.txt")]), ["/etc/b.txt"]);
    assert_eq!(
        paths(vec![inputs(&["."], "/")]),
        [
            "/a.txt",
            "/public",
            "/public/css",
            "/public/css/a.css",
            "/public/index.php"
        ],
        "COPY . / maps the context's files, not the whole tree"
    );
    let mut chmod = inputs(&["a.txt"], "/app/");
    chmod["mode"] = serde_json::json!(0o755);
    assert!(paths(vec![chmod]).is_empty(), "a --chmod copy is compared exactly");
}

#[test]
fn config_comparison_takes_env_as_a_set_and_skips_unsupported_fields() {
    let expected = serde_json::json!({
        "architecture": "amd64", "os": "linux", "created": "2020-01-01T00:00:00Z",
        "history": [{"created_by": "x"}], "rootfs": {"type": "layers", "diff_ids": []},
        "config": {"Env": ["A=1", "B=2"], "Volumes": {"/data": {}}, "Cmd": ["x"]}
    });
    let actual = serde_json::json!({
        "os": "linux", "architecture": "amd64",
        "config": {"Cmd": ["x"], "Env": ["B=2", "A=1"]}
    });
    assert!(compare_config(&expected, &actual).is_empty());
    let mut other = actual.clone();
    other["config"]["Cmd"] = serde_json::json!(["y"]);
    assert_eq!(compare_config(&expected, &other).len(), 1);
    other["config"]["Env"] = serde_json::json!(["A=1"]);
    assert_eq!(compare_config(&expected, &other).len(), 2);
}

#[test]
fn layers_apply_in_order_with_whiteouts_and_opaque_directories() {
    use kiln_erofs::testtar::{Opts, TarBuilder};
    let o = Opts::default();
    let mut lower = TarBuilder::new();
    lower
        .dir("etc", &Opts::default().mode(0o755))
        .file("etc/a", b"a", &o)
        .file("etc/b", b"b", &o)
        .dir("opt", &Opts::default().mode(0o755))
        .file("opt/old", b"old", &o)
        .file("keep/x", b"x", &o);
    let mut upper = TarBuilder::new();
    upper
        .whiteout("etc/a")
        .file("opt/new", b"new", &o)
        .opaque("opt")
        .symlink("link", "/etc/b", &o)
        .hardlink("keep/y", "keep/x");
    let mut tree = oci_fs::Tree::new();
    oci_fs::apply_layer(&mut tree, lower.finish().as_slice()).unwrap();
    oci_fs::apply_layer(&mut tree, upper.finish().as_slice()).unwrap();
    let paths: Vec<&str> = tree.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            "/etc", "/etc/b", "/keep", "/keep/x", "/keep/y", "/link", "/opt", "/opt/new"
        ]
    );
    assert_eq!(tree["/keep/y"], tree["/keep/x"]);
    assert_eq!(tree["/link"].link.as_deref(), Some("/etc/b"));
    let text = oci_fs::render(&tree);
    assert!(text.contains("/keep\td\t0755\t0:0\t-\t-\t-\n"), "{text}");
    assert!(
        text.contains(
            "/opt/new\tf\t0644\t0:0\t3\t11507a0e2f5e69d5dfa40a62a1bd7b6ee57e6bcd85c67c9b8431b36fff21c437\t-\n"
        ),
        "{text}"
    );
}

#[test]
fn an_unknown_tar_entry_type_is_an_error() {
    use kiln_erofs::testtar::{Opts, TarBuilder};
    let mut t = TarBuilder::new();
    t.entry(b"odd", b'Z', b"", b"", (0, 0), &Opts::default());
    let err = oci_fs::apply_layer(&mut oci_fs::Tree::new(), t.finish().as_slice()).unwrap_err();
    assert!(err.to_string().contains("/odd: unsupported tar entry type"), "{err}");
}

#[cfg(target_os = "linux")]
mod build {
    use super::*;
    use assert_cmd::Command;
    use std::os::unix::fs::PermissionsExt;
    use support::Ctx;

    /// The fixture's token file: the secret `secrets` mounts.
    const TOKEN: &str = "token.txt";

    /// What a build needs: the sandbox (and, for VM builds, the kernel and kiln-init); `None` (the test
    /// skips) when any of it is missing.
    fn setup() -> Option<(Ctx, Option<&'static support::VmEnv>)> {
        if std::env::var_os("POTTER_TEST_NETWORK").is_none_or(|v| v != "1") {
            skip("the bases come from Docker Hub: set POTTER_TEST_NETWORK=1");
            return None;
        }
        let vm = match executor() {
            Executor::Ns => None,
            Executor::Vm => match support::vm_env() {
                Some(env) => Some(env),
                None => {
                    skip("POTTER_TEST_EXECUTOR=vm needs POTTER_TEST_KERNEL and POTTER_TEST_KILN_INIT");
                    return None;
                }
            },
        };
        match Ctx::new() {
            Some(ctx) => Some((ctx, vm)),
            None => {
                skip("no VMKIT_SANDBOX");
                None
            }
        }
    }

    /// The fixture copied into a fresh context, its modes reduced to 0644 / 0755 (a checkout's follow
    /// the umask; buildx read 0644 / 0755).
    fn context(name: &str) -> tempfile::TempDir {
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755)).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let (src, dst) = (entry.path(), to.join(entry.file_name()));
                if entry.file_type().unwrap().is_dir() {
                    copy(&src, &dst);
                } else {
                    std::fs::copy(&src, &dst).unwrap();
                    let exec = std::fs::metadata(&src).unwrap().permissions().mode() & 0o111 != 0;
                    let mode = if exec { 0o755 } else { 0o644 };
                    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(mode)).unwrap();
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture_dir(name), dir.path());
        dir
    }

    /// `potter <args> -f <ctx>/Dockerfile [--secret …] <ctx>` with the executor's flags for `build`.
    fn potter(ctx: &Ctx, vm: Option<&support::VmEnv>, args: &[&str], context: &Path) -> (i32, String, String) {
        let mut cmd = Command::cargo_bin("potter").unwrap();
        cmd.args(args);
        if args[0] == "build" {
            match vm {
                None => {
                    cmd.args(["--executor", "ns"]);
                }
                Some(env) => {
                    cmd.args(["--executor", "vm", "--kernel"])
                        .arg(&env.kernel)
                        .arg("--kiln-init")
                        .arg(&env.init);
                }
            }
        }
        cmd.arg("-f").arg(context.join("Dockerfile"));
        if args[0] == "build" && context.join(TOKEN).exists() {
            cmd.arg("--secret")
                .arg(format!("id=token,src={}", context.join(TOKEN).display()));
        }
        let out = cmd
            .arg(context)
            .env("KILN_HOME", ctx.store.root())
            .env("POTTER_HOME", ctx.home.root())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// The OCI manifest potter's `potter/app:latest` was assembled from.
    fn built_manifest(ctx: &Ctx) -> Value {
        let digest = kiln_image::resolve_name(&ctx.store, "potter/app:latest").unwrap();
        let loaded = kiln_image::load(&ctx.store, &digest).unwrap();
        let source = &loaded.entries[0].1.config.source.manifest_digest;
        serde_json::from_slice(&ctx.store.read_metadata(source).unwrap()).unwrap()
    }

    fn blob(ctx: &Ctx, digest: &str) -> std::io::Result<std::fs::File> {
        let d = kiln_store::Digest::parse(digest).map_err(std::io::Error::other)?;
        ctx.store.open_blob(&d).map_err(std::io::Error::other)
    }

    fn read_blob(ctx: &Ctx, digest: &str) -> Vec<u8> {
        let d = kiln_store::Digest::parse(digest).unwrap();
        ctx.store.read_metadata(&d).unwrap_or_else(|_| {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut blob(ctx, digest).unwrap(), &mut bytes).unwrap();
            bytes
        })
    }

    /// Build fixture `name` and return the context, the potter context, the build's OCI manifest and the plan.
    fn build(name: &str) -> Option<(Ctx, tempfile::TempDir, Value, Value)> {
        let (ctx, vm) = setup()?;
        let dir = context(name);
        let (code, stdout, stderr) = potter(&ctx, None, &["plan", "--json"], dir.path());
        assert_eq!(code, 0, "{name}: potter plan -f: {stderr}");
        let plan: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{name}: plan JSON: {e}\n{stdout}"));
        let (code, stdout, stderr) = potter(&ctx, vm, &["build"], dir.path());
        assert_eq!(code, 0, "{name}: potter build -f exited {code}\n{stderr}");
        assert!(stdout.starts_with("potter/app:latest sha256:"), "{stdout}");
        let manifest = built_manifest(&ctx);
        Some((ctx, dir, manifest, plan))
    }

    /// Whether buildx builds every fixture too (`POTTER_TEST_BUILDX=1`).
    fn live() -> bool {
        std::env::var_os("POTTER_TEST_BUILDX").is_some_and(|v| v == "1")
    }

    /// `context` built by `docker buildx`, on the builder in use: its filesystem manifest and its config.
    fn buildx(context: &Path) -> (String, Value) {
        let out = tempfile::tempdir().unwrap();
        let tar = out.path().join("image.tar");
        let mut cmd = std::process::Command::new("docker");
        cmd.args(["buildx", "build", "--provenance=false", "--sbom=false", "--output"])
            .arg(format!("type=oci,dest={}", tar.display()));
        if context.join(TOKEN).exists() {
            cmd.arg("--secret")
                .arg(format!("id=token,src={}", context.join(TOKEN).display()));
        }
        let run = cmd.arg(context).output().expect("docker, for POTTER_TEST_BUILDX=1");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "docker buildx build failed:\n{stderr}");
        let layout = out.path().join("layout");
        tar::Archive::new(std::fs::File::open(&tar).unwrap())
            .unpack(&layout)
            .unwrap();
        oci_fs::layout_snapshot(&layout, &platform().replace('-', "/")).unwrap()
    }

    /// The committed snapshot of fixture `name` for this platform.
    fn snapshot(name: &str) -> (String, Value) {
        let read = |suffix: &str| {
            std::fs::read_to_string(fixture_dir(name).join(format!("expected.{}.{suffix}", platform()))).unwrap()
        };
        (read("fs"), serde_json::from_str(&read("config.json")).unwrap())
    }

    /// Build fixture `name` and compare it with what buildx makes of it.
    fn check(name: &str) {
        let Some((ctx, dir, manifest, plan)) = build(name) else {
            return;
        };
        let tree = oci_fs::filesystem(&manifest, |d| blob(&ctx, d)).unwrap();
        let fs = oci_fs::render(&tree);
        let config_digest = manifest["config"]["digest"].as_str().unwrap();
        let config: Value = serde_json::from_slice(&read_blob(&ctx, config_digest)).unwrap();

        let ((expected_fs, expected_config), relaxed) = if live() {
            (buildx(dir.path()), BTreeSet::new())
        } else {
            (snapshot(name), context_paths(&plan, dir.path()))
        };
        let mut diff = compare_fs(&expected_fs, &fs, &relaxed);
        diff.extend(compare_config(&expected_config, &config));
        assert!(
            diff.is_empty(),
            "{name}: potter's image differs from buildx's (- buildx, + potter):\n{}",
            diff.join("\n")
        );
    }

    #[test]
    fn go_multistage() {
        check("go-multistage");
    }

    #[test]
    fn laravel_cache() {
        check("laravel-cache");
    }

    #[test]
    fn heredocs() {
        check("heredocs");
    }

    #[test]
    fn secrets() {
        check("secrets");
    }

    /// VM builds cannot bind-mount yet (kiln's build mode has no read-only step disks): under
    /// `POTTER_TEST_EXECUTOR=vm` the fixture checks that refusal instead.
    #[test]
    fn node_bind() {
        if executor() == Executor::Ns {
            return check("node-bind");
        }
        let Some((ctx, vm)) = setup() else { return };
        let dir = context("node-bind");
        let (code, _, stderr) = potter(&ctx, vm, &["build"], dir.path());
        assert_eq!(code, 2, "{stderr}");
        assert!(stderr.contains("read-only step disks in kiln's build mode"), "{stderr}");
    }

    #[test]
    fn add_archive() {
        check("add-archive");
    }

    #[test]
    fn scratch_static() {
        check("scratch-static");
    }

    /// The secret's bytes are in no layer blob of the image (compressed or not).
    #[test]
    fn secrets_not_in_layers() {
        let Some((ctx, dir, manifest, _)) = build("secrets") else {
            return;
        };
        let token = std::fs::read(dir.path().join(TOKEN)).unwrap();
        let token = token.strip_suffix(b"\n").unwrap_or(&token);
        let mut layers = 0;
        for layer in manifest["layers"].as_array().unwrap() {
            let (digest, media_type) = (layer["digest"].as_str().unwrap(), layer["mediaType"].as_str().unwrap());
            let mut raw = Vec::new();
            std::io::Read::read_to_end(&mut blob(&ctx, digest).unwrap(), &mut raw).unwrap();
            let mut plain = Vec::new();
            std::io::Read::read_to_end(&mut oci_fs::decompress(media_type, raw.as_slice()).unwrap(), &mut plain)
                .unwrap();
            for bytes in [&raw, &plain] {
                assert!(
                    !bytes.windows(token.len()).any(|w| w == token),
                    "the secret is in layer {digest}"
                );
            }
            layers += 1;
        }
        assert!(layers >= 2, "the base and the RUN's layer: {layers}");
    }
}

/// Off Linux the builds cannot run: say so, or fail under `POTTER_REQUIRE_DOCKERFILE_TESTS=1`.
#[cfg(not(target_os = "linux"))]
#[test]
fn builds_need_linux() {
    skip("potter builds need Linux");
}

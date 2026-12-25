use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").join(name)
}

fn potter() -> Command {
    Command::cargo_bin("potter").unwrap()
}

#[test]
fn plan_human_output() {
    potter()
        .args(["plan"])
        .arg(fixture("laravel"))
        .assert()
        .success()
        .stdout(predicate::str::contains("target app (laravel, root .)"))
        .stdout(predicate::str::contains("php artisan queue:work"))
        .stdout(predicate::str::contains("(+ php-fpm)"));
}

#[test]
fn plan_json_is_canonical() {
    let out = potter()
        .args(["plan", "--json"])
        .arg(fixture("nestjs"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["schema"], "potter.plan/v1");
    assert!(!text.trim_end().contains('\n'), "canonical JSON is a single line");
}

#[test]
fn plan_explain() {
    potter()
        .args(["plan", "--explain"])
        .arg(fixture("php-composer"))
        .assert()
        .success()
        .stdout(predicate::str::contains("decisions for target app:"))
        .stdout(predicate::str::contains("composer.json require.php = ^8.3"));
}

#[test]
fn json_and_explain_conflict() {
    potter()
        .args(["plan", "--json", "--explain"])
        .arg(fixture("nestjs"))
        .assert()
        .code(2);
}

#[test]
fn ambiguous_exits_2() {
    potter()
        .args(["plan"])
        .arg(fixture("ambiguous"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("all claim the build root"));
}

#[test]
fn missing_path_exits_2() {
    potter().args(["plan", "/definitely/not/here"]).assert().code(2);
}

#[test]
fn unknown_target_exits_2() {
    potter()
        .args(["plan", "--target", "nope"])
        .arg(fixture("explicit-go"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("no target named `nope`"));
}

#[test]
fn detect_lists_claims() {
    potter()
        .args(["detect"])
        .arg(fixture("laravel"))
        .assert()
        .success()
        .stdout(predicate::str::contains("laravel"))
        .stdout(predicate::str::contains("chosen: laravel"));
}

#[test]
fn detect_monorepo_root_hints() {
    potter()
        .args(["detect"])
        .arg(fixture("monorepo-root"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("[target.backend]"));
}

#[test]
fn repo_text_in_errors_is_sanitised() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("composer.json"),
        "{\"require\":{\"php\":\"\\u001b[31mx\"}}",
    )
    .unwrap();
    std::fs::write(d.path().join("composer.lock"), "{\"packages\":[]}").unwrap();
    let out = potter()
        .arg("plan")
        .arg(d.path())
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    let err = String::from_utf8(out).unwrap();
    assert!(!err.contains('\u{1b}'), "{err:?}");
    assert!(err.contains("\\u{1b}"), "{err:?}");
}

#[test]
fn max_layers_enters_the_plan_and_wins_over_potter_toml() {
    let plan = |args: &[&str], dir: &Path| -> serde_json::Value {
        let out = potter()
            .args(["plan", "--json"])
            .args(args)
            .arg(dir)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };
    let budget = |v: &serde_json::Value| v["targets"][0]["image"]["max_layers"].clone();
    // Unset: absent, so plans without a budget keep their hash.
    assert_eq!(budget(&plan(&[], &fixture("nestjs"))), serde_json::Value::Null);
    assert_eq!(budget(&plan(&["--max-layers", "24"], &fixture("nestjs"))), 24);

    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("potter.toml"),
        "[target.app]\nprovider = \"none\"\n[target.app.base]\noci = \"debian:13\"\n\
         [target.app.process.web]\ncmd = [\"/bin/x\"]\n[target.app.image]\nmax_layers = 16\n",
    )
    .unwrap();
    assert_eq!(budget(&plan(&[], d.path())), 16);
    assert_eq!(budget(&plan(&["--max-layers", "12"], d.path())), 12);
    potter()
        .args(["plan"])
        .arg(d.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("max layers: 16"));
}

#[test]
fn max_layers_out_of_range_is_a_usage_error() {
    for bad in ["2", "129", "0", "-1", "ten"] {
        let flag = format!("--max-layers={bad}");
        potter()
            .args(["plan", &flag])
            .arg(fixture("nestjs"))
            .assert()
            .code(2)
            .stderr(predicate::str::contains("--max-layers"));
        potter()
            .args(["build", "--executor", "ns", &flag])
            .arg(fixture("nestjs"))
            .assert()
            .code(2);
    }
}

fn bare() -> assert_cmd::Command {
    let mut c = potter();
    c.env_remove("POTTER_KERNEL")
        .env_remove("POTTER_KILN_INIT")
        .env_remove("POTTER_VMM");
    c
}

#[test]
fn build_never_picks_an_executor_by_itself() {
    bare()
        .args(["build"])
        .arg(fixture("explicit-go"))
        .assert()
        .code(4)
        .stderr(predicate::str::contains("--executor vm").and(predicate::str::contains("--executor ns")));
}

#[cfg(not(target_os = "linux"))]
#[test]
fn a_vm_build_off_linux_exits_4_and_says_why() {
    bare()
        .args(["build", "--executor", "vm"])
        .arg(fixture("explicit-go"))
        .assert()
        .code(4)
        .stderr(predicate::str::contains("VM builds need Linux with KVM"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_vm_build_checks_given_paths_and_the_vmm_before_it_downloads_anything() {
    let home = tempfile::tempdir().unwrap();
    let vm = |extra: &[&str]| {
        let mut c = bare();
        c.env("KILN_HOME", home.path().join("kiln"))
            .env("POTTER_HOME", home.path().join("potter"))
            .env("VMKIT_FIRECRACKER", "/nonexistent")
            .args(["build", "--executor", "vm"])
            .args(extra)
            .arg(fixture("explicit-go"));
        c.assert()
            .code(4)
            .stderr(predicate::str::contains("fetching the pinned").not())
    };
    // Neither flag is required: without them, the first thing missing is the VMM.
    vm(&[]).stderr(predicate::str::contains("VM builds need firecracker"));
    vm(&["--kernel", "/nonexistent"]).stderr(predicate::str::contains("the kernel /nonexistent is not a file"));
    vm(&["--kiln-init", "/nonexistent"]).stderr(predicate::str::contains("kiln-init /nonexistent is not a file"));
}

#[test]
fn an_unknown_vmm_is_a_usage_error() {
    bare()
        .args(["build", "--executor", "vm", "--vmm", "qemu"])
        .arg(fixture("explicit-go"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("unknown VMM"));
}

fn build_fails(args: &[&str], code: i32, message: &str) {
    potter()
        .args(["build", "--executor", "ns"])
        .args(args)
        .arg(fixture("nestjs"))
        .assert()
        .code(code)
        .stderr(predicate::str::contains(message));
}

#[test]
fn a_tag_without_one_target_is_a_usage_error_before_any_home_opens() {
    let dir = tempfile::tempdir().unwrap();
    let not_a_dir = dir.path().join("file");
    std::fs::write(&not_a_dir, b"x").unwrap();
    potter()
        .args(["build", "--executor", "ns", "--tag", "x"])
        .arg(fixture("nestjs"))
        .env("POTTER_HOME", &not_a_dir)
        .env("KILN_HOME", &not_a_dir)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--tag needs exactly one --target"));
}

#[test]
fn output_flags_are_checked_before_anything_runs() {
    build_fails(&["--output", "oci=x"], 2, "--output: expected registry=<ref>");
    for empty in ["oci-archive=", "oci-layout="] {
        build_fails(&["--output", empty], 2, "--output: expected registry=<ref>");
    }
    build_fails(
        &["--output", "oci-archive=-", "--progress", "json", "--target", "app"],
        2,
        "both write to stdout",
    );
    build_fails(
        &["--output", "oci-archive=x.tar"],
        2,
        "--output needs exactly one --target",
    );
    build_fails(&["--output", "registry=Bad Ref"], 2, "--output");
    build_fails(
        &["--output", "registry=r.example/app:1"],
        2,
        "--output needs exactly one --target",
    );
    build_fails(
        &["--sign-key", "k.pem", "--target", "app"],
        2,
        "--sign-key needs --output",
    );
    build_fails(
        &[
            "--output",
            "registry=r.example/app:1",
            "--target",
            "app",
            "--sign-key",
            "kms://alias/x",
        ],
        2,
        "KMS",
    );
}

#[test]
fn a_tenant_key_file_must_hold_32_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let short = dir.path().join("short");
    std::fs::write(&short, b"abc").unwrap();
    build_fails(&["--tenant-key-file", short.to_str().unwrap()], 2, "32 bytes or 64 hex");
    build_fails(&["--tenant-key-file", "/nonexistent/key"], 4, "--tenant-key-file");
}

#[test]
fn key_generate_ed25519_writes_0600_key() {
    let dir = tempfile::tempdir().unwrap();
    potter()
        .args(["key", "generate", "--ed25519"])
        .arg(dir.path())
        .assert()
        .success();
    let private = dir.path().join("catalog.key");
    let pem = std::fs::read_to_string(&private).unwrap();
    assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----"), "{pem}");
    assert!(
        std::fs::read_to_string(dir.path().join("catalog.pub"))
            .unwrap()
            .contains("BEGIN PUBLIC KEY")
    );
    assert!(!dir.path().join("potter.key").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&private).unwrap().permissions().mode() & 0o777, 0o600);
    }
    potter()
        .args(["key", "generate", "--ed25519"])
        .arg(dir.path())
        .assert()
        .code(2);
}

#[test]
fn key_generate_then_verify_a_published_image() {
    use kiln_oci::media::{OCI_CONFIG, OCI_MANIFEST};
    use kiln_oci::{Descriptor, ImageManifest, canonical_json};
    use potter_exec::publish::{Attachment, Kind, Publisher};

    let dir = tempfile::tempdir().unwrap();
    potter().args(["key", "generate"]).arg(dir.path()).assert().success();
    let private = dir.path().join("potter.key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&private).unwrap().permissions().mode() & 0o777, 0o600);
    }
    potter().args(["key", "generate"]).arg(dir.path()).assert().code(2);
    let key = potter_supply::sign::SigningKey::load(private.to_str().unwrap()).unwrap();

    let reg = kiln_registry::testregistry::TestRegistry::start(Default::default());
    let store_dir = tempfile::tempdir().unwrap();
    let store = kiln_store::Store::open(store_dir.path()).unwrap();
    let config = store.put_bytes(b"{}").unwrap();
    let m = ImageManifest {
        schema_version: 2,
        media_type: Some(OCI_MANIFEST.into()),
        artifact_type: None,
        config: Descriptor::new(OCI_CONFIG, config, 2),
        layers: vec![],
        annotations: None,
    };
    let manifest = canonical_json(&m);
    let digest = store.put_bytes(&manifest).unwrap();
    let image = format!("{}/acme/app:v1", reg.host());
    let publisher = Publisher::new(
        &kiln_registry::Reference::parse(&image).unwrap(),
        kiln_registry::DockerConfig::anonymous(),
    )
    .unwrap();
    let subject = publisher.push_image(&store, "v1", &digest).unwrap();
    let d = digest.to_string();
    let repository = format!("{}/acme/app", reg.host());
    let statement = |p: &str| potter_supply::provenance::in_toto(&repository, &d, p, serde_json::json!({}));
    let sign = potter_supply::sign::sign_statement;
    let atts = [
        (
            Kind::Sbom,
            sign(&key, &statement(potter_supply::provenance::SPDX_PREDICATE)),
        ),
        (
            Kind::Provenance,
            sign(&key, &statement(potter_supply::provenance::SLSA_PREDICATE)),
        ),
        (Kind::Signature, potter_supply::sign::sign_manifest(&key, &manifest)),
    ]
    .map(|(kind, b)| Attachment {
        kind,
        media_type: potter_exec::publish::BUNDLE_TYPE.into(),
        bytes: serde_json::to_vec(&b).unwrap(),
    });
    publisher.attach(&store, &subject, &atts).unwrap();

    potter()
        .args(["verify", &image, "--key"])
        .arg(dir.path().join("potter.pub"))
        .assert()
        .success()
        .stdout(predicate::str::contains("sbom: verified"))
        .stdout(predicate::str::contains("signature: verified"))
        .stdout(predicate::str::contains(format!("{repository}@{digest}")));
    potter()
        .args(["verify", &image, "--expect-tenant", "acme", "--key"])
        .arg(dir.path().join("potter.pub"))
        .assert()
        .code(3)
        .stdout(predicate::str::contains("provenance: FAILED: the tenant"));
    let other = tempfile::tempdir().unwrap();
    potter().args(["key", "generate"]).arg(other.path()).assert().success();
    potter()
        .args(["verify", &image, "--key"])
        .arg(other.path().join("potter.pub"))
        .assert()
        .code(3)
        .stdout(predicate::str::contains("provenance: FAILED"));
}

#[test]
fn the_vmm_comes_from_the_flag_or_the_environment() {
    // Accepted values get past parsing: off Linux they stop at the platform check, on Linux at
    // the missing kernel, both exit 4 and never the usage error 2.
    for (env, flag) in [
        (Some("cloud-hypervisor"), None),
        (Some("qemu"), Some("firecracker")),
        (None, Some("cloud-hypervisor")),
        (None, None),
    ] {
        let mut c = bare();
        if let Some(e) = env {
            c.env("POTTER_VMM", e);
        }
        c.args(["build", "--executor", "vm"]);
        if let Some(f) = flag {
            c.args(["--vmm", f]);
        }
        c.arg(fixture("explicit-go")).assert().code(4);
    }
    bare()
        .env("POTTER_VMM", "qemu")
        .args(["build", "--executor", "vm"])
        .arg(fixture("explicit-go"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("unknown VMM"));
}

#[test]
fn the_default_vmm_is_firecracker() {
    bare()
        .args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[default: firecracker]"));
}

#[test]
fn a_rebase_dry_run_needs_no_vm_setup() {
    let kiln = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |extra: &[&str]| {
        bare()
            .env("KILN_HOME", kiln.path())
            .env("POTTER_HOME", home.path())
            .args(["rebase", "--dry-run"])
            .args(extra)
            .arg("potter/none:latest")
            .output()
            .unwrap()
    };
    let with_vm = run(&["--executor", "vm"]);
    let without = run(&[]);
    assert_eq!(with_vm.status.code(), without.status.code());
    assert_eq!(with_vm.stderr, without.stderr);
    assert!(!String::from_utf8_lossy(&with_vm.stderr).contains("VM builds need"));
}

// --- Dockerfile builds (`-f`). No network: every Dockerfile here is `FROM scratch`.

/// A context directory holding `Dockerfile` (with `text`) and a file `a`, plus homes of its own.
struct DfCtx {
    dir: tempfile::TempDir,
}

impl DfCtx {
    fn new(text: &str) -> DfCtx {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile"), text).unwrap();
        std::fs::write(dir.path().join("a"), "a").unwrap();
        std::fs::create_dir(dir.path().join(".homes")).unwrap();
        DfCtx { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn dockerfile(&self) -> PathBuf {
        self.path().join("Dockerfile")
    }

    fn cmd(&self, sub: &str) -> Command {
        let mut c = bare();
        c.arg(sub)
            .env("KILN_HOME", self.path().join(".homes/kiln"))
            .env("POTTER_HOME", self.path().join(".homes/potter"));
        c
    }

    /// `potter plan --json -f Dockerfile <ctx> <args>`, which must succeed.
    fn plan(&self, args: &[&str]) -> serde_json::Value {
        let out = self
            .cmd("plan")
            .args(["--json", "-f"])
            .arg(self.dockerfile())
            .args(args)
            .arg(self.path())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    }
}

fn df_steps(v: &serde_json::Value) -> Vec<serde_json::Value> {
    v["targets"][0]["build"]["steps"].as_array().unwrap().clone()
}

#[test]
fn plan_dockerfile_scratch() {
    let cx = DfCtx::new("FROM scratch\nCOPY a /a\nCMD [\"/a\"]\n");
    let v = cx.plan(&[]);
    let targets = v["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0]["name"], "app");
    assert_eq!(targets[0]["provider"], "dockerfile");
    let steps = df_steps(&v);
    assert!(
        steps.iter().any(|s| s["kind"] == "inputs" && s["layout"] == "docker"),
        "{steps:?}"
    );
    // Human output works on a Dockerfile plan too.
    cx.cmd("plan")
        .arg("-f")
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("target app (dockerfile, root .)"));
}

#[test]
fn target_name_flag() {
    let cx = DfCtx::new("FROM scratch\nCOPY a /a\n");
    assert_eq!(cx.plan(&["--target", "web"])["targets"][0]["name"], "web");
}

#[test]
fn stage_without_file_is_usage_error() {
    for (sub, flag, value) in [
        ("plan", "--stage", "x"),
        ("plan", "--build-arg", "A=1"),
        ("build", "--stage", "x"),
        ("build", "--build-arg", "A=1"),
    ] {
        let mut c = bare();
        c.arg(sub);
        if sub == "build" {
            c.args(["--executor", "ns"]);
        }
        c.args([flag, value])
            .arg(fixture("nestjs"))
            .assert()
            .code(2)
            .stderr(predicate::str::contains("-f"));
    }
}

#[test]
fn affected_with_file_is_usage_error() {
    let cx = DfCtx::new("FROM scratch\n");
    cx.cmd("build")
        .args(["--executor", "ns", "--affected", "HEAD", "-f"])
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("a Dockerfile build has one target"));
}

#[test]
fn build_arg_from_env() {
    let cx = DfCtx::new("ARG V\nFROM scratch\nARG V\nLABEL v=$V\n");
    let out = cx
        .cmd("plan")
        .env("V", "7")
        .args(["--json", "--build-arg", "V", "-f"])
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["targets"][0]["image"]["config"]["labels"]["v"], "7");
    let v = cx.plan(&["--build-arg", "V=8"]);
    assert_eq!(v["targets"][0]["image"]["config"]["labels"]["v"], "8");
}

#[test]
fn dockerignore_beside_dockerfile_wins() {
    let cx = DfCtx::new("FROM scratch\nCOPY . /src\n");
    std::fs::write(cx.path().join(".dockerignore"), "from-context\n").unwrap();
    let excludes = |v: &serde_json::Value| -> Vec<String> {
        let steps = df_steps(v);
        let inputs = steps.iter().find(|s| s["kind"] == "inputs").unwrap();
        serde_json::from_value(inputs["exclude"].clone()).unwrap()
    };
    assert!(excludes(&cx.plan(&[])).contains(&"from-context".to_string()));
    std::fs::write(cx.path().join("Dockerfile.dockerignore"), "beside\n").unwrap();
    let ex = excludes(&cx.plan(&[]));
    assert!(ex.contains(&"beside".to_string()), "{ex:?}");
    assert!(!ex.contains(&"from-context".to_string()), "{ex:?}");
}

#[test]
fn a_context_dockerignore_linking_out_of_the_context_is_refused() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("ignore"), "x\n").unwrap();
    let cx = DfCtx::new("FROM scratch\nCOPY . /src\n");
    std::os::unix::fs::symlink(outside.path().join("ignore"), cx.path().join(".dockerignore")).unwrap();
    cx.cmd("plan")
        .arg("-f")
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains(".dockerignore"));
}

#[test]
fn dockerfile_errors_name_the_line() {
    let cx = DfCtx::new("FROM scratch\nADD https://x/y /y\n");
    cx.cmd("plan")
        .arg("-f")
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Dockerfile:2:"));
}

#[test]
fn dockerfile_error_text_is_sanitised_onto_one_line() {
    let cx = DfCtx::new("FROM scratch\nFROB\u{1b}[31m x\n");
    let out = cx
        .cmd("plan")
        .arg("-f")
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    let err = String::from_utf8(out).unwrap();
    assert!(!err.contains('\u{1b}'), "{err:?}");
    assert!(err.contains("Dockerfile:2:"), "{err:?}");
    assert_eq!(err.trim_end().lines().count(), 1, "{err:?}");
}

#[test]
fn oversized_dockerfile_refused() {
    let cx = DfCtx::new(&format!("FROM scratch\n#{}\n", "x".repeat(2 << 20)));
    cx.cmd("plan")
        .arg("-f")
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("1 MiB"));
}

#[test]
fn a_missing_dockerfile_is_a_usage_error() {
    let cx = DfCtx::new("FROM scratch\n");
    cx.cmd("plan")
        .arg("-f")
        .arg(cx.path().join("Nope"))
        .arg(cx.path())
        .assert()
        .code(2);
}

#[test]
fn unsupplied_optional_secret_is_dropped() {
    let secrets = |v: &serde_json::Value| -> Vec<serde_json::Value> {
        let steps = df_steps(v);
        let run = steps.iter().find(|s| s["kind"] == "run").unwrap();
        run["secrets"].as_array().cloned().unwrap_or_default()
    };
    for optional in [
        "FROM scratch\nRUN --mount=type=secret,id=s true\n",
        "FROM scratch\nRUN --mount=type=secret,id=s,required=false true\n",
    ] {
        let cx = DfCtx::new(optional);
        assert!(secrets(&cx.plan(&[])).is_empty(), "{optional}");
    }
    let cx = DfCtx::new("FROM scratch\nRUN --mount=type=secret,id=s,required=true true\n");
    assert_eq!(secrets(&cx.plan(&[]))[0]["id"], "s");
}

/// A required secret no `--secret` supplies fails the build before anything runs.
#[cfg(target_os = "linux")]
#[test]
fn an_unsupplied_required_secret_fails_the_build() {
    let cx = DfCtx::new("FROM scratch\nRUN --mount=type=secret,id=s,required=true true\n");
    cx.cmd("build")
        .args(["--executor", "ns", "-f"])
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("needs the secret s"));
}

#[test]
fn unsupported_image_config_fields_warn() {
    let cx = DfCtx::new("FROM scratch\nEXPOSE 80\nVOLUME /data\n");
    cx.cmd("plan")
        .args(["--json", "-f"])
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "warning: EXPOSE is not written to the kiln image's config yet",
        ))
        .stderr(predicate::str::contains(
            "warning: VOLUME is not written to the kiln image's config yet",
        ))
        .stderr(predicate::str::contains("HEALTHCHECK").not());
}

#[test]
fn lowering_warnings_are_printed() {
    let cx = DfCtx::new("FROM scratch\n");
    cx.cmd("plan")
        .args(["--json", "--build-arg", "NOPE=1", "-f"])
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("warning: build arg NOPE is not declared"));
}

#[test]
fn an_unknown_stage_is_a_usage_error() {
    let cx = DfCtx::new("FROM scratch AS one\n");
    cx.cmd("plan")
        .args(["--stage", "two", "-f"])
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2);
}

impl DfCtx {
    /// `potter plan -f <file> <ctx>`, for its exit code and stderr.
    fn plan_with(&self, file: &Path) -> assert_cmd::assert::Assert {
        self.cmd("plan").arg("-f").arg(file).arg(self.path()).assert()
    }
}

fn mkfifo(path: &Path) {
    assert!(
        std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn non_regular_dockerfiles_and_dockerignores_are_refused() {
    // A FIFO must neither hang the read nor be read.
    let cx = DfCtx::new("FROM scratch\n");
    mkfifo(&cx.path().join("Dockerfile.dockerignore"));
    cx.plan_with(&cx.dockerfile())
        .code(2)
        .stderr(predicate::str::contains("not a regular file"));
    let cx = DfCtx::new("FROM scratch\n");
    mkfifo(&cx.path().join("Fifo"));
    cx.plan_with(&cx.path().join("Fifo"))
        .code(2)
        .stderr(predicate::str::contains("not a regular file"));
    // A directory, named by -f or as a .dockerignore.
    let cx = DfCtx::new("FROM scratch\n");
    cx.plan_with(cx.path()).code(2);
    std::fs::create_dir(cx.path().join(".dockerignore")).unwrap();
    cx.plan_with(&cx.dockerfile())
        .code(2)
        .stderr(predicate::str::contains(".dockerignore"));
}

#[test]
fn a_dockerignore_beside_the_dockerfile_may_not_link_out() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "token\n").unwrap();
    let cx = DfCtx::new("FROM scratch\nCOPY . /src\n");
    let beside = cx.path().join("Dockerfile.dockerignore");
    std::os::unix::fs::symlink(outside.path().join("secret"), &beside).unwrap();
    cx.plan_with(&cx.dockerfile())
        .code(2)
        .stderr(predicate::str::contains("a symlink out of the build context"))
        .stdout(predicate::str::contains("token").not());
    // One inside the context is followed.
    std::fs::remove_file(&beside).unwrap();
    std::fs::write(cx.path().join("ignores"), "inside\n").unwrap();
    std::os::unix::fs::symlink("ignores", &beside).unwrap();
    let ex = df_steps(&cx.plan(&[])).iter().find(|s| s["kind"] == "inputs").unwrap()["exclude"].clone();
    assert!(ex.as_array().unwrap().contains(&"inside".into()), "{ex}");
}

#[test]
fn a_dockerfile_in_the_context_may_not_link_out() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    let cx = DfCtx::new("FROM scratch\n");
    let link = cx.path().join("Linked");
    std::os::unix::fs::symlink(outside.path().join("Dockerfile"), &link).unwrap();
    cx.plan_with(&link)
        .code(2)
        .stderr(predicate::str::contains("a symlink out of the build context"));
}

#[test]
fn a_dockerfile_named_outside_the_context_is_read() {
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("app.Dockerfile");
    std::fs::write(&file, "FROM scratch\nCOPY . /src\n").unwrap();
    std::fs::write(outside.path().join("app.Dockerfile.dockerignore"), "beside\n").unwrap();
    let cx = DfCtx::new("FROM scratch\n");
    let out = cx
        .cmd("plan")
        .args(["--json", "-f"])
        .arg(&file)
        .arg(cx.path())
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let steps = df_steps(&v);
    let inputs = steps.iter().find(|s| s["kind"] == "inputs").unwrap();
    assert!(inputs["exclude"].as_array().unwrap().contains(&"beside".into()));
}

#[test]
fn path_mistakes_are_usage_errors() {
    // A dangling context .dockerignore.
    let cx = DfCtx::new("FROM scratch\n");
    std::os::unix::fs::symlink("nowhere", cx.path().join(".dockerignore")).unwrap();
    cx.plan_with(&cx.dockerfile()).code(2);
    // An unreadable Dockerfile.
    let cx = DfCtx::new("FROM scratch\n");
    let mut perms = std::fs::metadata(cx.dockerfile()).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o000);
    std::fs::set_permissions(cx.dockerfile(), perms).unwrap();
    if std::fs::read(cx.dockerfile()).is_err() {
        cx.plan_with(&cx.dockerfile()).code(2);
    }
    // A context that does not exist.
    let cx = DfCtx::new("FROM scratch\n");
    cx.cmd("plan")
        .arg("-f")
        .arg(cx.dockerfile())
        .arg(cx.path().join("no-such-context"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("the build context"));
}

#[test]
fn base_resolution_errors_stay_on_one_line() {
    let cx = DfCtx::new("ARG IMG\nFROM $IMG\n");
    let out = cx
        .cmd("plan")
        .args(["--build-arg", "IMG=bad\nforged: line", "-f"])
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    let err = String::from_utf8(out).unwrap();
    assert!(err.starts_with("error: Dockerfile:2:"), "{err:?}");
    assert_eq!(err.trim_end().lines().count(), 1, "{err:?}");
}

#[test]
fn a_dockerfile_under_a_symlinked_directory_out_of_the_context_is_refused() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    let cx = DfCtx::new("FROM scratch\n");
    std::os::unix::fs::symlink(outside.path(), cx.path().join("sub")).unwrap();
    cx.plan_with(&cx.path().join("sub/Dockerfile"))
        .code(2)
        .stderr(predicate::str::contains("a symlink out of the build context"));
    // Its .dockerignore too, even with the Dockerfile itself inside the context.
    std::fs::remove_file(cx.path().join("sub")).unwrap();
    std::fs::create_dir(cx.path().join("sub")).unwrap();
    std::fs::write(cx.path().join("sub/Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(outside.path().join("secret"), "token\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), cx.path().join("out")).unwrap();
    std::os::unix::fs::symlink("../out/secret", cx.path().join("sub/Dockerfile.dockerignore")).unwrap();
    cx.plan_with(&cx.path().join("sub/Dockerfile"))
        .code(2)
        .stderr(predicate::str::contains("a symlink out of the build context"));
}

#[test]
fn a_dockerfile_under_a_symlinked_directory_within_the_context_is_read() {
    let cx = DfCtx::new("FROM scratch\n");
    std::fs::create_dir(cx.path().join("real")).unwrap();
    std::fs::write(cx.path().join("real/Dockerfile"), "FROM scratch\nCOPY . /src\n").unwrap();
    std::fs::write(cx.path().join("real/Dockerfile.dockerignore"), "beside\n").unwrap();
    std::os::unix::fs::symlink("real", cx.path().join("sub")).unwrap();
    let out = cx
        .cmd("plan")
        .args(["--json", "-f"])
        .arg(cx.path().join("sub/Dockerfile"))
        .arg(cx.path())
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let steps = df_steps(&v);
    let inputs = steps.iter().find(|s| s["kind"] == "inputs").unwrap();
    assert!(inputs["exclude"].as_array().unwrap().contains(&"beside".into()));
}

#[test]
fn a_symlinked_context_spelling_does_not_loosen_the_dockerfile_roots() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "token\n").unwrap();
    let cx = DfCtx::new("FROM scratch\n");
    std::fs::remove_file(cx.dockerfile()).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), cx.dockerfile()).unwrap();
    // The context through a symlink, the Dockerfile by its real path.
    let spelled = tempfile::tempdir().unwrap();
    let link = spelled.path().join("ctx");
    std::os::unix::fs::symlink(cx.path().canonicalize().unwrap(), &link).unwrap();
    let real = cx.path().canonicalize().unwrap().join("Dockerfile");
    cx.cmd("plan")
        .arg("-f")
        .arg(&real)
        .arg(&link)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("a symlink out of the build context"))
        .stderr(predicate::str::contains("token").not());
    // And the other way round.
    cx.cmd("plan")
        .arg("-f")
        .arg(link.join("Dockerfile"))
        .arg(cx.path().canonicalize().unwrap())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("a symlink out of the build context"))
        .stderr(predicate::str::contains("token").not());
}

#[test]
fn plan_text_shows_stage_chains_and_their_bases() {
    let cx = DfCtx::new(
        "FROM scratch AS deps\nCOPY a /a\nFROM deps AS mid\nCOPY a /b\nFROM scratch\nCOPY --from=mid /b /c\n",
    );
    let out = cx
        .cmd("plan")
        .arg("-f")
        .arg(cx.dockerfile())
        .arg(cx.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("  stage deps:\n    base: scratch\n"), "{text}");
    assert!(text.contains("  stage mid:\n    base: stage deps\n"), "{text}");
    assert!(text.contains("copy-6"), "{text}");
    assert!(text.contains("copy-2") && text.contains("copy-4"), "{text}");
}

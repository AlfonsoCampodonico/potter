//! The build daemon end to end: `potter serve` and `potter build --remote`, on the namespace
//! executor, with kiln's in-process registry.
#![cfg(target_os = "linux")]

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const POTTER: &str = env!("CARGO_BIN_EXE_potter");

struct Daemon {
    child: Child,
    url: String,
    dir: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    /// Tenants `a` (two builds at once) and `b` (one); a tenant's token is `token-<name>`.
    fn start(flags: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let hash = |t: &str| Sha256::digest(t).iter().map(|b| format!("{b:02x}")).collect::<String>();
        std::fs::write(
            dir.path().join("tenants.toml"),
            format!(
                "[tenant.a]\ntoken_sha256 = \"{}\"\nmax_builds = 2\n[tenant.b]\ntoken_sha256 = \"{}\"\n",
                hash("token-a"),
                hash("token-b")
            ),
        )
        .unwrap();
        let mut child = Command::new(POTTER)
            .args(["serve", "--listen", "127.0.0.1:0", "--tenants"])
            .arg(dir.path().join("tenants.toml"))
            .arg("--state")
            .arg(dir.path().join("state"))
            .args(flags)
            .args(["--", "--executor=ns"])
            .env("SERVER_ONLY", "leaked")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut err = BufReader::new(child.stderr.take().unwrap());
        let mut first = String::new();
        err.read_line(&mut first).unwrap();
        let url = first
            .trim()
            .strip_prefix("listening on ")
            .unwrap_or_else(|| panic!("{first}"))
            .to_string();
        std::thread::spawn(move || std::io::copy(&mut err, &mut std::io::stderr()));
        Daemon { child, url, dir }
    }

    /// [`Daemon::start`] with HTTPS; its certificate is its own CA, which the clients are given.
    fn start_tls(flags: &[&str]) -> Self {
        let certs = tempfile::tempdir().unwrap();
        let (cert, key) = (certs.path().join("tls.crt"), certs.path().join("tls.key"));
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_string()]).unwrap();
        std::fs::write(&cert, made.cert.pem()).unwrap();
        std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
        let tls = [
            format!("--tls-cert={}", cert.display()),
            format!("--tls-key={}", key.display()),
        ];
        let flags: Vec<&str> = tls.iter().map(String::as_str).chain(flags.iter().copied()).collect();
        let d = Daemon::start(&flags);
        assert!(d.url.starts_with("https://"), "{}", d.url);
        std::fs::copy(&cert, d.ca()).unwrap();
        d
    }

    fn ca(&self) -> std::path::PathBuf {
        self.dir.path().join("ca.crt")
    }

    fn client(&self, token: &str, context: &Path, flags: &[&str]) -> Command {
        let mut c = Command::new(POTTER);
        c.args(["build", "--remote", &self.url]);
        if self.ca().exists() {
            c.arg("--remote-ca").arg(self.ca());
        }
        c.args(flags).arg(context).env("POTTER_TOKEN", token);
        c
    }

    fn contexts(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("state/contexts"))
            .unwrap()
            .count()
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn context(dockerfile: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Dockerfile"), dockerfile).unwrap();
    dir
}

/// Whether some process's command line holds `marker`.
fn running(marker: &str) -> bool {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .any(|p| std::fs::read(p.path().join("cmdline")).is_ok_and(|c| String::from_utf8_lossy(&c).contains(marker)))
}

#[test]
fn a_remote_build_pushes_and_the_next_one_is_cached() {
    let Some(_ctx) = support::Ctx::new() else { return };
    let (reg, _dir, base) = support::serve_busybox();
    let d = Daemon::start(&[]);
    let ctx = context(&format!(
        "FROM {base}\nARG WHO\nCOPY . /src\nRUN test ! -e /src/ignored && echo $WHO > /who && cat /src/kept\n"
    ));
    std::fs::write(ctx.path().join(".dockerignore"), "ignored\nDockerfile\n").unwrap();
    std::fs::write(ctx.path().join("ignored"), "x").unwrap();
    std::fs::write(ctx.path().join("kept"), "kept-content").unwrap();
    let file = ctx.path().join("Dockerfile");
    let output = format!("--output=registry={}/out/app:1", reg.host());
    let flags = ["-f", file.to_str().unwrap(), "--build-arg=WHO=me", &output];

    let first = d.client("token-a", ctx.path(), &flags).output().unwrap();
    assert!(first.status.success(), "{}", text(&first));
    assert!(text(&first).contains("kept-content"), "{}", text(&first));
    assert!(text(&first).contains("pushed "), "{}", text(&first));

    let second = d
        .client("token-a", ctx.path(), &flags)
        .arg("--progress=json")
        .output()
        .unwrap();
    let events: Vec<serde_json::Value> = String::from_utf8_lossy(&second.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let built = events.iter().find(|e| e["event"] == "target_built").unwrap();
    assert_eq!(built["executed"], 0, "{}", text(&second));
    assert_eq!(events.last().unwrap()["code"], 0);

    // Another tenant shares nothing.
    let other = d.client("token-b", ctx.path(), &flags).output().unwrap();
    assert!(text(&other).contains("done ("), "{}", text(&other));
    until("the contexts are removed", || d.contexts() == 0);
}

#[test]
fn a_failed_build_gives_its_own_exit_code() {
    let Some(_ctx) = support::Ctx::new() else { return };
    let (reg, _dir, base) = support::serve_busybox();
    let d = Daemon::start(&[]);
    let ctx = context(&format!("FROM {base}\nRUN echo to-stderr >&2; exit 7\n"));
    let file = ctx.path().join("Dockerfile");
    let output = format!("--output=registry={}/out/app:1", reg.host());
    let flags = ["-f", file.to_str().unwrap(), &output];
    let remote = d.client("token-a", ctx.path(), &flags).output().unwrap();
    let home = tempfile::tempdir().unwrap();
    let local = Command::new(POTTER)
        .args(["build", "--executor=ns"])
        .args(flags)
        .arg(ctx.path())
        .env("POTTER_HOME", home.path().join("p"))
        .env("KILN_HOME", home.path().join("k"))
        .output()
        .unwrap();
    assert!(!local.status.success());
    assert_eq!(remote.status.code(), local.status.code(), "{}", text(&remote));
    assert!(text(&remote).contains("to-stderr"), "{}", text(&remote));
}

#[test]
fn a_client_that_leaves_ends_its_build_and_frees_its_slot() {
    let Some(_ctx) = support::Ctx::new() else { return };
    leaves(Daemon::start(&["--max-builds=1"]), "98765");
}

#[test]
fn a_client_that_leaves_over_tls_does_too() {
    let Some(_ctx) = support::Ctx::new() else { return };
    leaves(Daemon::start_tls(&["--max-builds=1"]), "98764");
}

fn leaves(d: Daemon, secs: &str) {
    let (reg, _dir, base) = support::serve_busybox();
    let marker = format!("{secs}.{}", std::process::id());
    let slow = context(&format!("FROM {base}\nRUN sleep {marker}\n"));
    let quick = context(&format!("FROM {base}\nRUN echo ok\n"));
    let output = format!("--output=registry={}/out/app:1", reg.host());
    let run = |c: &Path| {
        let file = c.join("Dockerfile");
        d.client("token-a", c, &["-f", file.to_str().unwrap(), &output])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut first = run(slow.path());
    until("the step starts", || running(&marker));
    // Waits for the only slot, which it gets once the first client is gone.
    let mut second = run(quick.path());
    std::thread::sleep(Duration::from_millis(500));
    assert!(second.try_wait().unwrap().is_none());
    first.kill().unwrap();
    first.wait().unwrap();
    until("the step is killed", || !running(&marker));
    let out = second.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn sigterm_finishes_the_running_build_first() {
    let Some(_ctx) = support::Ctx::new() else { return };
    let (reg, _dir, base) = support::serve_busybox();
    let mut d = Daemon::start(&[]);
    let marker = format!("2.{}", std::process::id());
    let ctx = context(&format!("FROM {base}\nRUN sleep {marker}\n"));
    let file = ctx.path().join("Dockerfile");
    let output = format!("--output=registry={}/out/app:1", reg.host());
    let client = d
        .client("token-a", ctx.path(), &["-f", file.to_str().unwrap(), &output])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("the step starts", || running(&marker));
    let pid = rustix::process::Pid::from_child(&d.child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let out = client.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(d.child.wait().unwrap().success());
}

#[test]
fn requests_are_refused_before_anything_runs() {
    let d = Daemon::start(&["--max-context=1"]);
    let ctx = context("FROM scratch\nCOPY . /\n");
    let file = ctx.path().join("Dockerfile");
    let flags = ["-f", file.to_str().unwrap(), "--output=registry=127.0.0.1:1/x:1"];

    let out = d.client("wrong", ctx.path(), &flags).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("401"), "{}", text(&out));

    std::fs::write(ctx.path().join("big"), vec![1u8; 3 << 20]).unwrap();
    let out = d.client("token-a", ctx.path(), &flags).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("larger than 1 MiB"), "{}", text(&out));
    until("nothing is left", || d.contexts() == 0);

    // A client of its own: what `potter build` would never send.
    let host = d.url.strip_prefix("http://").unwrap();
    for (header, status) in [
        (r#"{"output":"r/x","file":"../../etc/passwd"}"#, "400"),
        (
            r#"{"output":"r/x","file":"Dockerfile","build_args":["SERVER_ONLY"]}"#,
            "400",
        ),
        (r#"{"output":"r/x","executor":"vm"}"#, "400"),
        ("{}", "400"),
    ] {
        let mut s = std::net::TcpStream::connect(host).unwrap();
        write!(
            s,
            "POST /v1/builds HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer token-a\r\n\
             potter-build: {header}\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with(&format!("HTTP/1.1 {status}")), "{header}: {answer}");
    }
    assert!(!d.dir.path().join("state/tenants").exists());

    let out = Command::new(POTTER)
        .args(["build", "--remote", "http://127.0.0.1:1"])
        .args(flags)
        .arg(ctx.path())
        .env("POTTER_TOKEN", "x")
        .output()
        .unwrap();
    assert!(text(&out).contains("onnection refused"), "{}", text(&out));
}

/// The files of a tar, by path.
fn files(tar: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    for e in tar::Archive::new(tar).entries().unwrap() {
        let mut e = e.unwrap();
        let mut data = Vec::new();
        e.read_to_end(&mut data).unwrap();
        out.insert(e.path().unwrap().display().to_string(), data);
    }
    out
}

#[test]
fn the_image_comes_back_to_the_client_over_tls() {
    let Some(_ctx) = support::Ctx::new() else { return };
    let (reg, _dir, base) = support::serve_busybox();
    let d = Daemon::start_tls(&[]);
    let ctx = context(&format!("FROM {base}\nRUN echo hi > /hi\n"));
    let file = ctx.path().join("Dockerfile");
    let out = tempfile::tempdir().unwrap();
    let archive = format!("--output=oci-archive={}", out.path().join("app.tar").display());
    let layout = format!("--output=oci-layout={}", out.path().join("layout").display());
    let push = format!("--output=registry={}/out/app:1", reg.host());
    let named = ["-f", file.to_str().unwrap(), "--tag=acme/app:1"];

    let mut all = d.client("token-a", ctx.path(), &named);
    let all = all
        .args([&archive, &layout, &push, "--progress=json"])
        .output()
        .unwrap();
    assert!(all.status.success(), "{}", text(&all));
    let events: Vec<serde_json::Value> = String::from_utf8_lossy(&all.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let of = |kind: &str| events.iter().filter(|e| e["event"] == kind).collect::<Vec<_>>();
    // Where the client wrote it, not where the server did.
    let to: Vec<&str> = of("written").iter().map(|e| e["to"].as_str().unwrap()).collect();
    assert_eq!(
        to,
        [
            out.path().join("layout").to_str().unwrap(),
            out.path().join("app.tar").to_str().unwrap()
        ]
    );
    assert_eq!(of("written")[0]["target"], "app");
    assert_eq!(of("written")[0]["digest"], of("published")[0]["digest"]);
    assert!(of("image").is_empty());

    let tar = std::fs::read(out.path().join("app.tar")).unwrap();
    let inside = files(&tar);
    let docker: serde_json::Value = serde_json::from_slice(&inside["manifest.json"]).unwrap();
    assert_eq!(docker[0]["RepoTags"], serde_json::json!(["acme/app:1"]));
    for (path, data) in &inside {
        let there = out.path().join("layout").join(path);
        if path.starts_with("blobs/sha256/") && !path.ends_with('/') {
            assert_eq!(&std::fs::read(there).unwrap(), data, "{path}");
        }
    }

    // Only the archive goes to stdout; the same image is the same bytes.
    let piped = d
        .client("token-a", ctx.path(), &named)
        .arg("--output=oci-archive=-")
        .output()
        .unwrap();
    assert!(piped.status.success(), "{}", String::from_utf8_lossy(&piped.stderr));
    assert!(piped.stdout == tar);

    // A failed build leaves nothing behind.
    let bad = context(&format!("FROM {base}\nRUN exit 7\n"));
    let gone = out.path().join("gone.tar");
    let failed = d
        .client(
            "token-a",
            bad.path(),
            &["-f", bad.path().join("Dockerfile").to_str().unwrap()],
        )
        .arg(format!("--output=oci-archive={}", gone.display()))
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{}", text(&failed));
    assert!(!gone.exists());
    until("the contexts are removed", || d.contexts() == 0);
}

#[test]
fn a_secret_reaches_its_step_and_nothing_else() {
    let Some(_ctx) = support::Ctx::new() else { return };
    let (_reg, _dir, base) = support::serve_busybox();
    let d = Daemon::start_tls(&[]);
    let ctx = context(&format!(
        "FROM {base}\n\
         RUN --mount=type=secret,id=npm,required=true --mount=type=secret,id=gh \\\n\
         \x20 test \"$(wc -c < /run/secrets/gh)\" -eq 3 && echo \"token is $(cat /run/secrets/npm)\"\n\
         RUN test ! -s /run/secrets/npm && echo kept-in-a-layer > /kept\n"
    ));
    let files = tempfile::tempdir().unwrap();
    let write = |name: &str, value: &[u8]| std::fs::write(files.path().join(name), value).unwrap();
    // Neither is text a line-based protocol would carry unharmed.
    write("gh", b"\n\0\xff");
    let file = ctx.path().join("Dockerfile");
    let secret = |id: &str| format!("--secret=id={id},src={}", files.path().join(id).display());
    let output = format!("--output=oci-archive={}", files.path().join("app.tar").display());
    let build = |flags: &[&str]| {
        d.client("token-a", ctx.path(), &["-f", file.to_str().unwrap(), &output])
            .args(flags)
            .output()
            .unwrap()
    };

    let missing = build(&[&secret("gh")]);
    assert_eq!(missing.status.code(), Some(2), "{}", text(&missing));
    assert!(text(&missing).contains("needs the secret npm"), "{}", text(&missing));

    write("npm", b"first-token-value");
    let first = build(&[&secret("npm"), &secret("gh")]);
    assert!(first.status.success(), "{}", text(&first));
    assert!(text(&first).contains("token is ***"), "{}", text(&first));
    assert!(!text(&first).contains("first-token"), "{}", text(&first));
    // The cache key follows the value.
    let again = build(&[&secret("npm"), &secret("gh")]);
    assert!(!text(&again).contains("token is"), "{}", text(&again));
    write("npm", b"other-token-value");
    let other = build(&[&secret("npm"), &secret("gh")]);
    assert!(text(&other).contains("token is ***"), "{}", text(&other));

    // Nothing the server keeps holds a value.
    fn holds(dir: &Path, what: &[u8]) -> bool {
        std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            if e.file_type().unwrap().is_dir() {
                return holds(&e.path(), what);
            }
            std::fs::read(e.path()).is_ok_and(|d| d.windows(what.len()).any(|w| w == what))
        })
    }
    until("the contexts are removed", || d.contexts() == 0);
    let state = d.dir.path().join("state");
    assert!(holds(&state, b"kept-in-a-layer"), "the search finds what is there");
    assert!(!holds(&state, b"first-token-value"));
}

#[test]
fn a_client_checks_who_it_talks_to() {
    let d = Daemon::start_tls(&[]);
    let ctx = context("FROM scratch\nCOPY . /\n");
    let file = ctx.path().join("Dockerfile");
    let build = |url: &str, flags: &[&str]| {
        Command::new(POTTER)
            .args(["build", "--remote", url, "-f"])
            .arg(&file)
            .args(["--output=registry=127.0.0.1:1/x:1"])
            .args(flags)
            .arg(ctx.path())
            .env("POTTER_TOKEN", "token-a")
            .output()
            .unwrap()
    };
    // Not a certificate the system trusts.
    let out = build(&d.url, &[]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out));
    assert!(text(&out).contains("certificate"), "{}", text(&out));
    // Another CA than the server's.
    let other = rcgen::generate_simple_self_signed(["127.0.0.1".to_string()]).unwrap();
    let ca = d.dir.path().join("other.crt");
    std::fs::write(&ca, other.cert.pem()).unwrap();
    let out = build(&d.url, &["--remote-ca", ca.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out));
    let out = build(&d.url, &["--remote-ca", file.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    // Plain HTTP gets nowhere, and a secret does not even leave for it.
    let out = build(&d.url.replace("https", "http"), &[]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out));
    let secret = format!("--secret=id=npm,src={}", file.display());
    let out = build("http://builds.example.com", &[&secret]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("not encrypted"), "{}", text(&out));
}

#[test]
fn an_interrupted_build_stops_its_step() {
    let Some(_ctx) = support::Ctx::new() else { return };
    let (_reg, _dir, base) = support::serve_busybox();
    let marker = format!("87654.{}", std::process::id());
    let ctx = context(&format!("FROM {base}\nRUN sleep {marker}\n"));
    let home = tempfile::tempdir().unwrap();
    let mut build = Command::new(POTTER)
        .args(["build", "--executor=ns", "-f"])
        .arg(ctx.path().join("Dockerfile"))
        .arg(ctx.path())
        .env("POTTER_HOME", home.path().join("p"))
        .env("KILN_HOME", home.path().join("k"))
        .spawn()
        .unwrap();
    until("the step starts", || running(&marker));
    let pid = rustix::process::Pid::from_child(&build);
    rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
    assert_eq!(build.wait().unwrap().code(), Some(130));
    until("the step is killed", || !running(&marker));
}

#[test]
fn warm_vms_are_refused_where_there_can_be_none() {
    let dir = tempfile::tempdir().unwrap();
    let hash: String = Sha256::digest("t").iter().map(|b| format!("{b:02x}")).collect();
    let tenants = dir.path().join("tenants.toml");
    std::fs::write(&tenants, format!("[tenant.a]\ntoken_sha256 = \"{hash}\"\n")).unwrap();
    let out = Command::new(POTTER)
        .args(["serve", "--listen=127.0.0.1:0", "--warm-vms=1", "--tenants"])
        .arg(&tenants)
        .arg("--state")
        .arg(dir.path().join("state"))
        .args(["--", "--executor=ns"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        text(&out).contains("--warm-vms needs `--executor vm`"),
        "{}",
        text(&out)
    );
}

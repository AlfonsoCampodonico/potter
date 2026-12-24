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

    fn client(&self, token: &str, context: &Path, flags: &[&str]) -> Command {
        let mut c = Command::new(POTTER);
        c.args(["build", "--remote", &self.url])
            .args(flags)
            .arg(context)
            .env("POTTER_TOKEN", token);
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
    let (reg, _dir, base) = support::serve_busybox();
    let d = Daemon::start(&["--max-builds=1"]);
    let marker = format!("98765.{}", std::process::id());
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

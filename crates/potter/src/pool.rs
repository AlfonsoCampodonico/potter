//! `potter serve --warm-vms`: processes that wait for a build with a VM already booted
//! (docs/daemon.md). Each is a `potter __warm` and serves one build; the pool then boots another.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::Notify;

/// The worker's line on stdout once its VM waits for a build, and again once it has the build.
pub const READY: &str = "ready";

/// The build, as one line of JSON. What follows it on stdin is the build's own.
#[derive(Serialize, Deserialize)]
pub struct Job {
    /// The arguments after `potter build`.
    pub args: Vec<String>,
    /// Added to the environment.
    pub env: BTreeMap<String, PathBuf>,
}

/// How often the waiting workers are looked at.
const LOOK: Duration = Duration::from_secs(5);
/// The pause after a worker failed; it doubles with each further one, up to [`MAX_PAUSE`].
const PAUSE: Duration = Duration::from_secs(5);
const MAX_PAUSE: Duration = Duration::from_secs(300);
/// How long the waiting VMs may take to end when the daemon stops.
const STOP: Duration = Duration::from_secs(10);

/// A process that is, or can become, a `potter build`.
pub struct Worker {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub out: BufReader<ChildStdout>,
    pub err: BufReader<ChildStderr>,
}

impl Worker {
    /// Starts `command` with pipes to all three.
    pub fn spawn(command: &mut tokio::process::Command) -> std::io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (out, err) = (child.stdout.take(), child.stderr.take());
        Ok(Worker {
            stdin: child.stdin.take(),
            out: BufReader::new(out.expect("piped")),
            err: BufReader::new(err.expect("piped")),
            child,
        })
    }

    /// Makes the worker the build `job`. Until this returns true it knows nothing of the build's
    /// secrets, and the build can go elsewhere.
    async fn claim(&mut self, job: &[u8]) -> bool {
        let Some(stdin) = &mut self.stdin else { return false };
        let mut answer = String::new();
        stdin.write_all(job).await.is_ok()
            && self.out.read_line(&mut answer).await.is_ok()
            && answer.trim_end() == READY
    }
}

/// Whether builds with `build_flags` can have warm VMs.
#[cfg(target_os = "linux")]
fn check(build_flags: &[String]) -> Result<(), String> {
    crate::warm::vm_args(build_flags).map(drop)
}

#[cfg(not(target_os = "linux"))]
fn check(_: &[String]) -> Result<(), String> {
    Err("--warm-vms needs Linux with KVM".into())
}

pub struct Pool {
    size: usize,
    program: PathBuf,
    build_flags: Vec<String>,
    /// The kiln store the VMs' own files live in, on the filesystem of the tenants' stores.
    store: PathBuf,
    ready: Mutex<VecDeque<Worker>>,
    taken: Notify,
}

impl Pool {
    /// A pool of `size` VMs for builds with `build_flags`, or why there can be none.
    pub fn new(size: usize, program: &Path, build_flags: &[String], state: &Path) -> Result<Arc<Self>, String> {
        check(build_flags)?;
        Ok(Arc::new(Pool {
            size,
            program: program.to_path_buf(),
            build_flags: build_flags.to_vec(),
            store: state.join("warm/kiln"),
            ready: Mutex::default(),
            taken: Notify::new(),
        }))
    }

    fn ready(&self) -> std::sync::MutexGuard<'_, VecDeque<Worker>> {
        self.ready.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Boots VMs, one after the other, whenever fewer than `size` wait. Builds never wait for it.
    pub async fn keep(self: Arc<Self>) {
        let mut pause = PAUSE;
        loop {
            let (dead, missing) = {
                let mut ready = self.ready();
                let before = ready.len();
                ready.retain_mut(|w| matches!(w.child.try_wait(), Ok(None)));
                (before - ready.len(), ready.len() < self.size)
            };
            let failed = if dead > 0 {
                Some(format!("{dead} ended while waiting for a build"))
            } else if missing {
                match self.boot().await {
                    Ok(w) => {
                        self.ready().push_back(w);
                        None
                    }
                    Err(e) => Some(e),
                }
            } else {
                pause = PAUSE;
                let _ = tokio::time::timeout(LOOK, self.taken.notified()).await;
                None
            };
            if let Some(why) = failed {
                eprintln!("warm VMs: {why}; trying again in {} s", pause.as_secs());
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(MAX_PAUSE);
            }
        }
    }

    /// A worker whose VM has booted.
    async fn boot(&self) -> Result<Worker, String> {
        let start = std::time::Instant::now();
        let mut command = tokio::process::Command::new(&self.program);
        command
            .arg("__warm")
            .arg(&self.store)
            .arg("--")
            .args(&self.build_flags)
            // What it fetches is public. The server's login is for no build.
            .env("DOCKER_CONFIG", self.store.join("no-registry-login"))
            // A Ctrl-C at the daemon's terminal is the daemon's: it ends the waiting workers itself.
            // Nothing here kills one, as its VM would outlive it; the end of its stdin does.
            .process_group(0);
        let mut w = Worker::spawn(&mut command).map_err(|e| format!("starting one: {e}"))?;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        loop {
            let said = tokio::select! {
                r = w.out.read_until(b'\n', &mut out) => {
                    if r.is_ok() && out.trim_ascii_end() == READY.as_bytes() {
                        eprintln!("warm VMs: one booted in {:.1} s", start.elapsed().as_secs_f32());
                        return Ok(w);
                    }
                    break;
                }
                n = w.err.read_until(b'\n', &mut err) => n.unwrap_or(0),
            };
            if said == 0 {
                break;
            }
            eprintln!("warm VMs: {}", String::from_utf8_lossy(&err).trim_end());
            err.clear();
        }
        w.stdin = None;
        while matches!(w.err.read_until(b'\n', &mut err).await, Ok(n) if n > 0) {
            eprintln!("warm VMs: {}", String::from_utf8_lossy(&err).trim_end());
            err.clear();
        }
        match w.child.wait().await {
            Ok(status) => Err(format!("one did not boot ({status})")),
            Err(e) => Err(format!("one did not boot: {e}")),
        }
    }

    /// A worker that has become the build `job`, if one was waiting.
    pub async fn take(&self, job: &Job) -> Option<Worker> {
        let mut text = serde_json::to_vec(job).ok()?;
        text.push(b'\n');
        loop {
            let mut w = self.ready().pop_front()?;
            self.taken.notify_one();
            if w.claim(&text).await {
                return Some(w);
            }
        }
    }

    /// Ends the workers that wait, and their VMs.
    pub async fn stop(&self) {
        let mut waiting = std::mem::take(&mut *self.ready());
        for w in &mut waiting {
            w.stdin = None;
        }
        let ends = futures_util::future::join_all(waiting.iter_mut().map(|w| w.child.wait()));
        if tokio::time::timeout(STOP, ends).await.is_err() {
            eprintln!("warm VMs: some are still ending");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A pool of one whose workers are `script`, called as `potter` would be.
    fn pool(dir: &Path, script: &str) -> Arc<Pool> {
        let program = dir.join("potter");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let flags = ["--executor=vm", "--vmm=firecracker"].map(String::from);
        Pool::new(1, &program, &flags, dir).unwrap()
    }

    fn job() -> Job {
        Job {
            args: vec!["ctx".into()],
            env: BTreeMap::new(),
        }
    }

    async fn full(pool: &Pool) {
        for _ in 0..200 {
            if !pool.ready().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no worker came");
    }

    #[tokio::test]
    async fn a_worker_serves_one_build_and_another_takes_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let p = pool(
            dir.path(),
            "echo booting >&2; echo ready; read job || exit 0; echo ready; cat",
        );
        let keeper = tokio::spawn(p.clone().keep());
        full(&p).await;
        let mut first = p.take(&job()).await.unwrap();
        full(&p).await;
        let second = p.take(&job()).await.unwrap();
        assert_ne!(first.child.id(), second.child.id());
        // What follows the job is the build's.
        let mut stdin = first.stdin.take().unwrap();
        stdin.write_all(b"secret\n").await.unwrap();
        drop(stdin);
        let mut line = String::new();
        first.out.read_line(&mut line).await.unwrap();
        assert_eq!(line, "secret\n");
        full(&p).await;
        keeper.abort();
        p.stop().await;
        assert!(p.take(&job()).await.is_none());
    }

    #[tokio::test]
    async fn a_worker_that_is_gone_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        // It ends when the job comes, without having taken it.
        let p = pool(dir.path(), "echo ready; read job; exit 1");
        let w = p.boot().await.unwrap();
        p.ready().push_back(w);
        assert!(p.take(&job()).await.is_none());
        let p = pool(dir.path(), "echo no kvm >&2; exit 4");
        let e = p.boot().await.err().unwrap();
        assert!(e.contains("exit status: 4"), "{e}");
    }
}

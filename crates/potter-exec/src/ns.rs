//! `NsExecutor` (spec §9.4): one `Run` step in vmkit's sandbox. The step sees an overlay of
//! its lowers with a fresh upper, runs in a nested user namespace under seccomp, and holds no
//! capability over the sandbox's network namespace or its policy.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use potter_plan::Command as StepCommand;
use vmkit::sandbox::{self, Command, Ids, Mount, Network, Program, Root, Spec, User};

use crate::error::{BuildError, io};
use crate::sandboxed::IDS;

/// Lines of output kept for a failure report (spec §12).
pub const TAIL: usize = 200;

pub struct StepRun<'a> {
    /// Top first.
    pub lowers: Vec<PathBuf>,
    /// Empty, on the same filesystem as `work`.
    pub upper: PathBuf,
    pub work: PathBuf,
    /// Arguments to `/bin/sh` (see [`wrap`]).
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub user: User,
    pub network: bool,
    /// Host directory and its target inside the step.
    pub cache_mounts: Vec<(PathBuf, String)>,
    /// Secret files (host path, target), bound read-only for this step only (spec §5.4).
    pub secrets: Vec<(PathBuf, String)>,
    /// Bind sources (host path, target), bound read-only for this step only (`RUN --mount=type=bind`).
    pub binds: Vec<(PathBuf, String)>,
    pub timeout: Duration,
    /// Holds the sandbox's own files and the step's `resolv.conf`.
    pub run_dir: PathBuf,
    /// Texts masked in every line before `log` sees it, on both sides of a cut too
    /// (`chain::keep_whole`; see `vm::Lines`).
    pub keep_whole: Vec<Vec<u8>>,
    /// Called with each line of the step's output: a longer one in pieces of `vm::LINE_CAP` bytes,
    /// whose text can be up to 4 bytes longer where a part of a secret at an end became `***`.
    pub log: &'a mut dyn FnMut(&str),
}

#[derive(Debug)]
pub struct StepOutcome {
    pub status: ExitStatus,
    pub tail: Vec<String>,
    pub timed_out: bool,
}

/// `/bin/sh` arguments that create and enter `workdir`, then run `command` (`Docker`'s WORKDIR).
pub fn wrap(command: &StepCommand, workdir: &str) -> Vec<String> {
    let mut args = vec![
        "-c".to_string(),
        r#"mkdir -p -- "$0" && cd -- "$0" && exec "$@""#.to_string(),
        workdir.to_string(),
    ];
    match command {
        StepCommand::Argv(argv) => args.extend(argv.iter().cloned()),
        StepCommand::Shell(script) => args.extend(["/bin/sh".to_string(), "-c".to_string(), script.clone()]),
    }
    args
}

/// Mount points the sandbox may create in the upper: left out of the diff when still empty.
pub fn mount_points(r: &StepRun) -> Vec<String> {
    let mut points: Vec<String> = r
        .cache_mounts
        .iter()
        .map(|(_, t)| t.trim_start_matches('/').to_string())
        .collect();
    if r.network {
        points.push("etc/resolv.conf".into());
    }
    // A secret's or a bind's mount point and the directories made for it.
    for (_, t) in r.secrets.iter().chain(&r.binds) {
        let t = t.trim_start_matches('/');
        points.extend(t.match_indices('/').map(|(i, _)| t[..i].to_string()));
        points.push(t.to_string());
    }
    points
}

/// Refuses a bind source that is a symlink: a bind mount follows it on the host, which would
/// show the step a host file. Links inside a bound directory stay links, resolved in the step.
pub fn check_bind_source(source: &std::path::Path) -> Result<(), BuildError> {
    let m = std::fs::symlink_metadata(source).map_err(io(format!("reading {}", source.display())))?;
    if m.file_type().is_symlink() {
        return Err(BuildError::Hostile(format!(
            "the bind source {} is a symlink, which a mount would follow on the host",
            source.display()
        )));
    }
    Ok(())
}

/// Runs the step to completion (or its timeout).
pub fn run_step(r: StepRun) -> Result<StepOutcome, BuildError> {
    for (source, _) in &r.binds {
        check_bind_source(source)?;
    }
    std::fs::create_dir_all(&r.run_dir).map_err(io(format!("creating {}", r.run_dir.display())))?;
    let mut mounts: Vec<Mount> = r
        .cache_mounts
        .iter()
        .map(|(source, target)| Mount::Bind {
            source: source.clone(),
            target: target.into(),
            writable: true,
        })
        .collect();
    mounts.extend(r.secrets.iter().chain(&r.binds).map(|(source, target)| Mount::Bind {
        source: source.clone(),
        target: target.into(),
        writable: false,
    }));
    if r.network {
        let resolv = r.run_dir.join("resolv.conf");
        std::fs::write(&resolv, format!("nameserver {}\n", vmkit::net::NAMESERVER))
            .map_err(io("writing resolv.conf"))?;
        mounts.push(Mount::Bind {
            source: resolv,
            target: "/etc/resolv.conf".into(),
            writable: false,
        });
    }
    let mut env = r.env.clone();
    env.entry("HOME".into())
        .or_insert_with(|| if r.user.uid == 0 { "/root".into() } else { "/".into() });
    let spec = Spec {
        command: Command {
            program: Program::Path("/bin/sh".into()),
            arg0: None,
            args: r.args.clone(),
            env: Some(env.into_iter().collect()),
            cwd: "/".into(),
            user: Some(r.user.clone()),
        },
        root: Root::Overlay {
            lowers: r.lowers.clone(),
            upper: r.upper.clone(),
            work: r.work.clone(),
        },
        mounts,
        ids: Ids::Subordinate { count: IDS },
        network: if r.network {
            Network::Egress(vmkit::NetSpec::default())
        } else {
            Network::None
        },
        nest: true,
        seccomp: true,
        limits: vmkit::sandbox::Limits {
            // spec §10: --step-mem 4 GiB and --step-cpus 2 by default.
            cgroup: Some(vmkit::sandbox::Cgroup {
                memory_mib: 4096,
                cpu_percent: 200,
                tasks: 16384,
            }),
            ..crate::sandboxed::limits(1 << 20, 16384)
        },
        run_dir: r.run_dir.join("sandbox"),
    };
    let mut child = sandbox::spawn(&spec, sandbox::Stdio::piped())
        .map_err(|e| BuildError::Infra(format!("starting the step's sandbox: {e}")))?;
    let (tx, rx) = mpsc::channel::<String>();
    let readers: Vec<_> = [
        child.stdout().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
        child.stderr().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    .map(|stream| {
        let tx = tx.clone();
        let keep = r.keep_whole.clone();
        std::thread::spawn(move || {
            // One `Lines` per stream thread, so either stream slot will do.
            let mut lines = crate::vm::Lines::new(keep);
            let mut send = |l: &str| {
                let _ = tx.send(l.to_owned());
            };
            let mut stream = stream;
            let mut chunk = vec![0u8; 16 << 10];
            loop {
                match stream.read(&mut chunk) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Ok(0) | Err(_) => break,
                    Ok(n) => lines.feed(crate::vm::backend::Stream::Stdout, &chunk[..n], &mut send),
                }
            }
            lines.flush(&mut send);
        })
    })
    .collect();
    drop(tx);
    let deadline = Instant::now() + r.timeout;
    let mut tail = VecDeque::with_capacity(TAIL);
    let mut timed_out = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => {
                (r.log)(&line);
                if tail.len() == TAIL {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                let _ = child.kill();
                break;
            }
        }
    }
    let status = child.wait().map_err(io("waiting for the step"))?;
    for r in readers {
        let _ = r.join();
    }
    // Lines that arrived after a timeout.
    for line in rx.try_iter() {
        if tail.len() == TAIL {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    Ok(StepOutcome {
        status,
        tail: tail.into(),
        timed_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_symlinked_bind_source_is_refused_at_mount_time() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        std::os::unix::fs::symlink("/etc/hosts", &tree).unwrap();
        let e = check_bind_source(&tree).unwrap_err();
        assert_eq!(e.exit_code(), 3, "{e}");
        // The same through run_step, before any sandbox starts.
        let mut log = |_: &str| {};
        let e = run_step(StepRun {
            lowers: vec![],
            upper: dir.path().join("upper"),
            work: dir.path().join("work"),
            args: vec![],
            env: Default::default(),
            user: User {
                uid: 0,
                gid: 0,
                groups: vec![],
            },
            network: false,
            cache_mounts: vec![],
            secrets: vec![],
            binds: vec![(tree, "/src".into())],
            timeout: Duration::from_secs(1),
            run_dir: dir.path().join("run"),
            keep_whole: vec![],
            log: &mut log,
        })
        .unwrap_err();
        assert_eq!(e.exit_code(), 3, "{e}");
        assert!(!dir.path().join("run").exists(), "refused before anything was made");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        check_bind_source(&real).unwrap();
    }

    #[test]
    fn wrapping_creates_the_workdir_and_keeps_the_argv() {
        assert_eq!(
            wrap(&StepCommand::argv(&["npm", "ci"]), "/app"),
            [
                "-c",
                r#"mkdir -p -- "$0" && cd -- "$0" && exec "$@""#,
                "/app",
                "npm",
                "ci"
            ]
        );
        assert_eq!(
            wrap(&StepCommand::shell("a && b"), "/w")[3..],
            ["/bin/sh", "-c", "a && b"]
        );
    }
}

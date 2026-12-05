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

/// A step's mounts in the order they are attached: parents first, so a mount inside another
/// stacks on it. The mount point of one inside another mount is made here, in that mount's
/// source (a bind's tree, a cache directory), so vmkit never creates it: nothing on the way may be
/// a symlink, and a mount inside a file is refused. Returns the mounts and the mount points made,
/// in the order they were made. Each want is (source, target, writable).
pub(crate) fn plan_mounts(wants: Vec<(PathBuf, String, bool)>) -> Result<(Vec<Mount>, Vec<PathBuf>), BuildError> {
    let mut wants = wants
        .into_iter()
        .map(|(source, target, writable)| {
            let parts: Vec<String> = target
                .split('/')
                .filter(|c| !c.is_empty() && *c != ".")
                .map(String::from)
                .collect();
            if parts.is_empty() || parts.iter().any(|c| c == "..") {
                return Err(BuildError::Plan(format!(
                    "the mount target {target:?} is the root or has a `..`"
                )));
            }
            Ok((parts, source, writable))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Parents first: a path sorts before every path below it.
    wants.sort_by(|a, b| a.0.cmp(&b.0));
    let mut made = Vec::new();
    for i in 0..wants.len() {
        let (parts, source, _) = &wants[i];
        let show = format!("/{}", parts.join("/"));
        if i > 0 && wants[i - 1].0 == *parts {
            return Err(BuildError::Plan(format!("two mounts at {show}")));
        }
        // The deepest mount this one is inside.
        let Some((outer, outer_source, _)) = wants[..i]
            .iter()
            .rev()
            .find(|(p, _, _)| p.len() < parts.len() && parts.starts_with(p))
        else {
            continue;
        };
        let outer_show = format!("/{}", outer.join("/"));
        let refuse =
            |why: &str| BuildError::Plan(format!("the mount at {show} {why} inside the mount at {outer_show}"));
        if !std::fs::symlink_metadata(outer_source).is_ok_and(|m| m.is_dir()) {
            return Err(refuse("would need a mount point in a file"));
        }
        let dir = source.is_dir();
        let mut at = outer_source.clone();
        let rest = &parts[outer.len()..];
        for (k, c) in rest.iter().enumerate() {
            let last = k + 1 == rest.len();
            let here = at.join(c);
            match std::fs::symlink_metadata(&here) {
                Ok(m) if m.file_type().is_symlink() => return Err(refuse("passes through a symlink")),
                Ok(m) if !last && !m.is_dir() => return Err(refuse("passes through a file")),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    make_point(&at, &here, last && !dir)?;
                    made.push(here.clone());
                }
                Err(e) => return Err(io(format!("reading {}", here.display()))(e)),
            }
            at = here;
        }
    }
    let mounts = wants
        .into_iter()
        .map(|(parts, source, writable)| Mount::Bind {
            source,
            target: format!("/{}", parts.join("/")).into(),
            writable,
        })
        .collect();
    Ok((mounts, made))
}

/// Makes `point` (an empty file when `file`, else a directory) in the directory `dir`, opening
/// `dir`'s owner write permission for it when that is missing (a bind's tree keeps its modes).
fn make_point(dir: &std::path::Path, point: &std::path::Path, file: bool) -> Result<(), BuildError> {
    use std::os::unix::fs::PermissionsExt;
    let make = || {
        if file {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(point)
                .map(drop)
        } else {
            std::fs::create_dir(point)
        }
    };
    match make() {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let mode = std::fs::metadata(dir)
                .map_err(io(format!("reading {}", dir.display())))?
                .permissions()
                .mode();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700))
                .map_err(io(format!("opening {}", dir.display())))?;
            let r = make();
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode));
            r
        }
        r => r,
    }
    .map_err(io(format!("creating the mount point {}", point.display())))
}

/// Mount points made in other mounts' sources, removed (deepest first, when still empty) on drop.
struct MadePoints(Vec<PathBuf>);

impl Drop for MadePoints {
    fn drop(&mut self) {
        for p in self.0.iter().rev() {
            match std::fs::symlink_metadata(p) {
                Ok(m) if m.is_dir() => {
                    let _ = std::fs::remove_dir(p);
                }
                Ok(m) if m.is_file() && m.len() == 0 => {
                    let _ = std::fs::remove_file(p);
                }
                _ => {}
            }
        }
    }
}

/// Runs the step to completion (or its timeout).
pub fn run_step(r: StepRun) -> Result<StepOutcome, BuildError> {
    for (source, _) in &r.binds {
        check_bind_source(source)?;
    }
    std::fs::create_dir_all(&r.run_dir).map_err(io(format!("creating {}", r.run_dir.display())))?;
    let mut wants: Vec<(PathBuf, String, bool)> = r
        .cache_mounts
        .iter()
        .map(|(source, target)| (source.clone(), target.clone(), true))
        .collect();
    wants.extend(
        r.secrets
            .iter()
            .chain(&r.binds)
            .map(|(source, target)| (source.clone(), target.clone(), false)),
    );
    if r.network {
        let resolv = r.run_dir.join("resolv.conf");
        std::fs::write(&resolv, format!("nameserver {}\n", vmkit::net::NAMESERVER))
            .map_err(io("writing resolv.conf"))?;
        wants.push((resolv, "/etc/resolv.conf".into(), false));
    }
    let (mounts, made) = plan_mounts(wants)?;
    // The mount points made in a mount below, removed once the step is done.
    let _made = MadePoints(made);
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

    fn targets(mounts: &[Mount]) -> Vec<String> {
        mounts
            .iter()
            .map(|m| match m {
                Mount::Bind { target, .. } => target.display().to_string(),
                _ => panic!("{m:?}"),
            })
            .collect()
    }

    /// The context bound read-only at `/app`, a cache at `/app/target` listed first: the bind is
    /// attached first, and the cache's mount point is made in the bind's tree, whatever its modes.
    #[test]
    fn a_cache_inside_a_bind_stacks_on_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (tree, cache) = (dir.path().join("tree"), dir.path().join("cache"));
        std::fs::create_dir(&tree).unwrap();
        std::fs::create_dir(&cache).unwrap();
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (mounts, made) = plan_mounts(vec![
            (cache.clone(), "/app/target".into(), true),
            (tree.clone(), "/app/".into(), false),
        ])
        .unwrap();
        assert_eq!(targets(&mounts), ["/app", "/app/target"]);
        assert!(matches!(&mounts[0], Mount::Bind { writable: false, .. }));
        assert!(tree.join("target").is_dir());
        assert_eq!(made, [tree.join("target")]);
        let mode = std::fs::metadata(&tree).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o555, "the tree's mode is restored");
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A bind inside a cache: its mount point is made in the cache directory for the step only.
    #[test]
    fn a_bind_inside_a_cache_leaves_nothing_in_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, file) = (dir.path().join("cache"), dir.path().join("go.mod"));
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(&file, "m").unwrap();
        let (mounts, made) = plan_mounts(vec![
            (file.clone(), "/root/.cache/deep/go.mod".into(), false),
            (cache.clone(), "/root/.cache".into(), true),
        ])
        .unwrap();
        assert_eq!(targets(&mounts), ["/root/.cache", "/root/.cache/deep/go.mod"]);
        assert!(cache.join("deep").is_dir() && cache.join("deep/go.mod").is_file());
        drop(MadePoints(made));
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0, "the cache is as it was");
        // A point the step filled in is kept.
        let (_, made) = plan_mounts(vec![
            (cache.clone(), "/c".into(), true),
            (file.clone(), "/c/d/f".into(), false),
        ])
        .unwrap();
        std::fs::write(cache.join("d/other"), "kept").unwrap();
        drop(MadePoints(made));
        assert!(cache.join("d/other").exists());
    }

    /// Two binds, the deeper one first: both are attached, the parent first, and the child's
    /// mount point is made in the parent's tree.
    #[test]
    fn nested_binds_both_attach() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, file) = (dir.path().join("tree"), dir.path().join("go.mod"));
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(&file, "m").unwrap();
        let (mounts, made) = plan_mounts(vec![
            (file.clone(), "/src/go.mod".into(), false),
            (tree.clone(), "/src".into(), false),
        ])
        .unwrap();
        assert_eq!(targets(&mounts), ["/src", "/src/go.mod"]);
        assert_eq!(made, [tree.join("go.mod")]);
        assert!(tree.join("go.mod").is_file());
        // Siblings and unrelated mounts keep a stable, sorted order and make nothing.
        let (mounts, made) = plan_mounts(vec![
            (file.clone(), "/run/secrets/b".into(), false),
            (file.clone(), "/run/secrets/a".into(), false),
            (tree.clone(), "/app".into(), false),
        ])
        .unwrap();
        assert_eq!(targets(&mounts), ["/app", "/run/secrets/a", "/run/secrets/b"]);
        assert!(made.is_empty());
    }

    #[test]
    fn mounts_that_cannot_stack_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, file) = (dir.path().join("cache"), dir.path().join("secret"));
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(&file, "s").unwrap();
        std::os::unix::fs::symlink("/etc", cache.join("link")).unwrap();
        let cases: Vec<Vec<(PathBuf, String, bool)>> = vec![
            // Inside a file.
            vec![
                (file.clone(), "/run/secrets/a".into(), false),
                (cache.clone(), "/run/secrets/a/b".into(), true),
            ],
            // Through a symlink in the cache directory.
            vec![
                (cache.clone(), "/c".into(), true),
                (file.clone(), "/c/link/x".into(), false),
            ],
            // Twice at one target, and at the root or through `..`.
            vec![(cache.clone(), "/c".into(), true), (file.clone(), "/c/".into(), false)],
            vec![(cache.clone(), "/".into(), true)],
            vec![(cache.clone(), "/a/../b".into(), true)],
        ];
        for wants in cases {
            let e = plan_mounts(wants.clone()).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{wants:?}: {e}");
        }
        assert!(!std::path::Path::new("/etc/x").exists());
    }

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

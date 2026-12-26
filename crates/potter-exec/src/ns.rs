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
    /// Exceptions to the network policy, for a step with `network`.
    pub allow: Vec<vmkit::net::Cidr>,
    /// Host directory and its target inside the step.
    pub cache_mounts: Vec<(PathBuf, String)>,
    /// Secret files (host path, target), bound read-only for this step only (spec §5.4).
    pub secrets: Vec<(PathBuf, String)>,
    /// Bind sources (host path, target), bound read-only for this step only (`RUN --mount=type=bind`).
    pub binds: Vec<(PathBuf, String)>,
    pub timeout: Duration,
    /// Kills the step once set: another chain of the build failed.
    pub cancel: &'a std::sync::atomic::AtomicBool,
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
pub(crate) fn plan_mounts(wants: Vec<(PathBuf, String, bool)>) -> Result<(Vec<Mount>, Vec<Made>), BuildError> {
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
        // Walked from a descriptor of the outer source, one component at a time, following
        // nothing: a cache directory's content is the steps' to change.
        let Some(mut cur) = open_dir_nofollow(rustix::fs::CWD, outer_source.as_os_str())? else {
            return Err(refuse("would need a mount point in a file"));
        };
        let dir = source.is_dir();
        let rest = &parts[outer.len()..];
        for (k, c) in rest.iter().enumerate() {
            let last = k + 1 == rest.len();
            let want_dir = !last || dir;
            let found = match rustix::fs::statat(&cur, c.as_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => Some(rustix::fs::FileType::from_raw_mode(st.st_mode)),
                Err(rustix::io::Errno::NOENT) => None,
                Err(e) => return Err(io(format!("reading {show}"))(e.into())),
            };
            match found {
                Some(rustix::fs::FileType::Symlink) => return Err(refuse("passes through a symlink")),
                Some(rustix::fs::FileType::Directory) if want_dir => {}
                Some(rustix::fs::FileType::RegularFile) if !want_dir => {}
                Some(_) if !last => return Err(refuse("passes through a file")),
                Some(_) => return Err(refuse("has a mount point of another kind")),
                None => {
                    make_point(&cur, c, !want_dir).map_err(io(format!("creating the mount point of {show}")))?;
                    made.push(Made {
                        root: outer_source.clone(),
                        rel: rest[..=k].to_vec(),
                        dir: want_dir,
                    });
                }
            }
            if !last {
                cur = open_dir_nofollow(&cur, c.as_str())?.ok_or_else(|| refuse("passes through a file"))?;
            }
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

/// Opens the directory `name` in `dir` without following a symlink; `None` when it is not a
/// directory (a symlink included).
fn open_dir_nofollow<Fd: std::os::fd::AsFd, P: rustix::path::Arg>(
    dir: Fd,
    name: P,
) -> Result<Option<std::os::fd::OwnedFd>, BuildError> {
    use rustix::fs::{Mode, OFlags};
    match rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP | rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(io("opening a mount's directory")(e.into())),
    }
}

/// Makes `name` in the directory `dir` (an empty file when `file`, else a directory), never
/// following a link, opening `dir`'s owner write permission for it when that is missing (a bind's
/// tree keeps its modes).
fn make_point(dir: &std::os::fd::OwnedFd, name: &str, file: bool) -> std::io::Result<()> {
    use rustix::fs::{Mode, OFlags};
    let make = || -> rustix::io::Result<()> {
        if file {
            rustix::fs::openat(
                dir,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o644),
            )
            .map(drop)
        } else {
            rustix::fs::mkdirat(dir, name, Mode::from_raw_mode(0o755))
        }
    };
    match make() {
        Err(rustix::io::Errno::ACCESS) => {
            let mode = rustix::fs::fstat(dir)?.st_mode;
            rustix::fs::fchmod(dir, Mode::from_raw_mode(mode | 0o700))?;
            let r = make();
            let _ = rustix::fs::fchmod(dir, Mode::from_raw_mode(mode));
            r
        }
        r => r,
    }
    .map_err(Into::into)
}

/// A mount point potter made: `rel` below the outer mount's source `root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Made {
    root: PathBuf,
    rel: Vec<String>,
    dir: bool,
}

impl Made {
    #[cfg(test)]
    fn path(&self) -> PathBuf {
        self.rel.iter().fold(self.root.clone(), |p, c| p.join(c))
    }

    /// Removes the point if it is still an empty directory or file, walking to it from `root`
    /// without following anything: a step may have swapped a directory on the way for a link.
    fn remove(&self) {
        let Some((name, parents)) = self.rel.split_last() else {
            return;
        };
        let Ok(Some(mut cur)) = open_dir_nofollow(rustix::fs::CWD, self.root.as_os_str()) else {
            return;
        };
        for c in parents {
            match open_dir_nofollow(&cur, c.as_str()) {
                Ok(Some(next)) => cur = next,
                _ => return,
            }
        }
        if self.dir {
            // Removes only an empty directory, and never a link.
            let _ = rustix::fs::unlinkat(&cur, name.as_str(), rustix::fs::AtFlags::REMOVEDIR);
        } else if let Ok(st) = rustix::fs::statat(&cur, name.as_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
            && rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::RegularFile
            && st.st_size == 0
        {
            let _ = rustix::fs::unlinkat(&cur, name.as_str(), rustix::fs::AtFlags::empty());
        }
    }
}

/// Mount points made in other mounts' sources, removed (deepest first, when still empty) on drop.
struct MadePoints(Vec<Made>);

impl Drop for MadePoints {
    fn drop(&mut self) {
        for m in self.0.iter().rev() {
            m.remove();
        }
    }
}

/// The umask a step runs with: BuildKit's (runc's) default, 0022.
pub const STEP_UMASK: rustix::fs::Mode = rustix::fs::Mode::WGRP.union(rustix::fs::Mode::WOTH);

/// Starts the step's sandbox with [`STEP_UMASK`], which the child inherits, whatever the caller's:
/// BuildKit runs every step with 0022. vmkit's spawn has no pre-exec hook, so the umask is set
/// around it and restored as soon as it returns. The umask is the whole process's until the thread
/// takes its own, as this one does: other threads start steps and write files meanwhile.
fn spawn_with_step_umask(spec: &Spec) -> Result<sandbox::Sandbox, BuildError> {
    own_umask()?;
    let spawned = {
        let _umask = UmaskSet::new(STEP_UMASK);
        sandbox::spawn(spec, sandbox::Stdio::piped())
    };
    spawned.map_err(|e| BuildError::Infra(format!("starting the step's sandbox: {e}")))
}

/// Gives the calling thread its own umask, root and working directory, as they are now.
#[cfg(target_os = "linux")]
fn own_umask() -> Result<(), BuildError> {
    // Deprecated for the flags that unshare more than this one does (file descriptors).
    #[allow(deprecated)]
    rustix::thread::unshare(rustix::thread::UnshareFlags::FS)
        .map_err(|e| BuildError::Infra(format!("giving the step's thread its own umask: {e}")))
}

/// Only Linux has sandboxes to start.
#[cfg(not(target_os = "linux"))]
fn own_umask() -> Result<(), BuildError> {
    Ok(())
}

/// The thread's umask set to a value until dropped, then the caller's again: also when what runs
/// in between panics.
struct UmaskSet(rustix::fs::Mode);

impl UmaskSet {
    fn new(mask: rustix::fs::Mode) -> Self {
        UmaskSet(rustix::process::umask(mask))
    }
}

impl Drop for UmaskSet {
    fn drop(&mut self) {
        rustix::process::umask(self.0);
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
        ids: Ids::Subordinate {
            count: crate::sandboxed::ids(),
        },
        network: if r.network {
            Network::Egress(vmkit::NetSpec {
                allow: r.allow.clone(),
                ..Default::default()
            })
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
    let mut child = spawn_with_step_umask(&spec)?;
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
        if r.cancel.load(std::sync::atomic::Ordering::Relaxed) || crate::schedule::interrupted() {
            let _ = child.kill();
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left.min(crate::schedule::POLL)) {
            Ok(line) => {
                (r.log)(&line);
                if tail.len() == TAIL {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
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
    fn the_callers_umask_comes_back_after_a_panic() {
        // The umask is the process's: changing it here would race the other tests that make
        // files, so the check runs in a child process of this test binary.
        const CHILD: &str = "POTTER_UMASK_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let caller = rustix::fs::Mode::from_raw_mode(0o077);
            rustix::process::umask(caller);
            let unwound = std::panic::catch_unwind(|| {
                let _umask = UmaskSet::new(STEP_UMASK);
                panic!("spawn panicked");
            });
            assert!(unwound.is_err());
            let now = rustix::process::umask(caller);
            assert_eq!(now.bits(), 0o077, "the umask after the panic");
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ns::tests::the_callers_umask_comes_back_after_a_panic",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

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
        assert_eq!(made.iter().map(Made::path).collect::<Vec<_>>(), [tree.join("target")]);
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
        assert_eq!(made.iter().map(Made::path).collect::<Vec<_>>(), [tree.join("go.mod")]);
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

    /// The step swaps a directory potter made in its cache for a link out of it: the cleanup
    /// walks without following it and touches nothing outside.
    #[test]
    fn cleanup_never_follows_a_link_the_step_left() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, file, outside) = (
            dir.path().join("cache"),
            dir.path().join("f"),
            dir.path().join("outside"),
        );
        std::fs::create_dir(&cache).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(&file, "m").unwrap();
        std::fs::write(outside.join("go.mod"), "").unwrap();
        std::fs::create_dir(outside.join("empty")).unwrap();
        let (_, made) = plan_mounts(vec![
            (cache.clone(), "/c".into(), true),
            (file.clone(), "/c/d/go.mod".into(), false),
            (outside.clone(), "/c/e/empty".into(), false),
        ])
        .unwrap();
        assert_eq!(made.len(), 4, "{made:?}");
        // What the step does: `mv d moved && ln -s <outside> d`, the same for `e`.
        for d in ["d", "e"] {
            std::fs::rename(cache.join(d), cache.join(format!("moved-{d}"))).unwrap();
            std::os::unix::fs::symlink(&outside, cache.join(d)).unwrap();
        }
        drop(MadePoints(made));
        assert!(outside.join("go.mod").is_file(), "nothing outside is unlinked");
        assert!(outside.join("empty").is_dir(), "nothing outside is removed");
        assert!(
            std::fs::symlink_metadata(cache.join("d"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // A link where a made point was is left alone too.
        let (_, made) = plan_mounts(vec![
            (cache.clone(), "/c".into(), true),
            (file.clone(), "/c/x".into(), false),
        ])
        .unwrap();
        std::fs::remove_file(cache.join("x")).unwrap();
        std::os::unix::fs::symlink(outside.join("go.mod"), cache.join("x")).unwrap();
        drop(MadePoints(made));
        assert!(outside.join("go.mod").is_file());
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
            // A mount point of another kind already there: a directory for a file.
            vec![
                (cache.clone(), "/c".into(), true),
                (file.clone(), "/c/dir".into(), false),
            ],
        ];
        std::fs::create_dir(cache.join("dir")).unwrap();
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
            allow: vec![],
            cache_mounts: vec![],
            secrets: vec![],
            binds: vec![(tree, "/src".into())],
            timeout: Duration::from_secs(1),
            cancel: &std::sync::atomic::AtomicBool::new(false),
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

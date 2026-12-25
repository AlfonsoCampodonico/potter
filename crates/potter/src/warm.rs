//! `potter __warm`: the process behind one of `potter serve`'s warm VMs (docs/daemon.md).
//!
//! It boots a build VM, says [`READY`] and waits for a [`Job`] on stdin; then it is that
//! `potter build`, and the VM is the first one the build needs. The process and the VM end with the
//! build, so no two builds ever share either. The end of stdin without a job ends both.

use std::io::BufRead;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use potter_exec::vm::kiln_backend::{KilnBackend, WarmBuildVm};

use crate::pool::{Job, READY};
use crate::{Cli, Cmd, Executor, VmArgs, VmBoot, executor_config, fail, interrupt};

/// How often a waiting worker looks whether its VM is still there.
const LOOK: i32 = 5_000;

fn parse(args: &[String]) -> Result<Cmd, String> {
    let args = ["potter", "build"].into_iter().chain(args.iter().map(String::as_str));
    Ok(Cli::try_parse_from(args).map_err(|e| e.to_string())?.command)
}

/// What the server's `potter build` flags make a VM of, or why there can be no warm one.
pub fn vm_args(build_flags: &[String]) -> Result<VmArgs, String> {
    match parse(build_flags)? {
        Cmd::Build {
            executor: Some(Executor::Vm),
            vm,
            ..
        } if vm.vmm == kiln_run::VmmKind::Firecracker => Ok(vm),
        _ => Err("--warm-vms needs `--executor vm` after `--`, with Firecracker".into()),
    }
}

fn boot(store: &Path, build_flags: &[String]) -> Result<WarmBuildVm, (String, u8)> {
    let vm = vm_args(build_flags).map_err(|e| (e, 2))?;
    let cfg = executor_config(Some(Executor::Vm), &vm).map_err(|e| (e, 4))?;
    let VmBoot { vmm, kernel, init, .. } = cfg.expect("a VM build");
    let store = kiln_store::Store::open(store).map_err(|e| (e.to_string(), 4))?;
    KilnBackend::with_boot_files(&store, vmm, &kernel, &init, &|s| eprintln!("{s}"))
        .and_then(|b| WarmBuildVm::boot(&store, b.config()))
        .map_err(|e| (e.to_string(), e.exit_code()))
}

/// Waits up to [`LOOK`] for something on stdin, or its end.
fn stdin_has_more() -> bool {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut fd, 1, LOOK) != 0 }
}

pub fn run(store: &Path, build_flags: &[String]) -> ExitCode {
    // From here on: the VM does not end by itself with this process.
    interrupt::watch();
    let warm = match boot(store, build_flags) {
        Ok(vm) => Arc::new(vm),
        Err((e, code)) => return fail(&e, code),
    };
    println!("{READY}");
    // Nothing has been read from stdin yet, so nothing of it is in a buffer.
    while !stdin_has_more() {
        if !warm.alive() {
            return fail("the VM ended while it waited for a build", 4);
        }
    }
    // Through the same buffer the build reads its secrets from.
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) => return ExitCode::SUCCESS,
        Ok(_) => {}
        Err(e) => return fail(&format!("reading the build: {e}"), 4),
    }
    let job: Job = match serde_json::from_str(&line) {
        Ok(j) => j,
        Err(e) => return fail(&format!("reading the build: {e}"), 4),
    };
    println!("{READY}");
    for (k, v) in &job.env {
        // SAFETY: the other threads are the VM's and the signal handler's. They wait on sockets and
        // signals, and read no environment variable.
        unsafe { std::env::set_var(k, v) };
    }
    let mut command = match parse(&job.args) {
        Ok(c) => c,
        Err(e) => return fail(&e, 2),
    };
    if let Cmd::Build { vm, .. } = &mut command {
        vm.warm = Some(warm);
    }
    crate::run(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_firecracker_builds_have_warm_vms() {
        let of = |flags: &[&str]| vm_args(&flags.iter().map(|f| f.to_string()).collect::<Vec<_>>());
        assert!(of(&["--executor", "vm", "--vmm", "firecracker", "--jobs", "2"]).is_ok());
        for bad in [
            &["--executor", "ns"][..],
            &[],
            &["--executor", "vm", "--vmm", "cloud-hypervisor"],
            &["--executor", "vm", "--no-such-flag"],
        ] {
            assert!(of(bad).is_err(), "{bad:?}");
        }
    }
}

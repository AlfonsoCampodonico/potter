//! SIGINT and SIGTERM during a build. Steps and VMs run in process groups of their own, so neither a
//! terminal's Ctrl-C nor potter's own death reaches them: potter ends them itself.

use std::time::Duration;

/// How long an interrupted build may take to end by itself.
const GRACE: Duration = Duration::from_secs(5);

/// The exit code of an interrupted build, as a shell reports SIGINT.
pub const CODE: u8 = 130;

/// From now on the first signal stops the build and everything it started; a second one, or
/// [`GRACE`], ends potter at once.
pub fn watch() {
    // A warm VM's process watches before it knows its build.
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(start);
}

fn start() {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let mut signals = match signal_hook::iterator::Signals::new([SIGINT, SIGTERM]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("warning: a signal will not stop the running steps: {e}");
            return;
        }
    };
    std::thread::spawn(move || {
        let mut signals = signals.forever();
        if signals.next().is_none() {
            return;
        }
        potter_exec::schedule::interrupt();
        eprintln!("interrupted: stopping the build");
        // Steps end at their next check; a VM only with its VMM.
        kill_descendants();
        std::thread::spawn(|| {
            std::thread::sleep(GRACE);
            end()
        });
        signals.next();
        end()
    });
}

fn end() -> ! {
    kill_descendants();
    std::process::exit(CODE.into())
}

/// Kills every process potter started, and theirs, whatever their process groups.
fn kill_descendants() {
    let parents: Vec<(i32, i32)> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|p| {
            let pid = p.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(p.path().join("stat")).ok()?;
            // `pid (comm) state ppid ...`, where comm may hold anything.
            let ppid = stat.rsplit_once(") ")?.1.split(' ').nth(1)?.parse().ok()?;
            Some((pid, ppid))
        })
        .collect();
    let mut tree = vec![std::process::id() as i32];
    let mut i = 0;
    while i < tree.len() {
        let of = tree[i];
        tree.extend(parents.iter().filter(|(_, ppid)| *ppid == of).map(|(pid, _)| *pid));
        i += 1;
    }
    for pid in &tree[1..] {
        // SAFETY: a plain system call. A step's process is another user's to potter and refuses the
        // signal, but dies with its sandbox's first process, which is potter's.
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
}

//! A process with services (nginx with php-fpm) in an ordinary container.
//!
//! In a microVM, kiln-init starts the services named by the image's `dev.kiln.services` label. A
//! container runtime starts the image's entrypoint and nothing else, so the standard form of the
//! image ([`crate::oci_output`]) starts through this shell script, which does the same: the services
//! first, each ready before the next, then the process; when one exits, or the container is asked to
//! stop, the rest are stopped in reverse order.

use potter_plan::{Ready, Service};

use crate::error::BuildError;

/// Where images with services hold the script.
pub const PATH: &str = "/etc/potter/launch";

/// How long a service may take to be ready.
const READY_SECS: u32 = 60;

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `SIGQUIT` as `kill` takes it everywhere.
fn signal(s: &str) -> &str {
    s.strip_prefix("SIG").unwrap_or(s)
}

/// The script: it runs `services`, then its arguments, which it stops with `stop_signal`.
pub fn script(services: &[Service], stop_signal: Option<&str>) -> Result<String, BuildError> {
    let mut s = String::from(
        r#"#!/bin/sh
# Written by potter. Runs the image's services, then "$@", in a container without kiln-init.
stopping=
pids=
trap 'stopping=1' TERM INT QUIT
alive() { kill -0 "$1" 2>/dev/null; }
# A wait that a signal cuts short leaves the process running: wait again.
reap() {
  while :; do
    wait "$1"
    code=$?
    alive "$1" || return "$code"
  done
}
# A sleep that a signal ends early.
nap() {
  sleep "$1" &
  wait $!
}
stop() {
  alive "$1" && kill -s "$2" "$1" 2>/dev/null
  reap "$1"
}
all_alive() {
  for pid in $pids; do
    alive "$pid" || return 1
  done
}
stop_services() {
  :
"#,
    );
    for i in (0..services.len()).rev() {
        s.push_str(&format!(
            "  [ -z \"${{service_{i}:-}}\" ] || stop \"$service_{i}\" {}\n",
            signal(&services[i].stop_signal)
        ));
    }
    s.push_str(
        r#"}
fail() {
  echo "potter: $1" >&2
  stop_services
  exit 1
}

"#,
    );
    for (i, service) in services.iter().enumerate() {
        let name = &service.name;
        let argv: Vec<String> = service.command.iter().map(|a| quote(a)).collect();
        let socket = match &service.ready {
            Ready::Unix(path) => Some(quote(path)),
            Ready::None => None,
            Ready::Tcp(port) => {
                return Err(BuildError::Plan(format!(
                    "service {name} is ready on tcp:{port}, which --output cannot wait for: use a unix socket"
                )));
            }
        };
        if let Some(socket) = &socket {
            // A container started again still has the socket of its last run.
            s.push_str(&format!("rm -f {socket}\n"));
        }
        s.push_str(&format!(
            "{} &\nservice_{i}=$!\npids=\"$pids $service_{i}\"\n",
            argv.join(" ")
        ));
        if let Some(socket) = &socket {
            s.push_str(&format!(
                r#"tries=0
until [ -S {socket} ]; do
  all_alive || fail "{name} did not start"
  [ -z "$stopping" ] || {{ stop_services; exit 143; }}
  [ "$tries" -lt {} ] || fail "{name} was not ready after {READY_SECS} s"
  tries=$((tries + 1))
  nap 0.1
done
"#,
                READY_SECS * 10
            ));
        }
    }
    s.push_str(&format!(
        r#"
"$@" &
main=$!
pids="$pids $main"
while [ -z "$stopping" ] && all_alive; do
  nap 1
done
# The container's status is that of the process that ended it, or of the main one when asked to stop.
status=
if [ -z "$stopping" ]; then
  for pid in $pids; do
    if ! alive "$pid"; then
      reap "$pid"
      status=$?
      [ "$pid" = "$main" ] || echo "potter: a service exited with status $status" >&2
      break
    fi
  done
fi
if alive "$main"; then
  stop "$main" {}
  : "${{status:=$?}}"
elif [ -z "$status" ]; then
  reap "$main"
  status=$?
fi
stop_services
exit "$status"
"#,
        signal(stop_signal.unwrap_or("SIGTERM"))
    ));
    Ok(s)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    fn service(command: &str, ready: Ready) -> Service {
        Service {
            name: "back".into(),
            command: vec!["sh".into(), "-c".into(), command.into()],
            ready,
            stop_signal: "SIGTERM".into(),
        }
    }

    fn start(dir: &Path, services: &[Service], main: &str) -> std::process::Child {
        let path = dir.join("launch");
        std::fs::write(&path, script(services, Some("SIGQUIT")).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Command::new("/bin/sh")
            .arg(&path)
            .args(["sh", "-c", main])
            .current_dir(dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn run(services: &[Service], main: &str) -> Output {
        let dir = tempfile::tempdir().unwrap();
        start(dir.path(), services, main).wait_with_output().unwrap()
    }

    /// A process that says when it is stopped with `signal`, and by itself exits after 30 s.
    fn until(signal: &str, says: &str, code: i32) -> String {
        format!(
            "trap 'echo {says}; exit {code}' {signal}; echo up >&2; i=0; while [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done"
        )
    }

    #[test]
    fn the_first_process_to_exit_ends_the_rest_with_its_status() {
        let main_first = run(
            &[service(&until("TERM", "back-stopped", 0), Ready::None)],
            "sleep 0.5; exit 7",
        );
        assert_eq!(main_first.status.code(), Some(7), "{main_first:?}");
        assert_eq!(String::from_utf8_lossy(&main_first.stdout), "back-stopped\n");
        let service_first = run(
            &[service("sleep 0.5; exit 9", Ready::None)],
            // A shell cannot trap the SIGQUIT it was started ignoring.
            r#"exec perl -e '$| = 1; $SIG{QUIT} = sub { print "main-stopped\n"; exit 0 }; sleep 30'"#,
        );
        assert_eq!(service_first.status.code(), Some(9), "{service_first:?}");
        assert_eq!(String::from_utf8_lossy(&service_first.stdout), "main-stopped\n");
    }

    #[test]
    fn a_stop_ends_the_main_process_then_the_services() {
        let dir = tempfile::tempdir().unwrap();
        // The shell ignores SIGQUIT in the processes it starts in the background, and a shell cannot
        // trap a signal it was started ignoring (nginx and php-fpm set their own handlers): use perl.
        let main =
            r#"exec perl -e '$SIG{QUIT} = sub { print "main-stopped\n"; exit 3 }; open(F, ">up"); close F; sleep 30'"#;
        let mut child = start(
            dir.path(),
            &[service(&until("TERM", "back-stopped", 0), Ready::None)],
            main,
        );
        let since = Instant::now();
        while !dir.path().join("up").exists() && since.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        Command::new("kill")
            .args(["-QUIT", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(child.wait().is_ok());
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "main-stopped\nback-stopped\n");
        assert!(since.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_main_process_starts_once_the_socket_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("it's.sock");
        // The socket of an earlier run does not count.
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let listen = format!(
            r#"sleep 0.4; echo listening; exec perl -MSocket -e 'socket(S, PF_UNIX, SOCK_STREAM, 0); bind(S, sockaddr_un($ARGV[0])) or die; listen(S, 1); sleep 30' "{}""#,
            socket.display()
        );
        let s = service(&listen, Ready::Unix(socket.display().to_string()));
        let out = start(dir.path(), &[s], "echo main").wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "listening\nmain\n");
    }

    #[test]
    fn a_service_that_fails_to_start_is_named() {
        let out = run(
            &[service("exit 1", Ready::Unix("/nonexistent/x.sock".into()))],
            "echo main",
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("back did not start"),
            "{out:?}"
        );
        assert!(script(&[service("x", Ready::Tcp(9000))], None).is_err());
    }
}

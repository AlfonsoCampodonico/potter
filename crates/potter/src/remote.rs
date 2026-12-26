//! `potter build --remote`: sends the context to a `potter serve` and shows its events.

use std::io::{BufRead, Cursor, Read, Seek, Write};
use std::path::Path;

use potter_exec::inputs::{InputsSpec, build_inputs};
use potter_plan::{IgnoreRules, InputsLayout};
use serde_json::Value;

use crate::Outputs;
use crate::serve::{BuildRequest, REQUEST_HEADER};

type Error = (String, u8);

/// A `potter serve` and how to talk to it.
pub struct Remote {
    url: reqwest::Url,
    token: String,
    /// The only CA its certificate may come from; none is the system's.
    ca: Option<Vec<reqwest::Certificate>>,
}

impl Remote {
    pub fn new(url: &str, token: String, ca: Option<&Path>) -> Result<Self, Error> {
        let url = reqwest::Url::parse(url).map_err(|e| (format!("--remote {url:?}: {e}"), 2))?;
        let ca = ca
            .map(|file| {
                let bad = |e: &dyn std::fmt::Display, code| (format!("--remote-ca {}: {e}", file.display()), code);
                let pem = std::fs::read(file).map_err(|e| bad(&e, 4))?;
                let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| bad(&e, 2))?;
                if certs.is_empty() {
                    return Err(bad(&"it holds no PEM certificate", 2));
                }
                Ok(certs)
            })
            .transpose()?;
        Ok(Remote { url, token, ca })
    }

    /// Whether the server is this machine itself.
    fn is_loopback(&self) -> bool {
        self.url.host_str().is_some_and(|h| {
            let ip = h
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>();
            h == "localhost" || ip.is_ok_and(|ip| ip.is_loopback())
        })
    }

    /// Refuses to send secrets where others can read them.
    pub fn check_secrets(&self) -> Result<(), Error> {
        if self.url.scheme() == "https" || self.is_loopback() {
            return Ok(());
        }
        Err((
            "--secret: the connection to --remote is not encrypted; use an https:// URL (potter serve --tls-cert)"
                .into(),
            2,
        ))
    }
}

/// The context at `root` as a tar: what potter itself would read from it. For a Dockerfile build
/// that is everything `dockerignore` leaves, and always `keep` (the ignore file and the
/// Dockerfile, which the server needs too).
pub fn pack(root: &Path, dockerignore: Option<&str>, keep: &[String]) -> Result<std::fs::File, Error> {
    let mut exclude: Vec<String> = dockerignore.unwrap_or_default().lines().map(str::to_string).collect();
    exclude.extend(keep.iter().map(|k| format!("!{k}")));
    let docker = !keep.is_empty();
    let spec = InputsSpec {
        root,
        include: &[if docker { "." } else { "**" }.to_string()],
        exclude: if docker { &exclude } else { &[] },
        dest: "/",
        owner: (0, 0),
        epoch: 0,
        layout: if docker {
            InputsLayout::Docker
        } else {
            InputsLayout::Tree
        },
        ignore: if docker {
            IgnoreRules::Docker
        } else {
            IgnoreRules::Potter
        },
        mode: None,
        unpack: None,
        below: &potter_exec::merge::Below::empty(),
        literal: false,
    };
    let bad = |e: std::io::Error| (format!("packing the context: {e}"), 4);
    let file = tempfile::tempfile().map_err(bad)?;
    let (out, _) = build_inputs(&spec, std::io::BufWriter::new(file)).map_err(|e| (e.to_string(), e.exit_code()))?;
    let mut file = out.into_inner().map_err(|e| bad(e.into_error()))?;
    file.rewind().map_err(bad)?;
    Ok(file)
}

/// Sends `request`, the values of its `secrets` and `context` to `remote`, and writes the image it
/// sends back to `outputs`; the build's own exit code.
pub fn build(
    remote: &Remote,
    request: &BuildRequest,
    secrets: Vec<u8>,
    context: std::fs::File,
    outputs: &Outputs,
    json: bool,
) -> Result<u8, Error> {
    let fail = |e: reqwest::Error| {
        // Its message alone says only that the request failed.
        let mut why = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(s) = source {
            why = format!("{why}: {s}");
            source = s.source();
        }
        (format!("--remote: {why}"), 4)
    };
    let header = serde_json::to_vec(request).expect("strings and numbers");
    let header = reqwest::header::HeaderValue::from_bytes(&header)
        .map_err(|_| ("--remote: a flag holds a control character".to_string(), 2))?;
    let size = context
        .metadata()
        .map_err(|e| (format!("packing the context: {e}"), 4))?
        .len()
        + secrets.len() as u64;
    let body = reqwest::blocking::Body::sized(Cursor::new(secrets).chain(context), size);
    let mut client = reqwest::blocking::Client::builder()
        .timeout(None)
        .connect_timeout(std::time::Duration::from_secs(10))
        // A redirect would send the token and the context elsewhere.
        .redirect(reqwest::redirect::Policy::none());
    if let Some(ca) = &remote.ca {
        client = client.tls_certs_only(ca.clone());
    }
    if remote.is_loopback() {
        client = client.no_proxy();
    }
    let client = client.build().map_err(fail)?;
    let url = remote.url.as_str().trim_end_matches('/');
    // A server that is not there is reported as itself here; below, as a body nobody read.
    client.get(format!("{url}/healthz")).send().map_err(fail)?;
    let response = client
        .post(format!("{url}/v1/builds"))
        .bearer_auth(&remote.token)
        .header(REQUEST_HEADER, header)
        .body(body)
        .send()
        .map_err(fail)?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        let mut why = String::new();
        let _ = response.take(4096).read_to_string(&mut why);
        let code = if status.is_client_error() { 2 } else { 4 };
        return Err((format!("--remote: {status}: {}", why.trim()), code));
    }
    let broke = |e: std::io::Error| (format!("--remote: the connection broke: {e}"), 4);
    let mut answer = std::io::BufReader::new(response);
    let mut line = String::new();
    while answer.read_line(&mut line).map_err(broke)? > 0 {
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            return Err(("--remote: the server sent something that is not an event".into(), 4));
        };
        line.clear();
        let mut events = vec![event];
        if events[0]["event"] == "image" {
            // As a local build reports it.
            let (event, size) = (&events[0], events[0]["size"].as_u64().unwrap_or(0));
            events = (save(&mut answer, size, outputs)?.into_iter())
                .map(|to| {
                    serde_json::json!({
                        "event": "written", "target": event["target"], "to": to, "digest": event["digest"],
                    })
                })
                .collect();
        }
        for event in events {
            if json {
                println!("{event}");
            } else {
                show(&event, outputs.to_stdout());
            }
            if event["event"] == "exit" {
                return Ok(event["code"].as_u64().and_then(|c| u8::try_from(c).ok()).unwrap_or(4));
            }
        }
    }
    Err(("--remote: the server went away before the build ended".into(), 4))
}

/// Writes the archive of `size` bytes that comes next in `from` to the files of `outputs`, once it
/// is all here; returns where.
fn save(from: &mut impl Read, size: u64, outputs: &Outputs) -> Result<Vec<String>, Error> {
    let failed = |e: std::io::Error| (format!("receiving the image: {e}"), 4);
    // Next to where it goes: /tmp may be small, or memory.
    let mut spool = tempfile::tempfile_in(outputs.scratch_dir()).map_err(failed)?;
    if std::io::copy(&mut from.take(size), &mut spool).map_err(failed)? < size {
        return Err(("--remote: the server went away while it sent the image".into(), 4));
    }
    let copy = |mut to: &mut dyn Write| -> Result<(), potter_exec::BuildError> {
        let failed = |e: std::io::Error| potter_exec::BuildError::Infra(format!("writing the image: {e}"));
        (&spool).rewind().map_err(failed)?;
        std::io::copy(&mut &spool, &mut to)
            .and_then(|_| to.flush())
            .map_err(failed)
    };
    outputs
        .write_files_with(
            |dir| {
                (&spool)
                    .rewind()
                    .map_err(|e| potter_exec::BuildError::Infra(format!("reading the image: {e}")))?;
                potter_exec::oci_output::archive_to_layout(std::io::BufReader::new(&spool), dir)
            },
            copy,
        )
        .map_err(|e| (e.to_string(), e.exit_code()))
}

/// One event for a person: the image on stdout, unless an archive goes there, the rest on stderr.
fn show(event: &Value, stdout_taken: bool) {
    let text = |k: &str| potter_plan::sanitize(event[k].as_str().unwrap_or_default());
    let step = || format!("[{}] {}", text("target"), text("step"));
    let mut err = std::io::stderr().lock();
    let secs = event["secs"]
        .as_f64()
        .map(|s| format!(" ({s:.1}s)"))
        .unwrap_or_default();
    let mut image = |line: String| match stdout_taken {
        true => writeln!(err, "{line}"),
        false => {
            println!("{line}");
            Ok(())
        }
    };
    let _ = match event["event"].as_str().unwrap_or_default() {
        "queued" => writeln!(err, "waiting for a build slot"),
        "started" | "exit" => Ok(()),
        "step_start" => writeln!(err, "{}: running", step()),
        "sealed" => writeln!(err, "{}: done{secs}", step()),
        "cache_hit" => writeln!(err, "{}: cached", step()),
        "log" => writeln!(err, "{} | {}", step(), text("line")),
        "warning" => writeln!(err, "warning: {}", text("message")),
        "target_built" => image(format!("{} {}", text("reference"), text("digest"))),
        "published" => image(format!("pushed {}@{}", text("reference"), text("digest"))),
        "written" => writeln!(err, "[{}] wrote {} to {}", text("target"), text("digest"), text("to")),
        kind => match (event["message"].as_str(), event["to"].as_str(), event["step"].as_str()) {
            (Some(_), ..) => writeln!(err, "{}", text("message")),
            (_, Some(_), _) => writeln!(err, "{kind} {} {}", text("to"), text("digest")),
            (.., Some(_)) => writeln!(err, "{}: {kind}{secs}", step()),
            _ => Ok(()),
        },
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            ".git/HEAD",
            ".dockerignore",
            "docker/Dockerfile",
            "docker/other",
            "node_modules/x",
            "src/a",
            "logs/l",
        ] {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, f).unwrap();
        }
        dir
    }

    fn files(tar: std::fs::File) -> Vec<String> {
        let mut out: Vec<String> = tar::Archive::new(tar)
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_file())
            .map(|e| e.path().unwrap().display().to_string())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_dockerfile_s_context_leaves_out_what_dockerignore_does_but_not_the_dockerfile() {
        let keep = ["docker/Dockerfile", "docker/Dockerfile.dockerignore", ".dockerignore"].map(String::from);
        let tar = pack(tree().path(), Some("docker\nlogs\n.git\n.dockerignore\n"), &keep).unwrap();
        assert_eq!(
            files(tar),
            [".dockerignore", "docker/Dockerfile", "node_modules/x", "src/a"]
        );
    }

    #[test]
    fn a_planned_target_s_context_is_what_potter_would_read() {
        let dir = tree();
        std::fs::write(dir.path().join(".potterignore"), "logs\n").unwrap();
        assert_eq!(
            files(pack(dir.path(), None, &[]).unwrap()),
            [
                ".dockerignore",
                ".potterignore",
                "docker/Dockerfile",
                "docker/other",
                "src/a"
            ]
        );
    }

    #[test]
    fn secrets_go_over_https_or_stay_on_the_machine() {
        let check = |url: &str| Remote::new(url, "t".into(), None).unwrap().check_secrets();
        for ok in [
            "https://builds.example.com",
            "http://localhost:7170",
            "http://127.0.0.1:7170",
            "http://[::1]:7170",
        ] {
            assert!(check(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://potter:7170",
            "http://10.0.0.1:7170",
            "http://localhost.example.com",
            "http://localhost@example.com",
        ] {
            assert_eq!(check(bad).unwrap_err().1, 2, "{bad}");
        }
        assert!(Remote::new("builds.example.com", "t".into(), None).is_err());
    }
}

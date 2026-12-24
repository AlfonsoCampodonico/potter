//! `potter build --remote`: sends the context to a `potter serve` and shows its events.

use std::io::{BufRead, Read, Seek, Write};
use std::path::Path;

use potter_exec::inputs::{InputsSpec, build_inputs};
use potter_plan::{IgnoreRules, InputsLayout};
use serde_json::Value;

use crate::serve::{BuildRequest, REQUEST_HEADER};

type Error = (String, u8);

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

/// Sends `request` and `context` to the server at `url`; the build's own exit code.
pub fn build(url: &str, token: &str, request: &BuildRequest, context: std::fs::File, json: bool) -> Result<u8, Error> {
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
    let client = reqwest::blocking::Client::builder()
        .timeout(None)
        .connect_timeout(std::time::Duration::from_secs(10))
        // A redirect would send the token and the context elsewhere.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(fail)?;
    let url = url.trim_end_matches('/');
    // A server that is not there is reported as itself here; below, as a body nobody read.
    client.get(format!("{url}/healthz")).send().map_err(fail)?;
    let response = client
        .post(format!("{url}/v1/builds"))
        .bearer_auth(token)
        .header(REQUEST_HEADER, header)
        .body(context)
        .send()
        .map_err(fail)?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        let mut why = String::new();
        let _ = response.take(4096).read_to_string(&mut why);
        let code = if status.is_client_error() { 2 } else { 4 };
        return Err((format!("--remote: {status}: {}", why.trim()), code));
    }
    for line in std::io::BufReader::new(response).lines() {
        let line = line.map_err(|e| (format!("--remote: the connection broke: {e}"), 4))?;
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            return Err(("--remote: the server sent something that is not an event".into(), 4));
        };
        if json {
            println!("{event}");
        } else {
            show(&event);
        }
        if event["event"] == "exit" {
            return Ok(event["code"].as_u64().and_then(|c| u8::try_from(c).ok()).unwrap_or(4));
        }
    }
    Err(("--remote: the server went away before the build ended".into(), 4))
}

/// One event for a person: the image on stdout, the rest on stderr.
fn show(event: &Value) {
    let text = |k: &str| potter_plan::sanitize(event[k].as_str().unwrap_or_default());
    let step = || format!("[{}] {}", text("target"), text("step"));
    let mut err = std::io::stderr().lock();
    let secs = event["secs"]
        .as_f64()
        .map(|s| format!(" ({s:.1}s)"))
        .unwrap_or_default();
    let _ = match event["event"].as_str().unwrap_or_default() {
        "queued" => writeln!(err, "waiting for a build slot"),
        "started" | "exit" => Ok(()),
        "step_start" => writeln!(err, "{}: running", step()),
        "sealed" => writeln!(err, "{}: done{secs}", step()),
        "cache_hit" => writeln!(err, "{}: cached", step()),
        "log" => writeln!(err, "{} | {}", step(), text("line")),
        "warning" => writeln!(err, "warning: {}", text("message")),
        "target_built" => {
            println!("{} {}", text("reference"), text("digest"));
            Ok(())
        }
        "published" => {
            println!("pushed {}@{}", text("reference"), text("digest"));
            Ok(())
        }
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
}

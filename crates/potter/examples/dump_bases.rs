//! `cargo run -p potter --example dump_bases -- <Dockerfile> [os/arch]`: resolves the bases the Dockerfile's
//! last stage needs, as `potter plan -f` does (default platform linux/amd64), and prints them as the
//! `bases.json` that `potter-dockerfile`'s offline lowering snapshots read. Only registry manifests and
//! configs are fetched, into a throwaway store.

#[allow(dead_code)]
#[path = "../src/dockerfile.rs"]
mod dockerfile;

use std::process::ExitCode;

use potter_dockerfile::{BaseConfig, LowerOptions};
use serde_json::{Value, json};

fn base_json(b: &BaseConfig) -> Value {
    json!({
        "digest": b.digest,
        "env": b.env,
        "workdir": b.workdir,
        "user": b.user,
        "entrypoint": b.entrypoint,
        "cmd": b.cmd,
        "exposed_ports": b.exposed_ports,
        "labels": b.labels,
        "stop_signal": b.stop_signal,
        "healthcheck": b.healthcheck,
        "volumes": b.volumes,
        "onbuild": b.onbuild,
    })
}

fn run(file: &str, platform: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let df = potter_dockerfile::parse(&text).map_err(|e| e.to_string())?;
    let platform = kiln_oci::Platform::parse(platform).map_err(|e| format!("{platform}: {e}"))?;
    let opts = LowerOptions {
        name: dockerfile::DEFAULT_TARGET.into(),
        root: ".".into(),
        build_args: Default::default(),
        stage: None,
        platform: platform.to_string(),
        dockerignore: None,
    };
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let store = kiln_store::Store::open(dir.path()).map_err(|e| e.to_string())?;
    let auth = kiln_registry::DockerConfig::anonymous();
    let configs = dockerfile::resolve_bases(&df, &opts, &store, &platform, auth, None).map_err(|e| e.message)?;
    let out: serde_json::Map<String, Value> = configs.iter().map(|(r, b)| (r.clone(), base_json(b))).collect();
    let mut text = serde_json::to_string_pretty(&Value::Object(out)).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (file, platform) = match args.as_slice() {
        [f] => (f.as_str(), "linux/amd64"),
        [f, p] => (f.as_str(), p.as_str()),
        _ => {
            eprintln!("usage: dump_bases <Dockerfile> [os/arch]");
            return ExitCode::from(2);
        }
    };
    match run(file, platform) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("dump_bases: {e}");
            ExitCode::FAILURE
        }
    }
}

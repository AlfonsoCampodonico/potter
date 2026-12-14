//! `cargo run -p potter --example oci_snapshot -- <oci-layout-dir> <os/arch> <out-prefix>`: writes
//! `<out-prefix>.fs` (the filesystem manifest) and `<out-prefix>.config.json` (the normalised config) of the
//! image for that platform. `scripts/dockerfile-snapshot.sh` runs it on `docker buildx` output; the format
//! is the one `tests/dockerfile.rs` compares potter's builds against.

#[path = "../tests/support/oci_fs.rs"]
mod oci_fs;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, platform, prefix] = args.as_slice() else {
        eprintln!("usage: oci_snapshot <oci-layout-dir> <os/arch> <out-prefix>");
        return ExitCode::from(2);
    };
    let (fs, config) = match oci_fs::layout_snapshot(&PathBuf::from(dir), platform) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("oci_snapshot: {dir}: {e}");
            return ExitCode::from(1);
        }
    };
    let write = |suffix: &str, text: &str| {
        let path = format!("{prefix}{suffix}");
        std::fs::write(&path, text).map_err(|e| format!("{path}: {e}"))
    };
    if let Err(e) = write(".fs", &fs).and_then(|()| write(".config.json", &oci_fs::config_text(&config))) {
        eprintln!("oci_snapshot: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

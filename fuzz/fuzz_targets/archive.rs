//! `ADD <local archive>`: any file is copied, unpacked or refused, and whatever is in it lands under the
//! destination.
#![no_main]

use std::path::Path;
use std::sync::LazyLock;

use libfuzzer_sys::fuzz_target;
use potter_exec::inputs::{InputsSpec, UnpackArchives, build_inputs};
use potter_exec::merge::Below;
use potter_plan::{IgnoreRules, InputsLayout, Unpack};

/// The context, reused: one file, `a`.
static CONTEXT: LazyLock<tempfile::TempDir> = LazyLock::new(|| {
    let shm = Path::new("/dev/shm");
    let parent = if shm.is_dir() { shm.to_path_buf() } else { std::env::temp_dir() };
    tempfile::tempdir_in(parent).unwrap()
});

fuzz_target!(|data: &[u8]| {
    let root = CONTEXT.path();
    std::fs::write(root.join("a"), data).unwrap();
    let below = Below::empty();
    let spec = InputsSpec {
        root,
        include: &["a".to_string()],
        exclude: &[],
        dest: "/dest",
        owner: (0, 0),
        epoch: 0,
        layout: InputsLayout::Docker,
        ignore: IgnoreRules::Docker,
        mode: None,
        unpack: Some(UnpackArchives {
            owner: Unpack::ArchiveOwner,
            spill_dir: root,
        }),
        below: &below,
        literal: false,
    };
    let Ok((layer, _)) = build_inputs(&spec, Vec::new()) else { return };
    for entry in tar::Archive::new(layer.as_slice()).entries().unwrap() {
        let entry = entry.unwrap();
        let path = entry.path_bytes();
        let path = String::from_utf8_lossy(&path);
        assert!(path.trim_end_matches('/') == "dest" || path.starts_with("dest/"), "{path}");
        assert!(!path.split('/').any(|c| c == ".." || c.starts_with(".wh.")), "{path}");
    }
});

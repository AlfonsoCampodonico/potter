//! Lowering: a Dockerfile, up to a NUL, and the `.dockerignore` after it become a plan or an error. Every
//! base image it names has the same config.
#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use potter_dockerfile::{BaseConfig, BaseConfigs, LowerOptions, bases, lower, parse};

fuzz_target!(|text: &str| {
    let (dockerfile, dockerignore) = match text.split_once('\0') {
        Some((d, i)) => (d, Some(i.to_string())),
        None => (text, None),
    };
    let Ok(df) = parse(dockerfile) else { return };
    let opts = LowerOptions {
        name: "app".into(),
        root: ".".into(),
        build_args: BTreeMap::from([("A".into(), "a b".into())]),
        stage: None,
        platform: "linux/amd64".into(),
        dockerignore,
    };
    let Ok(references) = bases(&df, &opts) else { return };
    let configs: BaseConfigs = references
        .into_iter()
        .map(|(_, reference)| {
            let config = BaseConfig {
                digest: format!("sha256:{}", "0".repeat(64)),
                env: vec![("PATH".into(), "/bin".into())],
                ..BaseConfig::default()
            };
            (reference, config)
        })
        .collect();
    let _ = lower(&df, &opts, &configs);
});

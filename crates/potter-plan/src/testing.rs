//! Shared fixtures for unit tests.

use std::collections::BTreeMap;

use crate::ir::*;

pub(crate) fn sample_plan() -> Plan {
    let run = Step::Run {
        name: "deps".into(),
        command: Command::shell("composer install --no-dev"),
        env: BTreeMap::from([("COMPOSER_CACHE_DIR".into(), "/cache/composer".into())]),
        workdir: "/app".into(),
        user: "root".into(),
        network: true,
        cache_mounts: vec![CacheMount {
            id: "composer".into(),
            target: "/cache/composer".into(),
            sharing: Sharing::Exclusive,
        }],
        secrets: vec![],
        binds: vec![],
        timeout_secs: None,
    };
    let inputs = Step::Inputs {
        name: "deps-inputs".into(),
        include: vec!["composer.json".into(), "composer.lock".into()],
        exclude: vec![],
        dest: "/app".into(),
        owner: "0:0".into(),
        layout: InputsLayout::Tree,
        ignore: IgnoreRules::Potter,
        mode: None,
        unpack: None,
    };
    let mut config = ImageConfig::new("/app", "root");
    config.port = Some(8080);
    Plan::new(vec![Target {
        name: "app".into(),
        root: ".".into(),
        platform: None,
        provider: "php".into(),
        stages: BTreeMap::new(),
        build: Chain {
            base: Base::Catalog {
                layers: vec![CatalogRef::new("os-min", None), CatalogRef::new("php", Some("8.4"))],
            },
            steps: vec![inputs, run],
        },
        image: Image {
            base: Base::Catalog {
                layers: vec![CatalogRef::new("os-min", None), CatalogRef::new("php-fpm", Some("8.4"))],
            },
            runtime_steps: vec![],
            export: vec![Export {
                path: "/app".into(),
                dest: "/app".into(),
                exclude: vec!["node_modules".into()],
            }],
            files: vec![GeneratedFile {
                path: "/etc/potter/nginx.conf".into(),
                content: "daemon off;\n".into(),
                mode: 0o644,
                name_in_dir: None,
            }],
            config,
            processes: BTreeMap::from([("web".into(), Process::new(&["nginx", "-c", "/etc/potter/nginx.conf"]))]),
            services: BTreeMap::from([(
                "web".into(),
                vec![Service {
                    name: "php-fpm".into(),
                    command: vec!["php-fpm".into(), "--nodaemonize".into()],
                    ready: Ready::Unix("/run/php-fpm.sock".into()),
                    stop_signal: "SIGQUIT".into(),
                }],
            )]),
            max_layers: None,
        },
    }])
}

pub(crate) fn stage_base(name: &str) -> Base {
    Base::Stage { name: name.into() }
}

/// A stage chain on an OCI base, or on another stage when `on` is set.
pub(crate) fn stage_chain(on: Option<&str>) -> Chain {
    Chain {
        base: match on {
            Some(name) => stage_base(name),
            None => Base::Oci {
                reference: "debian:bookworm".into(),
                digest: None,
            },
        },
        steps: vec![],
    }
}

pub(crate) fn copy_from_step(name: &str, from: CopySource) -> Step {
    Step::CopyFrom {
        name: name.into(),
        from,
        paths: vec!["/out/app".into()],
        dest: "/app/".into(),
        owner: "0:0".into(),
        mode: None,
    }
}

pub(crate) fn bind(from: BindSource, source: &str, target: &str) -> Bind {
    Bind {
        from,
        source: source.into(),
        target: target.into(),
        exclude: vec![],
    }
}

pub(crate) fn run_with_binds(name: &str, binds: Vec<Bind>) -> Step {
    Step::Run {
        name: name.into(),
        command: Command::shell("true"),
        env: BTreeMap::new(),
        workdir: "/".into(),
        user: "root".into(),
        network: false,
        cache_mounts: vec![],
        secrets: vec![],
        binds,
        timeout_secs: None,
    }
}

pub(crate) fn write_step(dirs: &[&str], files: Vec<GeneratedFile>, owner: &str) -> Step {
    Step::Write {
        name: "write".into(),
        dirs: dirs.iter().map(|d| d.to_string()).collect(),
        files,
        owner: owner.into(),
    }
}

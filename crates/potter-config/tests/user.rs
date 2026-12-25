//! The user an image runs as, and the files that belong to it.

use potter_config::{PlannedRepo, plan_repo};
use potter_plan::{Step, Target};

const GO: &[(&str, &str)] = &[
    ("go.mod", "module x\n\ngo 1.26\n"),
    ("main.go", "package main\n\nfunc main() {}\n"),
];
const NODE: &[(&str, &str)] = &[
    ("package.json", r#"{"name":"x","scripts":{"start":"node s.js"}}"#),
    ("package-lock.json", "{}"),
];

fn plan(files: &[(&str, &str)], toml: &str) -> Result<PlannedRepo, String> {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files.iter().chain(&[("potter.toml", toml)]) {
        std::fs::write(dir.path().join(path), text).unwrap();
    }
    plan_repo(dir.path(), None).map_err(|e| e.to_string())
}

fn target(files: &[(&str, &str)], toml: &str) -> Target {
    plan(files, toml).unwrap().plan.targets.remove(0)
}

/// The command of the step that sets the files' owners and modes, which is the build's last.
fn permissions(t: &Target) -> Option<String> {
    let at = t.build.steps.iter().position(|s| s.name() == "image-permissions")?;
    assert_eq!(at, t.build.steps.len() - 1);
    match &t.build.steps[at] {
        Step::Run {
            command, user, network, ..
        } => {
            assert_eq!((user.as_str(), network), ("root", &false));
            Some(command.to_string())
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn detected_apps_run_as_nonroot() {
    let t = target(GO, "");
    assert_eq!(t.image.config.user, "65532:65532");
    assert_eq!(permissions(&t), None, "a binary in /out needs nothing");
    let t = target(NODE, "[target.app.build]\ncommands = [\"true\"]\n");
    assert_eq!(t.image.config.user, "65532:65532");
    let script = permissions(&t).unwrap();
    assert!(script.starts_with("find /app "), "{script}");
}

#[test]
fn potter_toml_names_the_user() {
    let t = target(NODE, "[target.app.image]\nuser = \"root\"\nwritable = [\"data\"]\n");
    assert_eq!(t.image.config.user, "root");
    assert_eq!(permissions(&t), None, "root writes everywhere");
    let t = target(
        NODE,
        "[target.app.image]\nuser = \"1000:1000\"\nwritable = [\"data\"]\n",
    );
    assert_eq!(t.image.config.user, "1000:1000");
    let script = permissions(&t).unwrap();
    assert!(
        script.starts_with("mkdir -p /app/data && chown -R 1000:1000 /app/data && find /app "),
        "{script}"
    );
    let err = plan(NODE, "[target.app.image]\nuser = \"-x y\"\n").unwrap_err();
    assert!(err.contains("user"), "{err}");
}

#[test]
fn writable_paths_are_found_where_they_are_exported_from() {
    let toml = "[target.app]\nexport = [\"public\"]\n[target.app.image]\nwritable = [\"./data/\", \"/var/lib/it's\", \".\", \"public\"]\n";
    let t = target(GO, toml);
    let script = permissions(&t).unwrap();
    assert!(
        script.starts_with(r"mkdir -p /out/data '/var/lib/it'\''s' /out /app/public && "),
        "{script}"
    );
    let exports: Vec<(&str, &str)> = t
        .image
        .export
        .iter()
        .map(|e| (e.path.as_str(), e.dest.as_str()))
        .collect();
    assert_eq!(
        exports,
        [
            ("/out", "/out"),
            ("/app/public", "/out/public"),
            ("/var/lib/it's", "/var/lib/it's")
        ]
    );
    for bad in ["../x", "/", "/a/../b", ""] {
        let err = plan(GO, &format!("[target.app.image]\nwritable = [{bad:?}]\n")).unwrap_err();
        assert!(err.contains("image.writable"), "{bad:?}: {err}");
    }
}

#[test]
fn a_low_port_keeps_root_unless_a_user_is_named() {
    let p = plan(GO, "[target.app]\nport = 80\n").unwrap();
    assert_eq!(p.plan.targets[0].image.config.user, "root");
    assert!(
        p.decisions[0]
            .1
            .iter()
            .any(|d| d.field == "image.user" && d.origin.to_string().contains("port 80"))
    );
    let t = target(
        GO,
        "[target.app]\nport = 80\n[target.app.image]\nuser = \"65532:65532\"\n",
    );
    assert_eq!(t.image.config.user, "65532:65532");
}

#[test]
fn explicit_plans_stay_root_until_told_otherwise() {
    let toml = "[target.app]\nprovider = \"none\"\n[target.app.base]\ncatalog = [\"os-min\"]\n[target.app.process.web]\ncmd = [\"true\"]\n";
    let t = target(&[], toml);
    assert_eq!((t.image.config.user.as_str(), permissions(&t)), ("root", None));
    let t = target(&[], &format!("{toml}[target.app.image]\nuser = \"65532:65532\"\n"));
    assert_eq!(t.image.config.user, "65532:65532");
    assert!(permissions(&t).is_some());
}

const LARAVEL: &[(&str, &str)] = &[
    ("composer.json", r#"{"require":{"laravel/framework":"^12.0"}}"#),
    ("composer.lock", r#"{"packages":[]}"#),
    ("artisan", "<?php"),
];

#[test]
fn laravel_writes_its_storage_as_the_user_php_runs_as() {
    let t = target(LARAVEL, "");
    assert_eq!(t.image.config.user, "65532:65532");
    let script = permissions(&t).unwrap();
    assert!(
        script.starts_with(
            "mkdir -p /app/storage /app/bootstrap/cache && chown -R 65532:65532 /app/storage /app/bootstrap/cache"
        ),
        "{script}"
    );
    // As root, php-fpm's workers are www-data.
    let t = target(LARAVEL, "[target.app]\nport = 80\n");
    assert_eq!(t.image.config.user, "root");
    assert!(
        permissions(&t)
            .unwrap()
            .contains("chown -R www-data:www-data /app/storage")
    );
}

//! The detector's version tables and the catalog's recipes agree (P3 design §7.1): every line the detector can pick has a recipe under `catalog/` with that name and line, every
//! runtime recipe is a line the detector knows, and every catalog layer a detected plan names
//! exists. A drift here would plan builds the catalog cannot serve, or ship layers no detection
//! picks. PHP has lines the catalog leaves to the official images: there, the catalog's own list
//! (`potter_catalog::PHP_LAYERS`) and the recipes agree. No sandbox, no network.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use potter_catalog::{Kind, PHP_LAYERS, PHP_LINE, is_php_only, php_missing, without_bundled};
use potter_detect::catalog::RUNTIMES;
use potter_exec::catalog_build::recipe::{self, Recipe};
use potter_plan::{Base, CatalogRef};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn recipes() -> Vec<Recipe> {
    recipe::load(&repo().join("catalog")).expect("the catalog's recipes load")
}

fn has(recipes: &[Recipe], name: &str, line: Option<&str>) -> bool {
    recipes
        .iter()
        .any(|r| r.layer.name == name && line.is_none_or(|l| r.layer.line == l))
}

#[test]
fn every_table_line_has_a_recipe() {
    let recipes = recipes();
    let mut missing = Vec::new();
    for rt in RUNTIMES.iter().filter(|rt| !is_php_only(rt.name)) {
        for line in rt.lines {
            match recipes
                .iter()
                .find(|r| r.layer.name == rt.name && r.layer.line == line.version)
            {
                Some(r) if r.layer.kind == Kind::Runtime => {}
                Some(r) => missing.push(format!(
                    "{}@{} is a {:?} recipe, not a runtime",
                    rt.name, line.version, r.layer.kind
                )),
                None => missing.push(format!("{}@{}", rt.name, line.version)),
            }
        }
    }
    assert!(
        missing.is_empty(),
        "the detector picks lines no recipe under catalog/ builds: {}",
        missing.join(", ")
    );
}

#[test]
fn every_runtime_recipe_is_a_table_line() {
    let recipes = recipes();
    let mut extra = Vec::new();
    for r in &recipes {
        let l = &r.layer;
        if l.kind != Kind::Runtime {
            continue;
        }
        let known = RUNTIMES
            .iter()
            .any(|rt| rt.name == l.name && rt.lines.iter().any(|x| x.version == l.line));
        if !known {
            extra.push(format!("{}@{}", l.name, l.line));
        }
    }
    assert!(
        extra.is_empty(),
        "catalog/ builds runtime lines the detector's tables do not have: {}",
        extra.join(", ")
    );
}

#[test]
fn the_php_recipes_are_the_layers_potter_expects() {
    let recipes = recipes();
    let php: Vec<&Recipe> = recipes.iter().filter(|r| is_php_only(&r.layer.name)).collect();
    let names: BTreeSet<&str> = php.iter().map(|r| r.layer.name.as_str()).collect();
    assert_eq!(names, PHP_LAYERS.iter().copied().collect());
    let shared = |r: &Recipe| std::fs::read_to_string(r.dir.join("debian.sh")).ok();
    let one = php.iter().find_map(|r| shared(r)).expect("a recipe with debian.sh");
    for r in php {
        let l = &r.layer;
        if l.name.starts_with("php") {
            assert_eq!(l.line, PHP_LINE, "{}", l.name);
        }
        if let Some(text) = shared(r) {
            assert!(
                text == one,
                "catalog/{}/debian.sh differs from the other copies",
                l.name
            );
        }
    }
}

/// The project directories under `dir`.
fn projects(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    out.sort();
    out
}

#[test]
fn every_layer_a_detected_plan_names_has_a_recipe() {
    let recipes = recipes();
    let mut seen = BTreeSet::new();
    let mut missing = BTreeSet::new();
    let dirs = [
        repo().join("fixtures"),
        repo().join("crates/potter/tests/fixtures/catalog-e2e"),
    ];
    // No fixture uses pipenv: a small one made here.
    let pipenv = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(pipenv.path().join("app")).unwrap();
    std::fs::write(
        pipenv.path().join("app/main.py"),
        "from flask import Flask\n\napp = Flask(__name__)\n",
    )
    .unwrap();
    std::fs::write(
        pipenv.path().join("Pipfile"),
        "[packages]\nflask = \"==3.1.0\"\ngunicorn = \"==23.0.0\"\n",
    )
    .unwrap();
    std::fs::write(
        pipenv.path().join("Pipfile.lock"),
        r#"{"_meta": {"hash": {"sha256": "0"}, "pipfile-spec": 6, "requires": {}, "sources": []},
"default": {"flask": {"version": "==3.1.0"}, "gunicorn": {"version": "==23.0.0"}}, "develop": {}}"#,
    )
    .unwrap();
    let projects_all = dirs
        .iter()
        .flat_map(|d| projects(d))
        .chain([pipenv.path().to_path_buf()]);
    for project in projects_all {
        // Some fixtures exist to be refused (ambiguous, unsatisfiable); they name no layers.
        let Ok(planned) = potter_config::plan_repo(&project, None) else {
            continue;
        };
        // Explicit plans (provider `none`) name whatever their author chose.
        for t in planned.plan.targets.iter().filter(|t| t.provider != "none") {
            for base in [&t.build.base, &t.image.base] {
                let Base::Catalog { layers } = base else { continue };
                // A base naming PHP layers the catalog lacks goes through the stopgap whole.
                if !php_missing(layers).is_empty() {
                    continue;
                }
                for CatalogRef { name, version } in &without_bundled(layers) {
                    seen.insert(name.clone());
                    if !has(&recipes, name, version.as_deref()) {
                        let r = match version {
                            Some(v) => format!("{name}@{v}"),
                            None => name.clone(),
                        };
                        missing.insert(format!("{r} ({})", project.display()));
                    }
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "detected plans name catalog layers no recipe builds: {}",
        missing.into_iter().collect::<Vec<_>>().join(", ")
    );
    // The fixtures reach every kind of base the detectors make.
    for name in [
        "os-min",
        "build-tools",
        "static-server",
        "node",
        "bun",
        "deno",
        "python",
        "uv",
        "poetry",
        "pipenv",
        "go",
        "rust",
        "ruby",
        "php",
        "php-fpm",
        "php-ext-gd",
        "php-ext-intl",
        "php-ext-redis",
        "composer",
        "nginx",
    ] {
        assert!(seen.contains(name), "no fixture plans a base with {name}: {seen:?}");
    }
}

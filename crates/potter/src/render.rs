//! Human-readable output. Callers sanitise the whole string before printing.

use std::fmt::Write;

use potter_config::PlannedRepo;
use potter_detect::{Claim, ClaimKind, ProviderId};
use potter_plan::{Base, Step};

fn base(b: &Base) -> String {
    match b {
        Base::Catalog { layers } => layers.iter().map(|l| l.to_string()).collect::<Vec<_>>().join(", "),
        Base::Oci {
            reference,
            digest: Some(d),
        } => format!("{reference}@{d}"),
        Base::Oci {
            reference,
            digest: None,
        } => reference.clone(),
        Base::Stage { name } => format!("stage {name}"),
    }
}

fn summary(step: &Step) -> String {
    match step {
        Step::Inputs { include, .. } => include.join(" "),
        Step::Run { command, .. } => command.to_string(),
        Step::CopyFrom { paths, .. } => paths.join(" "),
        Step::Apt { packages, .. } => packages.join(" "),
        Step::Meta { .. } => String::new(),
        Step::Write { dirs, files, .. } => {
            let paths = dirs.iter().chain(files.iter().map(|f| &f.path));
            paths.map(String::as_str).collect::<Vec<_>>().join(" ")
        }
    }
}

pub fn plan(p: &PlannedRepo) -> String {
    let mut s = String::new();
    for t in &p.plan.targets {
        writeln!(s, "target {} ({}, root {})", t.name, t.provider, t.root).unwrap();
        // The stages the build chain uses (a Dockerfile's), each with its base and steps.
        for (name, chain) in &t.stages {
            writeln!(s, "  stage {name}:").unwrap();
            writeln!(s, "    base: {}", base(&chain.base)).unwrap();
            writeln!(s, "    steps:").unwrap();
            for st in &chain.steps {
                writeln!(s, "      {:<8} {:<18} {}", st.kind(), st.name(), summary(st)).unwrap();
            }
        }
        writeln!(s, "  build base: {}", base(&t.build.base)).unwrap();
        writeln!(s, "  steps:").unwrap();
        for st in &t.build.steps {
            writeln!(s, "    {:<8} {:<18} {}", st.kind(), st.name(), summary(st)).unwrap();
        }
        writeln!(s, "  image base: {}", base(&t.image.base)).unwrap();
        for st in &t.image.runtime_steps {
            writeln!(s, "  runtime: {} {}", st.name(), summary(st)).unwrap();
        }
        for e in &t.image.export {
            let exclude = if e.exclude.is_empty() {
                String::new()
            } else {
                format!(" (exclude {})", e.exclude.join(", "))
            };
            writeln!(s, "  export: {} -> {}{exclude}", e.path, e.dest).unwrap();
        }
        for f in &t.image.files {
            writeln!(s, "  file: {}", f.path).unwrap();
        }
        if let Some(port) = t.image.config.port {
            writeln!(s, "  port: {port}").unwrap();
        }
        writeln!(s, "  user: {}", t.image.config.user).unwrap();
        if let Some(n) = t.image.max_layers {
            writeln!(s, "  max layers: {n}").unwrap();
        }
        writeln!(s, "  processes:").unwrap();
        for (name, pr) in &t.image.processes {
            let services = t
                .image
                .services
                .get(name)
                .map(|v| {
                    format!(
                        "  (+ {})",
                        v.iter().map(|x| x.name.as_str()).collect::<Vec<_>>().join(", ")
                    )
                })
                .unwrap_or_default();
            writeln!(s, "    {:<10} {}{services}", name, pr.command.join(" ")).unwrap();
        }
    }
    s
}

pub fn explain(p: &PlannedRepo) -> String {
    let mut s = String::new();
    for (target, decisions) in &p.decisions {
        writeln!(s, "decisions for target {target}:").unwrap();
        for d in decisions {
            writeln!(s, "  {:<28} {:<24} {}", d.field, d.value, d.origin).unwrap();
        }
    }
    s
}

fn kind(k: ClaimKind) -> &'static str {
    match k {
        ClaimKind::Backend => "backend",
        ClaimKind::JsServer => "js-server",
        ClaimKind::JsAssets => "js-assets",
    }
}

pub fn detect(claims: &[Claim], chosen: Option<ProviderId>) -> String {
    let mut s = String::new();
    writeln!(s, "{:<10} {:<10} {:<8} evidence", "provider", "kind", "refines").unwrap();
    for c in claims {
        let refines = c.refines.map(|r| r.as_str()).unwrap_or("-");
        writeln!(
            s,
            "{:<10} {:<10} {:<8} {}",
            c.provider.as_str(),
            kind(c.kind),
            refines,
            c.evidence.join("; ")
        )
        .unwrap();
    }
    if let Some(id) = chosen {
        writeln!(s, "chosen: {id}").unwrap();
    }
    s
}

/// What fitting an image into its layer budget merged, if anything.
pub fn layer_merges(l: &potter_exec::assemble::LayerReport) -> Option<String> {
    let over = format!("{} over the budget of {}", l.stacked, l.max_layers);
    match (l.composite, l.app_composite) {
        (0, 0) => None,
        (c, 0) => Some(format!(
            "{over}: the bottom {c} (the base's {}) merged into one composite",
            l.base
        )),
        (0, a) => Some(format!("{over}: the lowest {a} above the run base merged into one")),
        (c, a) => Some(format!(
            "{over}: the bottom {c} (the base's {}) merged into one composite, and the lowest {a} above the run base into another",
            l.base
        )),
    }
}

/// The catalog entries as a table, each with an optional note after the digest.
pub fn catalog_table(rows: &[(&potter_catalog::Entry, Option<String>)]) -> String {
    let arch = |a| match a {
        potter_catalog::Arch::X86_64 => "x86_64",
        potter_catalog::Arch::Aarch64 => "aarch64",
    };
    let kind = |k| match k {
        potter_catalog::Kind::Base => "base",
        potter_catalog::Kind::Runtime => "runtime",
        potter_catalog::Kind::Extension => "extension",
        potter_catalog::Kind::Tool => "tool",
    };
    let mut cells = vec![["NAME", "LINE", "VERSION", "ARCH", "KIND", "EXECUTOR", "DIGEST", ""].map(String::from)];
    for (e, note) in rows {
        cells.push([
            e.name.clone(),
            e.line.clone(),
            e.version.clone(),
            arch(e.arch).into(),
            kind(e.kind).into(),
            e.executor.clone(),
            short_digest(&e.digest),
            note.clone().unwrap_or_default(),
        ]);
    }
    let widths: Vec<usize> = (0..7)
        .map(|i| cells.iter().map(|r| r[i].chars().count()).max().unwrap())
        .collect();
    let mut s = String::new();
    for r in &cells {
        let mut line = String::new();
        for (i, w) in widths.iter().enumerate() {
            write!(line, "{:<w$}  ", r[i]).unwrap();
        }
        line.push_str(&r[7]);
        writeln!(s, "{}", line.trim_end()).unwrap();
    }
    s
}

/// The first 12 hex digits of a `sha256:` digest.
pub fn short_digest(digest: &str) -> String {
    digest
        .strip_prefix("sha256:")
        .unwrap_or(digest)
        .chars()
        .take(12)
        .collect()
}

#[cfg(test)]
mod tests {
    use potter_exec::assemble::LayerReport;

    use super::layer_merges;

    #[test]
    fn layer_merges_names_each_side_of_the_run_base() {
        let r = |composite, app_composite| LayerReport {
            max_layers: 10,
            base: 5,
            run_base: 5,
            stacked: 15,
            composite,
            app_composite,
            kiln: 10,
        };
        assert_eq!(layer_merges(&r(0, 0)), None);
        assert_eq!(
            layer_merges(&r(5, 0)).unwrap(),
            "15 over the budget of 10: the bottom 5 (the base's 5) merged into one composite"
        );
        assert_eq!(
            layer_merges(&r(5, 2)).unwrap(),
            "15 over the budget of 10: the bottom 5 (the base's 5) merged into one composite, and the lowest 2 above the run base into another"
        );
        assert_eq!(
            layer_merges(&r(0, 2)).unwrap(),
            "15 over the budget of 10: the lowest 2 above the run base merged into one"
        );
    }
}

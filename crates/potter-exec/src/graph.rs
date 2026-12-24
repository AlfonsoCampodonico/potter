//! The target graph (spec §10): targets build after the targets they copy from, and a target's
//! stages before the chains that use them.

use std::collections::{BTreeMap, BTreeSet};

use potter_plan::{Base, BindSource, Chain, CopySource, Step, Target};

use crate::error::BuildError;

/// The targets `target` copies from, in its stages, its build chain or its runtime steps.
fn sources(target: &Target) -> Vec<&str> {
    let steps = target
        .stages
        .values()
        .chain(std::iter::once(&target.build))
        .flat_map(|c| &c.steps)
        .chain(&target.image.runtime_steps);
    let mut out = Vec::new();
    for step in steps {
        // An image is resolved like a base, and a stage builds with its target: no other target
        // builds them.
        if let Step::CopyFrom {
            from: CopySource::Target(t),
            ..
        } = step
            && !out.contains(&t.as_str())
        {
            out.push(t.as_str());
        }
    }
    out
}

/// The stages `chain` uses: its base, and the sources of its copies and binds, in step order.
pub(crate) fn stage_refs(chain: &Chain) -> Vec<&str> {
    let mut out = Vec::new();
    if let Base::Stage { name } = &chain.base {
        out.push(name.as_str());
    }
    for step in &chain.steps {
        match step {
            Step::CopyFrom {
                from: CopySource::Stage(n),
                ..
            } => out.push(n.as_str()),
            Step::Run { binds, .. } => out.extend(binds.iter().filter_map(|b| match &b.from {
                BindSource::Stage(n) => Some(n.as_str()),
                _ => None,
            })),
            _ => {}
        }
    }
    out
}

/// The stages of `target` its build chain and its image's run chain reach, each after the stages
/// it uses. Stages nothing reaches are left out, as BuildKit skips them.
pub fn stage_order(target: &Target) -> Result<Vec<String>, BuildError> {
    let run = Chain {
        base: target.image.base.clone(),
        steps: target.image.runtime_steps.clone(),
    };
    let mut done: Vec<String> = Vec::new();
    // Depth first: a stage is placed once every stage it uses is.
    fn visit<'t>(
        target: &'t Target,
        name: &'t str,
        path: &mut Vec<&'t str>,
        done: &mut Vec<String>,
    ) -> Result<(), BuildError> {
        if done.iter().any(|d| d == name) {
            return Ok(());
        }
        if path.contains(&name) {
            path.push(name);
            return Err(BuildError::Plan(format!(
                "the stages of target {} form a cycle: {}",
                target.name,
                path.join(" -> ")
            )));
        }
        let chain = target.stages.get(name).ok_or_else(|| {
            BuildError::Plan(format!(
                "target {} uses the stage {name}, which it does not have",
                target.name
            ))
        })?;
        path.push(name);
        for r in stage_refs(chain) {
            visit(target, r, path, done)?;
        }
        path.pop();
        done.push(name.to_string());
        Ok(())
    }
    for r in stage_refs(&target.build).into_iter().chain(stage_refs(&run)) {
        visit(target, r, &mut Vec::new(), &mut done)?;
    }
    Ok(done)
}

/// The indexes of `targets` to build, in an order where every target follows the targets it
/// copies from: `only` (all when empty) and what they need. Ties keep plan order.
pub fn order(targets: &[Target], only: &[String]) -> Result<Vec<usize>, BuildError> {
    let index: BTreeMap<&str, usize> = targets.iter().enumerate().map(|(i, t)| (t.name.as_str(), i)).collect();
    let mut deps: Vec<Vec<usize>> = Vec::with_capacity(targets.len());
    for t in targets {
        let mut d = Vec::new();
        for s in sources(t) {
            let i = *index
                .get(s)
                .ok_or_else(|| BuildError::Plan(format!("target {} copies from {s}, which is not a target", t.name)))?;
            d.push(i);
        }
        deps.push(d);
    }
    // The selection and everything it needs.
    let mut wanted = BTreeSet::new();
    let mut todo: Vec<usize> = if only.is_empty() {
        (0..targets.len()).collect()
    } else {
        only.iter()
            .map(|n| {
                index
                    .get(n.as_str())
                    .copied()
                    .ok_or_else(|| BuildError::Plan(format!("no target named {n:?}")))
            })
            .collect::<Result<_, _>>()?
    };
    while let Some(i) = todo.pop() {
        if wanted.insert(i) {
            todo.extend(&deps[i]);
        }
    }
    // Kahn's algorithm, smallest plan index first.
    let mut done: BTreeSet<usize> = BTreeSet::new();
    let mut out = Vec::new();
    while out.len() < wanted.len() {
        let next = wanted
            .iter()
            .copied()
            .find(|i| !done.contains(i) && deps[*i].iter().all(|d| done.contains(d)));
        let Some(i) = next else {
            let stuck: Vec<&str> = wanted
                .iter()
                .filter(|i| !done.contains(i))
                .map(|&i| targets[i].name.as_str())
                .collect();
            return Err(BuildError::Plan(format!(
                "copy_from steps form a cycle among {}",
                stuck.join(", ")
            )));
        };
        done.insert(i);
        out.push(i);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use potter_plan::*;

    use super::*;

    fn target(name: &str, copies: &[CopySource]) -> Target {
        let base = Base::Oci {
            reference: "x:1".into(),
            digest: None,
        };
        Target {
            name: name.into(),
            root: ".".into(),
            platform: None,
            provider: "none".into(),
            stages: Default::default(),
            build: Chain {
                base: base.clone(),
                steps: copies
                    .iter()
                    .enumerate()
                    .map(|(i, from)| Step::CopyFrom {
                        name: format!("copy-{i}"),
                        from: from.clone(),
                        paths: vec!["/app".into()],
                        dest: "/app".into(),
                        owner: "0:0".into(),
                        mode: None,
                    })
                    .collect(),
            },
            image: Image {
                base,
                runtime_steps: vec![],
                export: vec![],
                files: vec![],
                config: ImageConfig::new("/", "0:0"),
                processes: BTreeMap::new(),
                services: BTreeMap::new(),
                max_layers: None,
            },
        }
    }

    fn chain(base: Base, copies: &[CopySource]) -> Chain {
        Chain {
            base,
            steps: target("x", copies).build.steps,
        }
    }

    fn oci() -> Base {
        Base::Oci {
            reference: "x:1".into(),
            digest: None,
        }
    }

    #[test]
    fn stage_order_reachable_first() {
        let mut t = target("app", &[CopySource::Stage("b".into())]);
        t.stages.insert("a".into(), chain(oci(), &[]));
        t.stages
            .insert("b".into(), chain(Base::Stage { name: "a".into() }, &[]));
        t.stages.insert("c".into(), chain(oci(), &[]));
        assert_eq!(stage_order(&t).unwrap(), ["a", "b"]);
        // A base and copies: each stage once, after the stages it uses.
        t.build.base = Base::Stage { name: "c".into() };
        t.stages
            .insert("d".into(), chain(oci(), &[CopySource::Stage("a".into())]));
        t.stages.insert(
            "e".into(),
            chain(Base::Stage { name: "d".into() }, &[CopySource::Stage("b".into())]),
        );
        t.build.steps = chain(oci(), &[CopySource::Stage("e".into()), CopySource::Stage("a".into())]).steps;
        assert_eq!(stage_order(&t).unwrap(), ["c", "a", "d", "b", "e"]);
        // A stage's copy from another target orders the targets.
        let mut web = target("web", &[]);
        web.stages
            .insert("s".into(), chain(oci(), &[CopySource::Target("assets".into())]));
        let t = vec![web, target("assets", &[])];
        assert_eq!(names(&t, &order(&t, &[]).unwrap()), ["assets", "web"]);
    }

    fn names(targets: &[Target], order: &[usize]) -> Vec<String> {
        order.iter().map(|&i| targets[i].name.clone()).collect()
    }

    #[test]
    fn targets_follow_the_targets_they_copy_from() {
        let t = vec![
            target("api", &[CopySource::Target("web".into())]),
            target("web", &[CopySource::Target("assets".into())]),
            target("assets", &[]),
            target("docs", &[]),
        ];
        assert_eq!(names(&t, &order(&t, &[]).unwrap()), ["assets", "web", "api", "docs"]);
        // Selecting one target brings the targets it needs.
        assert_eq!(names(&t, &order(&t, &["web".to_string()]).unwrap()), ["assets", "web"]);
    }

    #[test]
    fn cycles_unknown_targets_and_stages_are_refused() {
        let cycle = vec![
            target("a", &[CopySource::Target("b".into())]),
            target("b", &[CopySource::Target("a".into())]),
        ];
        assert_eq!(order(&cycle, &[]).unwrap_err().exit_code(), 2);
        let unknown = vec![target("a", &[CopySource::Target("ghost".into())])];
        assert!(order(&unknown, &[]).unwrap_err().to_string().contains("ghost"));
        // A stage source is no other target's: it builds with its own target.
        let mut stage = target("a", &[CopySource::Stage("build".into())]);
        assert_eq!(
            names(
                std::slice::from_ref(&stage),
                &order(std::slice::from_ref(&stage), &[]).unwrap()
            ),
            ["a"]
        );
        // An unknown stage still fails (validation refuses it first).
        let err = stage_order(&stage).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("build"), "{err}");
        // So does a cycle among stages.
        stage
            .stages
            .insert("build".into(), chain(Base::Stage { name: "other".into() }, &[]));
        stage
            .stages
            .insert("other".into(), chain(Base::Stage { name: "build".into() }, &[]));
        let err = stage_order(&stage).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("cycle"), "{err}");
        assert_eq!(
            order(&[target("a", &[])], &["nope".to_string()])
                .unwrap_err()
                .exit_code(),
            2
        );
    }
}

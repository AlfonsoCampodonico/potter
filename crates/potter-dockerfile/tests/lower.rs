//! Lowering: Dockerfile + options + resolved base configs → a validated target.

use std::collections::BTreeMap;

use potter_dockerfile::{BaseConfig, BaseConfigs, LowerError, LowerOptions, Lowered, bases, lower, parse};
use potter_plan::{
    Base, Bind, BindSource, CacheMount, Command, CopySource, GeneratedFile, IgnoreRules, InputsLayout, Plan, SecretRef,
    Sharing, Step, Unpack, validate,
};

const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn digest(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

fn config(n: u8) -> BaseConfig {
    BaseConfig {
        digest: digest(n),
        env: vec![("PATH".into(), DEFAULT_PATH.into())],
        workdir: None,
        user: None,
        entrypoint: None,
        cmd: None,
        exposed_ports: vec![],
        labels: BTreeMap::new(),
        stop_signal: None,
        healthcheck: None,
        volumes: vec![],
        onbuild: vec![],
    }
}

fn base_configs() -> BaseConfigs {
    let mut m = BaseConfigs::new();
    let mut golang = config(1);
    golang.env = vec![
        ("PATH".into(), "/usr/local/go/bin:/usr/bin".into()),
        ("GOPATH".into(), "/go".into()),
    ];
    golang.workdir = Some("/go".into());
    m.insert("golang".into(), golang);
    m.insert("alpine".into(), config(2));
    m.insert("nginx:1".into(), config(3));
    m.insert("img:1".into(), config(4));
    m.insert("img:2".into(), config(5));
    let mut withcmd = config(6);
    withcmd.cmd = Some(vec!["sh".into()]);
    withcmd.labels.insert("from".into(), "base".into());
    m.insert("withcmd".into(), withcmd);
    let mut trig = config(7);
    trig.onbuild = vec!["RUN x".into()];
    m.insert("trig".into(), trig);
    let mut nopath = config(8);
    nopath.env = vec![];
    m.insert("nopath".into(), nopath);
    m
}

fn opts() -> LowerOptions {
    LowerOptions {
        name: "app".into(),
        root: ".".into(),
        build_args: BTreeMap::new(),
        stage: None,
        platform: "linux/amd64".into(),
        dockerignore: None,
    }
}

fn try_lower_with(text: &str, opts: &LowerOptions) -> Result<Lowered, LowerError> {
    lower(&parse(text).unwrap(), opts, &base_configs())
}

fn try_lower(text: &str) -> Result<Lowered, LowerError> {
    try_lower_with(text, &opts())
}

/// Lower and check the plan validates (`lowered_plans_validate` holds for every plan built here).
fn ok_with(text: &str, opts: &LowerOptions) -> Lowered {
    let l = try_lower_with(text, opts).unwrap_or_else(|e| panic!("{e}"));
    if let Err(e) = validate(&Plan::new(vec![l.target.clone()])) {
        panic!("plan does not validate: {e}\n{:#?}", l.target);
    }
    l
}

fn ok(text: &str) -> Lowered {
    ok_with(text, &opts())
}

fn err(text: &str) -> LowerError {
    match try_lower(text) {
        Ok(l) => panic!("expected an error, got {:#?}", l.target),
        Err(e) => e,
    }
}

fn runs(steps: &[Step]) -> Vec<&Step> {
    steps.iter().filter(|s| matches!(s, Step::Run { .. })).collect()
}

fn run_env(step: &Step) -> &BTreeMap<String, String> {
    match step {
        Step::Run { env, .. } => env,
        other => panic!("not a run step: {other:?}"),
    }
}

fn command(step: &Step) -> &Command {
    match step {
        Step::Run { command, .. } => command,
        other => panic!("not a run step: {other:?}"),
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn env_path_extends_base() {
    let l = ok("FROM golang\nENV PATH=/x:$PATH\nRUN true");
    let steps = &l.target.build.steps;
    assert!(matches!(&steps[0], Step::Meta { env, .. } if env["PATH"] == "/x:/usr/local/go/bin:/usr/bin"));
    let r = runs(steps);
    assert_eq!(run_env(r[0])["PATH"], "/x:/usr/local/go/bin:/usr/bin");
    assert_eq!(run_env(r[0])["GOPATH"], "/go");
    assert_eq!(l.target.image.config.env["PATH"], "/x:/usr/local/go/bin:/usr/bin");
    assert_eq!(l.target.image.config.workdir, "/go");
}

#[test]
fn relative_workdir_and_copy_dest_use_base_workdir() {
    let l = ok("FROM golang\nWORKDIR src\nCOPY a.go .");
    let steps = &l.target.build.steps;
    assert_eq!(steps.len(), 2, "{steps:#?}");
    match &steps[0] {
        Step::Write { dirs, files, owner, .. } => {
            assert_eq!(dirs, &s(&["/go/src"]));
            assert!(files.is_empty());
            assert_eq!(owner, "0:0");
        }
        other => panic!("{other:?}"),
    }
    match &steps[1] {
        Step::Inputs {
            include,
            dest,
            owner,
            layout,
            ignore,
            exclude,
            mode,
            ..
        } => {
            assert_eq!(include, &s(&["a.go"]));
            assert_eq!(dest, "/go/src/");
            assert_eq!(owner, "0:0");
            assert_eq!(*layout, InputsLayout::Docker);
            assert_eq!(*ignore, IgnoreRules::Docker);
            assert!(exclude.is_empty());
            assert_eq!(*mode, None);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(l.target.image.config.workdir, "/go/src");
}

#[test]
fn multi_stage_go() {
    let l = ok(
        "FROM golang AS build\nWORKDIR /src\nCOPY . .\nRUN go build -o /out/app .\n\
                FROM scratch\nCOPY --from=build /out/app /app\nENTRYPOINT [\"/app\"]",
    );
    let t = &l.target;
    assert_eq!(t.stages.keys().collect::<Vec<_>>(), vec!["build"]);
    assert_eq!(
        t.stages["build"].base,
        Base::Oci {
            reference: "golang".into(),
            digest: Some(digest(1))
        }
    );
    assert_eq!(
        t.build.base,
        Base::Oci {
            reference: "scratch".into(),
            digest: None
        }
    );
    assert_eq!(t.image.base, t.build.base);
    assert_eq!(t.build.steps.len(), 1);
    match &t.build.steps[0] {
        Step::CopyFrom {
            from,
            paths,
            dest,
            owner,
            mode,
            ..
        } => {
            assert_eq!(from, &CopySource::Stage("build".into()));
            assert_eq!(paths, &s(&["/out/app"]));
            assert_eq!(dest, "/app");
            assert_eq!(owner, "0:0");
            assert_eq!(*mode, None);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(t.image.config.entrypoint, Some(s(&["/app"])));
    assert_eq!(t.image.config.cmd, None);
    assert_eq!(t.name, "app");
    assert_eq!(t.root, ".");
    assert_eq!(t.provider, "dockerfile");
    assert!(t.image.processes.is_empty());
    // As BuildKit's empty image: PATH and `/`.
    assert_eq!(t.image.config.env["PATH"], DEFAULT_PATH);
    assert_eq!(t.image.config.workdir, "/");
    assert_eq!(t.image.config.user, "");
}

#[test]
fn stage_references_by_name_case_and_index() {
    let l = ok("FROM alpine AS Builder\nRUN true\nFROM alpine\nCOPY --from=builder /x /x\nCOPY --from=0 /y /y");
    let froms: Vec<_> = l
        .target
        .build
        .steps
        .iter()
        .map(|st| match st {
            Step::CopyFrom { from, .. } => from.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        froms,
        vec![CopySource::Stage("builder".into()), CopySource::Stage("builder".into())]
    );
    assert_eq!(l.target.stages.keys().collect::<Vec<_>>(), vec!["builder"]);

    // Building `a` reaches `b` through `--from`; building `b` (the default) never reads `a`, so it lowers,
    // as in BuildKit, which only dispatches reachable stages.
    let text = "FROM alpine AS a\nCOPY --from=b /x /x\nFROM alpine AS b";
    let mut o = opts();
    o.stage = Some("a".into());
    let e = try_lower_with(text, &o).unwrap_err();
    assert_eq!(e.line, Some(2));
    ok(text);
    assert!(e.message.contains("stage b is defined after this one"), "{e}");

    let e = err("FROM alpine AS a\nCOPY --from=a /x /x");
    assert_eq!(e.line, Some(2));
}

#[test]
fn unnamed_stages_are_keyed_by_index() {
    let l = ok("FROM alpine\nRUN a\nFROM alpine\nCOPY --from=0 /x /x");
    assert_eq!(l.target.stages.keys().collect::<Vec<_>>(), vec!["0"]);
    let l = ok("FROM alpine AS base\nRUN a\nFROM base\nRUN b");
    assert_eq!(l.target.build.base, Base::Stage { name: "base".into() });
}

#[test]
fn stage_names_are_checked() {
    let e = err("FROM alpine AS 1\nRUN a");
    assert_eq!(e.line, Some(1));
    let e = err("FROM alpine AS a\nRUN a\nFROM alpine AS A\nRUN b");
    assert_eq!(e.line, Some(3));
    assert!(e.message.contains("a"), "{e}");
}

#[test]
fn unreachable_stages_are_dropped() {
    let l = ok("FROM alpine AS a\nRUN a\nFROM alpine AS b\nRUN b\nFROM alpine\nCOPY --from=a /x /x");
    assert_eq!(l.target.stages.keys().collect::<Vec<_>>(), vec!["a"]);
}

#[test]
fn stage_option_selects() {
    let text = "FROM golang AS build\nRUN go build\nFROM alpine\nCOPY --from=build /x /x";
    let mut o = opts();
    o.stage = Some("build".into());
    let l = ok_with(text, &o);
    assert!(l.target.stages.is_empty());
    assert_eq!(
        command(runs(&l.target.build.steps)[0]),
        &Command::Shell("go build".into())
    );
    assert!(matches!(&l.target.build.base, Base::Oci { reference, .. } if reference == "golang"));

    o.stage = Some("nope".into());
    let e = try_lower_with(text, &o).unwrap_err();
    assert_eq!(e.line, None);
    assert!(e.message.contains("nope") && e.message.contains("build"), "{e}");
}

#[test]
fn args_scope() {
    let text = "ARG V=1\nFROM img:$V\nRUN one\nARG V\nRUN two";
    let l = ok(text);
    assert!(
        matches!(&l.target.build.base, Base::Oci { reference, digest: d } if reference == "img:1" && *d == Some(digest(4)))
    );
    let r = runs(&l.target.build.steps);
    assert!(!run_env(r[0]).contains_key("V"));
    assert_eq!(run_env(r[1])["V"], "1");
    assert!(!l.target.image.config.env.contains_key("V"));

    let mut o = opts();
    o.build_args.insert("V".into(), "2".into());
    let l = ok_with(text, &o);
    assert!(matches!(&l.target.build.base, Base::Oci { reference, .. } if reference == "img:2"));
    assert_eq!(run_env(runs(&l.target.build.steps)[1])["V"], "2");
    assert!(l.warnings.is_empty(), "{:?}", l.warnings);

    let l = ok("FROM alpine\nARG X=3\nRUN x");
    assert_eq!(run_env(runs(&l.target.build.steps)[0])["X"], "3");
    assert!(!l.target.image.config.env.contains_key("X"));

    let mut o = opts();
    o.build_args.insert("NOPE".into(), "1".into());
    let l = ok_with("FROM alpine\nRUN x", &o);
    assert!(l.warnings.iter().any(|w| w.contains("NOPE")), "{:?}", l.warnings);
}

#[test]
fn predefined_args_need_a_declaration_in_the_stage() {
    let l = ok("FROM alpine\nRUN a\nARG TARGETARCH\nRUN b");
    let r = runs(&l.target.build.steps);
    assert!(!run_env(r[0]).contains_key("TARGETARCH"));
    assert_eq!(run_env(r[1])["TARGETARCH"], "amd64");
}

#[test]
fn from_with_unset_arg_is_a_plan_error() {
    let e = err("ARG IMG\nFROM $IMG");
    assert_eq!(e.line, Some(2));
    assert!(e.message.contains("empty"), "{e}");
}

#[test]
fn run_mounts() {
    let l = ok("FROM golang\n\
                RUN --mount=type=cache,target=/root/.cache/go-build go build\n\
                RUN --mount=type=secret,id=npm,target=/root/.npmrc npm ci\n\
                RUN --mount=type=bind,source=go.mod,target=go.mod go mod download\n\
                RUN --network=none true\n\
                RUN --mount=type=cache,target=/c,sharing=shared true");
    let r = runs(&l.target.build.steps);
    match r[0] {
        Step::Run {
            cache_mounts, network, ..
        } => {
            assert_eq!(
                cache_mounts,
                &vec![CacheMount {
                    id: "root-.cache-go-build".into(),
                    target: "/root/.cache/go-build".into(),
                    sharing: Sharing::Exclusive,
                }]
            );
            assert!(*network);
        }
        other => panic!("{other:?}"),
    }
    match r[1] {
        Step::Run { secrets, .. } => assert_eq!(
            secrets,
            &vec![SecretRef {
                id: "npm".into(),
                target: "/root/.npmrc".into()
            }]
        ),
        other => panic!("{other:?}"),
    }
    assert!(l.optional_secrets.contains("npm"));
    match r[2] {
        Step::Run { binds, .. } => assert_eq!(
            binds,
            &vec![Bind {
                from: BindSource::Context,
                source: "go.mod".into(),
                target: "/go/go.mod".into(),
                exclude: vec![],
            }]
        ),
        other => panic!("{other:?}"),
    }
    assert!(matches!(r[3], Step::Run { network: false, .. }));
    assert!(l.warnings.iter().any(|w| w.contains("shared")), "{:?}", l.warnings);
}

#[test]
fn secret_defaults_and_required() {
    let l = ok("FROM alpine\nRUN --mount=type=secret,id=tok cat /run/secrets/tok\n\
                RUN --mount=type=secret,target=/etc/key,required x\n\
                RUN --mount=type=secret,id=b,required=true y");
    let r = runs(&l.target.build.steps);
    let secret = |i: usize| match r[i] {
        Step::Run { secrets, .. } => secrets[0].clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        secret(0),
        SecretRef {
            id: "tok".into(),
            target: "/run/secrets/tok".into()
        }
    );
    assert_eq!(
        secret(1),
        SecretRef {
            id: "key".into(),
            target: "/etc/key".into()
        }
    );
    assert_eq!(l.optional_secrets.iter().collect::<Vec<_>>(), vec!["tok"]);
}

#[test]
fn dockerignore_lines_no_context_path_matches_still_validate() {
    let mut o = opts();
    o.dockerignore = Some("/\n../x\n!../y\nnode_modules\n".into());
    let l = ok_with("FROM alpine\nCOPY . /src\n", &o);
    match &l.target.build.steps[0] {
        Step::Inputs { exclude, .. } => assert_eq!(exclude, &s(&["node_modules"])),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_empty_copy_from_copies_from_the_context() {
    let l = ok("FROM alpine\nCOPY --from= a /a\n");
    assert!(
        matches!(&l.target.build.steps[0], Step::Inputs { include, dest, .. } if *include == s(&["a"]) && dest == "/a"),
        "{:?}",
        l.target.build.steps
    );
}

#[test]
fn secret_ids_take_upper_case_and_dots() {
    let l = ok("FROM alpine\nRUN --mount=type=secret,id=GITHUB_TOKEN a\nRUN --mount=type=secret,id=npm.rc b");
    let r = runs(&l.target.build.steps);
    let secret = |i: usize| match r[i] {
        Step::Run { secrets, .. } => secrets[0].clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        secret(0),
        SecretRef {
            id: "GITHUB_TOKEN".into(),
            target: "/run/secrets/GITHUB_TOKEN".into()
        }
    );
    assert_eq!(
        secret(1),
        SecretRef {
            id: "npm.rc".into(),
            target: "/run/secrets/npm.rc".into()
        }
    );
    let e = err("FROM alpine\nRUN --mount=type=secret,id=a/b x").to_string();
    assert!(e.contains("[A-Za-z0-9._-]"), "{e}");
}

#[test]
fn bind_from_stage_and_image() {
    let l = ok("FROM alpine AS deps\nRUN x\nFROM alpine\n\
                RUN --mount=from=deps,source=/out,target=/deps --mount=type=bind,from=nginx:1,target=/n true");
    match runs(&l.target.build.steps)[0] {
        Step::Run { binds, .. } => assert_eq!(
            binds,
            &vec![
                Bind {
                    from: BindSource::Stage("deps".into()),
                    source: "/out".into(),
                    target: "/deps".into(),
                    exclude: vec![],
                },
                Bind {
                    from: BindSource::Image {
                        reference: "nginx:1".into(),
                        digest: Some(digest(3))
                    },
                    source: "/".into(),
                    target: "/n".into(),
                    exclude: vec![],
                },
            ]
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(l.target.stages.keys().collect::<Vec<_>>(), vec!["deps"]);
}

#[test]
fn refusals_name_the_line() {
    let cases = [
        ("FROM alpine\nADD https://x/y /y", 2),
        ("FROM alpine\nADD git@github.com:a/b /b", 2),
        ("FROM alpine\nRUN --mount=type=ssh true", 2),
        ("FROM alpine\nRUN --mount=type=tmpfs,target=/t true", 2),
        ("FROM alpine\nRUN --security=insecure true", 2),
        ("FROM alpine\nONBUILD RUN x", 2),
        ("FROM --platform=linux/s390x alpine", 1),
        ("# syntax=example/frontend\nFROM alpine", 1),
        ("# escape=`\n# syntax=docker/dockerfile:1-labs\nFROM alpine", 2),
        ("FROM alpine\nRUN --mount=type=bind,target=/x,rw true", 2),
        ("FROM alpine\nCOPY --parents a /b", 2),
        ("FROM alpine\nADD --checksum=sha256:00 a /b", 2),
        ("FROM alpine\nADD --keep-git-dir a /b", 2),
        ("FROM alpine\nCOPY https://x/y /y", 2),
        ("FROM alpine\nSHELL bash -c", 2),
    ];
    for (text, line) in cases {
        let e = err(text);
        assert!(
            e.to_string().starts_with(&format!("Dockerfile:{line}:")),
            "{text:?} -> {e}"
        );
        assert_eq!(e.exit_code(), 2);
    }
}

#[test]
fn add_unpacks_archives_and_copy_does_not() {
    let unpack = |line: &str| match &ok(&format!("FROM alpine\nARG O=1\n{line}")).target.build.steps[0] {
        Step::Inputs { unpack, .. } => *unpack,
        other => panic!("{other:?}"),
    };
    assert_eq!(unpack("ADD a.tar.gz /"), Some(Unpack::ArchiveOwner));
    assert_eq!(unpack("ADD a b /x/"), Some(Unpack::ArchiveOwner));
    assert_eq!(unpack("ADD --chown=$O:0 a /"), Some(Unpack::StepOwner));
    assert_eq!(unpack("ADD --chown=0:0 a /"), Some(Unpack::StepOwner));
    assert_eq!(unpack("ADD --chown=$NONE a /"), Some(Unpack::ArchiveOwner));
    assert_eq!(unpack("ADD --unpack a /"), Some(Unpack::ArchiveOwner));
    assert_eq!(unpack("ADD --unpack=true a /"), Some(Unpack::ArchiveOwner));
    assert_eq!(unpack("ADD --unpack=false a.tar /"), None);
    assert_eq!(unpack("COPY a.tar /"), None);
    assert!(err("FROM alpine\nCOPY --unpack a /").message.contains("unknown flag"));
    assert!(ok("FROM alpine\nADD a.tar /").warnings.is_empty());
}

#[test]
fn accepted_syntax_directives() {
    for d in [
        "docker/dockerfile:1",
        "docker/dockerfile:1.7",
        "docker/dockerfile:1.7.1",
        "docker/dockerfile",
        "docker.io/docker/dockerfile:1",
    ] {
        ok(&format!("# syntax={d}\nFROM alpine"));
    }
    ok("FROM --platform=$BUILDPLATFORM alpine\nRUN x");
    ok("FROM --platform=linux/amd64 alpine\nRUN x");
}

#[test]
fn onbuild_base_is_refused() {
    let e = err("ARG A=1\nFROM trig");
    assert_eq!(e.line, Some(2));
    assert!(e.message.contains("ONBUILD") || e.message.contains("OnBuild"), "{e}");
}

#[test]
fn shell_instruction() {
    let l = ok("FROM alpine\nSHELL [\"bash\",\"-eo\",\"pipefail\",\"-c\"]\nRUN a | b\nCMD run me");
    assert_eq!(
        command(runs(&l.target.build.steps)[0]),
        &Command::Argv(s(&["bash", "-eo", "pipefail", "-c", "a | b"]))
    );
    assert_eq!(
        l.target.image.config.cmd,
        Some(s(&["bash", "-eo", "pipefail", "-c", "run me"]))
    );
    let l = ok("FROM alpine\nRUN [\"echo\", \"hi\"]");
    assert_eq!(
        command(runs(&l.target.build.steps)[0]),
        &Command::Argv(s(&["echo", "hi"]))
    );
}

#[test]
fn entrypoint_resets_cmd() {
    let l = ok("FROM withcmd\nRUN x");
    assert_eq!(l.target.image.config.cmd, Some(s(&["sh"])));
    let l = ok("FROM withcmd\nENTRYPOINT [\"x\"]");
    assert_eq!(l.target.image.config.cmd, None);
    assert_eq!(l.target.image.config.entrypoint, Some(s(&["x"])));
    let l = ok("FROM withcmd\nENTRYPOINT [\"x\"]\nCMD [\"y\"]");
    assert_eq!(l.target.image.config.cmd, Some(s(&["y"])));
    let l = ok("FROM withcmd\nCMD [\"y\"]\nENTRYPOINT x -v");
    assert_eq!(l.target.image.config.cmd, Some(s(&["y"])));
    assert_eq!(l.target.image.config.entrypoint, Some(s(&["/bin/sh", "-c", "x -v"])));
}

#[test]
fn config_fields() {
    let l = ok("FROM withcmd\nEXPOSE 80 53/udp\nSTOPSIGNAL SIGQUIT\n\
                HEALTHCHECK --interval=30s --retries=3 CMD curl -f x\nVOLUME /data\nLABEL a=b\nUSER node");
    let c = &l.target.image.config;
    assert_eq!(c.exposed_ports, s(&["53/udp", "80/tcp"]));
    assert_eq!(c.stop_signal.as_deref(), Some("SIGQUIT"));
    let h = c.healthcheck.as_ref().unwrap();
    assert_eq!(h.test, s(&["CMD-SHELL", "curl -f x"]));
    assert_eq!(h.interval_ns, Some(30_000_000_000));
    assert_eq!(h.timeout_ns, None);
    assert_eq!(h.retries, Some(3));
    assert_eq!(c.volumes, s(&["/data"]));
    assert_eq!(c.labels["a"], "b");
    assert_eq!(c.labels["from"], "base");
    assert_eq!(c.user, "node");
    assert!(l.target.build.steps.is_empty(), "{:#?}", l.target.build.steps);

    let l = ok(
        "FROM alpine\nHEALTHCHECK --timeout=1m30s --start-period=500ms CMD [\"probe\", \"-q\"]\nVOLUME [\"/a\", \"/b\"]",
    );
    let h = l.target.image.config.healthcheck.as_ref().unwrap();
    assert_eq!(h.test, s(&["CMD", "probe", "-q"]));
    assert_eq!(h.timeout_ns, Some(90_000_000_000));
    assert_eq!(h.start_period_ns, Some(500_000_000));
    assert_eq!(l.target.image.config.volumes, s(&["/a", "/b"]));
    let l = ok("FROM alpine\nHEALTHCHECK NONE");
    assert_eq!(l.target.image.config.healthcheck.as_ref().unwrap().test, s(&["NONE"]));

    let l = ok("FROM alpine\nUSER 1000\nRUN id");
    assert!(
        matches!(runs(&l.target.build.steps)[0], Step::Run { user, workdir, .. } if user == "1000" && workdir == "/")
    );
}

#[test]
fn env_forms() {
    let l = ok("FROM alpine\nENV A=1 B=\"two words\"\nENV OLD value with  spaces\nENV C=$A D=${B}");
    let env = &l.target.image.config.env;
    assert_eq!(env["A"], "1");
    assert_eq!(env["B"], "two words");
    assert_eq!(env["OLD"], "value with  spaces");
    assert_eq!(env["C"], "1");
    assert_eq!(env["D"], "two words");
    // All pairs of one ENV expand against the state before it, as in BuildKit.
    let l = ok("FROM alpine\nENV A=1\nENV A=2 B=$A");
    assert_eq!(l.target.image.config.env["B"], "1");
}

#[test]
fn dockerignore_patterns_go_into_every_copy() {
    let mut o = opts();
    o.dockerignore = Some("# comment\nnode_modules\n\n!keep\n/*.md\nDockerfile\n".into());
    let l = ok_with("FROM alpine\nCOPY --exclude=tests . .", &o);
    match &l.target.build.steps[0] {
        Step::Inputs {
            include,
            exclude,
            layout,
            ignore,
            dest,
            ..
        } => {
            assert_eq!(include, &s(&["."]));
            assert_eq!(exclude, &s(&["node_modules", "!keep", "*.md", "Dockerfile", "tests"]));
            assert_eq!(*layout, InputsLayout::Docker);
            assert_eq!(*ignore, IgnoreRules::Docker);
            assert_eq!(dest, "/");
        }
        other => panic!("{other:?}"),
    }
    let l = ok_with("FROM alpine\nRUN --mount=target=/src make", &o);
    match runs(&l.target.build.steps)[0] {
        Step::Run { binds, .. } => {
            assert_eq!(binds[0].source, ".");
            assert_eq!(binds[0].exclude, s(&["node_modules", "!keep", "*.md", "Dockerfile"]));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn copy_flags() {
    let l = ok("FROM alpine\nARG U=1000\nCOPY --chown=$U:$U --chmod=0755 --link a b /opt/\nADD c /d");
    match &l.target.build.steps[0] {
        Step::Inputs {
            include,
            dest,
            owner,
            mode,
            ..
        } => {
            assert_eq!(include, &s(&["a", "b"]));
            assert_eq!(dest, "/opt/");
            assert_eq!(owner, "1000:1000");
            assert_eq!(*mode, Some(0o755));
        }
        other => panic!("{other:?}"),
    }
    assert!(
        matches!(&l.target.build.steps[1], Step::Inputs { include, dest, .. } if *include == s(&["c"]) && dest == "/d")
    );
}

#[test]
fn heredoc_run_and_copy() {
    let l = ok("FROM alpine\nRUN <<EOF\nset -e\necho $HOME\nEOF\nCOPY <<conf /etc/app.conf\nx=1\nconf");
    let steps = &l.target.build.steps;
    assert_eq!(command(&steps[0]), &Command::Shell("set -e\necho $HOME\n".into()));
    match &steps[1] {
        Step::Write { files, dirs, owner, .. } => {
            assert!(dirs.is_empty());
            assert_eq!(owner, "0:0");
            assert_eq!(
                files,
                &vec![GeneratedFile {
                    path: "/etc/app.conf".into(),
                    content: "x=1\n".into(),
                    mode: 0o644,
                    name_in_dir: Some("conf".into()),
                }]
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn heredoc_copy_expansion_and_directories() {
    let l = ok("FROM alpine\nENV N=7\nCOPY <<a <<'b' /etc/\nn=$N \"q\"\na\nn=$N\nb");
    match &l.target.build.steps[1] {
        Step::Write { files, .. } => assert_eq!(
            files,
            &vec![
                GeneratedFile {
                    path: "/etc/a".into(),
                    content: "n=7 \"q\"\n".into(),
                    mode: 0o644,
                    name_in_dir: None,
                },
                GeneratedFile {
                    path: "/etc/b".into(),
                    content: "n=$N\n".into(),
                    mode: 0o644,
                    name_in_dir: None,
                },
            ]
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn heredoc_run_with_interpreter_and_shebang() {
    let l = ok("FROM alpine\nRUN <<EOF python3\nprint(1)\nEOF");
    assert_eq!(
        command(&l.target.build.steps[0]),
        &Command::Shell("<<EOF python3\nprint(1)\nEOF".into())
    );
    let l = ok("FROM alpine\nRUN <<EOF\n#!/usr/bin/env python3\nprint(1)\nEOF");
    assert_eq!(
        command(&l.target.build.steps[0]),
        &Command::Shell(
            "'/usr/bin/env' 'python3' <<'POTTER_HEREDOC'\n#!/usr/bin/env python3\nprint(1)\nPOTTER_HEREDOC\n".into()
        )
    );
    let l = ok("FROM alpine\nRUN <<EOF\n#!/bin/sh\necho POTTER_HEREDOC\nEOF");
    match command(&l.target.build.steps[0]) {
        Command::Shell(s) => assert!(s.starts_with("'/bin/sh' <<'POTTER_HEREDOC_1'\n"), "{s}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn base_without_path_gets_the_default() {
    let l = ok("FROM nopath\nRUN x");
    assert_eq!(run_env(runs(&l.target.build.steps)[0])["PATH"], DEFAULT_PATH);
    assert_eq!(l.target.image.config.env["PATH"], DEFAULT_PATH);
}

#[test]
fn stage_inherits_parent_state() {
    let l = ok("FROM golang AS a\nENV X=1\nWORKDIR /w\nUSER 7\nARG Y=2\nFROM a\nRUN go");
    match runs(&l.target.build.steps)[0] {
        Step::Run { env, workdir, user, .. } => {
            assert_eq!(env["X"], "1");
            assert_eq!(env["Y"], "2");
            assert_eq!(workdir, "/w");
            assert_eq!(user, "7");
        }
        other => panic!("{other:?}"),
    }
    assert!(!l.target.image.config.env.contains_key("Y"));
    assert_eq!(l.target.image.config.workdir, "/w");
}

#[test]
fn bases_lists_images_once() {
    let df = parse(
        "FROM golang AS a\nRUN x\nFROM golang AS b\nCOPY --from=a /x /x\nCOPY --from=nginx:1 /y /y\n\
         FROM alpine AS unused\nRUN y",
    )
    .unwrap();
    let mut o = opts();
    o.stage = Some("b".into());
    assert_eq!(
        bases(&df, &o).unwrap(),
        vec![(1, "golang".to_string()), (5, "nginx:1".to_string())]
    );
    let df = parse("FROM scratch\nCOPY --from=alpine /x /x\nRUN --mount=from=img:1,target=/m true").unwrap();
    assert_eq!(
        bases(&df, &opts()).unwrap(),
        vec![(2, "alpine".to_string()), (3, "img:1".to_string())]
    );
}

#[test]
fn missing_base_config_is_an_error() {
    let e = err("FROM unknown:1\nRUN x");
    assert_eq!(e.line, Some(1));
}

#[test]
fn lowered_plans_validate() {
    // `ok` validates every plan; this one exercises everything at once.
    let mut o = opts();
    o.dockerignore = Some("target\n".into());
    o.build_args.insert("HTTP_PROXY".into(), "http://proxy:3128".into());
    let l = ok_with(
        "# syntax=docker/dockerfile:1\nARG GO=golang\nFROM $GO AS build\nWORKDIR /src\n\
         COPY go.mod go.sum ./\nRUN --mount=type=cache,target=/go/pkg/mod go mod download\nCOPY . .\n\
         RUN --mount=type=cache,target=/root/.cache/go-build CGO_ENABLED=0 go build -o /out/app ./cmd/app\n\
         FROM alpine\nRUN apk add --no-cache ca-certificates\nCOPY --from=build --chown=65532:65532 /out/app /usr/local/bin/app\n\
         COPY <<EOF /etc/app.toml\nport = 8080\nEOF\nUSER 65532\nEXPOSE 8080\nENTRYPOINT [\"app\"]\nCMD [\"serve\"]",
        &o,
    );
    assert_eq!(
        run_env(runs(&l.target.build.steps)[0])["HTTP_PROXY"],
        "http://proxy:3128"
    );
    assert!(l.warnings.is_empty(), "{:?}", l.warnings);
}

/// A fixture's `bases.json` (written by `cargo run -p potter --example dump_bases`) as lowering's input.
fn fixture_bases(json: &serde_json::Value) -> BaseConfigs {
    let strings = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .map(|a| a.iter().map(|s| s.as_str().unwrap().to_string()).collect())
            .unwrap_or_default()
    };
    let opt = |v: &serde_json::Value| v.as_str().map(str::to_string);
    let list = |v: &serde_json::Value| (!v.is_null()).then(|| strings(v));
    json.as_object()
        .unwrap()
        .iter()
        .map(|(reference, b)| {
            let config = BaseConfig {
                digest: b["digest"].as_str().unwrap().to_string(),
                env: b["env"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|kv| (kv[0].as_str().unwrap().to_string(), kv[1].as_str().unwrap().to_string()))
                    .collect(),
                workdir: opt(&b["workdir"]),
                user: opt(&b["user"]),
                entrypoint: list(&b["entrypoint"]),
                cmd: list(&b["cmd"]),
                exposed_ports: strings(&b["exposed_ports"]),
                labels: serde_json::from_value(b["labels"].clone()).unwrap(),
                stop_signal: opt(&b["stop_signal"]),
                healthcheck: serde_json::from_value(b["healthcheck"].clone()).unwrap(),
                volumes: strings(&b["volumes"]),
                onbuild: strings(&b["onbuild"]),
            };
            (reference.clone(), config)
        })
        .collect()
}

/// Every `fixtures/dockerfile/*` fixture lowers offline from its `bases.json` (linux/amd64) to the target
/// in its snapshot; `tests/dockerfile.rs` in the potter crate builds the same fixtures against buildx.
#[test]
fn dockerfile_fixtures_lower_to_their_snapshots() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/dockerfile");
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "add-archive",
            "go-multistage",
            "heredocs",
            "laravel-cache",
            "node-bind",
            "scratch-static",
            "secrets"
        ]
    );
    for name in names {
        let dir = root.join(&name);
        let text = std::fs::read_to_string(dir.join("Dockerfile")).unwrap();
        let bases: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("bases.json")).unwrap()).unwrap();
        let mut o = opts();
        o.dockerignore = std::fs::read_to_string(dir.join(".dockerignore")).ok();
        let l = lower(&parse(&text).unwrap(), &o, &fixture_bases(&bases)).unwrap_or_else(|e| panic!("{name}: {e}"));
        if let Err(e) = validate(&Plan::new(vec![l.target.clone()])) {
            panic!("{name}: the plan does not validate: {e}");
        }
        insta::assert_json_snapshot!(format!("fixture-{name}"), l.target);
    }
}

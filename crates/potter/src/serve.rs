//! `potter serve`: the build daemon (docs/daemon.md).
//!
//! `POST /v1/builds` takes a [`BuildRequest`] as JSON in the `potter-build` header and the build
//! context as a tar body, waits for a free slot, and answers with the build's `--progress json`
//! events, one per line. A build is a child `potter build`, so it has the CLI's isolation and one
//! that crashes takes nothing with it. Every tenant has its own state directory, and so its own
//! cache, bases, images and cache key, and its own registry credentials.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io::Seek;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::http::request::Parts;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};

/// The header that holds the [`BuildRequest`].
pub const REQUEST_HEADER: &str = "potter-build";

/// How long the rest of a refused context may take to arrive.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(20);

/// What a client may ask for. Everything else (the executor, the caches, the limits) is the
/// server's to choose.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRequest {
    /// The registry reference to push to.
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The Dockerfile, relative to the context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// `KEY=VALUE` each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_args: Vec<String>,
    #[serde(default)]
    pub no_cache: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_layers: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    /// Compress the layers with gzip, not zstd.
    #[serde(default)]
    pub gzip: bool,
}

impl BuildRequest {
    /// The `potter build` flags for this request. Each value is joined to its flag, so none can
    /// be read as another flag.
    fn args(&self, context: &Path) -> Result<Vec<String>, String> {
        if self.output.is_empty() {
            return Err("output: name the registry reference to push to".into());
        }
        let mut args = vec![format!("--output=registry={}", self.output)];
        if let Some(t) = &self.target {
            args.push(format!("--target={t}"));
        }
        if let Some(f) = &self.file {
            let inside = !f.is_empty() && Path::new(f).components().all(|c| matches!(c, Component::Normal(_)));
            if !inside {
                return Err(format!("file: {f:?} is not a path inside the context"));
            }
            args.push(format!("--file={}", context.join(f).display()));
        }
        if let Some(s) = &self.stage {
            args.push(format!("--stage={s}"));
        }
        for a in &self.build_args {
            // Without a value potter would read it from the server's environment.
            if !a.split_once('=').is_some_and(|(k, _)| !k.is_empty()) {
                return Err("build_args: expected KEY=VALUE".into());
            }
            args.push(format!("--build-arg={a}"));
        }
        if self.no_cache {
            args.push("--no-cache".into());
        }
        if let Some(n) = self.max_layers {
            args.push(format!("--max-layers={n}"));
        }
        if let Some(r) = &self.source_revision {
            args.push(format!("--source-revision={r}"));
        }
        if self.gzip {
            args.push("--compression=gzip".into());
        }
        Ok(args)
    }
}

/// The `--tenants` file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TenantsFile {
    tenant: BTreeMap<String, TenantEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TenantEntry {
    /// The SHA-256 of the tenant's bearer token, in hex.
    token_sha256: String,
    /// A directory with the `config.json` this tenant's builds pull and push with.
    docker_config: Option<PathBuf>,
    /// How many of the tenant's builds run at once.
    #[serde(default = "one")]
    max_builds: usize,
}

fn one() -> usize {
    1
}

struct Tenant {
    name: String,
    token: [u8; 32],
    docker_config: Option<PathBuf>,
    slots: Semaphore,
}

fn parse_tenants(text: &str) -> Result<Vec<Tenant>, String> {
    let file: TenantsFile = toml::from_str(text).map_err(|e| e.message().to_string())?;
    if file.tenant.is_empty() {
        return Err("it names no tenant".into());
    }
    let mut out: Vec<Tenant> = Vec::new();
    for (name, t) in file.tenant {
        potter_cache::Tenant::new(&name).map_err(|e| format!("tenant {name:?}: {e}"))?;
        let token =
            unhex(&t.token_sha256).ok_or_else(|| format!("tenant {name}: token_sha256 must be 64 hex characters"))?;
        if let Some(other) = out.iter().find(|o| o.token == token) {
            return Err(format!("tenants {} and {name} have the same token", other.name));
        }
        if t.max_builds == 0 {
            return Err(format!("tenant {name}: max_builds must be at least 1"));
        }
        out.push(Tenant {
            name,
            token,
            docker_config: t.docker_config,
            slots: Semaphore::new(t.max_builds),
        });
    }
    Ok(out)
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(clap::Args)]
pub struct ServeArgs {
    /// The address to listen on. The protocol is plain HTTP: terminate TLS in front of it
    #[arg(long, default_value = "127.0.0.1:7170")]
    listen: SocketAddr,
    /// The tenants and the SHA-256 of their tokens (docs/daemon.md)
    #[arg(long)]
    tenants: PathBuf,
    /// Where each tenant's cache, bases and images are kept
    #[arg(long)]
    state: PathBuf,
    /// How many builds run at once, over all tenants
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..))]
    max_builds: u16,
    /// How many builds may wait or run at once before new ones are refused (429)
    #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u16).range(1..))]
    max_queue: u16,
    /// The largest build context, in MiB
    #[arg(long, default_value_t = 2048)]
    max_context: u64,
    /// Passed on to every `potter build`, after `--`: at least --executor
    #[arg(last = true, required = true)]
    build_flags: Vec<String>,
}

struct Server {
    tenants: Vec<Tenant>,
    slots: Semaphore,
    state: PathBuf,
    /// Builds admitted: receiving their context, waiting or running.
    admitted: AtomicUsize,
    max_queue: usize,
    max_context: u64,
    build_flags: Vec<String>,
    program: PathBuf,
    next: AtomicU64,
}

/// One admitted build; dropping it frees its place.
struct Admitted(Arc<Server>);

impl Drop for Admitted {
    fn drop(&mut self) {
        self.0.admitted.fetch_sub(1, Ordering::SeqCst);
    }
}

type Body = BoxBody<Bytes, Infallible>;

/// Runs the daemon until SIGTERM or SIGINT, then finishes the builds it has.
pub fn serve(args: ServeArgs) -> Result<(), String> {
    let text =
        std::fs::read_to_string(&args.tenants).map_err(|e| format!("--tenants {}: {e}", args.tenants.display()))?;
    let tenants = parse_tenants(&text).map_err(|e| format!("--tenants {}: {e}", args.tenants.display()))?;
    std::fs::create_dir_all(&args.state).map_err(|e| format!("--state {}: {e}", args.state.display()))?;
    let state = args
        .state
        .canonicalize()
        .map_err(|e| format!("--state {}: {e}", args.state.display()))?;
    // Contexts of a server that was killed.
    let _ = std::fs::remove_dir_all(state.join("contexts"));
    std::fs::create_dir_all(state.join("contexts")).map_err(|e| format!("--state: {e}"))?;
    let server = Arc::new(Server {
        tenants,
        slots: Semaphore::new(args.max_builds.into()),
        state,
        admitted: AtomicUsize::new(0),
        max_queue: args.max_queue.into(),
        max_context: args.max_context << 20,
        build_flags: args.build_flags,
        program: std::env::current_exe().map_err(|e| format!("finding potter itself: {e}"))?,
        next: AtomicU64::new(1),
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting the server: {e}"))?;
    runtime.block_on(accept(server, args.listen))
}

async fn accept(server: Arc<Server>, listen: SocketAddr) -> Result<(), String> {
    use tokio::signal::unix::{SignalKind, signal};
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("--listen {listen}: {e}"))?;
    let at = listener.local_addr().map_err(|e| e.to_string())?;
    eprintln!("listening on http://{at}");
    let stop = |k| signal(k).map_err(|e| format!("handling signals: {e}"));
    let (mut term, mut int) = (stop(SignalKind::terminate())?, stop(SignalKind::interrupt())?);
    loop {
        let stream = tokio::select! {
            s = listener.accept() => match s {
                Ok((s, _)) => s,
                Err(e) => {
                    // Out of descriptors, or a connection that went away: neither ends the server.
                    eprintln!("accepting a connection: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = term.recv() => break,
            _ = int.recv() => break,
        };
        let server = server.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| handle(server.clone(), req));
            // One request per connection, so a finished build never holds one open. A client that
            // goes away is no error of the server's.
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
    drop(listener);
    while server.admitted.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // The last events of the last build leave the socket.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    Ok(())
}

fn refuse(status: StatusCode, why: &str) -> Response<Body> {
    let mut r = Response::new(Full::new(Bytes::from(format!("{why}\n"))).boxed());
    *r.status_mut() = status;
    r
}

async fn handle(server: Arc<Server>, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    Ok(match (req.method(), req.uri().path()) {
        (&Method::GET, "/healthz") => refuse(StatusCode::OK, "ok"),
        (&Method::POST, "/v1/builds") => {
            let (head, mut body) = req.into_parts();
            match build(server, &head, &mut body).await {
                Ok(r) => r,
                Err((status, why)) => {
                    // A client sends its whole context before it reads an answer.
                    let rest = async { while let Some(Ok(_)) = body.frame().await {} };
                    let _ = tokio::time::timeout(DRAIN, rest).await;
                    refuse(status, &why)
                }
            }
        }
        _ => refuse(StatusCode::NOT_FOUND, "no such endpoint"),
    })
}

/// The index of the tenant whose token `req` carries. Hashes are compared, so the time it takes
/// says nothing about a token.
fn authenticate(server: &Server, req: &Parts) -> Option<usize> {
    let value = req.headers.get(header::AUTHORIZATION)?.as_bytes();
    let token: [u8; 32] = Sha256::digest(value.strip_prefix(b"Bearer ")?).into();
    server.tenants.iter().position(|t| t.token == token)
}

async fn build(server: Arc<Server>, req: &Parts, body: &mut Incoming) -> Result<Response<Body>, (StatusCode, String)> {
    let internal = |what: &str, e: std::io::Error| {
        eprintln!("{what}: {e}");
        (StatusCode::INTERNAL_SERVER_ERROR, what.to_string())
    };
    let tenant = authenticate(&server, req).ok_or((StatusCode::UNAUTHORIZED, "unknown token".to_string()))?;
    let header = req.headers.get(REQUEST_HEADER).ok_or((
        StatusCode::BAD_REQUEST,
        format!("the {REQUEST_HEADER} header is missing"),
    ))?;
    let request: BuildRequest = serde_json::from_slice(header.as_bytes())
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("the {REQUEST_HEADER} header: {e}")))?;

    let before = server.admitted.fetch_add(1, Ordering::SeqCst);
    let admitted = Admitted(server.clone());
    if before >= server.max_queue {
        return Err((StatusCode::TOO_MANY_REQUESTS, "the build queue is full".into()));
    }
    let dir = tempfile::tempdir_in(server.state.join("contexts")).map_err(|e| internal("making a directory", e))?;
    let context = dir.path().join("context");
    let args = request.args(&context).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let tar = receive(body, server.max_context).await?;
    let into = context.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir(&into)?;
        let mut a = tar::Archive::new(std::io::BufReader::new(tar));
        a.set_preserve_mtime(false);
        a.unpack(&into)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)))
    .map_err(|e| (StatusCode::BAD_REQUEST, format!("unpacking the context: {e}")))?;

    let id = server.next.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel::<Bytes>(256);
    tokio::spawn(async move {
        let _place = admitted;
        run(&server, tenant, id, args, &context, &tx).await;
        drop(dir);
    });
    let events = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<_, Infallible>(Frame::data(b)), rx))
    });
    let mut r = Response::new(BodyExt::boxed(StreamBody::new(events)));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-ndjson"),
    );
    Ok(r)
}

/// The request's body, in an unnamed temporary file.
async fn receive(body: &mut Incoming, max: u64) -> Result<std::fs::File, (StatusCode, String)> {
    let disk = |e: std::io::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("storing the context: {}", e.kind()),
        )
    };
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().map_err(disk)?);
    let mut size = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| (StatusCode::BAD_REQUEST, format!("receiving the context: {e}")))?;
        if let Some(data) = frame.data_ref() {
            size += data.len() as u64;
            if size > max {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("the context is larger than {} MiB", max >> 20),
                ));
            }
            file.write_all(data).await.map_err(disk)?;
        }
    }
    file.flush().await.map_err(disk)?;
    let mut file = file.into_std().await;
    file.rewind().map_err(disk)?;
    Ok(file)
}

fn line(event: serde_json::Value) -> Bytes {
    Bytes::from(format!("{event}\n"))
}

/// Waits for a slot, runs the build and sends its events; the last is always `exit`.
async fn run(server: &Server, tenant: usize, id: u64, args: Vec<String>, context: &Path, tx: &mpsc::Sender<Bytes>) {
    let tenant = &server.tenants[tenant];
    let _ = tx.send(line(json!({"event": "queued", "build": id}))).await;
    // The tenant's slot first: a tenant waiting for its own builds holds none of the server's.
    let slots = async { (tenant.slots.acquire().await, server.slots.acquire().await) };
    let _slots = tokio::select! {
        s = slots => s,
        () = tx.closed() => return,
    };
    eprintln!("build {id}: started for {}", tenant.name);
    let _ = tx.send(line(json!({"event": "started", "build": id}))).await;
    let code = match child(server, tenant, args, context, tx).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("build {id}: {e}");
            let message = "the server could not run the build";
            let _ = tx.send(line(json!({"event": "error", "message": message}))).await;
            4
        }
    };
    eprintln!("build {id}: exit {code}");
    let _ = tx.send(line(json!({"event": "exit", "code": code}))).await;
}

async fn child(
    server: &Server,
    tenant: &Tenant,
    args: Vec<String>,
    context: &Path,
    tx: &mpsc::Sender<Bytes>,
) -> std::io::Result<i32> {
    let home = server.state.join("tenants").join(&tenant.name);
    std::fs::create_dir_all(&home)?;
    let mut child = tokio::process::Command::new(&server.program)
        .arg("build")
        .args(&server.build_flags)
        .args(["--progress=json", "--tenant", &tenant.name])
        .args(args)
        .arg("--")
        .arg(context)
        .env("POTTER_HOME", home.join("potter"))
        .env("KILN_HOME", home.join("kiln"))
        // Never the server's own login: a tenant without one is anonymous.
        .env(
            "DOCKER_CONFIG",
            tenant.docker_config.clone().unwrap_or(home.join("no-registry-login")),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let (out, err) = (out.expect("piped"), err.expect("piped"));
    let context = context.display().to_string();
    // The client going away ends the build. SIGTERM lets potter end the steps it runs, which are
    // no children of this process; it takes a few seconds at most.
    let pid = child.id().and_then(|p| i32::try_from(p).ok());
    let ended = async {
        tx.closed().await;
        if let Some(pid) = pid {
            // SAFETY: a plain system call, on a child that has not been waited for.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        std::future::pending::<()>().await
    };
    let events = async {
        tokio::join!(
            forward(out, tx, |l| Bytes::from(format!("{l}\n"))),
            // What `potter build` says outside its events. The path is the server's own business.
            forward(err, tx, |l| {
                let message = l.replace(&context, ".");
                line(json!({"event": "message", "message": message}))
            }),
        )
    };
    tokio::select! {
        _ = events => {}
        () = ended => {}
    }
    // As a shell reports a signal.
    Ok(child.wait().await?.code().unwrap_or(137))
}

async fn forward(from: impl AsyncRead + Unpin, tx: &mpsc::Sender<Bytes>, event: impl Fn(&str) -> Bytes) {
    let mut from = BufReader::new(from);
    let mut buf = Vec::new();
    while matches!(from.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
        let text = String::from_utf8_lossy(&buf);
        let _ = tx.send(event(text.trim_end_matches('\n'))).await;
        buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_becomes_flags_that_cannot_be_read_as_others() {
        let r = BuildRequest {
            output: "r.example/app:1".into(),
            target: Some("--executor=vm".into()),
            file: Some("docker/Dockerfile".into()),
            build_args: vec!["A=1".into()],
            no_cache: true,
            ..Default::default()
        };
        assert_eq!(
            r.args(Path::new("/ctx")).unwrap(),
            [
                "--output=registry=r.example/app:1",
                "--target=--executor=vm",
                "--file=/ctx/docker/Dockerfile",
                "--build-arg=A=1",
                "--no-cache",
            ]
        );
    }

    #[test]
    fn a_request_stays_inside_its_context_and_out_of_the_environment() {
        let with = |f: &str, a: &str| BuildRequest {
            output: "r.example/app".into(),
            file: Some(f.into()),
            build_args: vec![a.into()],
            ..Default::default()
        };
        for f in ["/etc/passwd", "../Dockerfile", "a/../../b", ""] {
            assert!(with(f, "A=1").args(Path::new("/ctx")).is_err(), "{f}");
        }
        for a in ["POTTER_TOKEN", "=x"] {
            assert!(with("Dockerfile", a).args(Path::new("/ctx")).is_err(), "{a}");
        }
        assert!(BuildRequest::default().args(Path::new("/ctx")).is_err());
    }

    #[test]
    fn tenants_need_a_name_a_token_of_their_own_and_a_slot() {
        let hash = |c: &str| c.repeat(64);
        let ok = format!(
            "[tenant.a]\ntoken_sha256 = \"{}\"\n[tenant.b]\ntoken_sha256 = \"{}\"\nmax_builds = 3\n",
            hash("a"),
            hash("b")
        );
        let t = parse_tenants(&ok).unwrap();
        assert_eq!((t[0].slots.available_permits(), t[1].slots.available_permits()), (1, 3));
        for bad in [
            String::new(),
            "[tenant]".into(),
            ok.replace(&hash("b"), &hash("a")),
            ok.replace(&hash("b"), "secret"),
            ok.replace("tenant.b", "tenant.\"../b\""),
            ok.replace("= 3", "= 0"),
        ] {
            let e = parse_tenants(&bad).err().expect(&bad);
            assert!(!e.contains("secret"), "{e}");
        }
    }
}

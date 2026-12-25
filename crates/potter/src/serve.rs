//! `potter serve`: the build daemon (docs/daemon.md).
//!
//! `POST /v1/builds` takes a [`BuildRequest`] as JSON in the `potter-build` header and, as the body,
//! the values of its secrets and the build context as a tar. It waits for a free slot, and answers
//! with the build's `--progress json` events, one per line, and the image when the client wants it
//! back. A build is a child `potter build`, so it has the CLI's isolation and one
//! that crashes takes nothing with it. Every tenant has its own state directory, and so its own
//! cache, bases, images and cache key, and its own registry credentials.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io::Seek;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::http::request::Parts;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls;

use crate::pool::{self, Pool, Worker};

/// The header that holds the [`BuildRequest`].
pub const REQUEST_HEADER: &str = "potter-build";

/// How long the rest of a refused context may take to arrive.
const DRAIN: Duration = Duration::from_secs(20);

/// How long a client may take over the TLS handshake.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// How often the TLS certificate is read again, for one that was renewed.
const RENEW: Duration = Duration::from_secs(60);

/// How long a client may take none of the image it is being sent.
const STALLED: Duration = Duration::from_secs(120);

/// The most a request's secrets may hold together: they are kept in memory.
pub const MAX_SECRETS: usize = 1 << 20;

/// What a client may ask for. Everything else (the executor, the caches, the limits) is the
/// server's to choose.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRequest {
    /// The registry reference to push to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Send the image back, as an OCI archive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image: bool,
    /// What the image is called, in the archive too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// The build secrets. Their values start the body, one after the other in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<SecretSize>,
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

/// A build secret, without its value: a header may end up in a log.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSize {
    pub id: String,
    pub size: usize,
}

impl BuildRequest {
    /// The `potter build` flags for this request, which writes the image to send back to `archive`.
    /// Each value is joined to its flag, so none can be read as another flag.
    fn args(&self, context: &Path, archive: &Path) -> Result<Vec<String>, String> {
        let mut args = Vec::new();
        match &self.output {
            Some(o) if !o.is_empty() => args.push(format!("--output=registry={o}")),
            None if self.image => {}
            _ => return Err("output: name the registry reference to push to, or ask for the image".into()),
        }
        if self.image {
            args.push(format!("--output=oci-archive={}", archive.display()));
        }
        args.extend(self.tags.iter().map(|t| format!("--tag={t}")));
        for (i, s) in self.secrets.iter().enumerate() {
            if !potter_plan::is_secret_id(&s.id) || self.secrets[..i].iter().any(|o| o.id == s.id) {
                return Err(format!("secrets: {:?} is not a secret id, or is there twice", s.id));
            }
            args.push(format!("--secret=id={},stdin={}", s.id, s.size));
        }
        self.secrets_size()?;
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

    /// How much of the body is secrets.
    fn secrets_size(&self) -> Result<usize, String> {
        self.secrets
            .iter()
            .try_fold(0usize, |sum, s| sum.checked_add(s.size))
            .filter(|n| *n <= MAX_SECRETS)
            .ok_or(format!("secrets: they hold more than {} KiB", MAX_SECRETS >> 10))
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

/// The certificate the server shows, read again as time passes: cert-manager renews it in place.
struct Tls {
    cert: PathBuf,
    key: PathBuf,
    every: Duration,
    current: Mutex<(Instant, TlsAcceptor)>,
}

impl Tls {
    fn new(cert: PathBuf, key: PathBuf, every: Duration) -> Result<Self, String> {
        let current = Mutex::new((Instant::now(), Self::load(&cert, &key)?));
        Ok(Tls {
            cert,
            key,
            every,
            current,
        })
    }

    fn load(cert: &Path, key: &Path) -> Result<TlsAcceptor, String> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let bad_cert = |e: &dyn std::fmt::Display| format!("--tls-cert {}: {e}", cert.display());
        let bad_key = |e: &dyn std::fmt::Display| format!("--tls-key {}: {e}", key.display());
        let chain = CertificateDer::pem_file_iter(cert)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .map_err(|e| bad_cert(&e))?;
        let private = PrivateKeyDer::from_pem_file(key).map_err(|e| bad_key(&e))?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| bad_cert(&e))?
            .with_no_client_auth()
            .with_single_cert(chain, private)
            .map_err(|e| bad_cert(&e))?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config).into())
    }

    /// What the next connection is accepted with. A pair that cannot be used, as one caught halfway
    /// through its renewal, leaves the last good one.
    fn acceptor(&self) -> TlsAcceptor {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if current.0.elapsed() >= self.every {
            current.0 = Instant::now();
            match Self::load(&self.cert, &self.key) {
                Ok(new) => current.1 = new,
                Err(e) => eprintln!("keeping the TLS certificate from before: {e}"),
            }
        }
        current.1.clone()
    }
}

#[derive(clap::Args)]
pub struct ServeArgs {
    /// The address to listen on
    #[arg(long, default_value = "127.0.0.1:7170")]
    listen: SocketAddr,
    /// Serve HTTPS with this certificate chain (PEM), read again every minute; without it the
    /// protocol is plain HTTP, for a proxy that terminates TLS
    #[arg(long, value_name = "PEM", requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// The private key of --tls-cert (PEM)
    #[arg(long, value_name = "PEM", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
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
    /// VMs kept booted for the next builds, each up to 4 GiB of memory and used for one build;
    /// needs `--executor vm` with Firecracker
    #[arg(long, value_name = "N", default_value_t = 0)]
    warm_vms: u16,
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
    pool: Option<Arc<Pool>>,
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
    let tls = match args.tls_cert.zip(args.tls_key) {
        Some((cert, key)) => Some(Arc::new(Tls::new(cert, key, RENEW)?)),
        None => None,
    };
    std::fs::create_dir_all(&args.state).map_err(|e| format!("--state {}: {e}", args.state.display()))?;
    let state = args
        .state
        .canonicalize()
        .map_err(|e| format!("--state {}: {e}", args.state.display()))?;
    // Contexts of a server that was killed.
    let _ = std::fs::remove_dir_all(state.join("contexts"));
    std::fs::create_dir_all(state.join("contexts")).map_err(|e| format!("--state: {e}"))?;
    let program = std::env::current_exe().map_err(|e| format!("finding potter itself: {e}"))?;
    let pool = match args.warm_vms {
        0 => None,
        n => Some(Pool::new(n.into(), &program, &args.build_flags, &state)?),
    };
    let server = Arc::new(Server {
        tenants,
        slots: Semaphore::new(args.max_builds.into()),
        state,
        admitted: AtomicUsize::new(0),
        max_queue: args.max_queue.into(),
        max_context: args.max_context << 20,
        build_flags: args.build_flags,
        program,
        pool,
        next: AtomicU64::new(1),
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting the server: {e}"))?;
    runtime.block_on(accept(server, args.listen, tls))
}

async fn accept(server: Arc<Server>, listen: SocketAddr, tls: Option<Arc<Tls>>) -> Result<(), String> {
    use tokio::signal::unix::{SignalKind, signal};
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("--listen {listen}: {e}"))?;
    let at = listener.local_addr().map_err(|e| e.to_string())?;
    eprintln!("listening on http{}://{at}", if tls.is_some() { "s" } else { "" });
    let stop = |k| signal(k).map_err(|e| format!("handling signals: {e}"));
    let keeper = server.pool.clone().map(|p| tokio::spawn(p.keep()));
    let (mut term, mut int) = (stop(SignalKind::terminate())?, stop(SignalKind::interrupt())?);
    loop {
        let stream = tokio::select! {
            s = listener.accept() => match s {
                Ok((s, _)) => s,
                Err(e) => {
                    // Out of descriptors, or a connection that went away: neither ends the server.
                    eprintln!("accepting a connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = term.recv() => break,
            _ = int.recv() => break,
        };
        let (server, tls) = (server.clone(), tls.clone());
        tokio::spawn(async move {
            let Some(tls) = tls else {
                return talk(server, stream).await;
            };
            // A handshake that fails is the client's to report.
            if let Ok(Ok(stream)) = tokio::time::timeout(HANDSHAKE, tls.acceptor().accept(stream)).await {
                talk(server, stream).await;
            }
        });
    }
    drop(listener);
    // The builds that are left can still have the VMs that wait, but need no new ones.
    if let Some(keeper) = keeper {
        keeper.abort();
    }
    while server.admitted.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if let Some(pool) = &server.pool {
        pool.stop().await;
    }
    // The last events of the last build leave the socket.
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

/// Answers the one request of a connection, so a finished build never holds one open.
async fn talk(server: Arc<Server>, stream: impl AsyncRead + AsyncWrite + Unpin) {
    let service = hyper::service::service_fn(move |req| handle(server.clone(), req));
    // A client that goes away is no error of the server's.
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), service)
        .await;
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
    let archive = dir.path().join("image.tar");
    let bad = |e| (StatusCode::BAD_REQUEST, e);
    let args = request.args(&context, &archive).map_err(bad)?;

    let (secrets, tar) = receive(body, request.secrets_size().map_err(bad)?, server.max_context).await?;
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
    let job = Job {
        id,
        args,
        context,
        secrets,
        archive: request.image.then_some(archive),
    };
    tokio::spawn(async move {
        let _place = admitted;
        run(&server, tenant, job, &tx).await;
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

/// The request's body: the first `secrets` bytes, which never touch the disk here, and the rest in an
/// unnamed temporary file.
async fn receive(
    body: &mut Incoming,
    secrets: usize,
    max: u64,
) -> Result<(Vec<u8>, std::fs::File), (StatusCode, String)> {
    let disk = |e: std::io::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("storing the context: {}", e.kind()),
        )
    };
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().map_err(disk)?);
    let mut size = 0u64;
    let mut values = Vec::with_capacity(secrets);
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| (StatusCode::BAD_REQUEST, format!("receiving the context: {e}")))?;
        if let Some(data) = frame.data_ref() {
            let (head, data) = data.split_at(data.len().min(secrets - values.len()));
            values.extend_from_slice(head);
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
    if values.len() < secrets {
        return Err((StatusCode::BAD_REQUEST, "the body ends within the secrets".into()));
    }
    file.flush().await.map_err(disk)?;
    let mut file = file.into_std().await;
    file.rewind().map_err(disk)?;
    Ok((values, file))
}

fn line(event: serde_json::Value) -> Bytes {
    Bytes::from(format!("{event}\n"))
}

/// One build: what the child process is given.
struct Job {
    id: u64,
    args: Vec<String>,
    context: PathBuf,
    /// The secrets' values, one after the other.
    secrets: Vec<u8>,
    /// Where the build writes the image that goes back to the client.
    archive: Option<PathBuf>,
}

/// Waits for a slot, runs the build and sends its events and its image; the last is always `exit`.
async fn run(server: &Server, tenant: usize, job: Job, tx: &mpsc::Sender<Bytes>) {
    let (id, archive) = (job.id, job.archive.clone());
    let tenant = &server.tenants[tenant];
    let _ = tx.send(line(json!({"event": "queued", "build": id}))).await;
    // The tenant's slot first: a tenant waiting for its own builds holds none of the server's.
    let slots = async { (tenant.slots.acquire().await, server.slots.acquire().await) };
    let slots = tokio::select! {
        s = slots => s,
        () = tx.closed() => return,
    };
    let _ = tx.send(line(json!({"event": "started", "build": id}))).await;
    let written = Mutex::new(None);
    let mut result = child(server, tenant, job, &written, tx).await;
    // A client that takes its time over the image keeps no other build waiting.
    drop(slots);
    if let (Ok(0), Some(archive)) = (&result, archive) {
        let written = written.into_inner().unwrap_or_else(|e| e.into_inner());
        match send_image(&archive, written.unwrap_or_default(), tx).await {
            Ok(true) => {}
            // The client was promised more than it got, so nothing else can follow.
            Ok(false) => return eprintln!("build {id}: the image was not sent whole"),
            Err(e) => result = Err(e),
        }
    }
    let code = match result {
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

/// Sends the image in `archive`: an `image` event with its size, then that many bytes. `written` is
/// the build's own event about it. Whether all of it was sent; an error is one from before the event.
async fn send_image(archive: &Path, written: serde_json::Value, tx: &mpsc::Sender<Bytes>) -> std::io::Result<bool> {
    let mut file = tokio::fs::File::open(archive).await?;
    let size = file.metadata().await?.len();
    let event = json!({
        "event": "image",
        "target": written["target"],
        "digest": written["digest"],
        "size": size,
    });
    let _ = tx.send(line(event)).await;
    let mut left = size;
    while left > 0 {
        let mut chunk = vec![0; left.min(256 << 10) as usize];
        if file.read_exact(&mut chunk).await.is_err() {
            return Ok(false);
        }
        left -= chunk.len() as u64;
        if !matches!(tokio::time::timeout(STALLED, tx.send(chunk.into())).await, Ok(Ok(()))) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The exit code of the build `job` asks for, and into `written` its event about the image archive.
async fn child(
    server: &Server,
    tenant: &Tenant,
    job: Job,
    written: &Mutex<Option<serde_json::Value>>,
    tx: &mpsc::Sender<Bytes>,
) -> std::io::Result<i32> {
    let home = server.state.join("tenants").join(&tenant.name);
    std::fs::create_dir_all(&home)?;
    let mut args = server.build_flags.clone();
    args.extend(["--progress=json".into(), "--tenant".into(), tenant.name.clone()]);
    args.extend(job.args.iter().cloned());
    args.extend(["--".into(), job.context.display().to_string()]);
    // Never the server's own login: a tenant without one is anonymous.
    let login = tenant.docker_config.clone().unwrap_or(home.join("no-registry-login"));
    let env = [
        ("POTTER_HOME", home.join("potter")),
        ("KILN_HOME", home.join("kiln")),
        ("DOCKER_CONFIG", login),
    ];
    let request = pool::Job {
        args,
        env: env.map(|(k, v)| (k.to_string(), v)).into(),
    };
    let warm = match &server.pool {
        Some(p) => p.take(&request).await,
        None => None,
    };
    let how = if warm.is_some() { ", on a warm VM" } else { "" };
    eprintln!("build {}: started for {}{how}", job.id, tenant.name);
    // The secrets go to stdin: neither its arguments nor a file on disk, which others could read.
    let Worker {
        mut child,
        stdin,
        out,
        err,
    } = match warm {
        Some(w) => w,
        None => Worker::spawn(
            tokio::process::Command::new(&server.program)
                .arg("build")
                .args(&request.args)
                .envs(&request.env)
                .kill_on_drop(true),
        )?,
    };
    let secrets = async {
        if let Some(mut to) = stdin {
            // A build that failed before it read them says so itself.
            let _ = to.write_all(&job.secrets).await;
        }
    };
    let context = job.context.display().to_string();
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
            secrets,
            forward(out, tx, |l| {
                // Where the archive is on this server means nothing to the client.
                if l.contains(r#""written""#)
                    && let Ok(event) = serde_json::from_str::<serde_json::Value>(l)
                    && event["event"] == "written"
                {
                    *written.lock().unwrap_or_else(|e| e.into_inner()) = Some(event);
                    return None;
                }
                Some(Bytes::from(format!("{l}\n")))
            }),
            // What `potter build` says outside its events. The path is the server's own business.
            forward(err, tx, |l| {
                let message = l.replace(&context, ".");
                Some(line(json!({"event": "message", "message": message})))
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

async fn forward(mut from: impl AsyncBufRead + Unpin, tx: &mpsc::Sender<Bytes>, event: impl Fn(&str) -> Option<Bytes>) {
    let mut buf = Vec::new();
    while matches!(from.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
        let text = String::from_utf8_lossy(&buf);
        if let Some(event) = event(text.trim_end_matches('\n')) {
            let _ = tx.send(event).await;
        }
        buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_becomes_flags_that_cannot_be_read_as_others() {
        let r = BuildRequest {
            output: Some("r.example/app:1".into()),
            image: true,
            tags: vec!["app:1".into()],
            secrets: vec![SecretSize {
                id: "npm".into(),
                size: 7,
            }],
            target: Some("--executor=vm".into()),
            file: Some("docker/Dockerfile".into()),
            build_args: vec!["A=1".into()],
            no_cache: true,
            ..Default::default()
        };
        assert_eq!(
            r.args(Path::new("/ctx"), Path::new("/b/image.tar")).unwrap(),
            [
                "--output=registry=r.example/app:1",
                "--output=oci-archive=/b/image.tar",
                "--tag=app:1",
                "--secret=id=npm,stdin=7",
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
            output: Some("r.example/app".into()),
            file: Some(f.into()),
            build_args: vec![a.into()],
            ..Default::default()
        };
        for f in ["/etc/passwd", "../Dockerfile", "a/../../b", ""] {
            assert!(with(f, "A=1").args(Path::new("/ctx"), Path::new("/i")).is_err(), "{f}");
        }
        for a in ["POTTER_TOKEN", "=x"] {
            assert!(
                with("Dockerfile", a).args(Path::new("/ctx"), Path::new("/i")).is_err(),
                "{a}"
            );
        }
        assert!(
            BuildRequest::default()
                .args(Path::new("/ctx"), Path::new("/i"))
                .is_err()
        );
    }

    #[test]
    fn secrets_are_named_once_and_have_a_limit() {
        let with = |ids: &[(&str, usize)]| BuildRequest {
            image: true,
            secrets: (ids.iter())
                .map(|(id, size)| SecretSize {
                    id: id.to_string(),
                    size: *size,
                })
                .collect(),
            ..Default::default()
        };
        let args = |ids: &[(&str, usize)]| with(ids).args(Path::new("/ctx"), Path::new("/i"));
        assert!(args(&[("a", MAX_SECRETS - 1), ("b", 1)]).is_ok());
        for bad in [
            &[("a,src=/etc/passwd", 1)][..],
            &[("a", 1), ("a", 1)],
            &[("a", MAX_SECRETS), ("b", 1)],
            &[("a", usize::MAX), ("b", 2)],
        ] {
            assert!(args(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_renewed_certificate_is_used_and_a_broken_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = (dir.path().join("tls.crt"), dir.path().join("tls.key"));
        let renew = || {
            let made = rcgen::generate_simple_self_signed(["localhost".to_string()]).unwrap();
            std::fs::write(&cert, made.cert.pem()).unwrap();
            std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
        };
        renew();
        let old_key = std::fs::read(&key).unwrap();
        let tls = Tls::new(cert.clone(), key.clone(), Duration::ZERO).unwrap();
        let first = tls.acceptor();
        renew();
        let renewed = tls.acceptor();
        assert!(!Arc::ptr_eq(first.config(), renewed.config()));
        // The new certificate with the old key.
        std::fs::write(&key, old_key).unwrap();
        assert!(Arc::ptr_eq(renewed.config(), tls.acceptor().config()));
        assert!(Tls::new(cert.clone(), key.clone(), Duration::ZERO).is_err());
        std::fs::write(&cert, "").unwrap();
        assert!(Tls::new(cert.clone(), key.clone(), Duration::ZERO).is_err());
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

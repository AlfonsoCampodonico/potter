# The build daemon

`potter serve` builds for other machines: a client sends its build context, the daemon builds it on a
warm cache, pushes the image and streams the progress back. Clients need `potter` alone, on Linux or
macOS, without a sandbox, KVM or registry login.

```sh
export POTTER_TOKEN=...
potter build --remote https://builds.example.com -f Dockerfile --output registry=registry.example.com/app:1 .
potter build --remote https://builds.example.com --target web --output registry=registry.example.com/web:1 .
```

- `-f`, `--stage`, `--build-arg`, `--target`, `--no-cache`, `--max-layers`, `--compression`,
  `--source-revision` and `--progress` mean what they do locally, and the exit code is the build's.
  Other flags are the server's to choose, and `potter build` refuses them with `--remote`.
- The context leaves out what `.dockerignore` (with `-f`) or `.potterignore` does.
- The image goes to a registry; it is not sent back to the client. Build secrets (`--secret`) are not
  supported yet.
- Ctrl-C on the client, or a lost connection, stops the build.

## Running it

```sh
potter serve --listen 127.0.0.1:7170 --tenants tenants.toml --state /var/lib/potter -- --executor ns
```

What follows `--` goes to every build: the executor and its flags, and for example `--jobs`,
`--cache-from`, `--cache-to` or `--sign-key`.

```toml
# tenants.toml
[tenant.acme]
token_sha256 = "…"                 # printf %s "$TOKEN" | sha256sum
docker_config = "/registry/acme"   # optional: a directory with this tenant's config.json
max_builds = 2                     # at once; default 1
```

Make tokens with `openssl rand -hex 32`. The file holds only their hashes. It is read at the start.

| Flag | Default | |
|---|---|---|
| `--max-builds` | 2 | Builds at once, over all tenants |
| `--max-queue` | 64 | Builds waiting or running before new ones get `429` |
| `--max-context` | 2048 | The largest context, in MiB |

- **Isolation.** Each build is a `potter build` process of its own. Each tenant has a directory under
  `--state`, so tenants share no cache, base, image or cache key, and one tenant's login is never used
  for another. Steps are isolated as the executor isolates them.
- **TLS.** The daemon speaks plain HTTP, and the token travels with every request. Off the machine,
  put an ingress or a proxy with TLS in front of it, and turn its request buffering and body size
  limit off.
- **Stopping.** On SIGTERM it takes no new build and finishes the ones it has.
- **Disk.** Nothing removes old cache entries by itself.

## In Kubernetes

`deploy/daemon.yaml` is a Deployment with a volume for the state, and a Service. The pod needs what a
build Job needs ([kubernetes.md](kubernetes.md)). One replica: two daemons must not share a state
directory.

```sh
kubectl create secret generic potter-tenants --from-file=tenants.toml
kubectl create secret generic potter-registry --from-file=config.json=$HOME/.docker/config.json
kubectl apply -f deploy/daemon.yaml
```

## The protocol

`POST /v1/builds` with `Authorization: Bearer <token>`, the request as JSON in the `potter-build`
header (`output`, and optionally `target`, `file`, `stage`, `build_args`, `no_cache`, `max_layers`,
`source_revision`, `gzip`) and the context as a tar body. The answer is one JSON event per line: `queued`,
`started`, the events of `potter build --progress json`, `message` for anything else it said, and last
`{"event":"exit","code":0}`. An answer without `exit` is a build that did not finish. `GET /healthz`
answers `200`.

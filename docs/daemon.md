# The build daemon

`potter serve` builds for other machines: a client sends its build context, the daemon builds it on a
warm cache, pushes the image or sends it back, and streams the progress. Clients need `potter` alone, on Linux or
macOS, without a sandbox, KVM or registry login.

```sh
export POTTER_TOKEN=...
potter build --remote https://builds.example.com -f Dockerfile --output registry=registry.example.com/app:1 .
potter build --remote https://builds.example.com --target web --output registry=registry.example.com/web:1 .
# The image itself, straight into Docker:
potter build --remote https://builds.example.com -f Dockerfile --tag app:1 --output oci-archive=- . | docker load
```

- `-f`, `--stage`, `--build-arg`, `--target`, `--tag`, `--secret`, `--no-cache`, `--max-layers`,
  `--compression`, `--source-revision` and `--progress` mean what they do locally, and the exit code is the build's.
  Other flags are the server's to choose, and `potter build` refuses them with `--remote`.
- The context leaves out what `.dockerignore` (with `-f`) or `.potterignore` does.
- At least one `--output` says where the image goes. `registry=<ref>` is pushed by the daemon.
  `oci-archive=<file>` (`-` is stdout) and `oci-layout=<dir>` are sent back and written by the client,
  whole or not at all. They can be combined.
- `--secret id=<id>,src=<file>` reads the file on the client. The client refuses to send secrets over
  plain HTTP, except to its own machine (`localhost`, a port-forward). At most 1 MiB in all.
- `--remote-ca <pem>` trusts the CA certificates in that file, and only those, for the daemon's own.
  Without it the system's count.
- Ctrl-C on the client, or a lost connection, stops the build.

## Running it

```sh
potter serve --listen 127.0.0.1:7170 --tenants tenants.toml --state /var/lib/potter -- --executor ns
```

What follows `--` goes to every build: the executor and its flags, and for example `--jobs`,
`--cache-from`, `--cache-to` or `--sign-key`. With `--allow-egress` the steps of every tenant may reach the
private address it names, such as a [package mirror's](kubernetes.md#a-private-package-mirror); a client cannot
ask for one.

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
| `--tls-cert`, `--tls-key` | none | Serve HTTPS with this certificate chain and private key (PEM) |
| `--max-builds` | 2 | Builds at once, over all tenants |
| `--max-queue` | 64 | Builds waiting or running before new ones get `429` |
| `--max-context` | 2048 | The largest context, in MiB |
| `--warm-vms` | 0 | VMs kept booted for the next builds (below) |

- **Isolation.** Each build is a `potter build` process of its own. Each tenant has a directory under
  `--state`, so tenants share no cache, base, image or cache key, and one tenant's login is never used
  for another. Steps are isolated as the executor isolates them.
- **TLS.** The token travels with every request, so off the machine use `--tls-cert` and `--tls-key`.
  The files are read again every minute, so a renewed certificate needs no restart; one that cannot be
  used is reported and the last good one stays. Without the flags the daemon speaks plain HTTP, for an
  ingress or a proxy that terminates TLS: turn its request and response buffering and its body size
  limit off, and keep the hop behind it private, as it carries the token and the secrets.
- **Secrets.** Their values are in the request's body, never in a header, and reach the build over a
  pipe, not in arguments or the environment. With `--executor ns` a secret is a file (mode 0400) under
  `--state` while its step runs; a daemon that is killed right then leaves it until the tenant's next
  build. What is cached holds only an HMAC of it, with the tenant's key. Logs are redacted as in a
  local build (best effort).
- **Images sent back.** The archive is kept under `--state` until the client has it. By then the build
  has given up its slot, and a client that reads nothing for two minutes is dropped. `--sign-key` signs
  what is pushed, so a daemon with that flag refuses a build that has no `registry=` output.
- **Stopping.** On SIGTERM it takes no new build and finishes the ones it has.
- **Disk.** Nothing removes old cache entries by itself.

## Warm VMs

With `--executor vm` on Firecracker, `--warm-vms <n>` keeps `n` VMs booted, so that a build's first step
does not wait for a boot. On a GitHub runner a remote build of one small step took 0.2 s instead of 1.1 s:

```sh
potter serve --tenants tenants.toml --state /var/lib/potter --warm-vms 2 -- --executor vm
```

- **One build each.** A waiting VM holds empty disks and nothing of any tenant. A build takes one, gets its
  own disks swapped in, and the VM and its process end with it. The daemon then boots the next one.
- **Never in the way.** A build that finds no VM waiting boots its own, as without the flag. So does one
  with more than three cache mounts. When VMs fail to boot the daemon says why and tries again, first after
  5 seconds and then less often.
- **What it does not speed up.** Only a build's first VM is a warm one: stages that run at the same time
  boot their own. A build that finds every step in the cache needs no VM, but still uses one up.
- **Memory.** A waiting VM holds about 190 MiB (measured on x86_64), and up to 4 GiB once its build runs. At most
  `--max-builds` times `--jobs`, plus `n`, VMs exist at once.
- On x86_64 a warm VM has room for nine layer disks where a build's own has twelve. A longer chain gets its
  lowest layers merged into one disk, once, and kept in the tenant's cache.
- With `--executor ns` there is nothing to boot, and the daemon refuses the flag.

## In Kubernetes

`deploy/daemon.yaml` is a Deployment with a volume for the state, and a Service that speaks HTTPS. The pod needs what a
build Job needs ([kubernetes.md](kubernetes.md)). One replica: two daemons must not share a state
directory.

```sh
kubectl create secret generic potter-tenants --from-file=tenants.toml
kubectl create secret generic potter-registry --from-file=config.json=$HOME/.docker/config.json
kubectl create secret tls potter-tls --cert=tls.crt --key=tls.key
kubectl apply -f deploy/daemon.yaml
```

With cert-manager, a `Certificate` with `secretName: potter-tls` and the names clients use (such as
`potter.<namespace>.svc`) in `dnsNames` makes the last Secret instead, and renews it in place. Clients
take its `ca.crt` as `--remote-ca`.

## The protocol

`POST /v1/builds` with `Authorization: Bearer <token>`, the request as JSON in the `potter-build`
header (`output`, or `image: true` to have the image sent back, or both; and optionally `target`,
`file`, `stage`, `build_args`, `tags`, `secrets`, `no_cache`, `max_layers`, `source_revision`, `gzip`).
`secrets` is a list of `{"id": "npm", "size": 36}`. The body is the secrets' values, one after the other
in that order, and then the context as a tar. The answer is one JSON event per line: `queued`,
`started`, the events of `potter build --progress json`, `message` for anything else it said, and last
`{"event":"exit","code":0}`. A build with `image` that succeeds has
`{"event":"image","target":"app","digest":"sha256:…","size":1234}` before that, and right after its
newline that many bytes: the OCI archive. An answer without `exit` is a build that did not finish. `GET /healthz`
answers `200`.

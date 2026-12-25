# Building in Kubernetes

`deploy/Dockerfile` is an image with `potter` and what its namespace executor needs. It builds in a
pod without a Docker socket, a daemon or KVM.

```sh
docker build -f deploy/Dockerfile -t <registry>/potter .
```

`deploy/job.yaml` is a Job that clones a repository, builds one target and pushes it. Change its image,
repository, target and registry; the registry login is a `kubernetes.io/dockerconfigjson` Secret named
`registry`.

```sh
kubectl create secret docker-registry registry --docker-server=... --docker-username=... --docker-password=...
kubectl apply -f deploy/tun-device-plugin.yaml   # once per cluster
kubectl create -f deploy/job.yaml
kubectl logs -f job/<name>
```

## What the pod needs

The pod is not privileged. potter runs as uid 65535 without capabilities, in the pod's own user namespace,
and makes each step's sandbox inside it.

| Setting | Why |
|---|---|
| `hostUsers: false` | The pod's root is an unprivileged id on the node, and `procMount: Unmasked` requires it |
| `procMount: Unmasked` | A step has its own PID namespace, and the kernel refuses a new `/proc` below a masked one |
| `seccompProfile` and `appArmorProfile`: `Unconfined` | The default profiles refuse `unshare` and `mount`. potter gives every step its own seccomp filter |
| `devic.es/tun: "1"` in the limits | `/dev/net/tun`, for `pasta`, the network of steps that may download |
| `allowPrivilegeEscalation` left unset | `newuidmap` gets its one capability from its file |

- User namespaces need Kubernetes 1.33 (where they are on by default), containerd 2 or CRI-O, and a node
  filesystem with id-mapped mounts (Linux 6.3 or later for all the volume types a pod mounts).
- **Ubuntu 23.10 and later nodes** restrict user namespaces through AppArmor, also for an `Unconfined` pod,
  and a build stops with `vmkit-sandbox: unshare: Operation not permitted`. Load
  [deploy/apparmor-vmkit-sandbox](../deploy/apparmor-vmkit-sandbox) on each such node, for example from its
  image or cloud-init. It lifts the restriction for potter's sandbox helper only.
- These settings are outside the `baseline` Pod Security Standard, so builds want a namespace of their
  own, labelled `pod-security.kubernetes.io/enforce: privileged`.
- A pod with its own user namespace has 65536 ids. potter needs two of them, so a step may use ids up to
  65534 (`nobody`), and an image with files of a higher id fails to unpack.
- On older clusters, `securityContext: {privileged: true}` in place of all of the above works too, without
  the isolation from the node.
- Steps are not limited one by one, as there is no cgroup delegation in a pod; the pod's `resources` bound
  the whole build.

## Steps that download

`npm ci`, `pip install` and the like work as they are. A step with network access has a `pasta` of its own
in the pod, so its connections are the pod's: a NetworkPolicy on the pod holds for them too, and has to let
out DNS and the package registries.

- **`/dev/net/tun`** comes from a device plugin, `deploy/tun-device-plugin.yaml`, as the resource
  `devic.es/tun`. A `hostPath` does not work with `hostUsers: false`: the node's `/dev` cannot be id-mapped,
  and the container fails to start with `failed to set MOUNT_ATTR_IDMAP on /dev/net/tun`. If the cluster has
  a plugin for the device already, use its resource name instead. The device must be open to every user on
  the node (mode 0666, udev's default).
- **Names** are looked up at the pod's first IPv4 nameserver, normally the cluster's DNS. A pod with only
  IPv6 has no network in its steps.
- **Private addresses are refused**, which covers services, pods and the metadata service. Connections to
  them are dropped, so a client waits for its timeout. A package mirror needs an exception, see below.
- **Public addresses are not**, and that includes the nodes' and the API server's when they have one. The
  pod has no service account token, but a NetworkPolicy is what keeps steps away from them.

`scripts/kubernetes-test.sh` builds a Node and a Python project this way, and one from a mirror in the
cluster; CI runs it on k3s.

### A private package mirror

`--allow-egress` opens one private address to the steps, and leaves the others refused:

```yaml
args:
  - build
  - --executor=ns
  - --allow-egress=npm-mirror.tools.svc.cluster.local
```

- It takes a host name, an IPv4 address or a CIDR such as `10.20.0.0/24`, and can be repeated. Every port of
  the address is open. With a CIDR, so is everything else in it: prefer the mirror's name.
- A name must be the full one (`<service>.<namespace>.svc.cluster.local`), as steps have no search domains. It
  is looked up once, when the build starts, and stands for the addresses it has then. A Service with a cluster
  IP keeps its address; a headless one does not.
- The project still has to use the mirror: an `.npmrc` with `registry=`, an index in `pyproject.toml` or
  `requirements.txt`, and so on. A project cannot open an address itself, only this flag can.
- Loopback, link-local (the metadata service) and multicast addresses stay closed, and the flag refuses them.
  The pod's own address cannot be reached either.
- A NetworkPolicy on the pod has to let the mirror through too.
- A mirror's TLS certificate must be from a CA that the build image trusts.
- It works with `--executor ns` only.

## The cache

`/var/lib/potter` holds the step cache and the unpacked bases. The Job uses an `emptyDir`, so each build
starts cold unless it shares a registry cache with `--cache-from` and `--cache-to`. The cache key is made
on first use, so builds that share a cache must share the key: pass one with `--tenant-key-file`.
A volume kept between builds is faster, for one pod at a time.

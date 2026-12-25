#!/usr/bin/env bash
# Builds projects with deploy/job.yaml on a Kubernetes cluster and runs the images: each clones its source and
# downloads its packages from the internet, inside a pod.
# Usage: scripts/kubernetes-test.sh <potter image> <git url> <branch> [project...]
#   project: a directory of crates/potter/tests/fixtures/catalog-e2e (default: node python-uv)
# Run it on the cluster's only node, with kubectl, jq and docker, after loading the potter image into the
# cluster and applying deploy/tun-device-plugin.yaml. The pods push to a registry beside potter, since plain
# HTTP is only for a loopback registry; it keeps its data in a directory of the node, from which docker then
# serves the images.
# It also builds the node project from an npm mirror inside the cluster (Verdaccio, a cache of npmjs.org),
# which works with --allow-egress and must fail without.
set -euo pipefail
cd "$(dirname "$0")/.."
if [ $# -lt 3 ]; then
    echo "usage: $0 <potter image> <git url> <branch> [project...]" >&2
    exit 2
fi
image=$1 url=$2 branch=$3
shift 3
[ $# -gt 0 ] || set -- node python-uv
data=${POTTER_TEST_REGISTRY_DIR:-/var/tmp/potter-kubernetes-test}
port=5055
namespace=potter-test

kubectl create namespace "$namespace" --dry-run=client -o yaml | kubectl apply -f -
kubectl label --overwrite namespace "$namespace" pod-security.kubernetes.io/enforce=privileged
kubectl() { command kubectl -n "$namespace" "$@"; }

mirror=npm-mirror.$namespace.svc.cluster.local
kubectl apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: npm-mirror
  labels: { app: npm-mirror }
spec:
  containers:
    - name: verdaccio
      image: verdaccio/verdaccio:6
      readinessProbe: { httpGet: { path: /-/ping, port: 4873 }, periodSeconds: 2 }
---
apiVersion: v1
kind: Service
metadata:
  name: npm-mirror
spec:
  selector: { app: npm-mirror }
  ports: [{ port: 4873 }]
EOF

# What differs from deploy/job.yaml: names, the image, the source and where the result goes.
# job <name> [project] [npmrc] [potter flag]: `npmrc` is added to the project.
job() {
    kubectl create --dry-run=client -o json -f deploy/job.yaml | jq \
        --arg name "$1" --arg image "$image" --arg url "$url" --arg branch "$branch" --arg data "$data" \
        --arg project "${2:-$1}" --arg npmrc "${3:-}" --arg flag "${4:-}" '
        "/work/src/crates/potter/tests/fixtures/catalog-e2e/\($project)" as $dir |
        del(.metadata.generateName) | .metadata.name = $name
        | .spec.template.spec |= (
            (.initContainers[0], .containers[0]) |= (.image = $image | .imagePullPolicy = "IfNotPresent")
            | .initContainers[0].command = ["sh", "-euc",
                "git clone --depth=1 --branch \"$1\" \"$2\" /work/src; [ -z \"$3\" ] || printf %s \"$3\" > \"$4/.npmrc\"",
                "sh", $branch, $url, $npmrc, $dir]
            | .initContainers += [{
                name: "registry", image: "registry:2", restartPolicy: "Always",
                securityContext: {runAsUser: 0, runAsGroup: 0, runAsNonRoot: false},
                startupProbe: {tcpSocket: {port: 5000}, periodSeconds: 1},
                volumeMounts: [{name: "data", mountPath: "/var/lib/registry"}]}]
            | .containers[0] |= (
                .args = ["build", "--executor=ns", "--progress=plain", "--target=app",
                    "--output=registry=localhost:5000/\($name):test"]
                    + (if $flag == "" then [] else [$flag] end) + [$dir]
                | del(.env)
                # Small enough for all the projects at once on a CI runner.
                | del(.resources.requests, .resources.limits.memory)
                | .volumeMounts |= map(select(.name != "registry")))
            | .volumes |= (map(select(.name != "registry"))
                + [{name: "data", hostPath: {path: $data, type: "DirectoryOrCreate"}}]))'
}

for project in "$@"; do
    kubectl delete job "$project" --ignore-not-found
    job "$project" | kubectl create -f -
done

kubectl wait --for=condition=Ready pod/npm-mirror --timeout=180s
npmrc="registry=http://$mirror:4873/
fetch-retries=0
fetch-timeout=10000
"
kubectl delete job mirror-allowed mirror-refused --ignore-not-found
job mirror-allowed node "$npmrc" "--allow-egress=$mirror" | kubectl create -f -
job mirror-refused node "$npmrc" | kubectl create -f -

failed=0
for project in "$@" mirror-allowed mirror-refused; do
    state=
    want=1/
    [ "$project" != mirror-refused ] || want=/1
    for _ in $(seq 300); do
        state=$(kubectl get job "$project" -o jsonpath='{.status.succeeded}/{.status.failed}')
        [ "$state" = / ] || break
        sleep 1
    done
    echo "== $project"
    kubectl logs "job/$project" -c build --tail=-1 || true
    if [ "$state" != "$want" ]; then
        echo "$project: the job ended with succeeded/failed $state, not $want" >&2
        kubectl logs "job/$project" -c source --tail=-1 || true
        kubectl describe pod -l "job-name=$project"
        failed=1
    fi
done
[ "$failed" = 0 ] || exit 1
# The refused build failed at its download, and the allowed one used the mirror. Not `grep -q`: it stops
# reading at the first match, and pipefail then reports kubectl's broken pipe.
kubectl logs job/mirror-refused -c build --tail=-1 | grep "request to http://$mirror" >/dev/null
kubectl logs pod/npm-mirror | grep '/ms/-/ms-2.1.3.tgz' >/dev/null

docker rm -f potter-test-registry >/dev/null 2>&1 || true
docker run -d --name potter-test-registry -p "127.0.0.1:$port:5000" -v "$data:/var/lib/registry" registry:2 >/dev/null
for project in "$@"; do
    # Host port chosen by docker; the Python image listens on 8000, the others on PORT.
    docker rm -f "potter-test-$project" >/dev/null 2>&1 || true
    docker run -d --name "potter-test-$project" -e PORT=8000 -p 127.0.0.1::8000 "localhost:$port/$project:test" >/dev/null
    address=$(docker port "potter-test-$project" 8000 | head -1)
    if ! curl -sS --fail --retry 20 --retry-delay 1 --retry-all-errors "http://$address/"; then
        echo "$project: the image does not answer" >&2
        docker logs "potter-test-$project" >&2
        exit 1
    fi
    docker rm -f "potter-test-$project" >/dev/null
done
docker rm -f potter-test-registry >/dev/null
echo "built on Kubernetes and served: $*; and from a mirror in the cluster"

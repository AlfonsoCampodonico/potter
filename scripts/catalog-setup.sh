#!/usr/bin/env bash
# The one-time catalog setup (docs/catalog.md, "Setup", steps 1 to 3), for the repository owner on
# a trusted machine: makes the signing key, creates the `catalog` environment that only `main` may
# deploy to, stores the private key there as POTTER_CATALOG_SIGNING_KEY, and writes the public key
# to crates/potter-catalog/keys/catalog.pub for you to commit. The private key is never printed,
# and its only local copy is deleted when the script ends.
# Usage: scripts/catalog-setup.sh [OWNER/REPO]   (needs cargo, and gh signed in as the owner)
set -euo pipefail
cd "$(dirname "$0")/.."
repo=${1:-$(gh repo view --json nameWithOwner --jq .nameWithOwner)}
pub=crates/potter-catalog/keys/catalog.pub
if [ -e "$pub" ]; then
    echo "catalog-setup: $pub exists: to replace a key, follow \"Key rotation\" in docs/catalog.md" >&2
    exit 1
fi
# An environment that does not exist yet has no secrets to list: any failure here is taken as none,
# and a real one (not signed in, no access) stops the script at the next call.
if gh api "repos/$repo/environments/catalog/secrets" --jq '.secrets[].name' 2>/dev/null |
    grep -qx POTTER_CATALOG_SIGNING_KEY; then
    echo "catalog-setup: $repo's catalog environment already holds POTTER_CATALOG_SIGNING_KEY" >&2
    exit 1
fi
cargo build --locked -p potter
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
"$(cargo metadata --no-deps --format-version 1 |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/debug/potter" \
    key generate --ed25519 "$dir/key" >/dev/null

gh api --silent -X PUT "repos/$repo/environments/catalog" --input - <<'JSON'
{"deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}}
JSON
policies=repos/$repo/environments/catalog/deployment-branch-policies
branches=$(gh api "$policies" --jq '.branch_policies[].name')
if [ -z "$branches" ]; then
    gh api --silent -X POST "$policies" -f name=main
elif [ "$branches" != main ]; then
    echo "catalog-setup: the catalog environment lets other branches deploy; leave only main: $branches" >&2
    exit 1
fi
gh secret set POTTER_CATALOG_SIGNING_KEY --repo "$repo" --env catalog < "$dir/key/catalog.key"
cp "$dir/key/catalog.pub" "$pub"
cat <<EOF
The signing key is in $repo's catalog environment. Next:
  1. commit $pub and merge it to main;
  2. publish the first catalog:  gh workflow run catalog.yml --repo $repo --ref main -f first=true
  3. when it has run, make the potter-catalog package public (its settings page on github.com).
EOF

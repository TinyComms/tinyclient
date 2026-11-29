#!/usr/bin/env bash
# Publishes one platform's release artifacts to a GitHub release, creating the release on first
# arrival, adding unversioned download aliases, and merging SHA256SUMS atomically under the
# workflow's release-assets concurrency group.
#
# Usage: packaging/ci/publish-assets.sh <tag> <label> [dist-dir]
set -euo pipefail

tag=${1:?usage: publish-assets.sh <tag> <label> [dist-dir]}
label=${2:?usage: publish-assets.sh <tag> <label> [dist-dir]}
dist_dir=${3:-dist}

repo_args=()
if [ -n "${GITHUB_REPOSITORY:-}" ]; then
    repo_args=(-R "$GITHUB_REPOSITORY")
fi

mkdir -p "$dist_dir"
cd "$dist_dir"

shopt -s nullglob
versioned=(tinyclient-"$label"-*)
if [ "${#versioned[@]}" -eq 0 ]; then
    echo "publish-assets.sh: no tinyclient-$label-* files in $dist_dir"
    exit 0
fi

for f in "${versioned[@]}"; do
    cp "$f" "tinyclient-${f#"tinyclient-$label-"}"
done

sha256sum tinyclient-* > new.sums

created=false
if ! gh release view "$tag" "${repo_args[@]}" >/dev/null 2>&1; then
    gh release create "$tag" "${repo_args[@]}" --title "$tag" --generate-notes
    created=true
fi

url=$(gh release view "$tag" "${repo_args[@]}" --json url --jq .url)

gh release download "$tag" "${repo_args[@]}" -p SHA256SUMS -O old.sums 2>/dev/null || touch old.sums
cat new.sums old.sums | awk '!seen[$2]++' | sort -k2 > SHA256SUMS
rm -f new.sums old.sums

gh release upload "$tag" "${repo_args[@]}" tinyclient-* SHA256SUMS --clobber

if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "created=$created" >> "$GITHUB_OUTPUT"
    echo "url=$url" >> "$GITHUB_OUTPUT"
fi

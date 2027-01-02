#!/usr/bin/env bash
# Sign a draft release with the release key, attach the signatures and the update
# manifest, and publish it. The release workflow runs this; it also works by hand.
#
#   scripts/sign-release.sh v0.1.0
#
# The key is the text of EDGE_RELEASE_KEY_PEM where that is set. Otherwise it is
# the file EDGE_RELEASE_KEY, by default ~/.schoolos-edge/release-key.pem.
set -euo pipefail

tag=${1:?usage: sign-release.sh <tag>}
key=${EDGE_RELEASE_KEY:-$HOME/.schoolos-edge/release-key.pem}
repo=rmhlabs/schoolos-edge
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [ -n "${EDGE_RELEASE_KEY_PEM:-}" ]; then
    key="$work/release-key.pem"
    (umask 077 && printf '%s\n' "$EDGE_RELEASE_KEY_PEM" > "$key")
    unset EDGE_RELEASE_KEY_PEM
elif [ ! -f "$key" ]; then
    echo "No release key: add the EDGE_RELEASE_KEY secret to the release environment, or put the key at $key" >&2
    exit 1
fi

committed=$(tr -d '[:space:]' < "$root/crates/edge/release.pub")
ours=$(openssl pkey -in "$key" -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \n')
[ "$committed" = "$ours" ] || { echo "The release key does not match release.pub" >&2; exit 1; }

gh release download "$tag" --repo "$repo" --dir "$work" --pattern 'schoolos-edge-*'
targets=""
for suffix in windows-x86_64.exe linux-x86_64; do
    file="$work/schoolos-edge-$suffix"
    (cd "$work" && shasum -a 256 -c "schoolos-edge-$suffix.sha256")
    openssl dgst -sha256 -binary "$file" > "$work/digest"
    signature=$(openssl pkeyutl -sign -inkey "$key" -rawin -in "$work/digest" | base64 | tr -d '\n')
    printf '%s\n' "$signature" > "$file.sig"
    sha=$(shasum -a 256 "$file" | cut -d' ' -f1)
    targets+="${targets:+,}\"${suffix%.exe}\":{\"url\":\"https://github.com/$repo/releases/download/$tag/schoolos-edge-$suffix\",\"sha256\":\"$sha\",\"signature\":\"$signature\"}"
done

channel="{\"version\":\"${tag#v}\",\"rollout_percent\":100,\"targets\":{$targets}}"
printf '{"channels":{"stable":%s,"beta":%s}}\n' "$channel" "$channel" > "$work/releases.json"
python3 -m json.tool "$work/releases.json" > /dev/null

gh release upload "$tag" --repo "$repo" --clobber "$work"/*.sig "$work/releases.json"
gh release edit "$tag" --repo "$repo" --draft=false --latest
echo "Published $tag."

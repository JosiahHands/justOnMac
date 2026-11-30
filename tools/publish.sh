#!/bin/bash
# Publishes run/justOnMac as a GitHub release. Only GitHub Actions runs this.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

if [ "${GITHUB_ACTIONS:-}" != "true" ]; then
    echo "Only GitHub Actions can publish releases. See the README." >&2
    exit 1
fi

# Prints the vX.X.X tags it's given. Finding none isn't an error.
versions() {
    grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' || true
}

if [ "$GITHUB_REF_TYPE" = "tag" ]; then
    tag="$GITHUB_REF_NAME"
elif [ -n "$(git tag --points-at HEAD | versions)" ]; then
    echo "This commit already has a version, so there's nothing to publish."
    exit 0
else
    latest="$(git tag --sort=version:refname | versions | tail -n 1)"
    if [ -z "$latest" ]; then
        tag="v0.1.0"
    else
        # Add one to the last number.
        tag="${latest%.*}.$((${latest##*.} + 1))"
    fi
fi

echo "Publishing $tag"
gh release create "$tag" run/justOnMac \
    --target "$GITHUB_SHA" --title "justOnMac $tag" --generate-notes

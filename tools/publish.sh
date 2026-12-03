#!/bin/bash
# Publishes the program, the app and the installer as a GitHub release. Only GitHub Actions runs this.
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
    tag="$(sed -n 's/^version = "\(.*\)"$/v\1/p' program/Cargo.toml)"
    if [ -n "$latest" ]; then
        # Add one to the last number, unless Cargo.toml has a higher version.
        next="${latest%.*}.$((${latest##*.} + 1))"
        tag="$(printf '%s\n' "$tag" "$next" | sort -V | tail -n 1)"
    fi
    if [ "$(versions <<< "$tag")" != "$tag" ] || [ -z "$tag" ]; then
        echo "The version in program/Cargo.toml isn't in the form X.X.X." >&2
        exit 1
    fi
fi

# Put this version's notes above GitHub's list of changes, if there are any.
notes=()
if head -n 1 program/release-notes.md 2>/dev/null | grep -qF " $tag:"; then
    notes=(--notes-file program/release-notes.md)
fi

echo "Publishing $tag"
gh release create "$tag" run/justOnMac.zip run/justOnMac program/install.sh \
    --target "$GITHUB_SHA" --title "justOnMac $tag" --generate-notes ${notes[@]+"${notes[@]}"}

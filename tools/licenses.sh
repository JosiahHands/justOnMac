#!/bin/bash
# Creates program/licenses.html, which is built into the program. It has the
# licenses for all the code in the program. Run this after changing LICENSE,
# Rust or a library. With --check, only checks that the file is up to date.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"

rust="$(rustc --print sysroot)/share/doc/rust"

# Adds a heading and a text file to the page.
section() {
    echo "<h2>$1</h2>"
    echo "<pre>"
    sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' "$2"
    echo "</pre>"
}

licenses() {
    echo '<!doctype html>'
    echo '<html lang="en"><head><meta charset="utf-8"><title>justOnMac licenses</title></head><body>'
    echo '<h1>justOnMac licenses</h1>'
    section "justOnMac" LICENSE
    for library in program/libs/rust/*/; do
        section "$(basename "$library")" "$library/LICENSE"
    done
    # The licenses that Rust's own notices, below, mention by name.
    for license in Apache-2.0 LLVM-exception MIT BSD-2-Clause Unicode-3.0; do
        section "Rust standard library: $license" "$rust/licenses/$license.txt"
    done
    echo '</body></html>'
    cat "$rust/COPYRIGHT-library.html"
}

if [ "${1:-}" = "--check" ]; then
    if ! licenses | cmp -s - program/licenses.html; then
        echo "program/licenses.html is out of date. Run tools/licenses.sh." >&2
        exit 1
    fi
else
    licenses > program/licenses.html
    echo "Updated program/licenses.html"
fi

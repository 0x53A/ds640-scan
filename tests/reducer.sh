#!/usr/bin/env bash
set -eu
dir=$(mktemp -d)
export REDUCER_FIXTURE="$dir/Mixed test.pdf"
export PDF_REDUCE_PYTHON="${PDF_REDUCE_PYTHON:-${XDG_DATA_HOME:-$HOME/.local/share}/pdf-image-reducer/venv/bin/python}"
"$PDF_REDUCE_PYTHON" tests/reducer.py create "$REDUCER_FIXTURE"
cargo test --locked reduce_mixed_pdf -- --ignored
"$PDF_REDUCE_PYTHON" tests/reducer.py check "$dir/Mixed test.reduced.pdf"
rm -- "$REDUCER_FIXTURE" "$dir/Mixed test.reduced.pdf"
rmdir "$dir"

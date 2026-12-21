#!/usr/bin/env bash
# Run in the project nix-shell on NixOS.
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release --locked
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
app="$data/pdf-image-reducer"
menus="$data/kio/servicemenus"
mkdir -p "$app" "$menus" "$data/applications"
uv venv --allow-existing --python 3.13 "$app/venv"
uv pip install --python "$app/venv/bin/python" pymupdf==1.26.7
install -m755 target/release/ds640-scan "$app/ds640-scan"
{
    echo '#!/usr/bin/env bash'
    printf 'export PDF_REDUCE_PYTHON=%q\n' "$app/venv/bin/python"
    if [[ -e /etc/NIXOS ]]; then
        printf 'export LD_LIBRARY_PATH=%q\n' "$LD_LIBRARY_PATH"
        printf 'export PATH=%q:"$PATH"\n' "$(dirname "$(command -v zenity)")"
    fi
    printf 'exec %q --reduce-pdf "$@"\n' "$app/ds640-scan"
} > "$app/reduce"
chmod +x "$app/reduce"
for type in service application; do
    dest="$data/applications/pdf-image-reducer.desktop"
    if [[ $type == service ]]; then dest="$menus/pdf-image-reducer.desktop"; fi
    template=$(<"desktop/$type.desktop.in")
    printf '%s\n' "${template//@launcher@/"$app/reduce"}" > "$dest"
done
chmod +x "$menus/pdf-image-reducer.desktop"
if command -v update-desktop-database >/dev/null; then update-desktop-database "$data/applications"; fi
if command -v kbuildsycoca6 >/dev/null; then kbuildsycoca6; fi

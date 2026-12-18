#!/bin/sh
# Installs kawaribanko from the latest GitHub release, then runs `kwb setup`.
#   curl -fsSL https://raw.githubusercontent.com/nomadoor/kawaribanko/main/install.sh | sh
# KWB_INSTALL_DIR changes where the programs go (default ~/.local/bin).
set -eu

repo="nomadoor/kawaribanko"
dir="${KWB_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) ;;
  *) echo "kawaribanko: only x86_64 Linux (and WSL) is built; build from source with cargo" >&2; exit 1 ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
url="https://github.com/$repo/releases/latest/download"
echo "kawaribanko: downloading $url/kawaribanko-x86_64-linux.tar.gz"
curl -fsSL "$url/kawaribanko-x86_64-linux.tar.gz" -o "$tmp/k.tar.gz"
curl -fsSL "$url/SHA256SUMS" -o "$tmp/SHA256SUMS"
(cd "$tmp" && grep ' kawaribanko-x86_64-linux.tar.gz$' SHA256SUMS | sed 's/kawaribanko-x86_64-linux.tar.gz/k.tar.gz/' | sha256sum -c -) >/dev/null
tar xzf "$tmp/k.tar.gz" -C "$tmp"

mkdir -p "$dir"
for f in kwb kwb-comfy kwb-claude kwb-winrun.exe; do
  install -m 755 "$tmp/kawaribanko/$f" "$dir/$f"
done
echo "kawaribanko: installed to $dir"
case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "kawaribanko: $dir is not on your PATH; add it (export PATH=\"$dir:\$PATH\")" ;;
esac

# Questions need a terminal; piped into sh, stdin is the script.
if [ -t 1 ] && { : < /dev/tty; } 2>/dev/null; then
  "$dir/kwb" setup < /dev/tty || true
else
  echo "kawaribanko: now run: kwb setup"
fi

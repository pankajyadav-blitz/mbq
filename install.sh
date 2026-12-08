#!/bin/sh
# Install mbq with your normal GitHub access (ssh, no token needed):
#   rm -rf /tmp/mbq-install && git clone -q --depth 1 -b release git@github.com:pankajyadav-blitz/mbq.git /tmp/mbq-install && sh /tmp/mbq-install/install.sh; rm -rf /tmp/mbq-install
# Or with the GitHub CLI:
#   gh release download -R pankajyadav-blitz/mbq -p install.sh -O - | sh
# Change the install dir with MBQ_INSTALL_DIR=/usr/local/bin
set -eu

repo="pankajyadav-blitz/mbq"
repo_url="${MBQ_REPO_URL:-git@github.com:${repo}.git}"
install_dir="${MBQ_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)" in
  Linux)  os_part="unknown-linux-musl" ;;
  Darwin) os_part="apple-darwin" ;;
  *) echo "mbq: unsupported OS $(uname -s) (on Windows run install.ps1 in PowerShell)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  x86_64 | amd64)  arch_part="x86_64" ;;
  arm64 | aarch64) arch_part="aarch64" ;;
  *) echo "mbq: unsupported CPU $(uname -m)" >&2; exit 1 ;;
esac
archive="mbq-${arch_part}-${os_part}.tar.gz"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# Retry network steps: a flaky connection shouldn't fail the install.
retry() {
  n=0
  until "$@"; do
    n=$((n + 1))
    if [ "$n" -ge 4 ]; then return 1; fi
    echo "mbq: retrying in $((n * 2))s…" >&2
    sleep $((n * 2))
  done
}

src="$(cd "$(dirname "$0")" 2>/dev/null && pwd || true)"
if [ -z "$src" ] || [ ! -f "$src/$archive" ]; then
  src="$tmp/release"
  if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
    echo "mbq: downloading the latest release with gh"
    mkdir -p "$src"
    retry gh release download -R "$repo" -D "$src" -p "$archive" -p "$archive.sha256" --clobber
    gh release view -R "$repo" --json tagName -q .tagName > "$src/VERSION" 2>/dev/null || true
  else
    echo "mbq: fetching the release branch from $repo_url"
    retry git clone -q --depth 1 -b release "$repo_url" "$src"
  fi
fi

version="$(cat "$src/VERSION" 2>/dev/null || echo unknown)"
echo "mbq: installing $archive ($version)"
expected="$(cut -d ' ' -f 1 "$src/$archive.sha256")"
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$src/$archive" | cut -d ' ' -f 1)"
else
  actual="$(shasum -a 256 "$src/$archive" | cut -d ' ' -f 1)"
fi
if [ "$expected" != "$actual" ]; then
  echo "mbq: checksum mismatch, aborting" >&2
  exit 1
fi

tar -xzf "$src/$archive" -C "$tmp"
mkdir -p "$install_dir"
install -m 755 "$tmp/mbq" "$install_dir/mbq"
echo "mbq: installed $install_dir/mbq"
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) echo "mbq: add $install_dir to your PATH, e.g. echo 'export PATH=\"$install_dir:\$PATH\"' >> ~/.zshrc" ;;
esac
"$install_dir/mbq" --version
if [ ! -f "$HOME/.metabase/env" ]; then
  echo "mbq: next, run 'mbq init' to log in (writes ~/.metabase/env, 0600)"
else
  echo "mbq: found ~/.metabase/env; run 'mbq doctor' to check, 'mbq catalog sync' to map every table, then plain 'mbq' for the workbench"
fi

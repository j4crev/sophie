#!/bin/sh
# Installs the latest `sophie` CLI & MCP server release.
#
#   curl -fsSL https://raw.githubusercontent.com/j4crev/sophie/main/install.sh | sh
#
# Options (environment variables):
#   SOPHIE_VERSION      a release tag such as v0.1.0 (default: latest)
#   SOPHIE_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
#   SOPHIE_GITHUB_REPO  GitHub owner/repo (default: j4crev/sophie)
#   SOPHIE_VERIFY       whether to check the release's build attestation,
#                       which needs the GitHub CLI (`gh`), signed in:
#                       "auto" (the default) checks when `gh` can, 1 always
#                       checks and fails without `gh`, 0 never checks
#
# The checksum below guards against a broken download. It comes from the
# same release as the archive, so it can't tell whether the release itself
# was tampered with; the attestation can.
set -eu

repo="${SOPHIE_GITHUB_REPO:-j4crev/sophie}"
version="${SOPHIE_VERSION:-latest}"
install_dir="${SOPHIE_INSTALL_DIR:-$HOME/.local/bin}"

os=$(uname -s)
arch=$(uname -m)
case "$os" in
  Linux) os_part="unknown-linux-musl" ;;
  Darwin) os_part="apple-darwin" ;;
  *) echo "sophie: unsupported OS: $os (build from source: cargo install --git https://github.com/${repo} sophie)" >&2; exit 1 ;;
esac
case "$arch" in
  x86_64 | amd64) arch_part="x86_64" ;;
  arm64 | aarch64) arch_part="aarch64" ;;
  *) echo "sophie: unsupported architecture: $arch (build from source: cargo install --git https://github.com/${repo} sophie)" >&2; exit 1 ;;
esac
target="${arch_part}-${os_part}"
asset="sophie-${target}.tar.gz"

if [ "$version" = "latest" ]; then
  base="https://github.com/${repo}/releases/latest/download"
else
  base="https://github.com/${repo}/releases/download/${version}"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

echo "sophie: downloading ${asset} (${version})"
curl -fsSL "${base}/${asset}" -o "${tmp}/${asset}"
curl -fsSL "${base}/${asset}.sha256" -o "${tmp}/${asset}.sha256"

expected=$(cut -d ' ' -f 1 "${tmp}/${asset}.sha256")
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "${tmp}/${asset}" | cut -d ' ' -f 1)
else
  actual=$(shasum -a 256 "${tmp}/${asset}" | cut -d ' ' -f 1)
fi
if [ "$expected" != "$actual" ]; then
  echo "sophie: checksum mismatch for ${asset}" >&2
  exit 1
fi

verify="${SOPHIE_VERIFY:-auto}"
if [ "$verify" = "auto" ]; then
  if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
    verify=1
  else
    verify=0
    echo "sophie: not checking the build attestation (it needs the GitHub CLI, signed in); set SOPHIE_VERIFY=1 to require it"
  fi
fi

if [ "$verify" = "1" ]; then
  if ! command -v gh >/dev/null 2>&1; then
    echo "sophie: SOPHIE_VERIFY=1 needs the GitHub CLI (https://cli.github.com)" >&2
    exit 1
  fi
  echo "sophie: verifying the build attestation"
  if ! gh attestation verify "${tmp}/${asset}" --repo "$repo" >/dev/null; then
    echo "sophie: ${asset} has no valid build attestation from ${repo}" >&2
    exit 1
  fi
fi

tar -xzf "${tmp}/${asset}" -C "$tmp"
mkdir -p "$install_dir"
install -m 755 "${tmp}/sophie" "${install_dir}/sophie"
echo "sophie: installed to ${install_dir}/sophie"

case ":$PATH:" in
  *":${install_dir}:"*) ;;
  *) echo "sophie: add ${install_dir} to your PATH" ;;
esac
"${install_dir}/sophie" --version
echo "sophie: run \`sophie init\` to install the background service and register MCP in detected coding agents"

#!/usr/bin/env bash
set -euo pipefail

case "$(dpkg --print-architecture)" in
  amd64)
    go_arch="amd64"
    go_sha256="dea9ca38a0b852a74e81c26134671af7c0fbe65d81b0dc1c5bfe22cf7d4c8858"
    ;;
  arm64)
    go_arch="arm64"
    go_sha256="c3fa6d16ffa261091a5617145553c71d21435ce547e44cc6dfb7470865527cc7"
    ;;
  *)
    echo "Unsupported architecture: $(dpkg --print-architecture)" >&2
    exit 1
    ;;
esac

archive="go1.24.0.linux-${go_arch}.tar.gz"
archive_path="$(mktemp)"
trap 'rm -f "$archive_path"' EXIT

curl --fail --location --retry 3 --output "$archive_path" "https://go.dev/dl/$archive"
echo "$go_sha256  $archive_path" | sha256sum --check --status
tar -C /usr/local -xzf "$archive_path"

#!/usr/bin/env bash
set -euo pipefail

version=v6.1.0
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    target=x86_64-unknown-linux-musl
    sha256=165dd7d694f4d5f776bf2e5ceadd03a4194f960e5d5a87a25645918c19c6692d
    ;;
  Linux-aarch64)
    target=aarch64-unknown-linux-musl
    sha256=9dc4cd6f98a54a64bf07de070fb104c531d9ddb59ab1a38e205b93b0851da0f0
    ;;
  Darwin-arm64)
    target=aarch64-apple-darwin
    sha256=dab87456ef2c5385a559c8ab8a22aa15f17edc39d53094ae39a36d50d9438ef6
    ;;
  *) echo "no cargo-codspeed release for $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

bin="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p "$bin"
download=$(mktemp "$bin/cargo-codspeed.XXXXXX")
trap 'rm -f "$download"' EXIT
url="https://github.com/CodSpeedHQ/codspeed-rust/releases/download/$version/cargo-codspeed-$target"
curl --fail --silent --show-error --location --output "$download" "$url"
printf '%s  %s\n' "$sha256" "$download" | shasum -a 256 --check
chmod +x "$download"
mv "$download" "$bin/cargo-codspeed"

#!/bin/sh
# Install plugcode: one command, one file.
#
#   curl -fsSL https://raw.githubusercontent.com/marciob/plugcode/main/install.sh | sh
#
# The script downloads the release binary for this system, checks its SHA-256, and puts it
# in ~/.local/bin (or in $PLUGCODE_DIR). It does not use sudo and it changes no other file.
set -eu

REPO="${PLUGCODE_REPO:-marciob/plugcode}"
DIR="${PLUGCODE_DIR:-$HOME/.local/bin}"
VERSION="${PLUGCODE_VERSION:-latest}"

case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-musl ;;
  *) echo "plugcode: this system is not supported: $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64 | aarch64) arch=aarch64 ;;
  x86_64 | amd64) arch=x86_64 ;;
  *) echo "plugcode: this processor is not supported: $(uname -m)" >&2; exit 1 ;;
esac
file="plugcode-$arch-$os"

if [ "$VERSION" = latest ]; then
  base="https://github.com/$REPO/releases/latest/download"
else
  base="https://github.com/$REPO/releases/download/$VERSION"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
echo "plugcode: downloading $file"
curl -fsSL "$base/$file" -o "$tmp/plugcode"
curl -fsSL "$base/$file.sha256" -o "$tmp/sum"

want="$(cut -d' ' -f1 < "$tmp/sum")"
if command -v sha256sum >/dev/null 2>&1; then
  got="$(sha256sum "$tmp/plugcode" | cut -d' ' -f1)"
else
  got="$(shasum -a 256 "$tmp/plugcode" | cut -d' ' -f1)"
fi
if [ "$want" != "$got" ]; then
  echo "plugcode: the SHA-256 of the download is wrong; nothing was installed" >&2
  exit 1
fi

mkdir -p "$DIR"
chmod +x "$tmp/plugcode"
mv "$tmp/plugcode" "$DIR/plugcode"
echo "plugcode: installed $("$DIR/plugcode" version) in $DIR"
case ":$PATH:" in
  *":$DIR:"*) ;;
  *) echo "plugcode: add $DIR to your PATH" ;;
esac
echo "plugcode: next, run: plugcode ui  (it makes the configuration file and opens the configuration page)"

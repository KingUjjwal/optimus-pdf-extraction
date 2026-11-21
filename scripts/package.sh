#!/usr/bin/env sh
# Packages the native Optimus desktop app as a portable tarball under dist/.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n 1)
if [ -z "$version" ]; then
    echo "Could not read the workspace version from Cargo.toml" >&2
    exit 1
fi

case "$(uname -s)" in
    Darwin) os=macos ;;
    Linux) os=linux ;;
    *) os=$(uname -s | tr '[:upper:]' '[:lower:]') ;;
esac
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    arm64 | aarch64) arch=aarch64 ;;
    *) arch=$(uname -m) ;;
esac

binary="$root/target/release/optimus"
if [ ! -f "$binary" ]; then
    echo "Missing $binary. Run: cargo build -p optimus-gpui --release" >&2
    exit 1
fi

name="Optimus-$version-$os-$arch"
stage="$root/dist/$name"
rm -rf "$stage"
mkdir -p "$stage"
cp "$binary" "$stage/optimus"
chmod +x "$stage/optimus"
cp "$root/README.md" "$root/optimus.toml" "$stage/"

cat > "$stage/README-PORTABLE.md" <<EOF
# Optimus $version ($os-$arch)

Portable build. Run \`optimus\` to start the native app, or
\`optimus <file.pdf>\` to open a document directly.

Configuration resolves in this order:

1. \`optimus.toml\` in the working directory or in \`\$XDG_CONFIG_HOME/Optimus/\`
2. \`OPTIMUS_LLM_*\` environment variables
3. \`\$XDG_DATA_HOME/Optimus/cache/config.json\` (saved from the in-app Settings screen)

\`optimus --self-test <file.pdf>\` runs the full pipeline headlessly.
EOF

archive="$root/dist/$name.tar.gz"
rm -f "$archive"
tar -C "$root/dist" -czf "$archive" "$name"
echo "Packaged $archive"

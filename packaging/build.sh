#!/usr/bin/env bash
# Builds what is handed out: one archive for each target, with a binary
# that needs no library of the system, its manual pages, the completion
# scripts, the systemd units and the licenses of what is linked in. Beside
# it goes a list of what the binary is made of (an SBOM, CycloneDX).
#
#   packaging/build.sh [--target TRIPLE]... [--out DIR]
#
#   --target   x86_64-unknown-linux-musl (the default) or
#              aarch64-unknown-linux-musl. Can be repeated. The target has
#              to be installed: rustup target add TRIPLE.
#   --out      where the archives go. Default: dist beside packaging.
#
# The same commit and the same toolchain make the same bytes: file times
# are those of the commit, and paths of this machine are not in the binary.
# Set SOURCE_DATE_EPOCH to use another time.

set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
targets=()
out="$root/dist"
while [ $# -gt 0 ]; do
    case "$1" in
        --target) targets+=("$2"); shift 2 ;;
        --out) out=$2; shift 2 ;;
        -h|--help) sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "build: unknown argument $1" >&2; exit 2 ;;
    esac
done
[ "${#targets[@]}" -gt 0 ] || targets=(x86_64-unknown-linux-musl)
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$root"

version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
: "${SOURCE_DATE_EPOCH:=$(git log -1 --format=%ct)}"
export SOURCE_DATE_EPOCH
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export CARGO_INCREMENTAL=0
# All targets are linked with the linker that comes with Rust: no C
# toolchain is needed, not even for the other architecture.
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export RUSTFLAGS="--remap-path-prefix=$root=/treadmill --remap-path-prefix=$cargo_home=/cargo"
target_dir=${CARGO_TARGET_DIR:-$root/target}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The manual pages and completions are written by the program itself, by
# one that runs on this machine.
echo "build: manual pages and completions"
cargo build --quiet --release --locked --package treadmill-cli
own="$target_dir/release/treadmill"
mkdir -p "$work/common/man" "$work/common/completions"
"$own" man-pages "$work/common/man"
gzip -9n "$work/common/man/"*.1
"$own" completions bash > "$work/common/completions/treadmill.bash"
"$own" completions zsh > "$work/common/completions/_treadmill"
"$own" completions fish > "$work/common/completions/treadmill.fish"

for target in "${targets[@]}"; do
    name="treadmill-$version-$target"
    echo "build: $name"
    cargo build --quiet --release --locked --package treadmill-cli --target "$target"
    tree="$work/$name"
    mkdir "$tree"
    install -m 0755 "$target_dir/$target/release/treadmill" "$tree/treadmill"
    cp -r "$work/common/." "$tree/"
    cp -r packaging/systemd packaging/sysusers packaging/tmpfiles "$tree/"
    cp README.md docs/guide/cli.md "$tree/"
    python3 packaging/third-party.py "$target" > "$tree/THIRD-PARTY.txt"
    python3 packaging/sbom.py "$target" > "$out/$name.cdx.json"
    # The standard library and its notices come from the same toolchain.
    cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" \
        "$tree/THIRD-PARTY-rust-library.html"
    cp LICENSE-MIT LICENSE-APACHE "$tree/"
    find "$tree" -type d -exec chmod 0755 {} +
    find "$tree" -type f ! -name treadmill -exec chmod 0644 {} +
    tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
        --format=ustar -C "$work" -cf - "$name" | gzip -9n > "$out/$name.tar.gz"
done

(cd "$out" && sha256sum -- treadmill-"$version"-*.tar.gz treadmill-"$version"-*.cdx.json > SHA256SUMS && cat SHA256SUMS)

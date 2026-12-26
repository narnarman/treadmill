#!/usr/bin/env bash
# Makes an RPM and a DEB out of each archive that packaging/build.sh made.
#
#   packaging/packages.sh [--dir DIR]
#
#   --dir   where the archives are and the packages go. Default: dist
#           beside packaging.
#
# Needs rpmbuild and dpkg-deb; both work for the other architecture too,
# since nothing is compiled. The same archive makes the same packages.
# SHA256SUMS is written anew, over the archives and the packages.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
dir="$here/../dist"
while [ $# -gt 0 ]; do
    case "$1" in
        --dir) dir=$2; shift 2 ;;
        -h|--help) sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "packages: unknown argument $1" >&2; exit 2 ;;
    esac
done
dir=$(cd "$dir" && pwd)
umask 022

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Lays the files of the archive $1 out under $2, the way both kinds of
# package have them.
stage() {
    local tree=$1 root=$2
    install -D -m 0755 "$tree/treadmill" "$root/usr/bin/treadmill"
    install -d "$root/usr/share/man/man1" "$root/usr/lib/systemd" "$root/usr/share/doc/treadmill"
    install -d -m 0750 "$root/etc/treadmill"
    install -m 0644 "$tree/man/"*.1.gz "$root/usr/share/man/man1/"
    cp -r "$tree/systemd/system" "$tree/systemd/user" "$root/usr/lib/systemd/"
    install -D -m 0644 "$tree/sysusers/treadmill.conf" "$root/usr/lib/sysusers.d/treadmill.conf"
    install -D -m 0644 "$tree/tmpfiles/treadmill.conf" "$root/usr/lib/tmpfiles.d/treadmill.conf"
    install -D -m 0644 "$tree/completions/treadmill.bash" \
        "$root/usr/share/bash-completion/completions/treadmill"
    install -D -m 0644 "$tree/completions/treadmill.fish" \
        "$root/usr/share/fish/vendor_completions.d/treadmill.fish"
    install -m 0644 "$tree/README.md" "$tree/cli.md" "$root/usr/share/doc/treadmill/"
}

licenses=(LICENSE-MIT LICENSE-APACHE THIRD-PARTY.txt THIRD-PARTY-rust-library.html)

shopt -s nullglob
archives=("$dir"/treadmill-*-unknown-linux-musl.tar.gz)
[ "${#archives[@]}" -gt 0 ] || { echo "packages: no archive in $dir; run packaging/build.sh" >&2; exit 2; }
made=()
for archive in "${archives[@]}"; do
    name=$(basename "$archive" .tar.gz)
    tar --extract --file "$archive" --directory "$work"
    tree="$work/$name"
    # The time of the archive is the time of everything made from it.
    SOURCE_DATE_EPOCH=$(stat --format=%Y "$tree/treadmill")
    export SOURCE_DATE_EPOCH
    rest=${name#treadmill-}
    machine=${rest%-unknown-linux-musl}
    machine=${machine##*-}
    version=${rest%-"$machine"-unknown-linux-musl}
    # A pre-release sorts before the release: 1.0.0-rc.1 is 1.0.0~rc.1.
    version=${version//-/\~}
    case "$machine" in
        x86_64) deb_arch=amd64 ;;
        aarch64) deb_arch=arm64 ;;
        *) echo "packages: no name for $machine" >&2; exit 2 ;;
    esac

    echo "packages: treadmill $version for $machine"
    root="$work/rpm-$machine"
    stage "$tree" "$root"
    install -D -m 0644 "$tree/completions/_treadmill" "$root/usr/share/zsh/site-functions/_treadmill"
    install -d "$root/usr/share/licenses/treadmill"
    for file in "${licenses[@]}"; do
        install -m 0644 "$tree/$file" "$root/usr/share/licenses/treadmill/"
    done
    find "$root" -exec touch --no-dereference --date="@$SOURCE_DATE_EPOCH" {} +
    rpmbuild -bb --quiet --target "$machine-linux" \
        --define "_topdir $work/rpmbuild-$machine" \
        --define "package_version $version" \
        --define "stage $root" \
        "$here/rpm/treadmill.spec"
    rpm_file="treadmill-$version-1.$machine.rpm"
    install -m 0644 "$work/rpmbuild-$machine/RPMS/$machine/$rpm_file" "$dir/$rpm_file"

    root="$work/deb-$machine"
    stage "$tree" "$root"
    install -D -m 0644 "$tree/completions/_treadmill" \
        "$root/usr/share/zsh/vendor-completions/_treadmill"
    for file in "${licenses[@]}"; do
        install -m 0644 "$tree/$file" "$root/usr/share/doc/treadmill/"
    done
    cat "$tree/LICENSE-MIT" > "$root/usr/share/doc/treadmill/copyright"
    printf '\nOr, at your choice, the Apache License, Version 2.0: LICENSE-APACHE here.\n' \
        >> "$root/usr/share/doc/treadmill/copyright"
    size=$(du --summarize --apparent-size --block-size=1024 "$root" | cut -f1)
    install -d "$root/DEBIAN"
    (cd "$root" && find usr -type f -print0 | LC_ALL=C sort --zero-terminated \
        | xargs --null md5sum) > "$root/DEBIAN/md5sums"
    sed -e "s/@VERSION@/$version-1/" -e "s/@ARCH@/$deb_arch/" -e "s/@SIZE@/$size/" \
        "$here/deb/control.in" > "$root/DEBIAN/control"
    install -m 0755 "$here/deb/postinst" "$here/deb/prerm" "$here/deb/postrm" "$root/DEBIAN/"
    find "$root" -exec touch --no-dereference --date="@$SOURCE_DATE_EPOCH" {} +
    deb_file="treadmill_$version-1_$deb_arch.deb"
    dpkg-deb --root-owner-group -Zxz --build "$root" "$dir/$deb_file" > /dev/null
    made+=("$name.cdx.json" "$rpm_file" "$deb_file")
done

(cd "$dir" && sha256sum -- "${archives[@]##*/}" "${made[@]}" > SHA256SUMS && cat SHA256SUMS)

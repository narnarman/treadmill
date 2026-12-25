#!/bin/sh
# Installs a package on a clean machine, runs a campaign with it, and
# removes it again. It changes the machine it runs on: run it in a container
# that is thrown away.
#
#   docker run --rm --volume "$PWD:/treadmill:ro" almalinux:9 \
#       /treadmill/packaging/install-test.sh /treadmill/dist/treadmill-….rpm

set -eu

package=$1
here=$(cd "$(dirname "$0")" && pwd)
. /etc/os-release
echo "install-test: $PRETTY_NAME, $(uname -m)"

case "$package" in
    *.rpm)
        # systemd first, as on a real machine: it makes the user.
        dnf install --assumeyes --quiet systemd
        dnf install --assumeyes --quiet "$package"
        remove() { dnf remove --assumeyes --quiet treadmill; }
        rpm --verify treadmill
        ;;
    *.deb)
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install --yes -qq systemd > /dev/null
        apt-get install --yes -qq "$package" > /dev/null
        remove() { apt-get purge --yes -qq treadmill > /dev/null; }
        ;;
    *) echo "install-test: what is $package?" >&2; exit 2 ;;
esac

# What the system services need is there, and closed to others.
is() { [ "$2" = "$3" ] || { echo "install-test: $1 is \"$2\", not \"$3\"" >&2; exit 1; }; }
is "the home of the user" "$(getent passwd treadmill | cut -d: -f6)" /var/lib/treadmill
is "the state directory" "$(stat -c '%U:%G %a' /var/lib/treadmill)" "treadmill:treadmill 750"
is "the settings directory" "$(stat -c '%U:%G %a' /etc/treadmill)" "root:root 750"
systemd-analyze verify /usr/lib/systemd/system/treadmill@.timer \
    /usr/lib/systemd/system/treadmill-run-all.service \
    /usr/lib/systemd/system/treadmill-watchdog@.timer

"$here/smoke.sh"

# A campaign outlives the package.
touch /var/lib/treadmill/kept
remove
is "the program after removal" "$(command -v treadmill || echo gone)" gone
[ -e /var/lib/treadmill/kept ] || { echo "install-test: the state went with the package" >&2; exit 1; }
echo "install-test: ok on $PRETTY_NAME"

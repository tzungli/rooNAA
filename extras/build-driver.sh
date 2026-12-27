#!/bin/bash
# Builds extras/built/genet-jumbo.ko.xz. Run it as root in a container with Ubuntu 26.04, because the
# compiler has to be the one that built the kernel. Usage: build-driver.sh WORKDIR
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); work=$(realpath -m "$1"); mkdir -p "$work/deb" "$work/hdr"
kernel=7.0.0-1024; pool=http://ports.ubuntu.com/ubuntu-ports/pool/main/l
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -yqq curl xz-utils gcc-aarch64-linux-gnu gcc make libelf-dev bc bison flex python3 kmod libssl-dev > /dev/null
for f in "linux-raspi/linux-headers-$kernel-raspi-realtime_$kernel.24_arm64.deb" "linux-raspi/linux-raspi-headers-${kernel}_$kernel.24_arm64.deb"; do
    deb=$work/deb/$(basename "$f")
    [ -s "$deb" ] || curl -fsSL -o "$deb" "$pool/$f"
    dpkg-deb -x "$deb" "$work/hdr"
done
shared=$work/hdr/usr/src/linux-raspi-headers-$kernel
headers=$work/hdr/usr/src/linux-headers-$kernel-raspi-realtime
# The helpers in the package are ARM programs
gcc -O2 -o "$headers/scripts/basic/fixdep" "$shared/scripts/basic/fixdep.c" -I"$shared/scripts/include"
(cd "$headers/scripts/mod" && gcc -O2 -I. -I"$shared/scripts/mod" -I"$shared/scripts/include" -o modpost "$shared"/scripts/mod/{modpost,file2alias,sumversion,symsearch}.c)
rm -rf "$work/mod"; cp -r "$here/genet-jumbo" "$work/mod"
make -C "$headers" ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- M="$work/mod" modules
aarch64-linux-gnu-strip --strip-debug "$work/mod/genet-jumbo.ko"
xz -9e --check=crc32 -c "$work/mod/genet-jumbo.ko" > "$here/built/genet-jumbo.ko.xz"
tar --sort=name --owner=0 --group=0 --mtime=2026-12-27 -C "$here" -cJf "$here/built/genet-jumbo-source.tar.xz" genet-jumbo

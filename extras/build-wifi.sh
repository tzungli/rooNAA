#!/bin/bash
# Builds extras/built/wifi.tar.xz: a static wpa_supplicant, and the drivers and firmware from the same
# packages as the card image. Run it as root in a container with Ubuntu 26.04.
# Usage: build-wifi.sh WORKDIR PKGDIR, where PKGDIR is WORK/pkg of image/build.sh.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); work=$(realpath -m "$1"); pkg=$(realpath "$2"); mkdir -p "$work/src" "$work/stage/firmware/brcm"
kernel=7.0.0-1024-raspi-realtime
export DEBIAN_FRONTEND=noninteractive
sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/ubuntu.sources
apt-get update -qq
apt-get install -yqq dpkg-dev gcc-aarch64-linux-gnu libc6-dev-arm64-cross make bison flex pkg-config xz-utils zstd > /dev/null
cd "$work/src"
[ -d wpa ] || { apt-get source -qq --download-only wpa; dpkg-source -x wpa_*.dsc wpa; }
[ -d libnl ] || { apt-get source -qq --download-only libnl3; dpkg-source -x libnl3_*.dsc libnl; }

export CC=aarch64-linux-gnu-gcc
if [ ! -f "$work/nl/lib/libnl-genl-3.a" ]; then
    # Keeps make from running the autotools again
    (cd libnl; touch aclocal.m4; sleep 1; find . -name Makefile.in -exec touch {} +; touch configure include/config.h.in lib/config.h.in 2>/dev/null || true
     ./configure --host=aarch64-linux-gnu --enable-static --disable-shared --disable-cli --prefix="$work/nl"; make -j"$(nproc)"; make install) > "$work/libnl.log" 2>&1
fi
cat > wpa/wpa_supplicant/.config <<C
CONFIG_DRIVER_NL80211=y
CONFIG_LIBNL32=y
CONFIG_TLS=internal
CONFIG_INTERNAL_LIBTOMMATH=y
CONFIG_CTRL_IFACE=y
CONFIG_BACKEND=file
CONFIG_NO_CONFIG_BLOBS=y
CONFIG_IEEE80211AC=y
CONFIG_NO_RANDOM_POOL=y
CONFIG_IEEE8021X_EAPOL=y
C
export CFLAGS="-Os -ffunction-sections -fdata-sections -I$work/nl/include/libnl3" LIBS="-lpthread -lm" PKG_CONFIG=false
export LDFLAGS="-static -Wl,--gc-sections -L$work/nl/lib"
make -C wpa/wpa_supplicant -j"$(nproc)" wpa_supplicant CONFIG_LIBNL3_ROUTE= > "$work/wpa.log" 2>&1
aarch64-linux-gnu-strip -o "$work/stage/wpa_supplicant" wpa/wpa_supplicant/wpa_supplicant

cd "$work"
find "$pkg/linux-modules-$kernel/usr/lib/modules/$kernel" -name '*.ko.zst' > modules.txt
for m in rfkill cfg80211 brcmutil brcmfmac brcmfmac-wcc brcmfmac-cyw bcm2835-mmc; do
    zstd -dqf "$(grep "/$m.ko.zst" modules.txt)" -o "stage/$m.ko"
done
fw=$(find "$pkg/linux-firmware-raspi" -name 'cyfmac43455-sdio-standard.bin*' | head -1)
echo "firmware: $fw"
copy() { case $1 in *.zst) zstd -dqf "$1" -o "$2" ;; *) cp -L "$1" "$2" ;; esac; }
copy "$fw" stage/firmware/brcm/brcmfmac43455-sdio.bin
copy "$(find "$pkg/linux-firmware-raspi" -name 'cyfmac43455-sdio.clm_blob*' | head -1)" stage/firmware/brcm/brcmfmac43455-sdio.clm_blob
copy "$(find "$pkg/linux-firmware-raspi" -name 'brcmfmac43455-sdio.txt*' | head -1)" stage/firmware/brcm/brcmfmac43455-sdio.txt
apt-get download -qq wireless-regdb; dpkg-deb -x wireless-regdb_*.deb regdb
cp -L "$(find regdb -name 'regulatory.db-*upstream' -o -name regulatory.db | sort | tail -1)" stage/firmware/regulatory.db
cp -L "$(find regdb -name 'regulatory.db.p7s-*upstream' -o -name regulatory.db.p7s | sort | tail -1)" stage/firmware/regulatory.db.p7s
tar --sort=name --owner=0 --group=0 --mtime=2026-12-27 -C stage -c . | xz -9e --check=crc32 > "$here/built/wifi.tar.xz"

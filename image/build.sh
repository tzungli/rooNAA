#!/bin/bash
# Builds the card image on Linux, without root rights.
# Needs: curl dpkg-deb xz zstd kmod cpio mtools dosfstools python3 cargo with aarch64-unknown-linux-musl gcc-aarch64-linux-gnu
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
work=${WORK:-$here/work}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
kernel=7.0.0-1024-raspi-realtime
mkdir -p "$work/deb" "$work/out"

# Ubuntu's kernel and firmware for the Raspberry Pi, fixed by checksum
while read -r sum path; do
    [ -n "$sum" ] || continue
    name=$(basename "$path"); name=${name%%_*}
    file=$work/deb/$name.deb
    echo "$sum  $file" | sha256sum -c --status 2>/dev/null || curl -fsSL -o "$file" "https://ports.ubuntu.com/ubuntu-ports/$path"
    echo "$sum  $file" | sha256sum -c --quiet
    [ -d "$work/pkg/$name" ] || { mkdir -p "$work/pkg/$name"; dpkg-deb -x "$file" "$work/pkg/$name"; }
done < "$here/packages.txt"

# The compiler believes that every Cortex-A72 has instructions for AES and SHA, but the one of the
# Raspberry Pi 4 lacks them and the program would be ended (0.5.0 was). Libraries still use them where
# they find them. The C compiler is for the encryption library (ring) only
(cd "$root" && CC_aarch64_unknown_linux_musl=aarch64-linux-gnu-gcc RUSTFLAGS="-C linker=rust-lld -C target-cpu=cortex-a72 -C target-feature=-aes,-sha2" cargo build --release --target aarch64-unknown-linux-musl)
program=$root/target/aarch64-unknown-linux-musl/release/roona

mods=$work/pkg/linux-modules-$kernel
[ -e "$mods/lib" ] || ln -s usr/lib "$mods/lib"
[ -e "$mods/usr/lib/modules/$kernel/modules.dep.bin" ] || depmod -b "$mods" "$kernel"

ram=$(mktemp -d "$work/ram.XXXXXX")
mkdir -p "$ram"/{bin,etc,proc,sys,dev,lib/modules/$kernel}
cp "$work/pkg/busybox-static/usr/bin/busybox" "$program" "$ram/bin/"
ln -s busybox "$ram/bin/sh"
install -m 755 "$here/init" "$ram/init"
install -m 755 "$here/network" "$here/dhcp" "$ram/etc/"
{ cat "$here/modules"; [ -z "${EXTRA_MODULES:-}" ] || tr ' ' '\n' <<< "$EXTRA_MODULES"; } > "$ram/etc/modules"
{ echo snd_usb_audio; echo snd-dummy; echo snd-aloop; echo dwc2; echo libcomposite; echo usb_f_uac2; cat "$ram/etc/modules"; } | while read -r m; do
    modprobe -d "$mods" -S "$kernel" --show-depends "$m" | awk '$1 == "insmod" {print $2}'
done | sort -u | while read -r f; do
    # busybox cannot read compressed modules
    to=$ram/lib/modules/$kernel/$(basename "$f" .zst)
    zstd -dqf "$f" -o "$to"
done
cp "$mods/usr/lib/modules/$kernel"/modules.{builtin,order,builtin.modinfo} "$ram/lib/modules/$kernel/"
depmod -b "$ram" "$kernel"
(cd "$ram" && find . -print0 | LC_ALL=C sort -z | cpio --null -o -H newc --owner 0:0 --quiet) | zstd -19 -q -T0 -f -o "$work/out/initrd.img"

# Boot partition: FAT32 from 1 MiB on, 256 MiB
img=$work/out/rooNAA-$version.img
fat=$work/out/boot.fat
rm -f "$img" "$fat"
truncate -s 256M "$fat"
mkfs.vfat -F 32 -s 1 -n ROONAA "$fat" > /dev/null
export MTOOLS_SKIP_CHECK=1
put() { mcopy -i "$fat" -o "$@"; }
fw=$work/pkg/linux-firmware-raspi/usr/lib/linux-firmware-raspi
dt=$mods/usr/lib/firmware/$kernel/device-tree
cp "$work/pkg/linux-image-$kernel/boot/vmlinuz-$kernel" "$work/out/vmlinuz"
echo "rooNAA $version" > "$work/out/roona.id"
cat > "$work/out/LICENSES.txt" <<T
rooNAA $version contains:
- Linux $kernel and BusyBox 1.37 (with glibc, GNU LGPL version 2.1), GNU GPL version 2
- Raspberry Pi boot firmware, see below
- the program rooNAA with the parts listed below

The source of all parts from Ubuntu is in rooNAA-$version-sources.tar, next to this image at
https://github.com/tzungli/rooNAA/releases/tag/v$version

T
{
    cat "$root/LICENSES-program.txt"
    printf '\n\nThe screen uses Noto Sans CJK TC, (c) 2014-2021 Adobe (http://www.adobe.com/), reduced to what the screen needs:\n\n'
    cat "$root/assets/OFL.txt" "$root/extras/LICENSES.txt"
    printf '\n\n'
    xz -dc "$root/extras/built/spotify-licenses.txt.xz"
    printf '\n\n--- BusyBox ---\n\n'
    cat "$work/pkg/busybox-static/usr/share/doc/busybox-static/copyright"
    printf '\n\n--- Linux ---\n\n'
    cat "$work/pkg/linux-modules-$kernel/usr/share/doc/linux-modules-$kernel/copyright"
    printf '\n\n--- Raspberry Pi firmware ---\n\n'
} >> "$work/out/LICENSES.txt"
cat "$work/pkg/linux-firmware-raspi/usr/share/doc/linux-firmware-raspi/copyright" >> "$work/out/LICENSES.txt"
put "$here/config.txt" "$here/cmdline.txt" "$work/out"/{vmlinuz,initrd.img,roona.id,LICENSES.txt} ::
put "$fw"/{start4.elf,fixup4.dat} "$dt"/broadcom/{bcm2711-rpi-4-b,bcm2712-rpi-5-b,bcm2712d0-rpi-5-b}.dtb ::
mmd -i "$fat" ::overlays
for o in overlay_map.dtb disable-wifi.dtbo disable-wifi-pi5.dtbo disable-bt.dtbo disable-bt-pi5.dtbo bcm2712d0.dtbo dwc2.dtbo; do
    [ ! -e "$dt/overlays/$o" ] || put "$dt/overlays/$o" ::overlays
done

python3 - "$img" "$fat" <<'P'
import os, struct, sys
img, fat = sys.argv[1:]
start, size = 2048, os.path.getsize(fat) // 512
mbr = bytearray(512)
mbr[440:444] = b"rNA1"
mbr[446:462] = struct.pack("<B3sB3sII", 0x80, b"\xfe\xff\xff", 0x0C, b"\xfe\xff\xff", start, size)
mbr[510:512] = b"\x55\xaa"
with open(img, "wb") as o, open(fat, "rb") as f:
    o.write(mbr)
    o.seek(start * 512)
    while block := f.read(1 << 20):
        o.write(block)
P
python3 - "$program" "$work/out/rooNAA-$version.roona" <<'P'
import struct, sys, zlib
p = open(sys.argv[1], "rb").read()
open(sys.argv[2], "wb").write(b"ROONA-UPDATE-1\n\0" + struct.pack("<II", len(p), zlib.crc32(p)) + p)
P
xz -T0 -6 -k -f "$img"
rm -f "$fat"
(cd "$work/out" && sha256sum "rooNAA-$version.img.xz" "rooNAA-$version.roona" > SHA256SUMS.txt)
ls -l "$work/out"

#!/bin/bash
# Builds extras/built/spotify-runtime.tar.xz: the libraries of an ordinary Linux that Spotify's
# Soloist needs. Soloist itself is not in it and must never be: Spotify does not allow to pass it on.
# Needs: curl dpkg-deb xz python3. The result only changes with extras/spotify-packages.txt.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=${WORK:-$here/work}/spotify
mkdir -p "$work/deb"
rm -rf "$work/pkg" "$work/root"
mkdir -p "$work/pkg" "$work/root"
while read -r sum path; do
    file=$work/deb/$(basename "$path")
    echo "$sum  $file" | sha256sum -c --status 2>/dev/null || curl -fsSL -o "$file" "https://ports.ubuntu.com/ubuntu-ports/$path"
    echo "$sum  $file" | sha256sum -c --quiet
    dpkg-deb -x "$file" "$work/pkg"
done < "$here/spotify-packages.txt"

lib=usr/lib/aarch64-linux-gnu
root=$work/root
mkdir -p "$root"/{etc/pulse,etc/ssl/certs,usr/share/doc} "$root/$lib/pulseaudio"
ln -s usr/lib "$root/lib"
ln -s aarch64-linux-gnu/ld-linux-aarch64.so.1 "$root/usr/lib/ld-linux-aarch64.so.1"
for l in libc.so.6 libm.so.6 libmvec.so.1 libdl.so.2 libpthread.so.0 librt.so.1 libresolv.so.2 libutil.so.1 libanl.so.1 ld-linux-aarch64.so.1 \
    libnss_files.so.2 libnss_dns.so.2 libatomic.so.1 libgcc_s.so.1 libstdc++.so.6 libasound.so.2 libpulse.so.0 libdbus-1.so.3 libsystemd.so.0 libsndfile.so.1 \
    libasyncns.so.0 libapparmor.so.1 libX11.so.6 libX11-xcb.so.1 libxcb.so.1 libXau.so.6 libXdmcp.so.6 libFLAC.so.14 libvorbis.so.0 \
    libvorbisenc.so.2 libogg.so.0 libopus.so.0 libmpg123.so.0 libmp3lame.so.0 libz.so.1 libssl.so.3 libcrypto.so.3; do
    install -m 755 "$work/pkg/$lib/$l" "$root/$lib/$l"
done
cp -a "$work/pkg/usr/share/alsa" "$root/usr/share/alsa"
install -m 755 "$work/pkg/$lib/pulseaudio"/libpulsecommon-*.so "$root/$lib/pulseaudio/"
find "$work/pkg/usr/share/ca-certificates/mozilla" -name '*.crt' -print0 | LC_ALL=C sort -z | xargs -0 cat > "$root/etc/ssl/certs/ca-certificates.crt"
printf 'autospawn = no\nenable-shm = no\nenable-memfd = no\n' > "$root/etc/pulse/client.conf"
echo 'hosts: files dns' > "$root/etc/nsswitch.conf"
echo '127.0.0.1 localhost' > "$root/etc/hosts"
echo 'spotify:x:990:990::/data:/' > "$root/etc/passwd"
echo 'spotify:x:990:' > "$root/etc/group"

to=$here
tar -C "$root" --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 --exclude=./usr/share/doc -c . | xz -9e --check=crc32 > "$to/built/spotify-runtime.tar.xz"
{
    echo "For Spotify Connect, rooNAA contains these unchanged libraries of Ubuntu 26.04. They are only used while"
    echo "it is switched on. Spotify's own program Soloist is not part of rooNAA. The source of every package:"
    echo
    while read -r _ path; do
        d=${path%/*}
        f=$(basename "$path" .deb)
        echo "${f%%_*} $(cut -d_ -f2 <<< "$f"): https://launchpad.net/ubuntu/+source/${d##*/}"
    done < "$here/spotify-packages.txt"
    for p in $(sed 's|.*/||; s|_.*||' "$here/spotify-packages.txt"); do
        c=$work/pkg/usr/share/doc/$p/copyright
        [ -e "$c" ] && ! [ -L "$c" ] || continue
        printf '\n\n===== %s\n\n' "$p"
        cat "$c"
    done
} | xz -9e --check=crc32 > "$to/built/spotify-licenses.txt.xz"
ls -l "$to/built"

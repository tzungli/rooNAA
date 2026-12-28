#!/bin/bash
# Collects the source of all parts from Ubuntu that are in the card image and in the program, as their
# licences ask for: extras/sources.sh <work folder> <result.tar>
# Needs: curl dpkg-deb python3
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd); mkdir -p "$1/deb" "$1/sources"; work=$(realpath "$1"); out=$(realpath -m "$2")
pool=https://ports.ubuntu.com/ubuntu-ports

# Older versions are only at Launchpad
fetch() { # file path package version
    curl -fsSL --retry 3 -o "$1" "$pool/$2" 2>/dev/null ||
        curl -fsSL --retry 3 -o "$1" "https://launchpad.net/ubuntu/+archive/primary/+sourcefiles/$3/$4/$(basename "$2")"
}
get() { # checksum file address
    echo "$1  $2" | sha256sum -c --status 2>/dev/null || curl -fsSL --retry 3 -o "$2" "$3"
    echo "$1  $2" | sha256sum -c --quiet
}

{
    while read -r sum path; do
        file=$work/deb/$(basename "$path")
        get "$sum" "$file" "$pool/$path" < /dev/null
        source=$(dpkg-deb -f "$file" Source); version=$(dpkg-deb -f "$file" Version)
        case "$source" in *\(*) version=${source#*\(}; version=${version%\)};; esac
        dir=$(dirname "$path")
        echo "$dir/${dir##*/}_${version#*:}.dsc"
    done < <(cat "$root/image/packages.txt" "$root/extras/spotify-packages.txt")
    # Inside wpa_supplicant (extras/build-wifi.sh) and inside BusyBox
    cat "$root/extras/more-sources.txt"
} | sort -u > "$work/list"

cd "$work/sources"
while read -r path; do
    dsc=$(basename "$path")
    package=${dsc%%_*}; version=${dsc#*_}; version=${version%.dsc}
    [ -s "$dsc" ] || fetch "$dsc" "$path" "$package" "$version"
    awk '/^Checksums-Sha256:/ {on = 1; next} /^[^ ]/ {on = 0} on {print $1, $3}' "$dsc" | while read -r sum name; do
        echo "$sum  $name" | sha256sum -c --status 2>/dev/null || fetch "$name" "$(dirname "$path")/$name" "$package" "$version" < /dev/null
        echo "$sum  $name" | sha256sum -c --quiet
    done
    echo "$dsc"
done < "$work/list"
sha256sum -- * > ../SHA256SUMS; mv ../SHA256SUMS .
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf "$out" -C "$work" sources

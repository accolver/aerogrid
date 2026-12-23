#!/usr/bin/env bash
# Run in the offline package container, beside the vendored source snapshot.
set -euo pipefail
[[ $EUID != 0 && $CARGO_NET_OFFLINE == true ]]
src=$PWD/aerogrid-0.2.0
recipe=$src/packaging/linux
root=$PWD/extracted
mkdir "$root"
validate_package() {
    [[ ${#package[@]} == 1 && -f ${package[0]} && -s ${package[0]} && ! -L ${package[0]} ]]
}

case "$1" in
    debian)
        cp -r "$recipe/debian" "$src/"
        (cd "$src" && dpkg-buildpackage -us -uc -b)
        package=(aerogrid_0.2.0-1_amd64.deb)
        validate_package
        dpkg-deb -R "${package[0]}" "$root"
        # --no-enable guards enablement with a previous-installation check.
        grep -Eq 'deb-systemd-helper --user debian-installed .*aerospace-rs\.service' \
            "$root/DEBIAN/postinst"
        ;;
    fedora)
        mkdir -p rpmbuild/SOURCES
        mv source.tar.gz rpmbuild/SOURCES/v0.2.0.tar.gz
        rpmbuild --define "_topdir $PWD/rpmbuild" -bb "$recipe/aerogrid.spec"
        package=(rpmbuild/RPMS/x86_64/aerogrid-0.2.0-*.x86_64.rpm)
        validate_package
        rpm2cpio "${package[0]}" |
            (cd "$root" && cpio -id --no-absolute-filenames)
        ;;
    arch)
        cp "$recipe/PKGBUILD" .
        mv source.tar.gz aerogrid-0.2.0.tar.gz
        makepkg --noconfirm
        package=(aerogrid-0.2.0-1-x86_64.pkg.tar.zst)
        validate_package
        bsdtar -xf "${package[0]}" -C "$root"
        ;;
    *) exit 2 ;;
esac

check_file() {
    local file=$root/usr/$1
    [[ -f $file && ! -L $file && $(stat -c %a "$file") == "$2" ]]
    if [[ $# == 3 ]]; then
        cmp "$file" "$src/$3"
    fi
    echo "Verified /usr/$1"
}

for bin in aerospace aerospaced; do
    check_file "bin/$bin" 755
    dynamic=$(readelf -d "$root/usr/bin/$bin")
    [[ $dynamic == *NEEDED* && $dynamic != *libxcb* && $dynamic != *libxkbcommon* ]]
done
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$src/Cargo.toml")
[[ -n $version ]]
[[ $("$root/usr/bin/aerospace" --version) == "aerospace CLI client version: $version" ]]
[[ $("$root/usr/bin/aerospaced" --version) == "aerospaced $version" ]]
check_file share/xsessions/aerospace.desktop 644 packaging/linux/aerospace.desktop
check_file lib/systemd/user/aerospace-rs.service 644 packaging/linux/aerospace-rs.service
for file in metadata.json compat.js protocol.js extension.js; do
    check_file "share/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/$file" 644 "bridges/gnome-shell/$file"
done
for file in metadata.json contents/ui/main.qml; do
    check_file "share/kwin/scripts/aerospace-rs/$file" 644 "bridges/kwin-plasma6/$file"
done

# Keep binary output separate from build logs, only after all checks pass.
if [[ ${2:-} == --export ]]; then
    cat "${package[0]}" >&3
fi

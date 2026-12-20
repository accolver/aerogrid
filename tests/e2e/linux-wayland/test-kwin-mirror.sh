#!/bin/sh
# Exercise the image's actual RUN command without Docker, network or host APT.
set -eu
image=$(dirname "$0")/Containerfile.kwin-66
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
sed -n '/^RUN /,/^    DEBIAN_FRONTEND=/p' "$image" |
    sed -e '1s/^RUN //' -e 's|/var/lib/apt/lists|./lists|g' \
        -e 's|/tmp/update.log|./update.log|g' -e '$s/\\$//' > "$tmp/run"
cd "$tmp"
mkdir lists
cat > apt-get <<'EOF'
#!/bin/sh
set -eu
echo "$1" >> calls
case "$*" in
    'update --error-on=any')
        test "$LC_ALL" = C
        test ! -e lists/stale
        touch lists/stale
        if [ "$(grep -c update calls)" -le "$failures" ]; then
            echo "$diagnostic" >&2
            echo 'E: Some index files failed to download. They have been ignored, or old ones used instead.' >&2
            exit 100
        fi ;;
    'install -y --no-install-recommends') exit "$install_status" ;;
    *) exit 99 ;;
esac
EOF
cat > sleep <<'EOF'
#!/bin/sh
echo "delay:$1" >> calls
EOF
chmod +x apt-get sleep
export PATH="$PWD:$PATH"
check() {
    : > calls
    rm -f lists/stale
    status=0
    diagnostic="$1" failures="$2" install_status="$3" sh run >log 2>&1 || status=$?
    actual="$status $(paste -sd ' ' calls)"
    if [ "$actual" != "$4" ]; then
        cat log >&2
        echo "expected '$4', got '$actual'" >&2
        exit 1
    fi
}
fetch='E: Failed to fetch http://archive.ubuntu.com/ubuntu/dists/resolute-updates/main/binary-amd64'
size="$fetch/Packages.gz  File has unexpected size (1221532 != 1221553). Mirror sync in progress?"
check '' 0 0 '0 update install'
check "$size [IP: 91.189.91.82 80]" 1 0 '0 update delay:10 update install'
check "$fetch/Packages.xz  404  Not Found" 2 0 '0 update delay:10 update delay:10 update install'
check "$size" 3 0 '1 update delay:10 update delay:10 update'
check '' 0 100 '100 update install'
check "$fetch/Packages.gz  Hash Sum mismatch" 1 0 '1 update'
check "$fetch/InRelease  404  Not Found" 1 0 '1 update'
check "$fetch/Packages.gz  403  Forbidden" 1 0 '1 update'
check "$size
$fetch/Packages.xz  Hash Sum mismatch" 1 0 '1 update'
check "$size
E: The repository is not signed." 1 0 '1 update'
check "$size
W: GPG error: invalid signature" 1 0 '1 update'

#!/usr/bin/env bash
set -euo pipefail

binary=$(cargo test --locked -p aero-ipc --lib --features server --no-run --message-format=json |
    python3 -c 'import json, sys
binary, = (a["executable"] for a in map(json.loads, sys.stdin)
           if a.get("executable") and a["target"]["name"] == "aero_ipc")
print(binary)')
image=ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18
# Keep PID 1 independent: a completed listener must not kill the client exec.
cid=$(docker run -d --rm --user 20001:20001 --cap-drop ALL --security-opt no-new-privileges \
    --network none --read-only --pids-limit 32 \
    --tmpfs /fixture:rw,nosuid,nodev,noexec,size=1m,mode=0750,uid=20001,gid=20001 \
    --mount "type=bind,src=$binary,dst=/probe,readonly" "$image" sleep 90)
trap 'docker rm -f "$cid" >/dev/null' EXIT

probe=(/probe --exact server::peer_identity::mutual_uid --nocapture)
run_probe() {
    local role=$1 output status=0
    shift
    output=$(docker exec -e "AERO_PEER_FIXTURE=$role" "$@") || status=$?
    printf '%s\n' "$output"
    if (( status != 0 )); then return "$status"; fi
    # libtest exits successfully even when the exact filter matches nothing.
    grep -Fq "$role:" <<<"$output"
}
run_probe owner "$cid" "${probe[@]}" &
owner=$!
run_probe foreign --user 20002:20001 "$cid" \
    timeout 40 sh -ec 'until test -f /fixture/ready; do sleep 0.05; done; exec "$@"' sh \
    "${probe[@]}"
wait "$owner"

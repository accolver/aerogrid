# KWin 6.6 native recovery

[KWin 6.6 native recovery](../../../.github/workflows/kwin-66.yml) runs the same
GTK fixture as the Debian 13 KWin 6.3 job, using Ubuntu 26.04 LTS packages.
The image pins the Ubuntu base; apt takes release updates. Each job prints
the KWin, Qt Core and GTK introspection package versions and requires the
running compositor to report `6.6.x`.

For [#173](https://github.com/accolver/aerogrid/issues/173), the unchanged
[`ef65b04` rerun](https://github.com/accolver/aerogrid/actions/runs/49893763103/job/156097200866)
passed the image build and `windowAdded` recovery checks. During Ubuntu
mirror synchronization, the build retries a Packages index 404 or reported
size skew twice, ten seconds apart, fetching fresh signed metadata each time.
Package installation runs once. Run `sh tests/e2e/linux-wayland/test-kwin-mirror.sh`
to check the retry bounds and failure paths offline.

| Mode | Adoption check |
| --- | --- |
| `0` | Start the bridge first, then map two windows (`windowAdded`). |
| `1` | Map both windows before enabling the script; retain their original UUIDs. |

Each case starts a new virtual display and session bus. The independent KWin
observer checks frame partitioning with 8 px gaps and original skip flags.
The test unloads and reloads the bridge twice with both clients hidden, checks
fresh journal and native evidence, switches back to verify focus, then hides
again and kills the daemon. Require `both original frames restored after SIGKILL`
in both job logs. These are script replacements, not compositor restarts.

### Evidence for [#31](https://github.com/accolver/aerogrid/issues/31)

At `3b0c42f`, both modes passed locally on KWin **6.6.4**, Qt **6.10.2**
and GTK **3.24.52**. The test used temporary amd64 packages checked against
Ubuntu's signed `resolute` release indexes. The host supplied the private
session bus and harness Python; the fixture interpreter and KWin ran through
the extracted Ubuntu loader. This run verifies native behavior, not the
Docker build, package installation scripts or hosted sandbox.

### Container replay

From the repository root on Linux x86-64 with Docker:

```bash
set -eu
cargo build --locked --bin aerogrid-daemon --bin aerogrid
docker build -t aerogrid-kwin-66 - < tests/e2e/linux-wayland/Containerfile.kwin-66
for mode in 0 1; do
    docker run --rm --network none --cap-drop ALL --security-opt no-new-privileges \
        --read-only --tmpfs /tmp:rw,nosuid,nodev,mode=1777 \
        -e AEROGRID_KWIN_EXISTING="$mode" \
        -v "$PWD/tests/e2e:/workspace/tests/e2e:ro" \
        -v "$PWD/target/debug/aerogrid-daemon:/workspace/target/debug/aerogrid-daemon:ro" \
        -v "$PWD/target/debug/aerogrid:/workspace/target/debug/aerogrid:ro" \
        aerogrid-kwin-66
done
```

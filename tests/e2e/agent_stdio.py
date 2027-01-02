"""Check an installed CLI and its actual sibling host, without a desktop."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def main():
    cli = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        env = dict(os.environ, HOME=tmp, XDG_CONFIG_HOME=tmp, USERPROFILE=tmp, APPDATA=tmp)
        path = home / "agent test.toml"
        path.write_bytes(b"config-version = 2\n")

        def invoke(*args, payload="", expected=0):
            result = subprocess.run(
                [cli, *args], input=payload, text=True, encoding="utf-8",
                capture_output=True, env=env, timeout=15,
            )
            assert result.returncode == expected, (result.stderr, result.stdout)
            return [json.loads(line) for line in result.stdout.splitlines()]

        options = ["--allow-config-write", "--config-path", str(path)]
        doc, = invoke("agent", *options, "read")
        assert doc["toml"] == "config-version = 2\n"
        invalid, = invoke("agent", "validate", payload="invalid =", expected=2)
        assert invalid["errors"] and not invalid["valid"]
        false, = invoke("agent", "call", "aerogrid_false", payload="{}", expected=1)
        assert false["exitCode"] == 1

        def rpc(method, **kwargs):
            return json.dumps(dict(jsonrpc="2.0", method=method, **kwargs)) + "\n"

        stream = rpc("initialize", id=1, params={
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "1"},
        })
        stream += rpc("notifications/initialized")
        stream += rpc("tools/list", id=2)
        stream += rpc("tools/call", id=3, params={
            "name": "aerogrid_config_edit",
            "arguments": {
                "revision": doc["revision"], "toml": doc["toml"] + "# edited\n",
                "apply": True,
            },
        })
        hello, listing, result = invoke("mcp", *options, payload=stream)
        assert hello["result"]["serverInfo"]["name"] == "aerogrid"
        names = {tool["name"] for tool in listing["result"]["tools"]}
        assert "aerogrid_config_edit" in names and "aerogrid_close" not in names
        assert result["result"]["structuredContent"]["applied"]
        assert path.read_bytes() == (doc["toml"] + "# edited\n").encode("utf-8")


if __name__ == "__main__":
    main()

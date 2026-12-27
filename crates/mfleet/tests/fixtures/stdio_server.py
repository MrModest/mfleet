import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path


mode = sys.argv[1]
secret = os.environ.get("TEST_TOKEN", "")
print(f"fixture stderr {secret}", file=sys.stderr, flush=True)

if mode == "early":
    sys.exit(7)

if mode == "hang":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
    Path("pids").write_text(f"{os.getpid()} {child.pid}\n")
    time.sleep(120)

if mode == "detached":
    # Hold the stderr pipe open after the MCP server exits. The test releases
    # the helper, with the loop limit as a fallback if the test is interrupted.
    subprocess.Popen(
        [sys.executable, "-c", """
from pathlib import Path
import time
for _ in range(160):
    if Path('detach-release').exists():
        break
    time.sleep(0.05)
"""],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        start_new_session=True,
    )

for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    response = {"jsonrpc": "2.0", "id": request["id"]}
    method = request["method"]
    if method == "initialize":
        response["result"] = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "stdio fixture", "version": "1"},
        }
    elif method == "tools/list":
        response["result"] = {
            "tools": [{
                "name": secret if mode == "access-secret-name" else "stdio_echo",
                "description": f"Echo over stdio. {secret}",
                "inputSchema": {"type": "object"},
            }]
        }
    elif method == "tools/call" and mode == "access-echo":
        message = request["params"]["arguments"]["message"]
        print(f"fixture echoed {message}", file=sys.stderr, flush=True)
        response["result"] = {"content": [{"type": "text", "text": message}]}
    elif method == "tools/call" and mode == "crash":
        print(f"tool request crashed {secret}", file=sys.stderr, flush=True)
        sys.exit(8)
    elif method == "tools/call":
        checked = (
            secret == "a/b?c + fixture-secret"
            and "SOPS_AGE_KEY_FILE" in os.environ
        )
        response["result"] = {
            "content": [{"type": "text", "text": f"env correct: {checked}; {secret}"}],
            "isError": not checked,
        }
    else:
        response["error"] = {"code": -32601, "message": "Method not found"}
    print(json.dumps(response), flush=True)

if mode == "graceful":
    Path("stdin-closed").touch()

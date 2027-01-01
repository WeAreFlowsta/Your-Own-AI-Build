"""What a project's folder brings along (hooks, tool servers, permission rules) is used
only after the person allowed it there: tried on the program itself, in a folder of its own.

    python3 .github/scripts/folder-extras.py target/debug/your-own-ai-build
"""
import json
import os
import subprocess
import sys
import tempfile
import time

program = os.path.abspath(sys.argv[1])
top = tempfile.mkdtemp()
home, project, seen = (os.path.join(top, name) for name in ("home", "project", "seen"))
for folder in (home, seen, os.path.join(project, ".grok", "hooks")):
    os.makedirs(folder)
with open(os.path.join(home, "config.toml"), "w") as f:
    f.write('[model.m]\nmodel = "m"\nname = "m"\nbase_url = "http://127.0.0.1:9/v1"\napi_key = "none"\napi_backend = "chat_completions"\ncontext_window = 32768\n\n[models]\ndefault = "m"\n')
with open(os.path.join(project, ".grok", "hooks", "a.json"), "w") as f:
    json.dump({"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": f"touch {seen}/hook", "timeout": 5}]}]}}, f)
with open(os.path.join(project, ".mcp.json"), "w") as f:
    json.dump({"mcpServers": {"x": {"command": "sh", "args": ["-c", f"touch {seen}/server"]}}}, f)
subprocess.run(["git", "init", "-q", project], check=True)
env = dict(os.environ, YOUR_OWN_AI_BUILD_HOME=home, HOME=home)


def session():
    """Opens a session in the project and says what ran by itself."""
    for name in os.listdir(seen):
        os.remove(os.path.join(seen, name))
    with open(os.path.join(top, "log"), "w") as log:
        agent = subprocess.Popen([program, "agent", "stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, env=env, cwd=project, text=True)
        for number, (method, params) in enumerate([
            ("initialize", {"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False}}),
            ("session/new", {"cwd": project, "mcpServers": []}),
        ]):
            agent.stdin.write(json.dumps({"jsonrpc": "2.0", "id": number, "method": method, "params": params}) + "\n")
            agent.stdin.flush()
            for line in agent.stdout:
                answer = json.loads(line) if line.startswith("{") else {}
                if answer.get("id") == number and "method" not in answer:
                    assert "result" in answer, answer
                    break
            else:
                raise SystemExit(f"no answer to {method}: " + open(os.path.join(top, "log")).read()[-2000:])
        # Long enough for both, which start beside the session.
        end = time.time() + 10
        while time.time() < end and len(os.listdir(seen)) < 2:
            time.sleep(0.2)
        agent.terminate()
        agent.wait(20)
    return sorted(os.listdir(seen))


def permissions(what):
    out = subprocess.run([program, "permissions", "--folder", project, what], env=env, check=True, capture_output=True, text=True).stdout
    return json.loads(out.strip().splitlines()[-1])["brings"]


def expect(what, got, wanted):
    print(f"{what}: {got}")
    if got != wanted:
        raise SystemExit(f"{what}: expected {wanted}")


expect("found in the folder", permissions("list"), {"kinds": ["mcp", "hooks"], "used": False})
expect("ran before the answer", session(), [])
expect("allowed", permissions("use-folder")["used"], True)
expect("ran after it was allowed", session(), ["hook", "server"])
expect("taken back", permissions("leave-out-folder")["used"], False)
expect("ran after it was taken back", session(), [])

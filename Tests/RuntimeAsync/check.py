#!/usr/bin/env python3
"""Capture a .NET 11 process with suspended Task, ValueTask and HTTP operations."""
import json
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time


def check(binary, folder):
    probe = Path(__file__).with_name("Probe.cs")
    subprocess.run(["dotnet", "build", probe, "-c", "Release", "-o", folder], check=True)
    dump = folder / "probe.dmp"
    with subprocess.Popen(["dotnet", folder / "Probe.dll"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, bufsize=0, cwd=folder) as app:
        try:
            deadline = time.monotonic() + 30
            while select.select([app.stdout], [], [], max(0, deadline - time.monotonic()))[0]:
                line = app.stdout.readline()
                if not line:
                    raise RuntimeError("probe stopped before capture")
                if line.strip() == f"ready {app.pid}".encode():
                    break
            else:
                raise TimeoutError("probe did not start")
            subprocess.run([binary, "dump", str(app.pid), "--offline", "--out", dump], check=True)
        finally:
            app.stdin.close()

    def report(command, *args):
        return json.loads(subprocess.check_output(
            [binary, command, dump, *args, "--json", "--limit", "0", "--cache", folder / "cache"]))

    summary = report("summary")
    for key in ("netCore", "aspNetCore"):
        assert summary["dump"][key].startswith("11.0."), summary["dump"]
    assert not any("outside the supported" in w for w in summary["warnings"])
    verification = json.loads(subprocess.check_output([binary, "verify", dump, "--json"]))
    assert not verification["invalid"] and not verification["missingMemory"], verification
    assert summary["dump"]["gcInfoFrames"] > 0, summary["dump"]
    # The raw array address in a stackalloc slot must not bypass its owner.
    owner, = report("instances", "Probe+Owner")["instances"]
    assert owner["retained"] >= 65536, owner
    local, = report("instances", "Probe+LiveLocal")["instances"]
    assert local["state"] == "live", local
    network = report("network")
    assert {r["direction"] for r in network["requests"] if r["target"].endswith("/probe")} == {"incoming", "outgoing"}, network
    assert any(s["kind"] == "outgoing" and s["pendingReceives"] for s in network["sockets"]), network

    groups = report("async")["tasksByAsyncStack"]
    batch = next((row for row in groups if row["call"].startswith("Task.WhenAll")), None)
    assert batch, [row["call"] for row in groups]
    for caller, callee, wait in [("Add", "ReadGate", "TaskCompletionSource task"),
                                 ("Consume", "ReadQueue", "Channel ReadAsync")]:
        rows = batch["children"][0]["children"]
        for name in (caller, callee):
            frame = next(row for row in rows if row["call"].startswith(f"Probe.{name} at runtime state "))
            rows = frame["children"]
        assert rows[0]["call"].startswith(wait), rows
    tasks = report("tasks")["groups"]
    running, = [g for g in tasks if g["outermostCall"].startswith("Probe.Run ")]
    assert running["state"] == "running" and running["tasks"] == 1, running
    group = next(g for g in tasks if g["outermostCall"] == "Task.WhenAll")
    task = report("tasks", group["example"])
    assert task["calls"] == 5 and task["state"] == "waiting", task
    gate = next(d for d in task["details"] if d["call"].startswith("Probe.ReadGate "))
    assert any(f.startswith("saved reference +") and f.endswith(" System.Int32[]")
               for f in gate["stateMachine"]), gate
    print("runtime async: passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="dotheap-async-") as tmp:
        check(Path(sys.argv[1]).resolve(), Path(tmp))

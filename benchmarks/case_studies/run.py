# /// script
# dependencies = ["tiktoken"]
# ///
"""Figures of docs/CASE_STUDIES.md. RUSTIPHY and REPO are absolute paths.

Usage: uv run benchmarks/case_studies/run.py RUSTIPHY REPO OUT_DIR < benchmarks/case_studies/zod.json
Deletes and rebuilds REPO/.rustiphy. Writes each answer to OUT_DIR. Needs rg and fd.
Times are medians of 5. "est" is bytes / 4, "o200k" an exact token count.
"""
import json
import os
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

import tiktoken

ENC = tiktoken.get_encoding("o200k_base")
ENV = {**os.environ, "RUSTIPHY_NO_AUTO_SETUP": "1"}
binary, repo, out = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3])
cases = json.load(sys.stdin)
out.mkdir(parents=True, exist_ok=True)


def size(text: str) -> str:
    n = len(text.encode())
    return f"{n} bytes, {n // 4} est, {len(ENC.encode(text, disallowed_special=()))} o200k, {len(text.splitlines())} lines"


def shell(args: list) -> tuple[str, float]:
    start = time.perf_counter()
    done = subprocess.run([str(a) for a in args], cwd=repo, env=ENV, capture_output=True, check=False,
                          stdin=subprocess.DEVNULL)
    ms = (time.perf_counter() - start) * 1000
    if done.returncode not in (0, 1):
        sys.exit(done.stderr.decode(errors="replace"))
    return done.stdout.decode(errors="replace"), ms


def repeat(run, *args):
    runs = [run(*args) for _ in range(5)]
    return runs[-1][0], statistics.median(ms for _, ms in runs)


def cold():
    shutil.rmtree(repo / ".rustiphy", ignore_errors=True)
    return shell([binary, "build", "."])


text, ms = repeat(cold)
print(f"cold build {ms:.0f} ms (whole process)\n{text.strip()}")
print("index", (repo / ".rustiphy/index.redb").stat().st_size, "bytes")
text, ms = repeat(shell, [binary, "build", "."])
print(f"no-op build {ms:.0f} ms\n{text.strip()}")

server = subprocess.Popen([binary, "mcp", "."], cwd=repo, env=ENV, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True, encoding="utf-8")
ids = iter(range(1, 10**6))


def ask(method: str, params: dict) -> dict:
    i = next(ids)
    server.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n")
    server.stdin.flush()
    while True:
        message = json.loads(server.stdout.readline())
        if message.get("id") == i:
            return message["result"]


ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "0"}})
server.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')


def tool(name: str, arguments: dict):
    start = time.perf_counter()
    result = ask("tools/call", {"name": name, "arguments": arguments})
    return "\n".join(b["text"] for b in result["content"]), (time.perf_counter() - start) * 1000


for i, case in enumerate(cases):
    if "tool" in case:
        text, ms = repeat(tool, case["tool"], case["args"])
        label = f"{case['tool']} {json.dumps(case['args'])}"
    elif "read" in case:
        text, ms, label = (repo / case["read"]).read_text(encoding="utf-8"), 0, f"whole file {case['read']}"
    else:
        text, ms = repeat(shell, case["shell"])
        label = " ".join(case["shell"])
    (out / f"{i:02}.txt").write_text(text, encoding="utf-8")
    print(f"[{i:02}] {label}\n     {size(text)}, {ms:.1f} ms")
server.kill()

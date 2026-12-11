#!/usr/bin/env python3
"""Exercises MCP wake without credentials: expects a provider error."""
import json, os, queue, shutil, subprocess, sys, tempfile, threading, time
from pathlib import Path

here = Path(__file__).parent.resolve()
omp = shutil.which('omp')
if not omp:
    raise SystemExit('omp is missing from PATH')
with tempfile.TemporaryDirectory(prefix='gateway-omp-wake-') as tmp:
    cfg = Path(tmp, 'omp')
    cfg.mkdir()
    (cfg / 'mcp.json').write_text(json.dumps({'mcpServers': {'gateway-fixture': {'command': sys.executable, 'args': [str(here / 'mcp_fixture.py')]}}}))
    env = {'PATH': os.environ['PATH'], 'HOME': tmp, 'PI_CODING_AGENT_DIR': str(cfg), 'NO_COLOR': '1'}
    cmd = [omp, '--mode', 'rpc', '--model', 'openai/gpt-5.2', '--no-session', '--no-skills', '--no-rules', '--no-context-files', '--no-lsp', '--no-extensions', '--offline', '--extension', str(here / 'extension_mcp_wake.ts')]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=env, cwd=tmp)
    q = queue.Queue()
    def read():
        for line in proc.stdout:
            try: q.put(json.loads(line))
            except json.JSONDecodeError: pass
    threading.Thread(target=read, daemon=True).start()
    events = []
    try:
        end = time.monotonic() + 15
        while time.monotonic() < end:
            try: frame = q.get(timeout=max(0.1, end-time.monotonic()))
            except queue.Empty: break
            events.append(frame)
            if frame.get('type') == 'agent_end': break
        assert any(f.get('type') == 'turn_start' for f in events), 'turn_start was not observed'
        errors = [f for f in events if f.get('type') == 'turn_end' and isinstance(f.get('message'),dict) and f['message'].get('stopReason') == 'error']
        assert errors, 'a provider error was expected without credentials'
        print('OK: MCP notification requests a turn over RPC; it ended in error as expected without credentials')
    finally:
        proc.terminate()
        try: proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

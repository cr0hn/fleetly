#!/usr/bin/env python3
import json, os, queue, shutil, subprocess, sys, tempfile, threading, time
from pathlib import Path

omp = shutil.which('omp')
if not omp:
    raise SystemExit('omp is missing from PATH')
here = Path(__file__).parent.resolve()
with tempfile.TemporaryDirectory(prefix='gateway-omp-mcp-') as tmp:
    cfg = Path(tmp, 'omp')
    cfg.mkdir()
    (cfg / 'mcp.json').write_text(json.dumps({'mcpServers': {'gateway-fixture': {'command': sys.executable, 'args': [str(here / 'mcp_fixture.py')]}}}))
    env = {'PATH': os.environ['PATH'], 'HOME': tmp, 'PI_CODING_AGENT_DIR': str(cfg), 'NO_COLOR': '1'}
    cmd = [omp, '--mode', 'rpc', '--model', 'openai/gpt-5.2', '--no-session', '--no-skills', '--no-rules', '--no-context-files', '--no-lsp', '--no-extensions', '--offline', '--extension', str(here / 'extension_mcp.ts')]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=env, cwd=tmp)
    q = queue.Queue()
    def read():
        for line in proc.stdout:
            try: q.put(json.loads(line))
            except json.JSONDecodeError: pass
    threading.Thread(target=read, daemon=True).start()
    frames = []
    try:
        deadline = time.monotonic() + 15
        found = False
        while time.monotonic() < deadline:
            rid = f'messages-{time.monotonic_ns()}'
            proc.stdin.write(json.dumps({'id': rid, 'type':'get_messages'}) + '\n')
            proc.stdin.flush()
            while time.monotonic() < deadline:
                frame = q.get(timeout=max(0.1, deadline-time.monotonic()))
                frames.append(frame)
                if frame.get('id') == rid:
                    if 'gateway-mcp-synthetic-marker' in json.dumps(frame.get('data',{})):
                        found = True
                    break
            if found: break
            time.sleep(.2)
        assert found, 'MCP notification not observed in the RPC history within 15 s'
        assert not any(f.get('type') == 'agent_start' for f in frames), 'an unexpected turn started'
        print('OK: test MCP notification reaches the extension and is added to the RPC context without running a model')
    finally:
        proc.terminate()
        try: proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

#!/usr/bin/env python3
import json, os, shutil, subprocess, tempfile
from pathlib import Path

omp = shutil.which('omp')
if not omp:
    raise SystemExit('omp is missing from PATH')
with tempfile.TemporaryDirectory(prefix='gateway-omp-') as tmp:
    cfg = Path(tmp, 'omp')
    cfg.mkdir()
    env = {'PATH': os.environ['PATH'], 'HOME': tmp, 'PI_CODING_AGENT_DIR': str(cfg), 'NO_COLOR': '1'}
    cmd = [omp, '--mode', 'rpc', '--model', 'openai/gpt-5.2', '--no-session', '--no-skills', '--no-rules', '--no-context-files', '--no-lsp', '--no-extensions', '--offline', '--extension', str(Path(__file__).with_name('extension.ts').resolve())]
    proc = subprocess.run(cmd, input=json.dumps({'id':'messages', 'type':'get_messages'})+'\n', capture_output=True, text=True, env=env, timeout=20)
    frames = []
    for line in proc.stdout.splitlines():
        try: frames.append(json.loads(line))
        except json.JSONDecodeError: pass
    if proc.returncode:
        raise SystemExit('OMP exited with an error: ' + proc.stderr[:1000])
    result = next((f for f in frames if f.get('id') == 'messages'), None)
    assert result and result.get('success'), 'get_messages did not respond successfully'
    data = json.dumps(result.get('data', {}))
    assert 'gateway-synthetic-marker' in data, 'the extension message does not appear in the messages'
    assert not any(f.get('type') == 'agent_start' for f in frames), 'an unexpected turn started'
    print('OK: extension injects content into an RPC session without starting a turn; TUI and triggerTurn were not tested')

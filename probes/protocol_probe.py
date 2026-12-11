#!/usr/bin/env python3
"""Local probes with no model calls and no access to existing sessions."""
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path


def run(cmd, requests, env):
    p = subprocess.run(cmd, input=''.join(json.dumps(x) + '\n' for x in requests),
                       text=True, capture_output=True, timeout=20, env=env)
    frames = []
    for line in p.stdout.splitlines():
        try:
            frames.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    if p.returncode:
        raise RuntimeError(f'{cmd[0]} exited with code {p.returncode}; stderr omitted for privacy')
    return frames


def main():
    with tempfile.TemporaryDirectory(prefix='agents-gateway-probe-') as tmp:
        env = {'PATH': os.environ.get('PATH', ''), 'HOME': tmp,
               'CODEX_HOME': str(Path(tmp) / 'codex'),
               'PI_CODING_AGENT_DIR': str(Path(tmp) / 'omp'),
               'NO_COLOR': '1'}
        Path(env['CODEX_HOME']).mkdir()
        Path(env['PI_CODING_AGENT_DIR']).mkdir()
        codex = shutil.which('codex')
        omp = shutil.which('omp')
        if not codex or not omp:
            raise RuntimeError('The codex and omp executables are required in PATH')
        import queue
        import threading
        events = queue.Queue()
        proc = subprocess.Popen([codex, 'app-server', '--listen', 'stdio://'],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, text=True, env=env)
        def reader():
            for line in proc.stdout:
                try:
                    events.put(json.loads(line))
                except json.JSONDecodeError:
                    pass
        threading.Thread(target=reader, daemon=True).start()
        def exchange(request):
            proc.stdin.write(json.dumps(request) + "\n")
            proc.stdin.flush()
            while True:
                frame = events.get(timeout=15)
                if frame.get('id') == request['id']:
                    return frame
        try:
            init = exchange({'id': 1, 'method': 'initialize', 'params': {'clientInfo': {
                'name': 'agents-gateway-probe', 'version': '0.1.0'}}})
            assert 'result' in init, 'Codex did not initialize the connection'
            proc.stdin.write(json.dumps({'method': 'initialized', 'params': {}}) + "\n")
            proc.stdin.flush()
            loaded = exchange({'id': 2, 'method': 'thread/loaded/list', 'params': {}})
            assert 'result' in loaded, f"Codex did not return thread/loaded/list: {loaded.get('error', {}).get('message', 'no result')}"
            print('OK Codex: initialize and thread/loaded/list on an isolated app-server')
        finally:
            proc.terminate()
            proc.wait(timeout=5)
        frames = run([omp, '--mode', 'rpc', '--model', 'openai/gpt-5.2', '--no-session', '--no-tools', '--no-skills',
                      '--no-rules', '--no-context-files', '--no-lsp', '--offline'],
                     [{'id': 'probe', 'type': 'get_state'}], env)
        ready = any(f.get('type') == 'ready' for f in frames)
        state = next((f for f in frames if f.get('id') == 'probe'), {})
        assert ready, 'OMP did not announce ready'
        assert state.get('success') is True, 'OMP did not respond successfully to get_state'
        print('OK OMP: ready and get_state over isolated ephemeral RPC')
        print('UNTESTED: turn activation, existing sessions and Claude Channels')


if __name__ == '__main__':
    main()

#!/usr/bin/env python3
"""Isolated Codex app-server: creation, presence, steer without a turn and shutdown.

No prompt is sent to the model and no existing sessions or credentials are used.
"""
import json
import os
import queue
import subprocess
import tempfile
import threading
import time
from pathlib import Path


def main():
    with tempfile.TemporaryDirectory(prefix='agents-gateway-codex-') as tmp:
        Path(tmp, 'codex').mkdir()
        env = {'PATH': os.environ['PATH'], 'HOME': tmp,
               'CODEX_HOME': str(Path(tmp, 'codex')), 'NO_COLOR': '1'}
        proc = subprocess.Popen(['codex', 'app-server', '-c', 'thread_unload_delay_secs=0'],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, text=True, env=env)
        frames = queue.Queue()

        def read():
            for line in proc.stdout:
                try:
                    frames.put(json.loads(line))
                except ValueError:
                    pass

        threading.Thread(target=read, daemon=True).start()

        def request(n, method, params):
            proc.stdin.write(json.dumps({'id': n, 'method': method, 'params': params}) + '\n')
            proc.stdin.flush()
            while True:
                frame = frames.get(timeout=20)
                if frame.get('id') == n:
                    return frame

        try:
            init = request(1, 'initialize', {'clientInfo': {'name': 'gateway-probe', 'version': '1'},
                                             'capabilities': {'experimentalApi': True}})
            assert 'result' in init
            proc.stdin.write('{"method":"initialized"}\n')
            proc.stdin.flush()
            created = request(2, 'thread/start', {'cwd': tmp})
            assert 'result' in created
            thread_id = created['result']['thread']['id']
            listed = request(3, 'thread/loaded/list', {})
            assert thread_id in listed['result']['data']
            queued = request(4, 'thread/queue/list', {'threadId': thread_id})
            assert 'result' in queued
            steer = request(5, 'turn/steer', {'threadId': thread_id, 'expectedTurnId': 'synthetic',
                                              'input': [{'type': 'text', 'text': 'synthetic'}]})
            assert 'error' in steer
            removed = request(6, 'thread/unsubscribe', {'threadId': thread_id})
            assert removed.get('result', {}).get('status') == 'unsubscribed'
            for i in range(50):
                time.sleep(.1)
                listed = request(100 + i, 'thread/loaded/list', {})
                if thread_id not in listed['result']['data']:
                    break
            else:
                raise AssertionError('The isolated session was not unloaded')
            print('OK Codex: thread/start, loaded/list, queue/list, rejection of steer on an inactive turn and unload')
            print('UNTESTED: queue of a persisted session, model, TUI and desktop')
        finally:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == '__main__':
    main()

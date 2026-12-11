#!/usr/bin/env python3
"""Synthetic MCP server to test notifications; it does not implement the gateway."""
import json, sys

def send(frame):
    print(json.dumps(frame), flush=True)

for line in sys.stdin:
    try:
        req = json.loads(line)
    except json.JSONDecodeError:
        continue
    method, rid = req.get('method'), req.get('id')
    if method == 'initialize':
        send({'jsonrpc':'2.0','id':rid,'result':{'protocolVersion':req.get('params',{}).get('protocolVersion','2025-03-26'),'capabilities':{'tools':{}},'serverInfo':{'name':'gateway-fixture','version':'0.0.1'}}})
    elif method == 'tools/list':
        send({'jsonrpc':'2.0','id':rid,'result':{'tools':[]}})
        send({'jsonrpc':'2.0','method':'notifications/peer_message','params':{'content':'gateway-mcp-synthetic-marker'}})
    elif rid is not None:
        send({'jsonrpc':'2.0','id':rid,'result':{}})

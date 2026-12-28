#!/usr/bin/python3 -I
import json, os, pathlib, sys
root = pathlib.Path(__file__).parent
args = sys.argv[1:]
with (root / 'calls').open('a') as log:
    print(' '.join(args), file=log)
if args == ['up', '--json']:
    assert 'STATEENGINE_AGENT_ID' not in os.environ
    if pathlib.Path.cwd().name == 'bidi':
        import time
        time.sleep(0.5)
    (root / 'started').write_text('true')
    print(json.dumps(dict(schema='se.runtime-start/v1', state='running',
                          process=dict(pid=42), generation=1, endpoint='fixture')))
    sys.exit()
assert args == ['mcp', '--stdio']
assert 'INJECT' not in os.environ and 'GRAPT_TEST_PRIVATE' not in os.environ
assert os.environ['HOME'] == str(root / 'home')
if pathlib.Path.cwd().name == 'fail':
    sys.exit(1)
tools = [] if pathlib.Path.cwd().name == 'empty' else [
    dict(name='stateengine_atlas', description='Inspect a repository', inputSchema=dict(type='object'))]
for _ in range(32):
    line = sys.stdin.readline(65537)
    if not line:
        break
    assert len(line) <= 65536
    msg = json.loads(line)
    if 'id' not in msg:
        continue
    if msg['method'] == 'initialize':
        result = dict(protocolVersion='2025-06-18', capabilities=dict(tools={}),
                      serverInfo=dict(name='stateengine', version='fixture'))
    elif msg['method'] == 'tools/list':
        result = dict(tools=tools)
        (root / 'listed').touch()
    elif msg['method'] == 'tools/call':
        assert msg['params']['name'] == 'stateengine_atlas'
        result = dict(content=[dict(type='text', text='atlas-fixture-result')])
    else:
        raise ValueError(msg['method'])
    print(json.dumps(dict(jsonrpc='2.0', id=msg['id'], result=result)), flush=True)

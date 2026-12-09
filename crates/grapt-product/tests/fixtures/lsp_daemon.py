import json, os, sys, time
if len(sys.argv) == 3 and sys.argv[1] == '--format':
    with open(sys.argv[2], 'w', newline='') as output:
        output.write('formatted\n')
    sys.exit(0)
def send(message):
    body = json.dumps(dict(jsonrpc='2.0', **message)).encode('utf-8')
    sys.stdout.buffer.write(('Content-Length: %d\r\n\r\n' % len(body)).encode('ascii') + body)
    sys.stdout.buffer.flush()
def publish(document, items, version):
    params = dict(uri=document['uri'], diagnostics=items)
    if version is not None:
        params['version'] = version
    send(dict(method='textDocument/publishDiagnostics', params=params))
def record(name, obj):
    with open(os.environ[name], 'a', encoding='utf-8') as marker:
        marker.write(json.dumps(dict(pid=os.getpid(), **obj)) + '\n')
document = None
saw_graceful = False
while True:
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(1)
        if line == b'\r\n':
            break
        key, value = line.decode('ascii').split(':', 1)
        headers[key.lower()] = value.strip()
    message = json.loads(sys.stdin.buffer.read(int(headers['content-length'])))
    method = message.get('method')
    if method == 'initialize':
        assert message['id'] == 1
        record('LSP_STARTS', {})
        send(dict(id=1, result=dict(capabilities=dict(textDocumentSync=1))))
    elif method == 'textDocument/didOpen':
        document = message['params']['textDocument']
        text, version = document['text'], document['version']
        record('LSP_OPENS', document)
        saw_graceful |= text.startswith('graceful')
        if text.startswith('crash'):
            os._exit(23)
        if text.startswith('silent'):
            continue
        if text.startswith('burst'):
            for _ in range(32):
                send(dict(method='window/logMessage', params=dict(type=3, message='x' * 4096)))
        summary = text.split('\n', 1)[0] if text.startswith(('burst', 'large')) else text
        item = dict(severity=1, message=summary, range=dict(
            start=dict(line=0, character=0), end=dict(line=0, character=1)))
        if text.startswith('invalid'):
            item['range']['start']['character'] = 2
        if text.startswith('stale'):
            publish(document, [dict(item, message='must-not-surface')], version - 1)
        publish(document, [] if text.startswith('clean') else [item],
                None if text.startswith('unversioned') else version)
    elif method in ('textDocument/definition', 'textDocument/references',
                    'textDocument/hover', 'textDocument/documentSymbol'):
        point = dict(line=0, character=0)
        span = dict(start=point, end=point)
        location = dict(uri=document['uri'], range=span)
        if method.endswith('/definition'):
            result = location
        elif method.endswith('/references'):
            assert message['params']['context']['includeDeclaration']
            result = [location, dict(uri='untitled:external', range=span)]
        elif method.endswith('/hover'):
            result = dict(contents=dict(kind='plaintext', value=document['text']))
        else:
            result = [dict(name='probe', kind=13, range=span, selectionRange=span)]
        send(dict(id=message['id'], result=result))
    elif method == 'shutdown':
        assert message['id'] == 2
        send(dict(id=2, result=None))
    elif method == 'exit':
        if saw_graceful:
            os.close(sys.stderr.fileno())
            time.sleep(0.2)
        record('LSP_EXIT_MARKER', document or {})
        if document and document['text'] == 'ignore-exit':
            time.sleep(60)
        sys.exit(0)

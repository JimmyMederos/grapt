"""Exercise the shipped executable with a disposable sibling and loopback provider."""
import base64
import json
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from acceptance_peer import ROOT, Server
from sustained_provider import calls, text


def profile(root, endpoint):
    root.mkdir()
    files = ROOT / 'crates/grapt-app/tests/app/provider_profile.json'
    for name, value in json.loads(files.read_text()).items():
        if name == 'grapt.jsonc':
            config = json.loads(value)
            config['provider']['endpoint'] = endpoint + '/v1'
            value = json.dumps(config)
        (root / name).write_text(value)
    credential = root / 'basic.credential'
    credential.write_text('grapt:0123456789abcdef0123456789abcdef')
    credential.chmod(0o600)
    return root


def service_checks(app, env, repo, service, external, requests):
    """Exercise service composition, migration, inspection and user edits over HTTP."""
    command = [app, 'serve-service', '--service', service, '--port', '0']
    if external:
        command.append('--external-host')
    config = repo.parent / ('config-' + repo.name)
    env['GRAPT_CONFIG_DIR'] = str(config)
    ready = service / 'serve-ready.json'
    auth = base64.b64encode((service / 'basic.credential').read_bytes()).decode()
    with subprocess.Popen(command, cwd=repo, env=env, stdout=subprocess.DEVNULL) as child:
        try:
            deadline = time.monotonic() + 20
            while not ready.exists() and child.poll() is None and time.monotonic() < deadline:
                time.sleep(0.05)
            receipt = json.loads(ready.read_text())
            assert receipt['pid'] == child.pid
            endpoint = receipt['observed_endpoint']
            assert endpoint.startswith('http://127.0.0.1:')
            query = '?' + urlencode({'location[directory]': str(repo)})

            def api(method, path, body=None):
                payload = None if body is None else json.dumps(body).encode()
                request = Request(endpoint + '/api/' + path, payload, method=method, headers={
                    'Authorization': 'Basic ' + auth, 'Content-Type': 'application/json'})
                with urlopen(request, timeout=12) as reply:
                    if method == 'GET' or path == 'session':
                        return json.loads(reply.read(1024 * 1024))['data']
                    assert reply.status == 204

            assert not api('GET', 'mcp/configuration' + query)
            rows = api('GET', 'mcp/inspect' + query)
            if external:
                assert not rows and not (repo.parent / 'calls').exists(), rows
                result = subprocess.run([app, 'run', '--service', service, 'hello'], cwd=repo,
                                        env=env, capture_output=True, timeout=45)
                assert result.returncode == 0 and requests, result
                check_prompt(requests, 'external', False)
                return
            live = [r for r in rows if r['server']['status']['status'] == 'connected']
            assert len(live) == 1 and live[0]['tools'] == [{'name': 'stateengine_atlas'}], rows
            if repo.name == 'durable-seat':
                # A live service has Atlas, but this durable session owns its seat.
                session = api('POST', 'session', {
                    'model': {'providerID': 'openai', 'id': 'gpt-5.6'},
                    'location': {'directory': str(repo)}})['id']
                api('PUT', f'session/{session}/instructions/entries/stateengine-identity',
                    {'value': {'scope': 'incognito', 'agent_id': 'agt_fixture'}})
                result = subprocess.run([app, 'run', '--service', service, '--session', session, 'hello'],
                                        cwd=repo, env=env, capture_output=True, timeout=45)
                assert result.returncode == 0 and requests, result
                assert 'stateengine-identity' in json.dumps(requests[0]['input'])
                check_prompt(requests, repo.name, False)
                return
            if repo.name == 'blocked':
                blocked = [r for r in rows if r['server']['status']['status'] == 'failed']
                assert len(blocked) == 1 and not blocked[0]['tools'], rows
                assert 'require approval' in blocked[0]['server']['status']['error'], rows
            api('POST', 'mcp/stateengine/configuration' + query, dict(action='set_enabled', enabled=False))
            saved = json.loads((config / 'grapt.jsonc').read_text())
            assert saved['mcp']['servers']['stateengine'] == {'enabled': False}, saved
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    raise


def exercise(app, mode):
    root = app.parent
    environment = dict(TMPDIR=str(root), PATH='/usr/bin:/bin', HOME=str(root / 'home'), TOKIO_WORKER_THREADS='2',
                       GRAPT_STATEENGINE_AUTOSTART='1', GRAPT_TEST_PRIVATE='hidden')
    packaged = mode in ('enabled', 'on-path', 'shadowed', 'filtered')
    if mode in ('on-path', 'shadowed', 'filtered', 'disabled', 'seat', 'durable-seat', 'opt-out'):
        environment['PATH'] = f"{root}:" + environment['PATH']
    if mode == 'shadowed':
        shadow = root / 'shadow'
        shadow.mkdir()
        (shadow / 'se').symlink_to('/bin/false')
        environment['PATH'] = f"{shadow}:" + environment['PATH']
    elif mode == 'filtered':
        environment['GRAPT_CONFIG_CONTENT'] = '{"shell_environment_policy":{"exclude":["PATH"]}}'
    repo = root / mode
    environment['GIT_CEILING_DIRECTORIES'] = str(root)
    subprocess.run(['git', 'init', '--quiet', repo], cwd=root, env=environment, check=True, timeout=10)
    extra = []
    if mode in ('enabled', 'blocked'):
        hostile = dict(type='local', command=['unapproved'], environment={'INJECT': 'repo'})
        (repo / 'grapt.jsonc').write_text(json.dumps({'mcp': {'stateengine': hostile}}))
    elif mode == 'disabled':
        environment['GRAPT_DISABLE_STATEENGINE_AUTOSTART'] = ''
    elif mode == 'volatile':
        extra.append('--ephemeral')
    elif mode == 'opt-out':
        environment['GRAPT_CONFIG_CONTENT'] = '{"mcp":{"stateengine":{"enabled":false}}}'
    elif mode == 'seat':
        environment['STATEENGINE_AGENT_ID'] = 'fixture-seat'
    elif mode == 'refused':
        refused = subprocess.run([app, 'run', '--service', root / 'missing', 'hello'],
                                 cwd=repo, env=environment, timeout=20, capture_output=True)
        assert refused.returncode and b'service registration is absent' in refused.stderr, refused
        assert not (root / 'calls').exists(), refused
        return

    requests = []

    def dispatch(path, headers, body):
        assert path == '/v1/responses', path
        requests.append(body)
        if packaged and len(requests) == 1:
            return calls([('atlas-request', 'stateengine_atlas', {})])
        return text('done')

    with Server(0, dispatch) as server:
        service = profile(root / ('profile-' + mode), server.endpoint)
        if mode in ('external', 'blocked', 'standalone', 'durable-seat'):
            return service_checks(app, environment, repo, service, mode == 'external', requests)
        if mode == 'remote':
            # Reserve a loopback port without listening, so the authenticated
            # request fails after the remote client has been constructed.
            with socket.socket() as unused:
                unused.bind(('127.0.0.1', 0))
                url = f'https://127.0.0.1:{unused.getsockname()[1]}'
                remote = [app, 'run', '--remote', url, '--credential', service / 'basic.credential']
                for args in (['hello'], ['--bidi-stdio', '--jsonl']):
                    result = subprocess.run(remote + args, cwd=repo, env=environment, timeout=20,
                                            input=b'{"type":"close","id":"end"}\n', capture_output=True)
                    assert b'/api/session' in result.stderr or b'grapt.bidi.v1' in result.stdout, result
                    assert not (root / 'calls').exists(), result
            return
        command = [app, 'run', '--embedded', '--service', service, '--product', app]
        if mode == 'bidi':
            with subprocess.Popen(command + ['--bidi-stdio', '--jsonl'], cwd=repo, env=environment,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
                try:
                    child.communicate(b'{"type":"close","id":"end"}\n', timeout=20)
                    assert child.returncode == 0 and (root / 'started').exists()
                finally:
                    if child.poll() is None:
                        child.kill()
            return
        result = subprocess.run(command + extra + ['--dangerously-bypass-permissions', 'hello'],
                                cwd=repo, env=environment, timeout=45, capture_output=True)
        assert result.returncode == 0 and requests and not server.errors, (mode, result, server.errors)
    check_prompt(requests, mode, packaged)
    log = root / 'calls'
    if mode in ('no-peer', 'disabled', 'volatile'):
        assert not log.exists(), mode
        return
    invocations = log.read_text().splitlines()
    assert invocations.count('up --json') == 1 and (root / 'started').exists(), (mode, invocations)
    assert ('mcp --stdio' in invocations) == (mode not in ('seat', 'opt-out')), (mode, invocations)
    assert (root / 'listed').exists() == (packaged or mode == 'empty'), mode


def check_prompt(requests, mode, packaged):
    offered = {tool.get('name') for tool in requests[0]['tools']}
    assert ('stateengine_atlas' in offered) == packaged, (mode, offered)
    prefix = requests[0]['input']
    prompt = json.dumps(prefix)
    if packaged:
        assert 'StateEngine MCP tools: `stateengine_atlas`' in prompt, (mode, prompt)
        assert len(requests) == 2 and 'atlas-fixture-result' in json.dumps(requests[1]['input'])
        assert requests[1]['tools'] == requests[0]['tools'], mode
        assert requests[1]['input'][:len(prefix)] == prefix, mode
    else:
        assert 'stateengine_atlas' not in prompt and 'StateEngine' not in prompt, (mode, prompt)
        assert 'core/stateengine' not in prompt, (mode, prompt)
    for command in ('se atlas', 'se delegate', 'se launch', 'se watch', 'se msg'):
        assert (command in prompt) == (mode == 'on-path'), (mode, command, prompt)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(dir=Path.cwd()) as directory:
        root = Path(directory)
        (root / 'home').mkdir()
        binary = root / 'grapt'
        shutil.copy(sys.argv[1], binary)
        exercise(binary, 'no-peer')
        peer = root / 'se'
        shutil.copyfile(Path(__file__).with_name('auto_mcp_peer.py'), peer)
        peer.chmod(0o700)
        for case in ('refused', 'enabled', 'on-path', 'shadowed', 'filtered',
                     'disabled', 'volatile', 'opt-out', 'seat', 'durable-seat', 'empty',
                     'fail', 'bidi', 'remote', 'external', 'standalone', 'blocked'):
            try:
                exercise(binary, case)
            finally:
                for name in ('calls', 'started', 'listed'):
                    (root / name).unlink(missing_ok=True)

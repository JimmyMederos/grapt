"""Exercise the shipped executable with a disposable sibling and loopback provider."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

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


def exercise(app, mode):
    root = app.parent
    environment = dict(TMPDIR=str(root), PATH='/usr/bin:/bin', HOME=str(root / 'home'), TOKIO_WORKER_THREADS='2',
                       GRAPT_STATEENGINE_AUTOSTART='1', GRAPT_TEST_PRIVATE='hidden')
    repo = root / mode
    environment['GIT_CEILING_DIRECTORIES'] = str(root)
    subprocess.run(['git', 'init', '--quiet', repo], cwd=root, env=environment, check=True, timeout=10)
    extra = []
    if mode == 'enabled':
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
        if mode not in ('disabled', 'volatile'):
            # Keep the command open until the parallel, non-blocking host
            # start has had a chance to execute, even on a busy builder.
            deadline = time.monotonic() + 3
            while not (root / 'started').exists() and time.monotonic() < deadline:
                time.sleep(0.02)
        requests.append(body)
        if mode == 'enabled' and len(requests) == 1:
            return calls([('atlas-request', 'stateengine_atlas', {})])
        return text('done')

    with Server(0, dispatch) as server:
        service = profile(root / ('profile-' + mode), server.endpoint)
        command = [app, 'run', '--embedded', '--service', service, '--product', app]
        if mode == 'bidi':
            with subprocess.Popen(command + ['--bidi-stdio', '--jsonl'], cwd=repo, env=environment,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
                try:
                    deadline = time.monotonic() + 15
                    while not (root / 'started').exists() and child.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.05)
                    child.communicate(b'{"type":"close","id":"end"}\n', timeout=20)
                    assert child.returncode == 0 and (root / 'started').exists()
                finally:
                    if child.poll() is None:
                        child.kill()
            return
        result = subprocess.run(command + extra + ['--dangerously-bypass-permissions', 'hello'],
                                cwd=repo, env=environment, timeout=45, capture_output=True)
        assert result.returncode == 0 and requests and not server.errors, (mode, result, server.errors)
    offered = {tool.get('name') for tool in requests[0]['tools']}
    assert ('stateengine_atlas' in offered) == (mode == 'enabled'), (mode, offered, result.stderr)
    if mode == 'enabled':
        assert len(requests) == 2 and 'atlas-fixture-result' in json.dumps(requests[1]['input'])
    log = root / 'calls'
    if mode in ('disabled', 'volatile'):
        assert not log.exists(), mode
        return
    invocations = log.read_text().splitlines()
    assert invocations.count('up --json') == 1 and (root / 'started').exists(), (mode, invocations)
    assert ('mcp --stdio' in invocations) == (mode not in ('seat', 'opt-out')), (mode, invocations)
    assert (root / 'listed').exists() == (mode in ('enabled', 'empty')), mode
    for name in ('calls', 'started', 'listed'):
        (root / name).unlink(missing_ok=True)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(dir=Path.cwd()) as directory:
        root = Path(directory)
        (root / 'home').mkdir()
        binary = root / 'grapt'
        shutil.copy(sys.argv[1], binary)
        peer = root / 'se'
        shutil.copyfile(Path(__file__).with_name('auto_mcp_peer.py'), peer)
        peer.chmod(0o700)
        for case in ('refused', 'enabled', 'disabled', 'volatile', 'opt-out', 'seat', 'empty', 'fail', 'bidi'):
            exercise(binary, case)

//! Every way out of a real terminal session ends the process promptly and
//! hands the terminal back with its modes restored.
#![cfg(target_os = "linux")]

/// Drives the built binary in a kernel pseudo-terminal, then checks the line
/// discipline and the escape sequences the terminal actually received.
const HARNESS: &str = r#"
import fcntl, json, os, pty, select, shutil, signal, socket, struct, subprocess, sys, tempfile, termios, time
tui, mode = sys.argv[1], sys.argv[2]
LEADER = '''
import fcntl, os, signal, sys, termios
tty = int(sys.argv[1])
fcntl.ioctl(tty, termios.TIOCSCTTY, 0)
signal.signal(signal.SIGHUP, signal.SIG_IGN)
pid = os.fork()
if pid == 0:
    os.setpgid(0, 0)
    signal.signal(signal.SIGTTOU, signal.SIG_IGN)
    os.tcsetpgrp(tty, os.getpid())
    signal.signal(signal.SIGTTOU, signal.SIG_DFL)
    os.close(tty); os.execv(sys.argv[2], sys.argv[2:])
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
'''
def opened():
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 100, 0, 0))
    return master, slave
def cooked(fd):
    return termios.tcgetattr(fd)[3] & (termios.ICANON | termios.ECHO) == termios.ICANON | termios.ECHO
def pump(seconds, done):
    until = time.monotonic() + seconds
    while not done() and time.monotonic() < until:
        if select.select([master], [], [], 0.05)[0]:
            output.extend(os.read(master, 65536))
    return done()
root = tempfile.mkdtemp()
silent = socket.socket()
child = None
try:
    env = {'HOME': root, 'XDG_CONFIG_HOME': root, 'XDG_DATA_HOME': root,
           'PATH': '/usr/bin:/bin', 'TERM': 'xterm-256color'}
    args = [tui, '--service', root, '--directory', root]
    if mode.startswith('stalled') or mode == 'invalid-identity':
        # Connections complete in the kernel backlog and are never answered.
        silent.bind(('127.0.0.1', 0))
        silent.listen(8)
        ready = dict(schema='secode.product.ready.v2', operation='serve', pid=1, build='placeholder', environment='placeholder', service_instance='placeholder', observed_endpoint='http://127.0.0.1:%d' % silent.getsockname()[1])
        if mode == 'invalid-identity':
            ready['pid'] = 0
        with open(os.path.join(root, 'serve-ready.json'), 'w') as receipt, open(os.path.join(root, 'basic.credential'), 'w') as credential:
            receipt.write(json.dumps(ready)), credential.write('placeholder:not-a-secret\n')
    master, slave = opened()
    errors = slave
    if mode == 'stalled-full-stderr':
        # A stderr pipe its reader stopped draining: any blocking write hangs.
        drained, errors = os.pipe()
        os.set_blocking(errors, False)
        for size in (4096, 1):
            try:
                while True: os.write(errors, b'x' * size)
            except BlockingIOError: pass
        os.set_blocking(errors, True)
    if mode == 'eof':
        # Input comes from a second terminal whose hangup only its leader is told of.
        input_master, input_slave = opened()
        child = subprocess.Popen([sys.executable, '-I', '-c', LEADER, str(input_slave)] + args,
                                 stdin=slave, stdout=slave, stderr=slave, env=env,
                                 pass_fds=(input_slave,), start_new_session=True)
        os.close(input_slave)
    else:
        child = subprocess.Popen(args, stdin=slave, stdout=slave, stderr=errors, env=env,
                                 start_new_session=True,
                                 preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
    output = bytearray()
    if mode != 'invalid-identity':
        assert pump(30, lambda: b'\x1b[?1049h' in output and not cooked(slave)), 'never started'
        pump(1, lambda: False); output.clear()
    if mode == 'invalid-identity':
        assert pump(5, lambda: child.poll() is not None), 'dead worker left an editable terminal'
        assert child.returncode != 0
    elif mode == 'sigterm':
        child.send_signal(signal.SIGTERM)
    elif mode == 'eof':
        os.close(input_master)
    else:
        for _ in range(2):
            os.write(master, b'\x03'), pump(0.2, lambda: False)
        assert not pump(1, lambda: child.poll() is not None), 'quit did not wait for its stop'
        os.write(master, b'\x03')
    exited = pump(3, lambda: child.poll() is not None); pump(0.2, lambda: False)
    assert exited, 'still running 3s later: %r' % bytes(output[-400:])
    assert cooked(slave), 'terminal left in raw mode'
    for sequence in [b'\x1b[?1049l', b'\x1b[?1000l', b'\x1b[?1002l', b'\x1b[?1003l', b'\x1b[?1006l', b'\x1b[?25h']:
        assert sequence in output, 'missing %r in %r' % (sequence, bytes(output[-400:]))
    if mode == 'invalid-identity':
        assert b'invalid product identity' in output, bytes(output[-400:])
    if mode == 'stalled':
        assert b'Exited before the session stop was confirmed' in output, bytes(output[-400:])
finally:
    if child is not None:
        for pid in [int(pid) for pid in os.listdir('/proc') if pid.isdigit()]:
            try: os.getsid(pid) == child.pid and os.kill(pid, signal.SIGKILL)
            except OSError: pass
        child.wait()
    silent.close()
    shutil.rmtree(root)
"#;

fn exits_restored(mode: &str) -> Result<(), Box<dyn std::error::Error>> {
    let result = std::process::Command::new("python3")
        .args(["-I", "-c", HARNESS, env!("CARGO_BIN_EXE_grapt-tui"), mode])
        .output()?;
    let report = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{report}");
    Ok(())
}

#[test]
fn invalid_product_identity_exits_and_restores_the_terminal(
) -> Result<(), Box<dyn std::error::Error>> {
    exits_restored("invalid-identity")
}

#[test]
fn a_termination_signal_restores_the_terminal() -> Result<(), Box<dyn std::error::Error>> {
    exits_restored("sigterm")
}

#[test]
fn closed_terminal_input_exits_and_restores() -> Result<(), Box<dyn std::error::Error>> {
    exits_restored("eof")
}

/// The unconfirmed-quit report must not hold the exit on a stderr nobody reads.
#[test]
fn a_full_stderr_pipe_cannot_hold_an_unconfirmed_exit() -> Result<(), Box<dyn std::error::Error>> {
    exits_restored("stalled-full-stderr")
}

#[test]
fn control_c_leaves_a_quit_stalled_on_a_silent_service() -> Result<(), Box<dyn std::error::Error>> {
    exits_restored("stalled")
}

//! Ctrl+G hands the draft to the user's editor in a real terminal, takes the
//! terminal back on every way the editor ends, and loads the edited draft.
//! Vim mode's edits are read back through that same editor.
#![cfg(target_os = "linux")]

/// Drives the built binary in a kernel pseudo-terminal with a scripted
/// editor, then checks the line discipline and the bytes the terminal saw.
const HARNESS: &str = r#"
import fcntl, json, os, pty, select, shutil, signal, struct, subprocess, sys, tempfile, termios, time
tui, mode = sys.argv[1], sys.argv[2]
EDITOR = '''
import json, os, signal, sys, termios, time, tty
path, marks, mode = sys.argv[1], os.environ['EDIT_MARKS'], os.environ['EDIT_MODE']
try: lflag = termios.tcgetattr(0)[3]
except termios.error: lflag = 0
if mode == 'raw': tty.setraw(0)
if mode == 'wrapped':
    signal.signal(signal.SIGHUP, signal.SIG_IGN), signal.signal(signal.SIGTERM, signal.SIG_IGN)
draft = open(path).read()
report = dict(pid=os.getpid(), draft=draft, path=path,
              cooked=lflag & (termios.ICANON | termios.ECHO) == termios.ICANON | termios.ECHO,
              file=os.stat(path).st_mode & 0o777, directory=os.stat(os.path.dirname(path)).st_mode & 0o777)
with open(marks + '.tmp', 'w') as out: json.dump(report, out)
os.rename(marks + '.tmp', marks)
if mode in ('raw', 'wrapped'):
    while True: time.sleep(1)
if mode == 'same': sys.exit(0)
line = sys.stdin.readline().strip()
with open(path, 'w') as out: out.write(draft + ' ' + line)
sys.exit(3 if mode == 'fail' else 0)
'''
# A wrapper whose shell outlives SIGHUP and SIGTERM, with the editor as its
# descendant rather than its direct child.
WRAPPER = '''trap '' HUP TERM
"$EDIT_PYTHON" -I "$EDIT_SCRIPT" "$1" &
wait $!
'''
def cooked(fd):
    return termios.tcgetattr(fd)[3] & (termios.ICANON | termios.ECHO) == termios.ICANON | termios.ECHO
def pump(seconds, done):
    until = time.monotonic() + seconds
    while True:
        if done():
            return True
        if time.monotonic() >= until:
            return False
        if select.select([master], [], [], 0.05)[0]:
            # A read can fail while the editor holds the terminal; keep
            # waiting for the condition rather than ending the window early.
            try: output.extend(os.read(master, 65536))
            except OSError: time.sleep(0.05)
def state(pid):
    try:
        with open('/proc/%d/stat' % pid) as stat: return stat.read().split(')')[-1].split()[0]
    except OSError: return 'gone'
def alive(pid):
    # Reaping moves a zombie ('Z') through EXIT_DEAD ('X') before /proc drops it.
    return state(pid) not in ('Z', 'X', 'x', 'gone')
def open_editor():
    output.clear()
    os.write(master, b'\x07')
    assert pump(10, lambda: os.path.exists(marks)), 'editor never started: %r' % bytes(output[-400:])
    report = json.load(open(marks))
    os.unlink(marks)
    return report
def after_release():
    pos = output.rfind(b'\x1b[?1049l')
    return bytes(output[pos:]) if pos >= 0 else b''
def repaint():
    tail = after_release()
    pos = tail.rfind(b'\x1b[?1049h')
    return tail[pos:] if pos >= 0 else b''
def taken_back():
    assert pump(10, lambda: b'\x1b[?1049h' in after_release() and not cooked(slave)), \
        'terminal not taken back; interface state %s, output %r' % (state(child.pid), bytes(output[-300:]))
def exits_with_launcher_modes():
    child.send_signal(signal.SIGTERM)
    assert pump(10, lambda: child.poll() is not None), 'did not exit'
    assert termios.tcgetattr(slave) == launcher, "terminal modes differ from the launcher's"
def key(data, *expect):
    output.clear()
    os.write(master, data)
    # A lone Esc needs a pause, or the next key reads as an Alt chord.
    assert pump(10, lambda: all(e in output for e in expect)) if expect else not pump(0.3, lambda: False), \
        'missing %r after %r (poll=%r state=%s): %r' % (expect, data, child.poll(), state(child.pid), bytes(output[-600:]))
def draft():
    report = open_editor()
    assert pump(10, lambda: not alive(report['pid'])), 'editor never finished'
    taken_back()
    return report['draft']
def vim():
    key(b'/vim\r', b'Vim keys on', b'-- INSERT --')
    assert json.load(open(os.path.join(root, 'input.json'))) == {'input_mode': 'vim'}
    assert not os.path.exists(os.path.join(root, 'display.json')), 'older builds would refuse it'
    # Only changed cells repaint, so the mode word is the witness.
    key(b'one two three'), key(b'\x1b', b'NORMAL')
    for data in [b'0', b'w', b'd', b'w', b'$', b'h']:
        key(data)
    key(b'i', b'INSERT'), key(b'X'), key(b'\x1b', b'NORMAL')
    key(b'o', b'INSERT'), key(b'second'), key(b'\x1b', b'NORMAL')
    for data in [b'd', b'd', b'0', b'c']:
        key(data)
    key(b'w', b'INSERT'), key(b'ONE'), key(b'\x1b', b'NORMAL')
    assert draft() == 'ONE thrXee'
    key(b'u')
    assert draft() == 'one thrXee', 'u did not undo the whole change'
    key(b'\r', b'INSERT')
    assert draft() == 'one thrXee', 'Enter lost the unsendable draft'
root = tempfile.mkdtemp()
child = None
try:
    script, wrapper = os.path.join(root, 'editor.py'), os.path.join(root, 'wrapper.sh')
    with open(script, 'w') as out: out.write(EDITOR)
    with open(wrapper, 'w') as out: out.write(WRAPPER)
    marks = os.path.join(root, 'marks.json')
    visual = '/bin/sh %s' % wrapper if mode == 'wrapped' else '%s -I %s' % (sys.executable, script)
    env = {'HOME': root, 'XDG_CONFIG_HOME': root, 'XDG_DATA_HOME': root, 'TMPDIR': root,
           'PATH': '/usr/bin:/bin', 'TERM': 'xterm-256color', 'EDIT_MARKS': marks,
           'EDIT_MODE': 'same' if mode == 'vim' else mode,
           'EDIT_PYTHON': sys.executable, 'EDIT_SCRIPT': script, 'VISUAL': visual}
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 100, 0, 0))
    launcher = termios.tcgetattr(slave)
    child = subprocess.Popen([tui, '--service', root, '--directory', root], stdin=slave, stdout=slave,
                             stderr=slave, env=env, start_new_session=True,
                             preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
    output = bytearray()
    assert pump(30, lambda: b'\x1b[?1049h' in output and b'\x1b[1;1H' in output and not cooked(slave)), 'never started'
    pump(1, lambda: False)
    if mode == 'vim':
        vim()
        exits_with_launcher_modes()
        sys.exit(0)
    # The newline case pastes a draft that already ends in a newline.
    os.write(master, b'\x1b[200~draft-before\n\x1b[201~' if mode == 'same' else b'draft-before')
    pump(0.5, lambda: False)
    report = open_editor()
    assert report['file'] == 0o600 and report['directory'] == 0o700, report
    if mode != 'wrapped':
        assert report['cooked'], 'editor got a raw terminal'
    release_sequences = [b'\x1b[?1049l', b'\x1b[?1000l', b'\x1b[?1002l', b'\x1b[?1003l', b'\x1b[?1006l', b'\x1b[?25h']
    assert pump(5, lambda: all(s in output for s in release_sequences)), \
        'missing release sequence before the editor: %r' % bytes(output[-400:])
    if mode in ('sigterm', 'raw', 'wrapped'):
        child.send_signal(signal.SIGTERM)
        assert pump(10, lambda: child.poll() is not None), 'still running with an editor open'
        assert pump(5, lambda: not alive(report['pid'])), 'the editor outlived the interface'
        assert termios.tcgetattr(slave) == launcher, "terminal modes differ from the launcher's"
        assert not os.path.exists(os.path.dirname(report['path'])), 'draft directory left behind'
    elif mode == 'same':
        assert report['draft'] == 'draft-before\n', report
        assert pump(10, lambda: not alive(report['pid'])), 'editor never finished'
        taken_back()
        assert pump(5, lambda: b'Draft updated from the editor' in repaint()), 'the draft did not come back'
        # An unchanged draft survives a second round trip byte for byte.
        again = open_editor()
        assert again['draft'] == report['draft'], (report['draft'], again['draft'])
        assert pump(10, lambda: not alive(again['pid'])), 'editor never finished'
        taken_back()
        assert pump(5, lambda: b'Draft updated from the editor' in repaint()), 'the draft did not come back'
        exits_with_launcher_modes()
    else:
        assert report['draft'] == 'draft-before', report
        # Keystrokes reach the editor, never the parked interface.
        os.write(master, b'typed-in-editor\n')
        assert pump(10, lambda: not alive(report['pid'])), 'editor never finished'
        taken_back()
        enter_sequences = [b'\x1b[?1000h', b'\x1b[?1002h', b'\x1b[?1006h', b'\x1b[?2004h']
        assert pump(5, lambda: all(s in repaint() for s in enter_sequences)), \
            'missing enter sequence after the editor: %r' % repaint()[-400:]
        assert b'\x1b[?1003h' not in repaint(), 'all-motion hover tracking re-enabled: %r' % repaint()[-400:]
        # The cooked terminal echoed the editor's input; only the repaint counts.
        expected = b'draft-before typed-in-editor' if mode == 'edit' else b'exited with status 3; draft kept'
        assert pump(10, lambda: expected in repaint()), 'missing %r in %r' % (expected, repaint()[-600:])
        if mode == 'edit':
            assert pump(5, lambda: b'Draft updated from the editor' in repaint()), repaint()[-600:]
        if mode == 'fail':
            assert pump(5, lambda: b'draft-before' in repaint()), 'the kept draft is not shown'
            assert b'typed-in-editor' not in repaint(), 'a failed edit replaced the draft'
        assert not os.path.exists(os.path.dirname(report['path'])), 'draft directory left behind'
        # The interface reads keys again in raw mode.
        output.clear()
        os.write(master, b'Z')
        assert pump(5, lambda: b'Z' in output), 'input did not resume'
        exits_with_launcher_modes()
finally:
    if child is not None:
        for pid in [int(pid) for pid in os.listdir('/proc') if pid.isdigit()]:
            try: os.getsid(pid) == child.pid and os.kill(pid, signal.SIGKILL)
            except OSError: pass
        child.wait()
    shutil.rmtree(root)
"#;

fn edits(mode: &str) -> Result<(), Box<dyn std::error::Error>> {
    let result = std::process::Command::new("python3")
        .args(["-I", "-c", HARNESS, env!("CARGO_BIN_EXE_grapt-tui"), mode])
        .output()?;
    let report = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{report}");
    Ok(())
}

#[test]
fn an_edited_draft_returns_to_the_composer_and_the_terminal_is_taken_back(
) -> Result<(), Box<dyn std::error::Error>> {
    edits("edit")
}

#[test]
fn a_failed_editor_keeps_the_draft_and_restores_the_terminal(
) -> Result<(), Box<dyn std::error::Error>> {
    edits("fail")
}

#[test]
fn a_termination_signal_during_the_editor_stops_it_and_restores_the_terminal(
) -> Result<(), Box<dyn std::error::Error>> {
    edits("sigterm")
}

#[test]
fn a_killed_raw_mode_editor_leaves_the_launcher_terminal_modes(
) -> Result<(), Box<dyn std::error::Error>> {
    edits("raw")
}

#[test]
fn a_wrapper_editor_descendant_is_stopped_with_the_interface(
) -> Result<(), Box<dyn std::error::Error>> {
    edits("wrapped")
}

#[test]
fn an_unchanged_draft_keeps_its_final_newline_across_round_trips(
) -> Result<(), Box<dyn std::error::Error>> {
    edits("same")
}

#[test]
fn vim_mode_edits_in_normal_mode_submit_and_restore_the_terminal(
) -> Result<(), Box<dyn std::error::Error>> {
    edits("vim")
}

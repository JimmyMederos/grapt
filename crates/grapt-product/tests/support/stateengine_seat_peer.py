"""A small native Unix IPC peer whose receipt for the first turn stays pending."""
import hashlib
import json
import os
from pathlib import Path
import socket
import struct
import sys

VERSION = {"major": 1, "minor": 0}
GENERATION = 1


def native_path(path):
    return {"encoding": "unix_bytes", "units": list(os.fsencode(path))}


def receive(wire):
    length, = struct.unpack("!I", wire.read(4))
    assert 0 < length <= 4096
    return json.loads(wire.read(length))


def send(stream, frame):
    payload = json.dumps(frame).encode()
    stream.sendall(struct.pack("!I", len(payload)) + payload)


def activity(listener, epoch, image, nonce, state, reported):
    stream, _ = listener.accept()
    with stream, stream.makefile("rb") as wire:
        stream.settimeout(12)
        send(stream, {"version": VERSION, "epoch": epoch, "nonce": [nonce] * 32,
                      "image_sha256": image})
        hello = receive(wire)
        assert hello["authority"]["kind"] == "owner_proof"
        send(stream, {"version": VERSION, "epoch": epoch, "generation": GENERATION,
                      "maximum_reply_bytes": 4096, "package_version": "0.1.0",
                      "store_id": "store_fixture", "capabilities": hello["client_capabilities"]})
        request = receive(wire)
        assert request["request"]["input"]["state"] == state
        receipt = {"project_id": "prj_fixture", "agent_id": "ag_fixture",
                   "session_id": "ses_fixture", "state": reported, "turn_ended": False}
        reply = {"schema": "se.session-activity/v1", "window": None, "value": receipt}
        send(stream, {"version": VERSION, "request_id": request["request_id"],
                      "generation": GENERATION, "result": {"state": "output", "value": reply}})
        if state == "busy":
            turn = receive(wire)["request"]["input"]
            assert turn["name"] == "session.publish_turn"
            assert turn["arguments"]["vendor_turn_id"] == "exe_in_flight"
            print("turn")
        # On the first stream this must be EOF, with the turn receipt withheld.
        assert wire.read(1) == b""


def main(root, final_receipt):
    root.chmod(0o700)
    executable = os.readlink("/proc/self/exe")
    with open(executable, "rb") as binary:
        image = hashlib.sha256(binary.read()).hexdigest()
    start = int(Path("/proc/self/stat").read_text().rsplit(")", 1)[1].split()[19])
    epoch = {"generation": GENERATION, "owner": {
        "pid": os.getpid(), "started": {"os": "linux", "start_ticks": start},
        "machine": "fixture", "boot": "fixture", "executable": native_path(executable),
        "argv_sha256": "ab" * 32,
    }}
    address = root / "se.sock"
    endpoint = {"schema": 1, "epoch": epoch, "generation": GENERATION, "api": VERSION,
                "address": {"kind": "unix_socket", "path": native_path(address)},
                "kind": "standalone", "package_version": "0.1.0", "listener_port": None,
                "image_sha256": image}
    for name, data in [("endpoint.json", json.dumps(endpoint).encode()), ("credential", bytes([3]) * 32)]:
        path = root / name
        path.write_bytes(data)
        path.chmod(0o600)
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(address))
        listener.listen()
        listener.settimeout(12)
        print("ready")
        activity(listener, epoch, image, 1, "busy", "busy")
        activity(listener, epoch, image, 2, "idle", final_receipt)
        print("idle")


if __name__ == "__main__":
    main(Path(sys.argv[1]), sys.argv[2])

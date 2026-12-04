"""Tests for bounded-timeout LocalFrameStream, LocalFrameListener, NonBlockingFrameClient,
and container-safe endpoint helpers."""

import json
import os
import sys
import threading
import time
import pytest

import ipckit


def _unique_endpoint(tag: str) -> str:
    pid = os.getpid()
    nonce = int(time.time() * 1_000_000) & 0xFFFFFF
    if sys.platform == "win32":
        return rf"\\.\pipe\ipckit-py-{tag}-{pid}-{nonce}"
    return f"/tmp/ipckit-py-{tag}-{pid}-{nonce}.sock"


def test_expand_tilde_safe_and_resolve_local_endpoint(monkeypatch):
    monkeypatch.delenv("HOME", raising=False)
    monkeypatch.delenv("USERPROFILE", raising=False)
    monkeypatch.delenv("XDG_RUNTIME_DIR", raising=False)

    expanded = ipckit.expand_tilde_safe("~/.dcc-mcp/buddy.sock")
    assert not expanded.startswith("~")
    assert expanded.endswith("buddy.sock")

    monkeypatch.setenv("IPCKIT_PY_TEST_EP", "  " + _unique_endpoint("override") + "  ")
    resolved = ipckit.resolve_local_endpoint(
        "~/.dcc-mcp/default.sock", "IPCKIT_PY_TEST_EP"
    )
    assert "override" in resolved


def test_local_frame_stream_15ms_timeout_and_exclusive_bind():
    ep = _unique_endpoint("frame")
    with ipckit.LocalFrameListener.bind_exclusive(ep) as listener:
        with pytest.raises(FileExistsError):
            ipckit.LocalFrameListener.bind_exclusive(ep)

        stop_evt = threading.Event()
        received = []

        def _server():
            srv = listener.accept_timeout(2000)
            with srv:
                line = srv.read_line_timeout(1000)
                received.append(line)
                # Stay silent until client finishes its 15ms timeout check
                stop_evt.wait(timeout=2.0)

        t = threading.Thread(target=_server, daemon=True)
        t.start()

        with ipckit.LocalFrameStream.connect(listener.endpoint, 200) as cli:
            cli.write_all_timeout(b'{"hello":1}\n', 100)
            t0 = time.monotonic()
            reply = cli.read_line_timeout(15, 262144)
            elapsed_ms = (time.monotonic() - t0) * 1000.0
            assert reply is None
            assert elapsed_ms < 200.0

        stop_evt.set()
        t.join(timeout=2.0)
        assert received == ['{"hello":1}\n']


def test_non_blocking_frame_client_noop_and_roundtrip():
    noop = ipckit.NonBlockingFrameClient.noop()
    assert not noop.is_connected
    assert noop.endpoint is None
    assert noop.emit_line('{"noop":true}') is False
    assert noop.emit_json({"noop": True}) is False
    assert noop.request_line('{"cmd":"ping"}', 15) is None

    absent = ipckit.NonBlockingFrameClient.try_connect(_unique_endpoint("missing"), 5)
    assert not absent.is_connected

    ep = _unique_endpoint("nbclient")
    emitted = []
    ready = threading.Event()

    def _daemon():
        with ipckit.LocalFrameListener.bind_exclusive(ep) as listener:
            ready.set()
            emit_srv = listener.accept_timeout(2000)
            sync_srv = listener.accept_timeout(2000)
            with emit_srv, sync_srv:
                line = emit_srv.read_line_timeout(1000)
                if line:
                    emitted.append(json.loads(line))
                req = sync_srv.read_line_timeout(1000)
                assert req is not None
                req_obj = json.loads(req)
                sync_srv.write_frame_timeout(
                    json.dumps({"pong": req_obj["ping"]}), 100
                )

    t = threading.Thread(target=_daemon, daemon=True)
    t.start()
    assert ready.wait(timeout=2.0)

    with ipckit.NonBlockingFrameClient.try_connect(ep, 200) as client:
        assert client.is_connected
        assert client.emit_json({"event": "status", "ok": True}) is True
        resp = client.request_line('{"ping":42}', 500)
        assert resp is not None
        assert json.loads(resp) == {"pong": 42}

    t.join(timeout=2.0)
    assert emitted == [{"event": "status", "ok": True}]

#!/usr/bin/env python3
"""Dependency-free client contract tests: no network and no paid model calls."""
import asyncio
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import wave

PATH = Path(__file__).resolve().parents[1] / "src/core/examples/speech_websocket.py"
SPEC = importlib.util.spec_from_file_location("speech_client", PATH)
client = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(client)


class Socket:
    def __init__(self):
        self.events = asyncio.Queue()
        self.sent = []
        self.id = None
        self.chunks = 0

    async def send(self, message):
        self.sent.append(message)
        if isinstance(message, bytes):
            self.chunks += 1
            assert not message.startswith(b"RIFF")
            return
        value = json.loads(message)
        action = value["header"]["action"]
        self.id = value["header"]["task_id"]
        if action == "run-task":
            await self.events.put(json.dumps({"header": {"event": "task-started", "task_id": self.id}, "payload": {}}))
        elif action == "continue-task":
            await self.events.put(b"\0\0")
        elif action == "finish-task":
            await self.events.put(json.dumps({"header": {"event": "task-finished", "task_id": self.id}, "payload": {"usage": {}}}))

    async def recv(self):
        return await self.events.get()


class ClientTests(unittest.TestCase):
    def test_asr_strips_wav_header_and_completes(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "speech.wav"
            with wave.open(str(path), "wb") as output:
                output.setnchannels(1)
                output.setsampwidth(2)
                output.setframerate(16000)
                output.writeframes(b"\0\0\1\0")
            ws = Socket()
            args = SimpleNamespace(mode="asr", file=path)
            with contextlib.redirect_stderr(io.StringIO()):
                asyncio.run(client.run_connection(args, ws))
            self.assertEqual(ws.chunks, 1)
            request = json.loads(ws.sent[0])
            self.assertEqual(request["payload"]["parameters"]["sample_rate"], 16000)
            self.assertEqual(json.loads(ws.sent[-1])["header"]["action"], "finish-task")

    def test_tts_sends_multiple_chunks_and_writes_raw_pcm(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "speech.pcm"
            args = SimpleNamespace(mode="tts", output=path, sample_rate=24000, voice="v", text="one\ntwo")
            ws = Socket()
            with contextlib.redirect_stderr(io.StringIO()):
                asyncio.run(client.run_connection(args, ws))
            self.assertEqual(path.read_bytes(), b"\0\0\0\0")
            self.assertEqual([json.loads(v)["header"]["action"] for v in ws.sent],
                             ["run-task", "continue-task", "continue-task", "finish-task"])
            with self.assertRaises(FileExistsError):
                asyncio.run(client.run_connection(args, Socket()))

    def test_wrong_task_and_task_failure_are_rejected(self):
        for value in [{"header": {"task_id": "other", "event": "task-started"}},
                      {"header": {"task_id": "id", "event": "task-failed"}}]:
            with self.assertRaises(RuntimeError):
                client.check_event(json.dumps(value), "id")

    def test_stdin_producer_is_cancelled_if_server_disconnects(self):
        async def check(path):
            cancelled = asyncio.Event()
            waiting = asyncio.Event()
            async def lines():
                try:
                    waiting.set()
                    await asyncio.Future()
                    yield "unreachable"
                finally:
                    cancelled.set()
            class Broken(Socket):
                async def recv(self):
                    if self.events.empty():
                        await waiting.wait()
                        raise RuntimeError("connection closed")
                    return await super().recv()
            args = SimpleNamespace(mode="tts", output=path, sample_rate=24000, voice="v", text=None)
            with patch.object(client, "stdin_lines", lines):
                async with asyncio.timeout(1):
                    with self.assertRaises(ExceptionGroup):
                        await client.run_connection(args, Broken())
            self.assertTrue(cancelled.is_set())
        with tempfile.TemporaryDirectory() as directory:
            asyncio.run(check(Path(directory) / "cancelled.pcm"))

    def test_cli_has_separate_native_routes(self):
        self.assertTrue(client.arguments(["asr", "--file", "speech.wav"]).url.endswith("/transcriptions/ws"))
        self.assertTrue(client.arguments(["tts", "--voice", "v"]).url.endswith("/speech/ws"))


if __name__ == "__main__":
    unittest.main()

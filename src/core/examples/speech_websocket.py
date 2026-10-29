#!/usr/bin/env python3
"""Native ASR/TTS client. Python 3.11+, websockets>=14,<16; no auto-retry.

Uses only the gateway key from RESTAI_GATEWAY_KEY, never a provider key.
ASR WAV input is streamed as paced mono PCM16; TTS stdin lines are sent as
independent text chunks while PCM output is written concurrently.
"""
import argparse
import asyncio
import contextlib
import json
import os
from pathlib import Path
import sys
import uuid
import wave


def command(task_id, action, input_):
    return {"header": {"action": action, "task_id": task_id, "streaming": "duplex"},
            "payload": {"input": input_}}


async def send_json(ws, value):
    await ws.send(json.dumps(value, ensure_ascii=False, separators=(",", ":")))


def check_event(message, task_id):
    if not isinstance(message, str):
        raise RuntimeError("expected a task control event")
    value = json.loads(message)
    if value.get("header", {}).get("task_id") != task_id:
        raise RuntimeError("unexpected task ID")
    if value["header"].get("event") == "task-failed":
        raise RuntimeError("speech task failed")
    return value


async def send_audio(ws, task_id, audio):
    rate = audio.getframerate()
    started = asyncio.get_running_loop().time()
    samples = 0
    while chunk := audio.readframes(max(1, rate // 10)):
        await asyncio.sleep(max(0, started + samples / rate - asyncio.get_running_loop().time()))
        await ws.send(chunk)
        samples += len(chunk) // 2
    await asyncio.sleep(max(0, started + samples / rate - asyncio.get_running_loop().time()))
    await send_json(ws, command(task_id, "finish-task", {}))


async def stdin_lines():
    # A cancellable POSIX pipe/terminal reader: no executor thread remains stuck
    # in stdin.readline() if the WebSocket disconnects while waiting for text.
    reader = asyncio.StreamReader(limit=65536)
    transport, _ = await asyncio.get_running_loop().connect_read_pipe(
        lambda: asyncio.StreamReaderProtocol(reader), sys.stdin)
    try:
        while line := await reader.readline():
            yield line.decode(sys.stdin.encoding or "utf-8")
    finally:
        transport.close()


async def send_text(ws, task_id, text):
    if text is None:
        async for line in stdin_lines():
            if line.strip():
                await send_json(ws, command(task_id, "continue-task", {"text": line}))
    else:
        for line in text.splitlines(keepends=True):
            if line.strip():
                await send_json(ws, command(task_id, "continue-task", {"text": line}))
                await asyncio.sleep(0)  # let audio reception progress even for small chunks
    await send_json(ws, command(task_id, "finish-task", {}))


async def receive(ws, task_id, output):
    while True:
        message = await ws.recv()
        if isinstance(message, bytes):
            if output is None:
                raise RuntimeError("unexpected ASR output audio")
            output.write(message)
            output.flush()
            continue
        value = check_event(message, task_id)
        kind = value["header"].get("event")
        if kind == "result-generated":
            sentence = value.get("payload", {}).get("output", {}).get("sentence")
            if sentence and not sentence.get("heartbeat"):
                # Print each revision with its identity instead of appending hypotheses.
                print(json.dumps({"sentence_id": sentence.get("sentence_id"),
                                  "begin_time": sentence.get("begin_time"),
                                  "text": sentence.get("text", ""),
                                  "final": sentence.get("sentence_end", False)},
                                 ensure_ascii=False), flush=True)
        elif kind == "task-finished":
            print(json.dumps({"complete": True, "usage": value.get("payload", {}).get("usage")},
                             ensure_ascii=False), file=sys.stderr, flush=True)
            return
        else:
            raise RuntimeError("unexpected speech server event")


async def run_connection(args, ws):
    asr = args.mode == "asr"
    task_id = str(uuid.uuid4())
    with contextlib.ExitStack() as files:
        audio = output = None
        if asr:
            audio = files.enter_context(wave.open(str(args.file), "rb"))
            if (audio.getnchannels() != 1 or audio.getsampwidth() != 2
                    or audio.getcomptype() != "NONE" or audio.getnframes() == 0
                    or audio.getframerate() not in (8000, 16000, 24000, 48000)):
                raise ValueError("ASR requires nonempty mono PCM16 WAV at 8/16/24/48 kHz")
            parameters = {"format": "pcm", "sample_rate": audio.getframerate(),
                          "intermediate_result_enabled": True}
        else:
            # Exclusive create protects existing audio. A failed task may leave a
            # partial file; only task-finished marks successful output.
            output = files.enter_context(Path(args.output).open("xb"))
            parameters = {"format": "pcm", "sample_rate": args.sample_rate, "voice": args.voice}
        request = command(task_id, "run-task", {})
        request["payload"].update(task_group="audio", task="asr" if asr else "tts",
                                  function="recognition" if asr else "SpeechSynthesizer",
                                  parameters=parameters)
        await send_json(ws, request)
        started = check_event(await asyncio.wait_for(ws.recv(), timeout=30), task_id)
        if started["header"].get("event") != "task-started":
            raise RuntimeError("provider did not start the task")
        async with asyncio.TaskGroup() as tasks:
            if asr:
                tasks.create_task(send_audio(ws, task_id, audio))
            else:
                tasks.create_task(send_text(ws, task_id, args.text))
            tasks.create_task(receive(ws, task_id, output))


def arguments(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    asr = modes.add_parser("asr")
    asr.add_argument("--file", type=Path, required=True)
    asr.add_argument("--url", default="ws://127.0.0.1:8080/v1/audio/transcriptions/ws")
    tts = modes.add_parser("tts")
    tts.add_argument("--voice", required=True)
    tts.add_argument("--output", type=Path, default=Path("speech.pcm"))
    tts.add_argument("--text", help="optional text; otherwise stream lines from stdin")
    tts.add_argument("--sample-rate", type=int, choices=(8000, 16000, 22050, 24000, 44100, 48000), default=24000)
    tts.add_argument("--url", default="ws://127.0.0.1:8080/v1/audio/speech/ws")
    return parser.parse_args(argv)


async def main(args):
    try:
        from websockets.asyncio.client import connect
    except ImportError as error:
        raise RuntimeError("install websockets>=14,<16 in your Python environment") from error
    key = os.environ.get("RESTAI_GATEWAY_KEY")
    headers = {"Authorization": f"Bearer {key}"} if key else None
    async with connect(args.url, additional_headers=headers, compression=None,
                       open_timeout=15, close_timeout=2, max_size=65536, max_queue=8) as ws:
        async with asyncio.timeout(600):
            await run_connection(args, ws)


if __name__ == "__main__":
    try:
        asyncio.run(main(arguments()))
    except (Exception, KeyboardInterrupt):
        # Don't print credential-bearing connection exceptions or mark partial
        # text/audio as successful after a failed/unfinished task.
        print("Speech task incomplete; check gateway logs, credentials, input and output path. "
              "Any received text/audio may be partial. No automatic retry.", file=sys.stderr)
        sys.exit(1)

#!/usr/bin/env python3
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


LOG_PATH = os.environ.get("CODEBUDDY_MOCK_LOG", "/tmp/codebuddy-mock-requests.jsonl")
MODE = os.environ.get("CODEBUDDY_MOCK_MODE", "text")
TEXT = os.environ.get("CODEBUDDY_MOCK_TEXT", "MOCK_API_OK")


def write_log(record):
    line = json.dumps(record, ensure_ascii=False)
    with open(LOG_PATH, "a", encoding="utf-8") as f:
        f.write(line + "\n")


def sse_chunk(completion_id, model, delta, finish_reason=None):
    obj = {
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": int(time.time()),
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    }
    return f"data: {json.dumps(obj, ensure_ascii=False)}\n\n"


def text_response(model, content):
    return {
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": int(time.time()),
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop",
            }
        ],
    }


def tool_response(model, call_id, name, arguments):
    return {
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": int(time.time()),
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "id": call_id,
                            "type": "function",
                            "function": {"name": name, "arguments": json.dumps(arguments)},
                        }
                    ],
                },
                "finish_reason": "tool_calls",
            }
        ],
    }


def sse_tool_chunk(completion_id, model, call_id, name, arguments, finish_reason=None):
    delta = {
        "role": "assistant",
        "tool_calls": [
            {
                "index": 0,
                "id": call_id,
                "type": "function",
                "function": {"name": name, "arguments": json.dumps(arguments)},
            }
        ],
    }
    obj = {
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": int(time.time()),
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    }
    return f"data: {json.dumps(obj, ensure_ascii=False)}\n\n"


def tool_sequence():
    return [
        ("Read", {"file_path": "README.md"}),
        ("Write", {"file_path": "result.txt", "content": "MOCK_FILE_OK\n"}),
        (
            "Bash",
            {
                "command": "sh -c 'test \"$(cat result.txt)\" = MOCK_FILE_OK && echo SHELL_CHECK_OK'",
                "description": "Verify the mock-generated file",
            },
        ),
    ]


class Handler(BaseHTTPRequestHandler):
    server_version = "CodeBuddyMock/1.0"

    def log_message(self, fmt, *args):
        pass

    def _send_json(self, obj, status=200):
        data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _send_sse(self, model, content):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        chunks = [
            sse_chunk("chatcmpl-mock", model, {"role": "assistant", "content": content}),
            sse_chunk("chatcmpl-mock", model, {}, "stop"),
            "data: [DONE]\n\n",
        ]
        for chunk in chunks:
            self.wfile.write(chunk.encode("utf-8"))
            self.wfile.flush()

    def _send_sse_tool(self, model, call_id, name, arguments):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        chunks = [
            sse_tool_chunk("chatcmpl-mock", model, call_id, name, arguments),
            sse_chunk("chatcmpl-mock", model, {}, "tool_calls"),
            "data: [DONE]\n\n",
        ]
        for chunk in chunks:
            self.wfile.write(chunk.encode("utf-8"))
            self.wfile.flush()

    def do_GET(self):
        write_log({"method": "GET", "path": self.path, "headers": dict(self.headers)})
        if self.path.rstrip("/") in ("/v1/models", "/models"):
            self._send_json(
                {
                    "object": "list",
                    "data": [{"id": "mock", "object": "model", "owned_by": "mock"}],
                }
            )
            return
        self._send_json({"error": {"message": "not found", "type": "not_found"}}, 404)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw.decode("utf-8"))
        except Exception:
            payload = {"_raw": raw.decode("utf-8", "replace")}
        write_log(
            {
                "method": "POST",
                "path": self.path,
                "headers": dict(self.headers),
                "body": payload,
            }
        )

        if self.path.rstrip("/") not in ("/v1/chat/completions", "/chat/completions"):
            self._send_json({"error": {"message": "not found", "type": "not_found"}}, 404)
            return

        model = payload.get("model", "mock")
        if MODE == "tool":
            messages = payload.get("messages") or []
            tool_messages = [m for m in messages if m.get("role") == "tool"]
            step = len(tool_messages)
            sequence = tool_sequence()
            if step < len(sequence):
                name, arguments = sequence[step]
                call_id = f"mock_call_{step + 1}"
                if payload.get("stream"):
                    self._send_sse_tool(model, call_id, name, arguments)
                else:
                    self._send_json(tool_response(model, call_id, name, arguments))
                return
            content = "MOCK_TASK_COMPLETE"
        elif MODE == "tui":
            raw = json.dumps(payload.get("messages") or [], ensure_ascii=False)
            if "TUI_SECOND_PROMPT" in raw:
                if "TUI_FIRST_PROMPT" in raw and "MOCK_TUI_REPLY_ONE" in raw:
                    content = "MOCK_TUI_REPLY_TWO_HISTORY_OK"
                else:
                    content = "MOCK_TUI_HISTORY_MISSING"
            elif "TUI_FIRST_PROMPT" in raw:
                content = "MOCK_TUI_REPLY_ONE"
            else:
                content = "MOCK_TUI_OTHER"
        else:
            content = TEXT

        if payload.get("stream"):
            self._send_sse(model, content)
        else:
            self._send_json(text_response(model, content))


def main():
    host = os.environ.get("CODEBUDDY_MOCK_HOST", "127.0.0.1")
    port = int(os.environ.get("CODEBUDDY_MOCK_PORT", "18080"))
    if os.path.exists(LOG_PATH):
        os.unlink(LOG_PATH)
    server = ThreadingHTTPServer((host, port), Handler)
    print(f"listening on http://{host}:{port} log={LOG_PATH} mode={MODE}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()

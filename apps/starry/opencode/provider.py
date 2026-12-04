"""Loopback-only model endpoint used by the OpenCode acceptance cases."""
import http.client
import json
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PORT = 18096
MODEL = "qwen-plus"
UPSTREAM = "dashscope.aliyuncs.com"


def request_model(key, body, timeout=90):
    connection = http.client.HTTPSConnection(UPSTREAM, timeout=timeout)
    try:
        connection.request("POST", "/compatible-mode/v1/chat/completions", body,
                           {"Content-Type": "application/json", "Authorization": "Bearer " + key})
        return connection, connection.getresponse()
    except Exception:
        connection.close()
        raise


def mock_response(data):
    """The only source of the challenge value is an actual tool result."""
    messages = data["messages"]
    user = next((m["content"] for m in reversed(messages) if m["role"] == "user"), "")
    found = None
    for message in messages:
        if message["role"] == "tool":
            matches = re.findall(r"\b[0-9a-f]{28}-?[0-9a-f]{4}\b", str(message.get("content", "")))
            if matches:
                found = matches[-1]
    finish = "stop"
    if found:
        delta = {"content": found[-4:] if "last four" in str(user) else found}
    elif "challenge.txt" in str(user) and any(t["function"]["name"] == "read" for t in data.get("tools", [])):
        # Read requires an absolute path; OpenCode includes the work directory in its system context.
        context = "\n".join(str(m["content"]) for m in messages if m["role"] == "system")
        project = re.search(r"/tmp/opencode-check\.[\w-]+/project", context)
        if not project:
            raise ValueError("missing guest working directory")
        args = {"filePath": project[0] + "/challenge.txt"}
        delta = {"tool_calls": [{"index": 0, "id": "call_read_file", "type": "function",
                  "function": {"name": "read", "arguments": json.dumps(args)}}]}
        finish = "tool_calls"
    else:
        delta = {"content": "File reading task"}
    if not data.get("stream"):
        return "application/json", json.dumps({"id": "test", "object": "chat.completion", "model": MODEL,
            "choices": [{"index": 0, "message": {"role": "assistant", **delta}, "finish_reason": finish}]}).encode()
    events = []
    for chunk, reason in [({"role": "assistant"}, None), (delta, None), ({}, finish)]:
        events.append("data: " + json.dumps({"id": "test", "object": "chat.completion.chunk",
            "model": MODEL, "choices": [{"index": 0, "delta": chunk, "finish_reason": reason}]}))
    return "text/event-stream", ("\n\n".join(events + ["data: [DONE]", ""]) + "\n").encode()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status, mime, body):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/health":
            self.reply(200, "text/plain", self.server.mode.encode())
        else:
            self.send_error(404)

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        try:
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.server.mode == "mock":
                mime, result = mock_response(json.loads(body))
                self.reply(200, mime, result)
                return
            conn, res = request_model(self.server.key, body)
            try:
                print("provider http", res.status, flush=True)
                if res.status != 200:
                    self.reply(res.status, "application/json", b'{"error":{"message":"provider request rejected"}}')
                    return
                self.send_response(200)
                self.send_header("Content-Type", res.getheader("Content-Type"))
                self.end_headers()
                while chunk := res.read1(16384):
                    self.wfile.write(chunk)
                    self.wfile.flush()
            finally:
                conn.close()
        except (BrokenPipeError, ConnectionResetError):
            return
        except Exception as err:
            print("request error", type(err).__name__, flush=True)
            self.send_error(502)


def main():
    server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    server.mode = "mock"
    secret = Path("/dev/shm/opencode-key")
    server.key = secret.read_text().strip() if secret.exists() else ""
    secret.unlink(missing_ok=True)
    if server.key:
        try:
            probe = {"model": MODEL, "messages": [{"role": "user", "content": "Reply OK"}], "max_tokens": 8}
            conn, res = request_model(server.key, json.dumps(probe), timeout=30)
            try:
                print("credential probe HTTP", res.status, flush=True)
                if res.status == 200:
                    server.mode = "dashscope"
            finally:
                conn.close()
        except OSError as err:
            print("credential probe", type(err).__name__, flush=True)
    print("backend=" + server.mode, flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()

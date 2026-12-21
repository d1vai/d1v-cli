"""A scripted model server for agent benchmarks.

Speaks the three wire formats the compared agents use, streaming and not:

- OpenAI Chat Completions  (POST .../chat/completions)   d1vd, pi, OpenCode
- OpenAI Responses         (POST .../responses)          Codex
- Anthropic Messages       (POST .../messages)           Claude Code

Every request is recorded with its arrival time, size and what it carries (system
prompt, tool definitions, messages), so a run can be measured without spending
model money. Replies are scripted:

- scenario "text": every request gets a short text answer.
- scenario "tool": a request that offers a shell tool and carries no tool result
  yet gets one call to that tool (`echo bench-ok`); once the result is back, a
  short text answer. Requests without a shell tool (titles, summaries) get text.

Control endpoints (JSON):

- POST /_bench/reset    {"scenario": "text" | "tool", "command": "...", "tool_args": {...}}
                        clears the record; `command` replaces `echo bench-ok` in the shell
                        call and `tool_args` adds fields to it (e.g. run_in_background)
- GET  /_bench/requests                                 the record so far

Standard library only, so it runs anywhere Python 3.9+ runs.
"""

from __future__ import annotations

import argparse
import json
import re
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REPLY_TEXT = "bench-ok: done."
SHELL_TOOL_NAMES = ("bash", "shell", "exec_command", "run_shell_command", "shell_command")
BENCH_COMMAND = "echo bench-ok"
# Extra arguments for the shell call, set per run through /_bench/reset ("tool_args").
TOOL_ARGS: dict = {}


class Record:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.scenario = "text"
        self.command = BENCH_COMMAND
        self.extra_args: dict = {}
        self.requests: list[dict] = []

    def reset(self, scenario: str, command: str | None = None,
              extra_args: dict | None = None) -> None:
        with self.lock:
            self.scenario = scenario
            self.command = command or BENCH_COMMAND
            self.extra_args = extra_args or {}
            self.requests = []

    def add(self, entry: dict) -> None:
        with self.lock:
            self.requests.append(entry)

    def snapshot(self) -> dict:
        with self.lock:
            return {"scenario": self.scenario, "requests": list(self.requests)}


RECORD = Record()


# --------------------------------------------------------------------------------------
# Reading requests


def text_len(value) -> int:
    """Characters of text in a system prompt or message content, whatever its shape."""
    if value is None:
        return 0
    if isinstance(value, str):
        return len(value)
    if isinstance(value, list):
        return sum(text_len(item) for item in value)
    if isinstance(value, dict):
        for key in ("text", "content", "input_text", "output"):
            if key in value:
                return text_len(value[key])
    return 0


def tool_name(tool: dict) -> str:
    if "function" in tool and isinstance(tool["function"], dict):
        return tool["function"].get("name", "")
    return tool.get("name", "")


def tool_schema(tool: dict) -> dict:
    if "function" in tool and isinstance(tool["function"], dict):
        return tool["function"].get("parameters") or {}
    return tool.get("input_schema") or tool.get("parameters") or {}


def describe(api: str, body: dict) -> dict:
    """What a request carries: prompt sizes, tools, and whether a tool result came back."""
    tools = body.get("tools") or []
    system_chars = 0
    messages = []
    has_tool_result = False
    if api == "anthropic":
        system_chars = text_len(body.get("system"))
        messages = body.get("messages") or []
        for message in messages:
            content = message.get("content")
            if isinstance(content, list) and any(
                isinstance(block, dict) and block.get("type") == "tool_result" for block in content
            ):
                has_tool_result = True
    elif api == "responses":
        system_chars = text_len(body.get("instructions"))
        messages = body.get("input") if isinstance(body.get("input"), list) else []
        for item in messages:
            if item.get("role") in ("system", "developer"):
                system_chars += text_len(item.get("content"))
            if item.get("type") in ("function_call_output", "custom_tool_call_output"):
                has_tool_result = True
    else:
        messages = body.get("messages") or []
        for message in messages:
            if message.get("role") in ("system", "developer"):
                system_chars += text_len(message.get("content"))
            if message.get("role") == "tool":
                has_tool_result = True
    tool_bytes = len(json.dumps(tools, ensure_ascii=False).encode())
    return {
        "model": body.get("model"),
        "stream": bool(body.get("stream")),
        "system_chars": system_chars,
        "tools": len(tools),
        "tool_names": [tool_name(tool) for tool in tools][:200],
        "tool_bytes": tool_bytes,
        "messages": len(messages),
        "has_tool_result": has_tool_result,
    }


def shell_tool(tools: list[dict]) -> tuple[str, dict] | None:
    """The offered shell tool and the arguments that run the bench command with it."""
    for tool in tools:
        name = tool_name(tool)
        if name.lower() not in SHELL_TOOL_NAMES:
            continue
        properties = (tool_schema(tool) or {}).get("properties") or {}
        args: dict = {}
        for key in ("command", "cmd"):
            if key in properties:
                kind = properties[key].get("type")
                command = RECORD.command
                args[key] = ["bash", "-lc", command] if kind == "array" else command
                break
        else:
            continue
        # Fill other required fields with harmless values (descriptions, timeouts).
        for key in (tool_schema(tool) or {}).get("required") or []:
            if key in args:
                continue
            kind = (properties.get(key) or {}).get("type")
            args[key] = {"string": "bench", "integer": 10000, "number": 10000,
                         "boolean": False, "array": []}.get(kind, "bench")
        args.update({k: v for k, v in RECORD.extra_args.items()
                     if k in properties or not properties})
        return name, args
    return None


def plan_reply(api: str, body: dict, info: dict) -> tuple[str, dict | None]:
    """("text", None) or ("tool", {"name", "args"}) for this request."""
    if RECORD.snapshot()["scenario"] != "tool" or info["has_tool_result"]:
        return "text", None
    tool = shell_tool(body.get("tools") or [])
    if tool is None:
        return "text", None
    return "tool", {"name": tool[0], "args": tool[1]}


# --------------------------------------------------------------------------------------
# Replies


def usage_numbers(body_bytes: int) -> tuple[int, int]:
    return max(1, body_bytes // 4), 8


def chat_reply(handler, body, kind, call, body_bytes):
    model = body.get("model") or "fake-model"
    prompt_tokens, completion_tokens = usage_numbers(body_bytes)
    usage = {"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens,
             "total_tokens": prompt_tokens + completion_tokens}
    rid = "chatcmpl-" + uuid.uuid4().hex[:12]
    call_id = "call_" + uuid.uuid4().hex[:12]
    if not body.get("stream"):
        message = {"role": "assistant", "content": REPLY_TEXT if kind == "text" else None}
        if kind == "tool":
            message["tool_calls"] = [{"id": call_id, "type": "function", "function": {
                "name": call["name"], "arguments": json.dumps(call["args"])}}]
        handler.send_json({"id": rid, "object": "chat.completion", "created": int(time.time()),
                           "model": model, "choices": [{"index": 0, "message": message,
                           "finish_reason": "stop" if kind == "text" else "tool_calls"}],
                           "usage": usage})
        return

    def chunk(delta, finish=None, with_usage=False):
        data = {"id": rid, "object": "chat.completion.chunk", "created": int(time.time()),
                "model": model, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
        if with_usage:
            data["usage"] = usage
        return data

    events = [chunk({"role": "assistant", "content": ""})]
    if kind == "text":
        events.append(chunk({"content": REPLY_TEXT}))
        events.append(chunk({}, "stop", True))
    else:
        events.append(chunk({"tool_calls": [{"index": 0, "id": call_id, "type": "function",
                      "function": {"name": call["name"], "arguments": json.dumps(call["args"])}}]}))
        events.append(chunk({}, "tool_calls", True))
    handler.send_sse([(None, event) for event in events] + [(None, "[DONE]")])


def responses_reply(handler, body, kind, call, body_bytes):
    model = body.get("model") or "fake-model"
    prompt_tokens, completion_tokens = usage_numbers(body_bytes)
    usage = {"input_tokens": prompt_tokens, "output_tokens": completion_tokens,
             "total_tokens": prompt_tokens + completion_tokens,
             "input_tokens_details": {"cached_tokens": 0},
             "output_tokens_details": {"reasoning_tokens": 0}}
    rid = "resp_" + uuid.uuid4().hex[:12]
    if kind == "text":
        item = {"id": "msg_" + uuid.uuid4().hex[:12], "type": "message", "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": REPLY_TEXT, "annotations": []}]}
    else:
        item = {"id": "fc_" + uuid.uuid4().hex[:12], "type": "function_call", "status": "completed",
                "call_id": "call_" + uuid.uuid4().hex[:12], "name": call["name"],
                "arguments": json.dumps(call["args"])}
    response = {"id": rid, "object": "response", "created_at": int(time.time()), "model": model,
                "status": "completed", "output": [item], "usage": usage}
    if not body.get("stream"):
        handler.send_json(response)
        return
    started = dict(response, status="in_progress", output=[], usage=None)
    events = [("response.created", {"type": "response.created", "response": started}),
              ("response.in_progress", {"type": "response.in_progress", "response": started})]
    if kind == "text":
        empty = dict(item, status="in_progress", content=[])
        part = {"type": "output_text", "text": "", "annotations": []}
        events += [
            ("response.output_item.added", {"type": "response.output_item.added",
             "output_index": 0, "item": empty}),
            ("response.content_part.added", {"type": "response.content_part.added",
             "item_id": item["id"], "output_index": 0, "content_index": 0, "part": part}),
            ("response.output_text.delta", {"type": "response.output_text.delta",
             "item_id": item["id"], "output_index": 0, "content_index": 0, "delta": REPLY_TEXT}),
            ("response.output_text.done", {"type": "response.output_text.done",
             "item_id": item["id"], "output_index": 0, "content_index": 0, "text": REPLY_TEXT}),
            ("response.content_part.done", {"type": "response.content_part.done",
             "item_id": item["id"], "output_index": 0, "content_index": 0,
             "part": item["content"][0]}),
        ]
    else:
        events += [
            ("response.output_item.added", {"type": "response.output_item.added",
             "output_index": 0, "item": dict(item, arguments="", status="in_progress")}),
            ("response.function_call_arguments.delta", {
             "type": "response.function_call_arguments.delta", "item_id": item["id"],
             "output_index": 0, "delta": item["arguments"]}),
            ("response.function_call_arguments.done", {
             "type": "response.function_call_arguments.done", "item_id": item["id"],
             "output_index": 0, "arguments": item["arguments"]}),
        ]
    events += [
        ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0,
         "item": item}),
        ("response.completed", {"type": "response.completed", "response": response}),
    ]
    handler.send_sse(events)


def anthropic_reply(handler, body, kind, call, body_bytes):
    model = body.get("model") or "fake-model"
    prompt_tokens, completion_tokens = usage_numbers(body_bytes)
    mid = "msg_" + uuid.uuid4().hex[:12]
    if kind == "text":
        block = {"type": "text", "text": REPLY_TEXT}
    else:
        block = {"type": "tool_use", "id": "toolu_" + uuid.uuid4().hex[:12],
                 "name": call["name"], "input": call["args"]}
    stop = "end_turn" if kind == "text" else "tool_use"
    if not body.get("stream"):
        handler.send_json({"id": mid, "type": "message", "role": "assistant", "model": model,
                           "content": [block], "stop_reason": stop, "stop_sequence": None,
                           "usage": {"input_tokens": prompt_tokens,
                                     "output_tokens": completion_tokens}})
        return
    start_block = dict(block, input={})
    if kind == "text":
        start_block = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": REPLY_TEXT}
    else:
        delta = {"type": "input_json_delta", "partial_json": json.dumps(call["args"])}
    events = [
        ("message_start", {"type": "message_start", "message": {
            "id": mid, "type": "message", "role": "assistant", "model": model, "content": [],
            "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": prompt_tokens, "output_tokens": 1}}}),
        ("content_block_start", {"type": "content_block_start", "index": 0,
                                 "content_block": start_block}),
        ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": delta}),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", {"type": "message_delta",
                           "delta": {"stop_reason": stop, "stop_sequence": None},
                           "usage": {"output_tokens": completion_tokens}}),
        ("message_stop", {"type": "message_stop"}),
    ]
    handler.send_sse(events)


# --------------------------------------------------------------------------------------
# Server


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "bench-mock/1"

    def log_message(self, *_args):  # quiet
        pass

    def send_json(self, data, status=200):
        raw = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def send_sse(self, events):
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()
        for name, data in events:
            payload = data if isinstance(data, str) else json.dumps(data)
            frame = (f"event: {name}\n" if name else "") + f"data: {payload}\n\n"
            self.wfile.write(frame.encode())
            self.wfile.flush()
        self.close_connection = True

    def read_body(self) -> bytes:
        length = int(self.headers.get("content-length") or 0)
        return self.rfile.read(length) if length else b""

    def do_GET(self):
        path = self.path.split("?")[0]
        if path == "/_bench/requests":
            self.send_json(RECORD.snapshot())
            return
        RECORD.add({"t": time.time(), "method": "GET", "path": path, "api": "other", "bytes": 0})
        if path.endswith("/models"):
            self.send_json({"object": "list", "data": [
                {"id": "fake-model", "object": "model", "owned_by": "bench"}]})
            return
        self.send_json({"error": {"message": "not found"}}, 404)

    def do_HEAD(self):
        self.send_response(200)
        self.end_headers()

    def do_POST(self):
        arrived = time.time()
        path = self.path.split("?")[0]
        raw = self.read_body()
        if path == "/_bench/reset":
            request = json.loads(raw or b"{}")
            scenario = request.get("scenario") or "text"
            RECORD.reset(scenario, request.get("command"), request.get("tool_args"))
            self.send_json({"ok": True, "scenario": scenario})
            return
        try:
            body = json.loads(raw or b"{}")
        except ValueError:
            body = {}
        if path.endswith("/count_tokens"):
            RECORD.add({"t": arrived, "method": "POST", "path": path, "api": "count_tokens",
                        "bytes": len(raw)})
            self.send_json({"input_tokens": max(1, len(raw) // 4)})
            return
        if re.search(r"/chat/completions$", path):
            api, reply = "chat", chat_reply
        elif re.search(r"/responses$", path):
            api, reply = "responses", responses_reply
        elif re.search(r"/messages$", path):
            api, reply = "anthropic", anthropic_reply
        else:
            RECORD.add({"t": arrived, "method": "POST", "path": path, "api": "other",
                        "bytes": len(raw)})
            self.send_json({"error": {"message": "not found"}}, 404)
            return
        info = describe(api, body)
        kind, call = plan_reply(api, body, info)
        RECORD.add(dict(info, t=arrived, method="POST", path=path, api=api, bytes=len(raw),
                        reply=kind, call=call and call["name"]))
        reply(self, body, kind, call, len(raw))


def serve(port: int) -> ThreadingHTTPServer:
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--scenario", default="text", choices=("text", "tool"))
    args = parser.parse_args()
    RECORD.reset(args.scenario)
    server = serve(args.port)
    print(f"mock model on http://127.0.0.1:{server.server_address[1]}", flush=True)
    try:
        threading.Event().wait()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()

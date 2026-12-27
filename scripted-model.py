"""A loopback Anthropic API that plays the model for the demo: no key, no network."""
import http.server, json, re, sys, time
def text_of(c):
    return c if isinstance(c, str) else "\n".join(b.get("text", "") for b in c if b.get("type") == "text")
class Mock(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_): pass
    def do_HEAD(self): self.send_response(200); self.end_headers()
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
        if "count_tokens" in self.path:
            self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers()
            return self.wfile.write(b'{"input_tokens": 10}')
        msgs = body.get("messages", [])
        # The turn: what follows the last prompt that is not a tool result.
        start, said = 0, ""
        for i, m in enumerate(msgs):
            c = m["content"]
            if m["role"] == "user" and not (isinstance(c, list) and any(b.get("type") == "tool_result" for b in c)):
                start, said = i, text_of(c)
        done = [b for m in msgs[start:] if m["role"] == "assistant" and isinstance(m["content"], list) for b in m["content"] if b.get("type") == "tool_use"]
        everything = "\n".join(text_of(m["content"]) for m in msgs)
        name = re.search(r"YOUR NAME: (\S+)", everything)
        tools = {t["name"] for t in body.get("tools", [])}
        step, wait = None, 0.5
        if not tools: step = {"type": "text", "text": "OK"}
        elif name:
            wait = 2
            task = re.search(r"OMAR TASK ID: (\S+)", everything)
            rounds = 12 if name[1] == "fix-flaky-test" else 60
            if len(done) < rounds: step = self.tool("Bash", {"command": f"sleep 3; echo step {len(done) + 1}", "description": f"Run step {len(done) + 1}"})
            elif len(done) == rounds and task: step = self.tool("mcp__omar__finish_task", {"task_id": task[1], "status": "completed", "result": "Fixed"})
            else: step = {"type": "text", "text": "Done."}
        elif "Fix the flaky test" in said and "Start long-job" not in said:
            order = [("mcp__omar__add_project", {"name": "Bug fixes"})] + [("mcp__omar__spawn_agent", {"name": n, "project_id": 1, "task": t, "backend": "claude", "workdir": "/tmp"}) for n, t in (("fix-flaky-test", "Fix the flaky scheduler test"), ("docs-writer", "Document the fix"))]
            step = self.tool(*order[len(done)]) if len(done) < 3 else {"type": "text", "text": "Two workers are on it."}
        elif m2 := re.findall(r"Start (\S+) in project (\d+)", said):
            step = self.tool("mcp__omar__spawn_agent", {"name": m2[-1][0], "project_id": int(m2[-1][1]), "task": "Long job", "backend": "claude", "workdir": "/tmp"}) if not done else {"type": "text", "text": "Started."}
        elif "Stop docs-writer" in said:
            step = self.tool("mcp__omar__kill_agent", {"name": "docs-writer"}) if not done else {"type": "text", "text": "Stopped docs-writer."}
        else: step = {"type": "text", "text": "Noted."}
        print(name and name[1], len(done), step.get("name") or step["text"], repr(said[:80]), flush=True)
        time.sleep(wait); self.reply(step, body)
    def tool(self, name, args): return {"type": "tool_use", "id": f"toolu_{time.time_ns()}", "name": name, "input": args}
    def reply(self, block, body):
        call = block["type"] == "tool_use"
        n = len(json.dumps(body)) // 4
        usage = {"input_tokens": 2, "cache_read_input_tokens": n, "cache_creation_input_tokens": 1500, "output_tokens": 5}
        msg = {"id": f"msg_{time.time_ns()}", "type": "message", "role": "assistant", "model": body.get("model"), "content": [block], "stop_reason": "tool_use" if call else "end_turn", "stop_sequence": None, "usage": usage}
        self.send_response(200)
        if not body.get("stream"):
            self.send_header("Content-Type", "application/json"); self.end_headers()
            return self.wfile.write(json.dumps(msg).encode())
        self.send_header("Content-Type", "text/event-stream"); self.end_headers()
        delta = {"type": "input_json_delta", "partial_json": json.dumps(block["input"])} if call else {"type": "text_delta", "text": block["text"]}
        empty = dict(block, input={}) if call else dict(block, text="")
        for name, data in [("message_start", {"message": dict(msg, content=[])}), ("content_block_start", {"index": 0, "content_block": empty}), ("content_block_delta", {"index": 0, "delta": delta}), ("content_block_stop", {"index": 0}), ("message_delta", {"delta": {"stop_reason": msg["stop_reason"], "stop_sequence": None}, "usage": {"output_tokens": 400}}), ("message_stop", {})]:
            self.wfile.write(f"event: {name}\ndata: {json.dumps(dict(data, type=name))}\n\n".encode())
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Mock).serve_forever()

"""Loopback stand-in for an OpenAI-compatible speech-to-text and language-model server.

Used by demo/record-docs.sh to record the documentation pictures. Every answer is synthetic and
fixed: no model runs, nothing leaves the machine, and requests are neither logged nor stored.

    python3 -I demo/mock-server.py PORT [DELAY_SECONDS]

Endpoints: GET */models, POST */audio/transcriptions and POST */chat/completions. Which reply
a chat request gets depends on taskvoice's system prompt (structuring, question, meeting or the
doctor probe); which transcript an audio upload gets depends on its size, so the scenes can
send different recordings.
"""

import json
import re
import sys
import time
from datetime import date, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1])
DELAY = float(sys.argv[2]) if len(sys.argv) > 2 else 0.8
TOMORROW = (date.today() + timedelta(days=1)).isoformat()

# The README sentence (memo.wav, about 2 seconds) and two shorter phone memos for the inbox.
SPOKEN = "Send the draft tomorrow. The editor needs a PDF. I finished the figures."
SHORT_MEMOS = [
    (40_000, "Ask Ben for the camera-ready template."),
    (56_000, "The ablation run is done. Rank 16 matched full fine-tuning."),
]

MEETING = {
    "title": "Weekly paper sync",
    "summary": "The team submits the draft on Friday and reruns the baseline on the new split first.",
    "key_decisions": ["Submit the draft on Friday", "Report every number on the new data split"],
    "discussion_topics": [{"topic": "Baseline", "bullets": ["The old split leaks test sentences"]}],
    "open_questions": ["Does the venue accept supplementary video?"],
    "items": [
        {"kind": "todo", "description": "[Ana] Regenerate the figures with the new split", "tags": []},
        {"kind": "todo", "description": "[Ben] Check related work for 2026 papers", "tags": []},
        {"kind": "finding", "description": "The old data split leaks test sentences", "tags": []},
    ],
}


def transcript_for(size):
    for limit, text in SHORT_MEMOS:
        if size < limit:
            return text
    return SPOKEN


def open_task_id(workspace, word):
    """The ID of the first open task in the workspace data whose JSON object mentions `word`."""
    for blob in re.findall(r"\{[^{}]*\}", workspace):
        if word in blob.lower():
            found = re.search(r'"id"\s*:\s*"?(\d+)', blob)
            if found:
                return found.group(1)
    return None


def structure(user):
    workspace, _, said = user.rpartition("Utterance to structure:")
    said = said.lower()
    items = []
    if "draft" in said:
        items.append({"kind": "todo", "description": "Send draft", "due": TOMORROW, "tags": []})
    if "pdf" in said:
        items.append({"kind": "finding", "description": "Editor needs a PDF", "tags": []})
    if "figures" in said:
        target = open_task_id(workspace, "figures")
        if target:
            items.append({"kind": "done", "target": target, "description": "", "tags": []})
    if "birthday" in said:
        items.append({"kind": "todo", "description": "Buy a birthday present", "tags": []})
    if "template" in said:
        items.append({"kind": "todo", "description": "Ask Ben for the camera-ready template", "tags": []})
    if "ablation" in said:
        items.append({"kind": "finding", "description": "LoRA rank 16 matched full fine-tuning", "tags": []})
        target = open_task_id(workspace, "ablation")
        if target:
            items.append({"kind": "done", "target": target, "description": "", "tags": []})
    if not items:
        items.append({"kind": "todo", "description": said.strip().capitalize(), "tags": []})
    return json.dumps({"items": items})


def answer(user):
    """An answer that cites the finding about the PDF and the draft task by their refs."""
    refs = {}
    found = re.search(r"```json\n(.*?)\n```", user, re.S)
    data = json.loads(found.group(1)) if found else {}
    for item in data.get("logged_findings", []):
        if "pdf" in item.get("description", "").lower():
            refs.setdefault("pdf", item.get("ref"))
    for item in data.get("pending_todos", []):
        if "send draft" in item.get("description", "").lower():
            refs.setdefault("draft", item.get("ref"))
    pdf = f" [{refs['pdf']}]" if refs.get("pdf") else ""
    draft = f" [{refs['draft']}]" if refs.get("draft") else ""
    return (
        f"- The editor needs the draft as a **PDF**{pdf}.\n"
        f"- **Send draft** is due tomorrow{draft}.\n"
        "- Nothing else in this project mentions the editor."
    )


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, obj):
        body = json.dumps(obj).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.send_json({"object": "list", "data": [{"id": "whisper-large-v3"}, {"id": "qwen3-8b"}]})

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        time.sleep(DELAY)
        if self.path.endswith("/audio/transcriptions"):
            return self.send_json({"text": transcript_for(len(raw))})
        messages = json.loads(raw or b"{}").get("messages", [])
        system = " ".join(str(m.get("content", "")) for m in messages if m.get("role") == "system")
        user = " ".join(str(m.get("content", "")) for m in messages if m.get("role") != "system")
        if '{"ok": true}' in system + user:
            content = '{"ok": true}'
        elif "meeting note-taker" in system:
            content = json.dumps(MEETING)
        elif "convert spoken or typed" in system:
            content = structure(user)
        elif "answering questions" in system:
            content = answer(user)
        else:
            content = "- Send draft is due tomorrow."
        usage = {"prompt_tokens": 900, "completion_tokens": 60, "total_tokens": 960}
        self.send_json({"choices": [{"message": {"role": "assistant", "content": content}}], "usage": usage})


ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()

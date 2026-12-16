"""The always-on live session: one realtime model hears the user and watches
the screen; its function calls become Freefall line commands.

    mic PCM ──────────────┐
    screen frames (≤fps) ─┼─> LiveBackend (Gemini Live / OpenAI Realtime / Qwen)
                          │         │ tool calls          │ transcripts, audio
                          │         v                     v
                          │   act / find / check / say / task   -> client bubble, speaker
                          │     │      │      │            └─ delegate -> planner loop
                          │     │      │      └─ Decider (Decisions API)
                          │     │      └─ Resolver: AX tree -> grounding model
                          │     └─ Session.live_act -> safety gate -> computer.commands
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import shutil
import subprocess
import sys
import time
import uuid
from dataclasses import dataclass, field
from io import BytesIO
from pathlib import Path
from typing import Any

from PIL import Image, ImageChops

from .. import draw
from ..commands import POINTER, Command, Rejected, parse_line
from ..decide.base import Question
from ..types import Frame, ToolSpec
from .base import LiveBackend, LiveEvent, Usage
from .resolve import Found, Resolver

LIVE_PROMPT = f"""You are AeroVision, a voice and screen assistant on the user's {"Windows PC" if sys.platform == "win32" else "Mac"}. You hear the user live and see their screen as a video (about one frame per second; the newest frame is the current screen).

Language rule: ALWAYS speak and respond in natural, clear Mandarin Chinese (简体中文/普通话) unless the user explicitly speaks or asks for another language. Never switch to random languages.

Speed & Reliability rules:
- For creating a NEW file/folder (including on Desktop / 桌面): call file(op="write", ..., open_after=true) so it creates the file in 10ms AND opens it immediately for the user to see. NEVER right-click the desktop to create files.
- IMPORTANT: If Notepad or another editor is ALREADY OPEN on screen and the user asks you to write/replace text inside it, DO NOT edit the file on disk with file(...) (Notepad will not auto-reload!). Instead, click inside the text editing area (use @"文本编辑器" or @"编辑区", NEVER click the filename tab!) and call clipboard(op="set", text="...", paste=true, select_all=true) — do NOT emit act and clipboard in parallel in the same turn, or pass select_all=true to clipboard directly after focusing!
- For opening websites or web searches: call shell('Start-Process "https://..."') for instant 10ms browser launch.
- For system settings (Bluetooth, Display, Sound, etc.): call shell('Start-Process "ms-settings:..."') directly.
- For clicking visual UI buttons, icons, menus, or web elements: use act(lines) with click/double @"target" or instant keyboard shortcuts (like press alt+f4 to close the active window, press ctrl+w to close a tab, press ctrl+s to save, open "notepad"). NEVER use shell taskkill to close ordinary windows—always use act(["press alt+f4"]).

Act with tools as soon as the request is clear, even mid-sentence; harmless steps need no permission. Keep spoken replies brief and natural, and never read out coordinates.
Honesty rule: NEVER say you created, opened, closed, clicked, or changed something unless you ACTUALLY called the tool and received ok=true in this turn. If a tool fails, say so briefly.

Tools:
- file(op, path, content, dest, open_after): direct OS file & folder operations (10ms, 100% reliable):
    op="write" (create/overwrite file), "append", "mkdir" (create folder), "read", "list", "move" (rename/move to dest), "delete" (asks user confirmation).
    path supports shortcuts like "Desktop/note.txt", "桌面/测试.txt", "Documents/...", "Downloads/...", or full paths like "D:/foo.txt".
- shell(command, timeout_s): run a PowerShell (Windows) / shell command directly for fine-grained system, file search, batch, or automation tasks. Destructive commands automatically ask the user for confirmation.
- clipboard(op, text, paste): op="set" copies UTF-8 text to clipboard (if paste=true, immediately pastes it with Ctrl+V into the focused app); op="get" reads current clipboard text.
- act(lines): run Freefall GUI command lines in order, one per item:
    open "notepad"     click @"target"    double @"target"    move @"target"    scroll @"target" 0 5
    type "text"        press enter        press {"ctrl" if sys.platform == "win32" else "cmd"}+a       wait 300
  @"target" is a short description of a visible element ("search field", "Search button", "second result"); Freefall locates it. A ref from find (@t1) also works. Never write pixel coordinates.
  To fill a field: click @"the field", then type "text", then press enter if it should submit.
- find(target): check whether an element exists and where; returns a ref like t1.
- check(question): yes/no question about the current screen, answered by a fast verifier. Use it to confirm an outcome instead of guessing.
- say(text): show a short message on screen (for things the user must read).
- draw(lines): draw on the user's screen to show where, never acting, one line per item:
    circle @"target" 30    step 1 @"target" "Type here"    label @"target" "This one"    arrow 40 40 @"target"
    answer "a written answer with details"    clear
  @"target" becomes the target's centre. Drawings fade after a few seconds; Esc clears them.
- task(op, text): op "delegate" hands long or multi-app jobs to the planner (it works while you keep talking; you get a note when it ends), "add" notes a task for later, "status" lists tasks, "stop" stops the delegated job.

If a tool fails, fix it or tell the user in a few words. If the user corrects you, follow the correction. Spelled letters ("J E V") mean that exact word."""

TOOLS = [
    ToolSpec(
        "file",
        'Direct OS file/folder operations (100% reliable, instant). Use this instead of GUI right-click menus for creating, editing, reading, listing, moving, or deleting files/folders. Supports "Desktop/...", "桌面/...", "Documents/...", "Downloads/...", or full paths.',
        {
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["write", "create", "append", "mkdir", "read", "list", "move", "rename", "delete"],
                },
                "path": {"type": "string", "description": "File or folder path (e.g. 'Desktop/test.txt')."},
                "content": {"type": "string", "description": "UTF-8 text content for write/create/append."},
                "dest": {"type": "string", "description": "Destination path for move/rename."},
                "open_after": {
                    "type": "boolean",
                    "description": "Open the created/written file or folder immediately so the user sees it.",
                },
            },
            "required": ["op", "path"],
        },
    ),
    ToolSpec(
        "shell",
        "Run a PowerShell (Windows) or shell command for fine-grained system, search, batch, or automation tasks. Destructive commands ask user confirmation.",
        {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Command to execute."},
                "timeout_s": {"type": "integer", "description": "Optional timeout in seconds (default 20, max 60)."},
            },
            "required": ["command"],
        },
    ),
    ToolSpec(
        "clipboard",
        "Read or write the system clipboard. With op='set' and paste=true, instantly pastes Chinese or long text into the focused input box (set select_all=true to replace existing text cleanly).",
        {
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["set", "get"]},
                "text": {"type": "string", "description": "Text to put on clipboard when op='set'."},
                "paste": {"type": "boolean", "description": "If true with op='set', immediately press Ctrl+V."},
                "select_all": {
                    "type": "boolean",
                    "description": "If true with paste=true, press Ctrl+A before Ctrl+V to replace all text in the focused editor.",
                },
            },
            "required": ["op"],
        },
    ),
    ToolSpec(
        "act",
        'Run Freefall command lines in order (click @"target", type "text", press KEY, scroll, wait). Use @"description" or a find ref instead of coordinates.',
        {
            "type": "object",
            "properties": {
                "lines": {"type": "array", "items": {"type": "string"}, "description": "One command per item."}
            },
            "required": ["lines"],
        },
    ),
    ToolSpec(
        "find",
        "Locate a visible UI element by description. Returns a ref (t1, t2...) for act, or found=false.",
        {"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]},
    ),
    ToolSpec(
        "check",
        "Ask a fast verifier a yes/no question about the current screen, e.g. 'Does the result list show Jev?'.",
        {"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]},
    ),
    ToolSpec(
        "say",
        "Show a short message to the user on screen.",
        {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    ),
    ToolSpec(
        "draw",
        'Draw on the user\'s screen to show where (circle, arrow, step badge, label, answer card, clear). Never acts. Use @"description" for a place.',
        {
            "type": "object",
            "properties": {
                "lines": {"type": "array", "items": {"type": "string"}, "description": "One draw line per item."}
            },
            "required": ["lines"],
        },
    ),
    ToolSpec(
        "task",
        "Task list and delegation. op: delegate (planner runs a long job in the background), add, status, stop.",
        {
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["delegate", "add", "status", "stop"]},
                "text": {"type": "string"},
            },
            "required": ["op"],
        },
    ),
]

REF = re.compile(r'@(?:"([^"]+)"|\'([^\']+)\'|(t\d+)\b)')
BARE_TARGET = re.compile(r'^((?:click|double|right|move|scroll)\s+)(?:"([^"]+)"|\'([^\']+)\')', re.I)
RAW_TOLERANCE_PX = 16


@dataclass
class LiveMetrics:
    started_t: float = 0.0
    frames_sent: int = 0
    frames_skipped: int = 0
    crops_sent: int = 0
    audio_s: float = 0.0
    tool_calls: list[dict] = field(default_factory=list)
    usage: Usage = field(default_factory=Usage)
    decisions: int = 0
    decision_tokens: int = 0
    interrupts: int = 0
    errors: list[str] = field(default_factory=list)
    speech_events: list[tuple[float, bool]] = field(default_factory=list)


def voiced(pcm: bytes, threshold: float = 0.01) -> bool:
    """Cheap energy check on PCM16LE (RMS over full scale)."""
    import array
    import math

    a = array.array("h")
    a.frombytes(pcm[: len(pcm) // 2 * 2][:4800])  # first 100 ms is plenty
    if not a:
        return False
    return math.sqrt(sum(x * x for x in a[::4]) / len(a[::4])) / 32768 > threshold


def diff_box(
    prev: Image.Image | None, cur: Image.Image, threshold: int = 24
) -> tuple[float, tuple[int, int, int, int] | None]:
    """(changed fraction 0..1, bounding box in `cur` pixels) between frames."""
    if prev is None or prev.size != cur.size:
        return 1.0, (0, 0, cur.width, cur.height)
    w = 160
    h = max(1, round(cur.height * w / cur.width))
    a = prev.convert("L").resize((w, h))
    b = cur.convert("L").resize((w, h))
    d = ImageChops.difference(a, b).point(lambda v: 255 if v > threshold else 0)
    box = d.getbbox()
    if box is None:
        return 0.0, None
    sx, sy = cur.width / w, cur.height / h
    full = (int(box[0] * sx), int(box[1] * sy), int(box[2] * sx) + 1, int(box[3] * sy) + 1)
    frac = (box[2] - box[0]) * (box[3] - box[1]) / (w * h)
    return frac, full


# Outcome words that mean the line did not run. They also appear inside text
# the user asked to type, so only the outcome is inspected, never the command.
_ACT_FAIL = ("denied", "error", "skipped", "busy", "refused")


def _escaped(text: str, i: int) -> bool:
    """Whether the quote at text[i] is escaped: an odd run of backslashes
    before it. quote() writes a name ending in a backslash as two backslashes
    and then the closing quote, which is not escaped."""
    n = 0
    while i - n - 1 >= 0 and text[i - n - 1] == "\\":
        n += 1
    return n % 2 == 1


def _trailing_group(text: str) -> str | None:
    """The text inside the last balanced parenthesis group at the end of
    `text`, or None. Parentheses inside double-quoted text (element names,
    typed text; inner quotes are backslash-escaped) do not count."""
    if not text.endswith(")"):
        return None
    depth, quoted = 0, False
    for i in range(len(text) - 1, -1, -1):
        c = text[i]
        if c == '"' and not _escaped(text, i):
            quoted = not quoted
        elif quoted:
            continue
        elif c == ")":
            depth += 1
        elif c == "(":
            depth -= 1
            if depth == 0:
                return text[i + 1 : -1]
    return None


def act_failed(status: str) -> bool:
    """True when one `act` result says that line did not run.

    A result is either a bare outcome (`busy: ...`, `denied: ...`) or a command
    plus the outcome the brain appends (`type "busy" (ok)`,
    `click 1 2 (denied: risk 1.00 (not confirmed))`).
    """
    text = (status or "").strip()
    if not text or text == "no result":
        return True
    # Only the brain's own trailing group counts: a reason can quote an
    # element name such as button "Send (ok)", which must never read as ok.
    outcome = _trailing_group(text)
    if outcome is None or not outcome.startswith((*_ACT_FAIL, "ok", "pointer ")):
        # No outcome group the brain wrote (bare "busy: ...", or a status
        # that cannot be read): fail closed, so it never lets a batch go on.
        return not text.endswith("(ok)")
    if outcome.startswith("ok"):
        return False
    if outcome.startswith("pointer "):
        kind = outcome.split()[1].rstrip(",") if len(outcome.split()) > 1 else ""
        return kind not in {"done", "pressed"}
    return outcome.startswith(_ACT_FAIL)


class LiveAgent:
    def __init__(
        self,
        session,
        backend: LiveBackend,
        resolver: Resolver,
        decider,
        *,
        crop_below: float = 0.3,
        keepalive_s: float = 60.0,
        idle_gap_s: float = 3.0,
        busy_hold_s: float = 4.0,
    ):
        self.s = session
        self.backend = backend
        self.resolver = resolver
        self.decider = decider
        self.crop_below = crop_below
        self.keepalive_s = keepalive_s
        # Frame pacing (LiveKit-style): the backend's max fps while the user
        # speaks or the agent acts, one frame per `idle_gap_s` otherwise.
        self.idle_gap_s = idle_gap_s
        self.busy_hold_s = busy_hold_s
        self.last_voice_t = -1e9
        self.last_tool_t = -1e9
        self.trace: list[dict[str, Any]] = []
        self.metrics = LiveMetrics()
        self.refs: dict[str, Found] = {}
        self.tasks: set[asyncio.Task] = set()
        self._tool_tasks: dict[str, asyncio.Task] = {}
        self._cancelled_calls: set[str] = set()
        self.loops: list[asyncio.Task] = []
        self.audio_q: asyncio.Queue[bytes | None] = asyncio.Queue(maxsize=500)
        self.act_lock = asyncio.Lock()
        self.last_act_t: float | None = None
        self.agent_text = ""
        self.user_text = ""
        self.closed = False

    # ---------------------------------------------------------------- lifecycle
    async def start(self) -> None:
        await self.backend.connect(LIVE_PROMPT, TOOLS)
        self.metrics.started_t = self.s.clock.now()
        self.loops = [
            asyncio.create_task(self._events()),
            asyncio.create_task(self._frames()),
            asyncio.create_task(self._audio()),
        ]

    async def close(self) -> None:
        self.closed = True
        self.cancel_tools()
        # A provider disconnect initiates shutdown from the event loop task itself.
        others = [t for t in self.loops if t is not asyncio.current_task()]
        for t in others:
            t.cancel()
        await asyncio.gather(*others, return_exceptions=True)
        await self.backend.close()

    def cancel_tools(self) -> None:
        for t in list(self.tasks):
            t.cancel()

    def feed_audio(self, pcm: bytes) -> None:
        """Client mic PCM16 24 kHz. Never blocks the receive loop."""
        try:
            self.audio_q.put_nowait(pcm)
        except asyncio.QueueFull:
            pass

    # ------------------------------------------------------------------- pumps
    async def _audio(self) -> None:
        while True:
            pcm = await self.audio_q.get()
            if pcm is None:
                return
            self.metrics.audio_s += len(pcm) / 2 / 24000
            if voiced(pcm):
                self.last_voice_t = self.s.clock.now()
            await self.backend.send_audio(pcm, 24000)

    def frame_gap(self) -> float:
        """Seconds between frames right now (see __init__)."""
        now = self.s.clock.now()
        busy = now - self.last_voice_t < 1.0 or now - self.last_tool_t < self.busy_hold_s or bool(self.tasks)
        fast = 1.0 / max(0.05, self.backend.max_fps)
        return fast if busy else max(fast, self.idle_gap_s)

    async def _frames(self) -> None:
        """Change-gated frames at <= the backend's fps (paced by activity);
        crops of small changes for backends that bill each image separately."""
        ring = self.s.ring
        last_seq, last_sent, prev = 0, -1e9, None
        while True:
            f = await ring.wait_for(lambda f, after=last_seq: f.seq > after, timeout=5)
            if f is None:
                f = ring.newest()
                idle = getattr(self.backend, "idle_s", 0.0)
                if f is not None and prev is not None and idle > self.keepalive_s:
                    await self.backend.send_frame(f)  # keeps the 120 s idle timer away
                continue
            # Wait out the gap, but wake early when the user starts talking.
            while (wait := self.frame_gap() - (time.monotonic() - last_sent)) > 0:
                await asyncio.sleep(min(wait, 0.1))
            f = ring.newest()
            last_seq = f.seq
            try:
                with Image.open(BytesIO(f.jpeg)) as im:
                    img = im.convert("RGB")
            except Exception:
                continue
            frac, box = diff_box(prev, img)
            if box is None:
                self.metrics.frames_skipped += 1
                continue
            send, note = f, ""
            if self.backend.prefers_crops and prev is not None and frac < self.crop_below:
                send, note = self._crop(f, img, box)
                self.metrics.crops_sent += 1
            if await self.backend.send_frame(send, note):
                self.metrics.frames_sent += 1
                last_sent = time.monotonic()
                prev = img

    def _crop(self, f: Frame, img: Image.Image, box) -> tuple[Frame, str]:
        x0, y0, x1, y1 = box
        pad = 24
        x0, y0 = max(0, x0 - pad), max(0, y0 - pad)
        x1, y1 = min(img.width, x1 + pad), min(img.height, y1 + pad)
        buf = BytesIO()
        img.crop((x0, y0, x1, y1)).save(buf, "JPEG", quality=75)
        note = f"Screen update: only the region x={x0} y={y0} w={x1 - x0} h={y1 - y0} of the {img.width}x{img.height} screen changed; this image is that region."
        return Frame(
            buf.getvalue(), x1 - x0, y1 - y0, f.t, seq=f.seq, meta=dict(f.meta, crop=[x0, y0, x1 - x0, y1 - y0])
        ), note

    async def _events(self) -> None:
        async for ev in self.backend.events():
            try:
                await self._on_event(ev)
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                self.metrics.errors.append(f"{type(exc).__name__}: {exc}"[:200])
            if ev.kind == "closed":
                if self.s.live is self:
                    await self.s.live_stop(disconnected=True)
                return

    async def _on_event(self, ev: LiveEvent) -> None:
        s = self.s
        if ev.kind == "tool_call":
            t = asyncio.create_task(self._tool(ev))
            self.tasks.add(t)
            if ev.call_id:
                self._tool_tasks[ev.call_id] = t

            def _done(task: asyncio.Task, cid: str = ev.call_id) -> None:
                self.tasks.discard(task)
                if cid:
                    self._cancelled_calls.discard(cid)
                    if self._tool_tasks.get(cid) is task:
                        self._tool_tasks.pop(cid, None)

            t.add_done_callback(_done)
        elif ev.kind == "tool_cancel":
            for cid in ev.args.get("ids") or ():
                cid_str = str(cid)
                task = self._tool_tasks.get(cid_str)
                if task is not None and not task.done():
                    self._cancelled_calls.add(cid_str)
                    task.cancel()
        elif ev.kind == "transcript_in":
            self.user_text = (self.user_text + ev.text) if not ev.final else ev.text
            self.trace.append({"t": round(s.clock.now(), 3), "user": self.user_text[-200:]})
            await s.emit("live.transcript", role="user", text=self.user_text[-400:], final=ev.final)
        elif ev.kind == "transcript_out":
            self.agent_text += ev.text
            await s.emit("live.transcript", role="agent", text=self.agent_text[-400:], final=False)
        elif ev.kind == "audio_out":
            await s.emit_media(3, ev.audio)
        elif ev.kind == "activity":
            self.metrics.speech_events.append((s.clock.now(), ev.active))
            self.trace.append({"t": round(s.clock.now(), 3), "vad": "start" if ev.active else "end"})
            if ev.active:
                self.user_text = ""
            await s.emit("live.activity", who="user", active=ev.active)
        elif ev.kind == "interrupted":
            self.metrics.interrupts += 1
            await s.emit("live.activity", who="agent", active=False, interrupted=True)
        elif ev.kind == "turn_complete":
            if self.agent_text.strip():
                self.trace.append({"t": round(s.clock.now(), 3), "agent": self.agent_text[-200:]})
                await s.emit("live.transcript", role="agent", text=self.agent_text[-400:], final=True)
            self.agent_text = ""
        elif ev.kind == "usage" and ev.usage:
            self.metrics.usage.add(ev.usage)
        elif ev.kind == "error":
            self.metrics.errors.append(ev.text[:200])

    # ------------------------------------------------------------------- tools
    async def _tool(self, ev: LiveEvent) -> None:
        t0 = self.s.clock.now()
        self.last_tool_t = t0
        handler = {
            "file": self.tool_file,
            "shell": self.tool_shell,
            "clipboard": self.tool_clipboard,
            "act": self.tool_act,
            "find": self.tool_find,
            "check": self.tool_check,
            "say": self.tool_say,
            "task": self.tool_task,
            "draw": self.tool_draw,
        }.get(ev.name)
        try:
            result = await handler(**ev.args) if handler else {"ok": False, "error": f"unknown tool {ev.name}"}
        except asyncio.CancelledError:
            if ev.call_id in self._cancelled_calls:
                self._cancelled_calls.discard(ev.call_id)
                raise
            result = {"ok": False, "error": "stopped by the user"}
            await self._reply(ev, result)
            raise
        except TypeError as exc:
            result = {"ok": False, "error": f"bad arguments: {exc}"[:200]}
        except Exception as exc:
            result = {"ok": False, "error": f"{type(exc).__name__}: {exc}"[:200]}
        done = self.s.clock.now()
        self.last_tool_t = done
        self.metrics.tool_calls.append(
            {"t": t0, "done_t": done, "name": ev.name, "args": ev.args, "ok": bool(result.get("ok", True))}
        )
        self.trace.append(
            {"t": round(t0, 3), "ms": round((done - t0) * 1000), "tool": ev.name, "args": ev.args, "result": result}
        )
        try:
            log_dir = Path("runs")
            try:
                log_dir.mkdir(exist_ok=True)
                log_path = log_dir / "live-latest.jsonl"
                with log_path.open("a", encoding="utf-8") as lf:
                    lf.write(json.dumps(self.trace[-1], ensure_ascii=False) + "\n")
            except OSError:
                fallback_dir = Path.home() / ".local" / "state" / "aerovision"
                fallback_dir.mkdir(parents=True, exist_ok=True)
                with (fallback_dir / "live-latest.jsonl").open("a", encoding="utf-8") as lf:
                    lf.write(json.dumps(self.trace[-1], ensure_ascii=False) + "\n")
        except Exception:
            pass
        await self._reply(ev, result)

    async def _reply(self, ev: LiveEvent, result: dict) -> None:
        try:
            await self.backend.send_tool_result(ev.call_id, ev.name, result)
        except Exception as exc:
            self.metrics.errors.append(f"tool reply: {exc}"[:200])

    def _ref(self, found: Found) -> str:
        key = f"t{len(self.refs) + 1}"
        self.refs[key] = found
        return key

    async def tool_find(self, target: str = "") -> dict:
        f = await self.resolver.find(target, wait_s=0.6)
        if f is None:
            return {"ok": True, "found": False, "target": target}
        await self.s.emit(
            "ink.draw",
            shape="circle",
            params={"x": f.x - 14, "y": f.y - 14, "w": 28, "h": 28},
            color="#4285ff",
            ttl_ms=900,
        )
        return {"ok": True, "found": True, "ref": self._ref(f), "label": f.label, "via": f.via}

    async def _resolve_line(self, line: str) -> tuple[str | None, str | None]:
        """Replace @"target" / @tN (or bare quoted "target" after a pointer verb) with coordinates."""
        m = REF.search(line)
        if not m:
            bm = BARE_TARGET.match(line)
            if bm:
                desc = bm.group(2) or bm.group(3)
                f = await self.resolver.find(desc)
                if f is None:
                    return None, f"could not find {desc!r} on screen"
                self._ref(f)
                return bm.group(1) + f"{f.x} {f.y}" + line[bm.end() :], None
        if m:
            desc = m.group(1) or m.group(2)
            if desc:
                f = await self.resolver.find(desc)
                if f is None:
                    return None, f"could not find {desc!r} on screen"
                self._ref(f)
            else:
                f = self.refs.get(m.group(3))
                if f is None:
                    return None, f"unknown ref {m.group(3)}"
            return line[: m.start()] + f"{f.x} {f.y}" + line[m.end() :], None
        frame = self.s.ring.newest()
        p = parse_line(line, width=frame.width if frame else None, height=frame.height if frame else None)
        if isinstance(p, Rejected):
            return None, f"bad line {line!r}: {p.reason}"
        if p is None:
            return None, f"not a command: {line!r}"
        if p.verb in POINTER:
            x, y = p.args.get("x", p.args.get("x1")), p.args.get("y", p.args.get("y1"))
            near = any(
                abs(f.x - x) <= RAW_TOLERANCE_PX and abs(f.y - y) <= RAW_TOLERANCE_PX for f in self.refs.values()
            )
            if not near:
                return None, f'{line!r}: use @"description" or a find ref, not raw coordinates'
        return line, None

    async def tool_act(self, lines: list[str] | str = ()) -> dict:
        if isinstance(lines, str):
            lines = [l for l in lines.splitlines() if l.strip()]
        if not lines:
            return {"ok": False, "error": "no lines"}
        done: list[str] = []
        async with self.act_lock:
            for line in lines[:12]:
                resolved, err = await self._resolve_line(line.strip())
                if err:
                    return {"ok": False, "done": done, "error": err}
                out = await self.s.live_act([resolved])
                status = out[-1] if out else "no result"
                done.append(status)
                self.last_act_t = self.s.clock.now()
                if act_failed(status):
                    return {"ok": False, "done": done, "error": status}
        return {"ok": True, "done": done}

    async def tool_draw(self, lines: list[str] | str = ()) -> dict:
        """Draw lines only (draw.py), through the same path as act: the brain's
        draw limits, the client's checks. @"target" becomes its centre."""
        if isinstance(lines, str):
            lines = [l for l in lines.splitlines() if l.strip()]
        if not lines:
            return {"ok": False, "error": "no lines"}
        frame = self.s.ring.newest()
        ready: list[str] = []
        for line in lines[:12]:
            line = line.strip()
            while m := REF.search(line):
                desc = m.group(1) or m.group(2)
                f = await self.resolver.find(desc) if desc else self.refs.get(m.group(3))
                if f is None:
                    return {"ok": False, "error": f"could not find {desc or m.group(3)!r} on screen"}
                if desc:
                    self._ref(f)
                line = line[: m.start()] + f"{f.x} {f.y}" + line[m.end() :]
            p = parse_line(line, width=frame.width if frame else None, height=frame.height if frame else None)
            if not isinstance(p, Command) or p.verb not in draw.ALL_DRAW_VERBS:
                reason = p.reason if isinstance(p, Rejected) else "not a draw line"
                return {"ok": False, "error": f"{line!r}: {reason}"}
            ready.append(p.raw)
        async with self.act_lock:
            out = await self.s.live_act(ready)
        return {"ok": not any("denied" in o or "error" in o or "not drawn" in o for o in out), "done": out}

    async def tool_check(self, question: str = "") -> dict:
        if self.last_act_t is not None:
            # look at a frame taken after the last action
            await self.s.ring.wait_for(lambda f: f.t > self.last_act_t + 0.15, timeout=1.2)
        frame = self.s.ring.newest()
        if frame is None:
            return {"ok": False, "error": "no screen frame"}
        q = Question(name="check", kind="predicate", instructions=question or "Is the task done?")
        answers = await asyncio.wait_for(self.decider.decide([q], images=[frame]), 8)
        self.metrics.decisions += 1
        p = answers[0].probability if answers else None
        if p is None:
            return {"ok": False, "error": "no answer"}
        return {"ok": True, "answer": "yes" if p >= 0.5 else "no", "probability": round(p, 2)}

    async def tool_say(self, text: str = "") -> dict:
        await self.s.emit("say", text=text[:300])
        return {"ok": True}

    async def _confirm_user(self, summary: str) -> bool:
        s = self.s
        if not hasattr(s, "request"):
            return True
        key = uuid.uuid4().hex
        if hasattr(s, "label"):
            await s.label("Waiting for you")
        approved = await s.request(
            key,
            "confirm.request",
            25,
            confirm_id=key,
            cmd_id=getattr(s, "cmd_id", key),
            summary=summary[:120],
            countdown_s=25,
        )
        if hasattr(s, "label"):
            await s.label("Working")
        return approved is True

    @staticmethod
    def _known_folder(kind: str) -> Path:
        home = Path.home()
        fallback = {"desktop": home / "Desktop", "documents": home / "Documents", "downloads": home / "Downloads"}[kind]
        if sys.platform != "win32":
            return fallback
        try:
            import ctypes
            from ctypes import wintypes

            class GUID(ctypes.Structure):
                _fields_ = [
                    ("Data1", wintypes.DWORD),
                    ("Data2", wintypes.WORD),
                    ("Data3", wintypes.WORD),
                    ("Data4", ctypes.c_ubyte * 8),
                ]

            ids = {
                "desktop": GUID(0xB4BFCC3A, 0xDB2C, 0x424C, (ctypes.c_ubyte * 8)(0xB0, 0x29, 0x7F, 0xE9, 0x9A, 0x87, 0xC6, 0x41)),
                "documents": GUID(0xFDD39AD0, 0x238F, 0x46AF, (ctypes.c_ubyte * 8)(0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7)),
                "downloads": GUID(0x374DE290, 0x123F, 0x4565, (ctypes.c_ubyte * 8)(0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B)),
            }
            shell32 = ctypes.windll.shell32
            ole32 = ctypes.windll.ole32
            p_path = ctypes.c_wchar_p()
            hr = shell32.SHGetKnownFolderPath(ctypes.byref(ids[kind]), 0, None, ctypes.byref(p_path))
            if hr == 0 and p_path.value:
                res = Path(p_path.value)
                ole32.CoTaskMemFree(p_path)
                return res
        except Exception:
            pass
        return fallback

    @staticmethod
    def _notify_shell_dir(directory: Path) -> None:
        if sys.platform != "win32":
            return
        try:
            import ctypes

            SHCNE_UPDATEDIR = 0x00001000
            SHCNF_PATHW = 0x0005
            ctypes.windll.shell32.SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_PATHW, str(directory), None)
        except Exception:
            pass

    def _resolve_path(self, raw: str) -> Path:
        s = (raw or "").strip().strip('"').strip("'")
        desktop = self._known_folder("desktop")
        documents = self._known_folder("documents")
        downloads = self._known_folder("downloads")
        norm = s.replace("\\", "/")
        lower = norm.lower()
        prefixes = {
            "desktop/": desktop,
            "桌面/": desktop,
            "documents/": documents,
            "文档/": documents,
            "downloads/": downloads,
            "下载/": downloads,
        }
        if lower in ("desktop", "桌面"):
            return desktop
        if lower in ("documents", "文档"):
            return documents
        if lower in ("downloads", "下载"):
            return downloads
        for pre, base in prefixes.items():
            if lower.startswith(pre):
                return (base / norm[len(pre) :]).resolve()
        p = Path(os.path.expandvars(os.path.expanduser(s)))
        if not p.is_absolute():
            p = desktop / p
        return p.resolve()

    async def tool_file(
        self,
        op: str = "read",
        path: str = "",
        content: str = "",
        dest: str = "",
        open_after: bool = False,
    ) -> dict:
        op = (op or "").strip().lower()
        if not path.strip():
            return {"ok": False, "error": "path is required"}
        p = self._resolve_path(path)
        mutating = op in ("write", "create", "append", "mkdir", "move", "rename", "delete")
        mode = getattr(self.s, "mode", "drive")
        if mutating and mode in ("dry-run", "guide"):
            return {"ok": False, "error": f"{mode} mode: file {op} is disabled"}

        try:
            if op == "list":
                if not p.exists():
                    return {"ok": False, "error": f"not found: {p}"}
                if not p.is_dir():
                    return {"ok": False, "error": f"not a directory: {p}"}
                entries = sorted(p.iterdir(), key=lambda x: (not x.is_dir(), x.name.lower()))[:60]
                return {
                    "ok": True,
                    "path": str(p),
                    "items": [{"name": e.name, "dir": e.is_dir()} for e in entries],
                }
            if op == "read":
                if not p.is_file():
                    return {"ok": False, "error": f"file not found: {p}"}
                txt = p.read_text(encoding="utf-8", errors="replace")
                return {"ok": True, "path": str(p), "content": txt[:8000], "truncated": len(txt) > 8000}
            if op == "mkdir":
                p.mkdir(parents=True, exist_ok=True)
                self._notify_shell_dir(p.parent)
                if open_after and sys.platform == "win32":
                    os.startfile(str(p))
                return {"ok": True, "path": str(p), "created": True}
            if op in ("write", "create"):
                p.parent.mkdir(parents=True, exist_ok=True)
                enc = "utf-8-sig" if (sys.platform == "win32" and p.suffix.lower() == ".txt") else "utf-8"
                p.write_text(content or "", encoding=enc)
                self._notify_shell_dir(p.parent)
                if open_after and sys.platform == "win32":
                    os.startfile(str(p))
                return {"ok": True, "path": str(p), "bytes": len((content or "").encode("utf-8"))}
            if op == "append":
                p.parent.mkdir(parents=True, exist_ok=True)
                with p.open("a", encoding="utf-8") as f:
                    f.write(content or "")
                return {"ok": True, "path": str(p), "appended": True}
            if op in ("move", "rename"):
                if not dest.strip():
                    return {"ok": False, "error": "dest is required for move/rename"}
                d = self._resolve_path(dest)
                if not p.exists():
                    return {"ok": False, "error": f"source not found: {p}"}
                d.parent.mkdir(parents=True, exist_ok=True)
                shutil.move(str(p), str(d))
                return {"ok": True, "from": str(p), "to": str(d)}
            if op == "delete":
                if not p.exists():
                    return {"ok": False, "error": f"not found: {p}"}
                if not await self._confirm_user(f"删除 {p.name}"):
                    return {"ok": False, "error": "denied by user"}
                if p.is_dir():
                    shutil.rmtree(p)
                else:
                    p.unlink()
                return {"ok": True, "deleted": str(p)}
            return {"ok": False, "error": f"unknown file op: {op}"}
        except Exception as exc:
            return {"ok": False, "error": f"{type(exc).__name__}: {exc}"[:240]}

    async def tool_shell(self, command: str = "", timeout_s: int = 20) -> dict:
        cmd = (command or "").strip()
        if not cmd:
            return {"ok": False, "error": "command is required"}
        mode = getattr(self.s, "mode", "drive")
        if mode in ("dry-run", "guide"):
            return {"ok": False, "error": f"{mode} mode: shell is disabled"}

        risky = re.search(
            r"(?i)\b(rm|del|erase|rmdir|remove-item|format-|stop-computer|restart-computer|shutdown|"
            r"taskkill|diskpart|clear-content|reg\s+delete|set-executionpolicy|net\s+user)\b",
            cmd,
        )
        if risky:
            if not await self._confirm_user(f"运行命令: {cmd[:60]}"):
                return {"ok": False, "error": "denied by user"}

        t = max(2, min(int(timeout_s or 20), 60))
        if sys.platform == "win32":
            wrapped = (
                "$PSDefaultParameterValues['*:Encoding']='utf8'; "
                "[Console]::InputEncoding=[System.Text.Encoding]::UTF8; "
                "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; "
                + cmd
            )
            argv = ["powershell", "-NoProfile", "-NonInteractive", "-Command", wrapped]
        else:
            argv = ["sh", "-c", cmd]

        def _run():
            kwargs: dict[str, Any] = {
                "capture_output": True,
                "text": True,
                "encoding": "utf-8",
                "errors": "replace",
                "timeout": t,
            }
            if sys.platform == "win32":
                kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
            return subprocess.run(argv, **kwargs)

        try:
            cp = await asyncio.to_thread(_run)
            return {
                "ok": cp.returncode == 0,
                "returncode": cp.returncode,
                "stdout": (cp.stdout or "").strip()[:3000],
                "stderr": (cp.stderr or "").strip()[:1000],
            }
        except subprocess.TimeoutExpired:
            return {"ok": False, "error": f"command timed out after {t}s"}
        except Exception as exc:
            return {"ok": False, "error": f"{type(exc).__name__}: {exc}"[:240]}

    async def tool_clipboard(
        self,
        op: str = "get",
        text: str = "",
        paste: bool = False,
        select_all: bool = False,
    ) -> dict:
        op = (op or "get").strip().lower()
        if sys.platform != "win32":
            return {"ok": False, "error": "clipboard only implemented on Windows"}

        import ctypes
        from ctypes import wintypes

        CF_UNICODETEXT = 13
        GMEM_MOVEABLE = 0x0002
        u32 = ctypes.windll.user32
        k32 = ctypes.windll.kernel32
        u32.OpenClipboard.argtypes = [wintypes.HWND]
        u32.OpenClipboard.restype = wintypes.BOOL
        u32.CloseClipboard.argtypes = []
        u32.CloseClipboard.restype = wintypes.BOOL
        u32.EmptyClipboard.argtypes = []
        u32.EmptyClipboard.restype = wintypes.BOOL
        u32.GetClipboardData.argtypes = [wintypes.UINT]
        u32.GetClipboardData.restype = wintypes.HANDLE
        u32.SetClipboardData.argtypes = [wintypes.UINT, wintypes.HANDLE]
        u32.SetClipboardData.restype = wintypes.HANDLE
        k32.GlobalAlloc.argtypes = [wintypes.UINT, ctypes.c_size_t]
        k32.GlobalAlloc.restype = wintypes.HGLOBAL
        k32.GlobalLock.argtypes = [wintypes.HGLOBAL]
        k32.GlobalLock.restype = ctypes.c_void_p
        k32.GlobalUnlock.argtypes = [wintypes.HGLOBAL]
        k32.GlobalUnlock.restype = wintypes.BOOL

        if op == "get":
            def _get() -> str:
                if not u32.OpenClipboard(None):
                    raise RuntimeError("OpenClipboard failed")
                try:
                    h = u32.GetClipboardData(CF_UNICODETEXT)
                    if not h:
                        return ""
                    ptr = k32.GlobalLock(h)
                    if not ptr:
                        return ""
                    try:
                        return ctypes.wstring_at(ptr)
                    finally:
                        k32.GlobalUnlock(h)
                finally:
                    u32.CloseClipboard()

            try:
                val = await asyncio.to_thread(_get)
                return {"ok": True, "text": val[:4000]}
            except Exception as exc:
                return {"ok": False, "error": str(exc)[:200]}

        if op == "set":
            def _set(val: str) -> None:
                data = (val + "\0").encode("utf-16-le")
                h = k32.GlobalAlloc(GMEM_MOVEABLE, len(data))
                if not h:
                    raise RuntimeError("GlobalAlloc failed")
                ptr = k32.GlobalLock(h)
                if not ptr:
                    raise RuntimeError("GlobalLock failed")
                ctypes.memmove(ptr, data, len(data))
                k32.GlobalUnlock(h)
                if not u32.OpenClipboard(None):
                    raise RuntimeError("OpenClipboard failed")
                try:
                    u32.EmptyClipboard()
                    if not u32.SetClipboardData(CF_UNICODETEXT, h):
                        raise RuntimeError("SetClipboardData failed")
                finally:
                    u32.CloseClipboard()

            try:
                await asyncio.to_thread(_set, text or "")
            except Exception as exc:
                return {"ok": False, "error": str(exc)[:200]}
            if paste:
                async with self.act_lock:
                    cmds = ["press ctrl+a", "press ctrl+v"] if select_all else ["press ctrl+v"]
                    out = await self.s.live_act(cmds)
                status = out[-1] if out else "no result"
                if act_failed(status) or any("busy:" in str(x).lower() for x in out):
                    return {"ok": False, "pasted": False, "error": status, "done": out}
                return {"ok": True, "pasted": True, "done": out}
            return {"ok": True, "pasted": False}

        return {"ok": False, "error": f"unknown clipboard op: {op}"}

    async def tool_task(self, op: str = "status", text: str = "") -> dict:
        s = self.s
        if op == "delegate":
            if not text.strip():
                return {"ok": False, "error": "delegate needs text"}
            try:
                # The live model wrote this text: never a user task for memory.
                t = await s.start(text, user=False)
            except ValueError as exc:
                return {"ok": False, "error": str(exc)}
            watcher = asyncio.create_task(self._watch_delegate(t["task_id"]))
            self.tasks.add(watcher)
            watcher.add_done_callback(self.tasks.discard)
            return {
                "ok": True,
                "task_id": t["task_id"],
                "state": t["state"],
                "note": "the planner is working; you will get a note when it ends",
            }
        if op == "add":
            t = s.tasks.add(text)
            await s.publish_tasks()
            return {"ok": True, "task_id": t.id}
        if op == "stop":
            await s.stop()
            return {"ok": True}
        return {"ok": True, "tasks": [s.describe(t) for t in s.tasks.list()][-8:]}

    async def _watch_delegate(self, task_id: int) -> None:
        job = self.s.job
        if job is not None:
            await asyncio.gather(job, return_exceptions=True)
        d = self.s.describe(self.s.tasks.get(task_id))
        note = (d.get("notes") or [""])[-1]
        await self.backend.send_text(f"[Freefall note] Delegated task #{task_id} ended ({d['state']}): {note}"[:500])

    # ----------------------------------------------------------------- report
    def summary(self) -> dict[str, Any]:
        m = self.metrics
        mins = max(1e-6, (self.s.clock.now() - m.started_t) / 60)
        return {
            "provider": self.backend.name,
            "frames_sent": m.frames_sent,
            "frames_per_min": round(m.frames_sent / mins, 1),
            "crops_sent": m.crops_sent,
            "audio_s": round(m.audio_s, 1),
            "tool_calls": len(m.tool_calls),
            "usage": json.loads(json.dumps(m.usage.__dict__)),
            "cost_usd": round(m.usage.cost(self.backend.model), 5),
            "resolver": dict(self.resolver.stats),
            "decisions": m.decisions,
            "interrupts": m.interrupts,
            "errors": m.errors[-5:],
        }
